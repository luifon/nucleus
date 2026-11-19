//! The executables Nucleus runs for the issue pipeline (ADR-036): `git` and
//! `gh`, resolved once to canonical absolute paths (symlinks followed to the
//! real file) and pinned by SHA-256.
//!
//! Every git and gh process work starts goes through [`Pin::command`],
//! which checks the file's hash immediately before it spawns the process;
//! a changed file is a [`ToolChanged`] error and the pipeline blocks the
//! item. `git` is pinned once per process (the first use, or
//! [`pin_git_at`]); `gh` is pinned when the pipeline context opens, and
//! work with a GitHub source refuses to start when `gh` cannot be found.
//!
//! The implementation agent runs as the same OS user, so it could replace
//! either file between two ticks, and the next tick would pin the replaced
//! file; only an OS sandbox or a separate OS identity closes that, and the
//! operator deferred it.

use anyhow::{bail, Context, Result};
use std::path::{Path, PathBuf};

/// A pinned executable changed (or became unreadable) since it was pinned.
#[derive(Debug)]
pub struct ToolChanged(pub String);

impl std::fmt::Display for ToolChanged {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}
impl std::error::Error for ToolChanged {}

/// One pinned executable: its canonical path and SHA-256.
#[derive(Debug, Clone)]
pub struct Pin {
    pub path: PathBuf,
    sha256: String,
}

impl Pin {
    pub fn new(path: &Path) -> Result<Pin> {
        let path = path.canonicalize().with_context(|| format!("resolving {}", path.display()))?;
        let sha256 = file_sha256(&path)?;
        Ok(Pin { path, sha256 })
    }

    /// `Err(reason)` when the file changed or cannot be read.
    pub fn verify(&self) -> std::result::Result<(), String> {
        match file_sha256(&self.path) {
            Ok(h) if h == self.sha256 => Ok(()),
            Ok(_) => Err(format!("executable-changed: {}", name(&self.path))),
            Err(_) => Err(format!("executable-unreadable: {}", name(&self.path))),
        }
    }

    /// A command for this executable, created only after the hash check
    /// passed. Other features use it; work starts git and gh only through
    /// [`Pin::start`].
    pub fn command(&self) -> Result<tokio::process::Command> {
        self.verify().map_err(|why| anyhow::Error::new(ToolChanged(why)))?;
        Ok(tokio::process::Command::new(&self.path))
    }

    /// The only way work starts git or gh: the hash check, then, in a test
    /// instance, the spawn guard ([`TestInstanceGuard`]) on `args` (git: the
    /// subcommand and its arguments; gh: every argument), then the start is
    /// logged ([`spawn_log`]). The caller adds the arguments to the command.
    pub fn start(&self, tool: Tool, args: &[&str]) -> Result<tokio::process::Command> {
        self.verify().map_err(|why| anyhow::Error::new(ToolChanged(why)))?;
        if let Some(g) = GUARD.get() {
            let checked = match tool {
                Tool::Git => g.check_git(args),
                Tool::Gh => Err("gh is never started in a test instance".to_string()),
            };
            if let Err(why) = checked {
                record(tool, args, Some(why.clone()));
                return Err(anyhow::Error::new(TestInstanceRefused(format!("{}: {why}", tool.as_str()))));
            }
        }
        record(tool, args, None);
        Ok(tokio::process::Command::new(&self.path))
    }
}

/// The executables work starts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tool {
    Git,
    Gh,
}

impl Tool {
    pub fn as_str(self) -> &'static str {
        match self {
            Tool::Git => "git",
            Tool::Gh => "gh",
        }
    }
}

/// The spawn guard refused a start in a test instance.
#[derive(Debug)]
pub struct TestInstanceRefused(pub String);

impl std::fmt::Display for TestInstanceRefused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "test-instance-refused: {}", self.0)
    }
}
impl std::error::Error for TestInstanceRefused {}

/// What a test instance may start (ADR-049 P3): never gh; git only locally,
/// or against a remote that is the scratch repository of a work repository
/// (a local path strictly inside the workspace root) or a path inside the
/// work clones folder (the mirror a clone fetches from). Set once per
/// process when a test instance opens the work pipeline
/// ([`enter_test_instance`]); nothing unsets it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TestInstanceGuard {
    /// The scratch remotes, resolved (links followed).
    pub remotes: Vec<PathBuf>,
    /// The work clones folder, resolved.
    pub clones_dir: PathBuf,
}

/// The git subcommands that talk to a remote and name it as their first
/// argument that is not an option.
const NAMED_REMOTE: &[&str] = super::git::NETWORK_SUBCOMMANDS;
/// Git subcommands that can reach a remote another way; refused in a test
/// instance (work does not use them).
const OTHER_NETWORK: &[&str] = &["remote", "submodule", "archive", "fetch-pack", "send-pack", "request-pull", "bundle"];

impl TestInstanceGuard {
    /// `Err(reason)` when a git start with `args` would talk to a remote
    /// other than the allowed ones.
    pub fn check_git(&self, args: &[&str]) -> std::result::Result<(), String> {
        let Some(sub) = args.iter().find(|a| !a.starts_with('-')) else { return Ok(()) };
        if OTHER_NETWORK.contains(sub) {
            return Err(format!("git {sub} is not started in a test instance"));
        }
        if !NAMED_REMOTE.contains(sub) {
            return Ok(());
        }
        let mut after = args.iter().skip_while(|a| *a != sub).skip(1);
        let Some(remote) = after.find(|a| !a.starts_with('-')) else {
            return Err(format!("git {sub} without a remote is not started in a test instance"));
        };
        if !remote.starts_with('/') || remote.split('/').any(|c| c == "..") {
            return Err(format!("git {sub} to {remote:?}: only a local scratch remote is allowed in a test instance"));
        }
        let Some(real) = crate::instance::resolve(Path::new(remote)) else {
            return Err(format!("git {sub} to {remote:?}: the path cannot be resolved"));
        };
        if self.remotes.contains(&real) || (real != self.clones_dir && real.starts_with(&self.clones_dir)) {
            Ok(())
        } else {
            Err(format!("git {sub} to {remote:?}: not the scratch repository of a work repository"))
        }
    }
}

static GUARD: std::sync::OnceLock<TestInstanceGuard> = std::sync::OnceLock::new();

/// Enter the test-instance spawn guard for this process. A second call with
/// a different guard is an error; the guard is never left.
pub fn enter_test_instance(guard: TestInstanceGuard) -> Result<()> {
    let got = GUARD.get_or_init(|| guard.clone());
    if *got != guard {
        bail!("this process already entered another test-instance guard");
    }
    Ok(())
}

/// The guard this process entered, if any.
pub fn test_instance_guard() -> Option<&'static TestInstanceGuard> {
    GUARD.get()
}

/// One start of git or gh by work, as [`Pin::start`] saw it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SpawnRecord {
    pub tool: Tool,
    pub args: Vec<String>,
    /// Why the guard refused it; `None` when it was started.
    pub refused: Option<String>,
}

const SPAWN_LOG_MAX: usize = 1_000;
static SPAWNS: std::sync::Mutex<std::collections::VecDeque<SpawnRecord>> = std::sync::Mutex::new(std::collections::VecDeque::new());

fn record(tool: Tool, args: &[&str], refused: Option<String>) {
    if let Ok(mut log) = SPAWNS.lock() {
        if log.len() == SPAWN_LOG_MAX {
            log.pop_front();
        }
        log.push_back(SpawnRecord { tool, args: args.iter().map(|a| a.to_string()).collect(), refused });
    }
}

/// The last starts of git and gh by work in this process (at most 1 000),
/// oldest first.
pub fn spawn_log() -> Vec<SpawnRecord> {
    SPAWNS.lock().map(|l| l.iter().cloned().collect()).unwrap_or_default()
}

fn name(p: &Path) -> String {
    p.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default()
}

fn file_sha256(path: &Path) -> Result<String> {
    use sha2::{Digest, Sha256};
    use std::io::Read;
    let mut f = std::fs::File::open(path).with_context(|| format!("opening {}", path.display()))?;
    let mut h = Sha256::new();
    let mut buf = vec![0u8; 1 << 16];
    loop {
        let n = f.read(&mut buf)?;
        if n == 0 {
            break;
        }
        h.update(&buf[..n]);
    }
    Ok(h.finalize().iter().map(|b| format!("{b:02x}")).collect())
}

/// `name` as an absolute path: itself when absolute, else the first
/// executable file of that name on `PATH`.
pub fn resolve_bin(name: &str) -> Result<PathBuf> {
    let p = Path::new(name);
    if p.is_absolute() {
        if p.is_file() {
            return Ok(p.to_path_buf());
        }
        bail!("{name} does not exist");
    }
    if name.contains('/') || name.is_empty() {
        bail!("{name:?} is neither an absolute path nor a command name");
    }
    let path = std::env::var_os("PATH").context("PATH is not set")?;
    for dir in std::env::split_paths(&path) {
        let c = dir.join(name);
        if c.is_file() && c.is_absolute() {
            return Ok(c);
        }
    }
    bail!("{name} is not on PATH")
}

static GIT: std::sync::OnceLock<std::result::Result<Pin, String>> = std::sync::OnceLock::new();

/// Pin `path` as this process's git. Only before the first git use; a
/// different path after that is an error.
pub fn pin_git_at(path: &Path) -> Result<()> {
    let want = Pin::new(path)?;
    let got = GIT.get_or_init(|| Ok(want.clone()));
    match got {
        Ok(p) if p.path == want.path => Ok(()),
        Ok(p) => bail!("git is already pinned at {}", p.path.display()),
        Err(e) => bail!("git: {e}"),
    }
}

/// This process's git: resolved through `PATH` and pinned at first use.
pub fn git_pin() -> Result<&'static Pin> {
    GIT.get_or_init(|| resolve_bin("git").and_then(|p| Pin::new(&p)).map_err(|e| format!("{e:#}")))
        .as_ref()
        .map_err(|e| anyhow::anyhow!("git: {e}"))
}

/// The pipeline's pins: git (per process) and gh (per context).
#[derive(Debug, Clone)]
pub struct ToolPins {
    /// `None` only when work has no GitHub source.
    pub gh: Option<Pin>,
}

impl ToolPins {
    /// Pin git and the configured `gh`. With `need_gh` (work enabled
    /// with a GitHub repo), a `gh` that cannot be resolved is an error: the
    /// tick does not start, and nothing falls back to a bare name.
    pub fn pin(gh_bin: &str, need_gh: bool) -> Result<ToolPins> {
        git_pin()?;
        let gh = match resolve_bin(gh_bin) {
            Ok(p) => Some(Pin::new(&p)?),
            Err(e) if need_gh => {
                return Err(e.context(format!("work cannot start: [work.github] gh_bin {gh_bin:?} was not found")))
            }
            Err(_) => None,
        };
        Ok(ToolPins { gh })
    }

    /// `Err(reason)` when a pinned file changed since it was pinned.
    pub fn verify(&self) -> std::result::Result<(), String> {
        git_pin().map_err(|e| format!("{e:#}"))?.verify()?;
        if let Some(gh) = &self.gh {
            gh.verify()?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_test_instance_guard_allows_only_local_work_and_the_scratch_remotes() {
        let d = tempfile::tempdir().unwrap();
        let root = d.path().canonicalize().unwrap();
        for p in ["ws/scratch/remote.git", "clones/acme__widget/mirror.git", "elsewhere/remote.git"] {
            std::fs::create_dir_all(root.join(p)).unwrap();
        }
        std::os::unix::fs::symlink(root.join("elsewhere"), root.join("ws/scratch/link")).unwrap();
        let g = TestInstanceGuard { remotes: vec![root.join("ws/scratch/remote.git")], clones_dir: root.join("clones") };
        let p = |s: &str| root.join(s).to_string_lossy().into_owned();
        let (remote, mirror) = (p("ws/scratch/remote.git"), p("clones/acme__widget/mirror.git"));
        for ok in [
            vec!["rev-parse", "HEAD"],
            vec!["commit-tree", "abc", "-p", "def"],
            vec!["fetch", "--quiet", "--prune", &remote, "+refs/heads/*:refs/heads/*"],
            vec!["push", "--quiet", "--force-with-lease=refs/heads/x:", &remote, "abc:refs/heads/x"],
            vec!["ls-remote", "--symref", &remote, "HEAD"],
            vec!["clone", "--quiet", "--no-checkout", &mirror, "/tmp/x"],
            vec!["fetch", "--quiet", "--no-tags", &mirror, "+refs/nucleus/item-1:refs/heads/b"],
        ] {
            assert_eq!(g.check_git(&ok), Ok(()), "{ok:?}");
        }
        let other = p("elsewhere/remote.git");
        let linked = p("ws/scratch/link/remote.git");
        let dotdot = p("ws/scratch/../../elsewhere/remote.git");
        for (bad, why) in [
            (vec!["fetch", "https://github.com/acme/widget.git"], "only a local scratch remote"),
            (vec!["push", "origin", "abc:refs/heads/x"], "only a local scratch remote"),
            (vec!["ls-remote", other.as_str(), "HEAD"], "not the scratch repository"),
            (vec!["fetch", linked.as_str()], "not the scratch repository"),
            (vec!["fetch", dotdot.as_str()], "only a local scratch remote"),
            (vec!["fetch"], "without a remote"),
            (vec!["remote", "add", "x", "https://example.invalid/r.git"], "not started"),
            (vec!["submodule", "update"], "not started"),
            (vec!["clone", "https://github.com/acme/widget.git", "/tmp/x"], "only a local scratch remote"),
        ] {
            let e = g.check_git(&bad).unwrap_err();
            assert!(e.contains(why), "{bad:?}: {e}");
        }
    }

    /// Work starts git and gh only through [`Pin::start`] (ADR-049 P3): a
    /// new process spawn in `core/src/work` fails here until it is reviewed
    /// and listed.
    #[test]
    fn work_starts_processes_only_at_the_listed_places() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("src/work");
        let mut found = Vec::new();
        // The work code's own folder, and the command sandbox it calls to
        // run repository commands (package "sandboxed commands").
        let mut stack = vec![root.clone()];
        let extra = [("../sandbox/command.rs", root.join("../sandbox/command.rs"))];
        while let Some(dir) = stack.pop() {
            for e in std::fs::read_dir(&dir).unwrap() {
                let p = e.unwrap().path();
                if p.is_dir() {
                    stack.push(p);
                    continue;
                }
                let name = p.strip_prefix(&root).unwrap().to_string_lossy().into_owned();
                if !name.ends_with(".rs") || name.contains("tests") {
                    continue;
                }
                scan(&name, &p, &mut found);
            }
        }
        for (name, p) in &extra {
            scan(name, p, &mut found);
        }
        fn scan(name: &str, p: &Path, found: &mut Vec<String>) {
            {
                let text = std::fs::read_to_string(p).unwrap();
                // Test modules at the end of a file are not production code.
                let code = text.split("#[cfg(test)]\nmod tests").next().unwrap();
                for (i, line) in code.lines().enumerate() {
                    let l = line.trim_start();
                    if l.starts_with("//") {
                        continue;
                    }
                    // Where a process command is created; `.spawn()` and
                    // `.output()` run commands created here.
                    for pat in ["Command::new(", ".command()", "std::process::Command"] {
                        if l.contains(pat) {
                            found.push(format!("{name}:{}:{pat}", i + 1));
                        }
                    }
                }
            }
        }
        // The one script work runs (the secret guard) runs in no-git mode
        // with a refusing git first on PATH (review P3-01); the publish
        // tests run the real script that way.
        let publish = std::fs::read_to_string(root.join("publish.rs")).unwrap();
        assert!(publish.contains(".env(\"NUCLEUS_GUARD_NO_GIT\", \"1\")") && publish.contains("git is not started by the secret guard"));
        let script = std::fs::read_to_string(root.join("../../../tools/check-secrets.sh")).unwrap();
        assert!(script.contains("NUCLEUS_GUARD_NO_GIT") && script.contains("git is not started in no-git mode"));
        found.sort();
        let kinds: Vec<String> = found.iter().map(|f| {
            let mut parts = f.splitn(3, ':');
            let file = parts.next().unwrap().to_string();
            let _line = parts.next();
            format!("{file}:{}", parts.next().unwrap())
        }).collect();
        assert_eq!(
            kinds,
            [
                // The sandbox's probe: the sandbox tool (`sandbox-exec` or
                // `bwrap`) with a code-made profile or arguments and a fixed
                // probe command; no agent text in its arguments.
                "../sandbox/command.rs:Command::new(",
                // The run's clean-up: `/usr/sbin/lsof -a -d cwd -u <uid>
                // -Fpn` on macOS, fixed arguments and this process's user
                // id; it reads working folders and passes nothing from an
                // agent (review P9-03).
                "../sandbox/command.rs:Command::new(",
                "../sandbox/command.rs:std::process::Command",
                // The repository's own test command (`sh -c`, or the
                // sandbox tool around it), not git or gh.
                "git.rs:Command::new(",
                // The secret guard script (`bash`), not git or gh.
                "publish.rs:Command::new(",
                // Pin::command (other features) and Pin::start (work).
                "tools.rs:Command::new(",
                "tools.rs:Command::new(",
            ],
            "{found:?}"
        );
    }

    #[test]
    fn a_changed_file_fails_verification_and_is_not_spawned() {
        let d = tempfile::tempdir().unwrap();
        let real = d.path().join("gh-real");
        std::fs::write(&real, "#!/bin/sh\necho one\n").unwrap();
        let link = d.path().join("gh");
        std::os::unix::fs::symlink(&real, &link).unwrap();
        let pin = Pin::new(&link).unwrap();
        assert_eq!(pin.path, real.canonicalize().unwrap(), "symlinks are followed to the real file");
        assert!(pin.verify().is_ok() && pin.command().is_ok());
        std::fs::write(&real, "#!/bin/sh\necho two\n").unwrap();
        assert_eq!(pin.verify().unwrap_err(), "executable-changed: gh-real");
        let e = pin.command().unwrap_err();
        assert!(e.downcast_ref::<ToolChanged>().is_some());
        assert!(ToolPins::pin("definitely-not-a-gh-binary", true).is_err(), "gh is required with a GitHub source");
        assert!(ToolPins::pin("definitely-not-a-gh-binary", false).unwrap().gh.is_none());
    }
}
