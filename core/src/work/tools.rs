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

    /// A pin from settings (ADR-049 S5): `path` must be the absolute,
    /// canonical path of a regular file whose SHA-256 is `sha256` now; the
    /// hash is checked again before every start ([`Pin::command`]).
    pub fn pinned(path: &Path, sha256: &str) -> Result<Pin> {
        let want = sha256.trim().to_ascii_lowercase();
        if want.len() != 64 || !want.chars().all(|c| c.is_ascii_hexdigit()) {
            anyhow::bail!("the pinned SHA-256 of {} is not 64 hex characters", path.display());
        }
        if !path.is_absolute() {
            anyhow::bail!("the pinned path {} is not absolute", path.display());
        }
        let canonical = path.canonicalize().with_context(|| format!("resolving {}", path.display()))?;
        if canonical != path {
            anyhow::bail!("the pinned path {} is not canonical (it resolves to {})", path.display(), canonical.display());
        }
        let p = Pin { path: canonical, sha256: want };
        p.verify().map_err(|why| anyhow::anyhow!("{why} (the pinned SHA-256 does not match)"))?;
        Ok(p)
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
    /// The instance's workspace root, resolved: a scratch remote's git
    /// folder and common folder must be strictly inside it (review P10-02).
    pub workspace_root: PathBuf,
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
        if real != self.clones_dir && real.starts_with(&self.clones_dir) {
            Ok(())
        } else if self.remotes.contains(&real) {
            // The scratch repository, verified by git's own answers right
            // before the command that names it (review P10-02).
            let git = git_pin().map_err(|e| format!("{e:#}"))?;
            verify_local_remote(git, &real, &self.workspace_root).map_err(|why| format!("git {sub} to {remote:?}: {why}"))
        } else {
            Err(format!("git {sub} to {remote:?}: not the scratch repository of a work repository"))
        }
    }
}

/// A local remote (a test instance's scratch repository) is the repository
/// it names and nothing else (review P10-02), by git's own answers:
/// `git -C <remote> rev-parse --path-format=absolute --git-dir
/// --git-common-dir` gives its git folder and common folder, which must be
/// the same and strictly inside `workspace_root` (links resolved); it has no
/// `commondir` file, no linked worktrees, no object alternates, no
/// `include`/`includeIf` in its configuration (`git config --local
/// --get-regexp ^include`), and no symbolic ref below `refs/heads`
/// (`git for-each-ref --format=%(symref) refs/heads/`), and no entry inside
/// the git folder is a link (review S-02). `git` is the pinned executable,
/// its hash checked before each start, with no global or system
/// configuration.
pub fn verify_local_remote(git: &Pin, remote: &Path, workspace_root: &Path) -> std::result::Result<(), String> {
    let run = |args: &[&str]| -> std::result::Result<(Option<i32>, String), String> {
        // The pinned git, its hash checked right before each start (review
        // S-13); the remote is the working folder (no `-C`).
        git.verify()?;
        let o = std::process::Command::new(&git.path)
            .current_dir(remote)
            .args(args)
            .env_clear()
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_NO_LAZY_FETCH", "1")
            .stdin(std::process::Stdio::null())
            .output()
            .map_err(|e| format!("git did not start: {e}"))?;
        Ok((o.status.code(), String::from_utf8_lossy(&o.stdout).into_owned()))
    };
    let (code, out) = run(&["rev-parse", "--path-format=absolute", "--git-dir", "--git-common-dir"])?;
    let lines: Vec<&str> = out.lines().collect();
    let [gd, cd] = lines.as_slice() else { return Err(format!("not a git repository ({code:?})")) };
    let ws = workspace_root.canonicalize().map_err(|e| format!("the workspace root: {e}"))?;
    let (gd, cd) = (
        Path::new(gd).canonicalize().map_err(|e| format!("its git folder: {e}"))?,
        Path::new(cd).canonicalize().map_err(|e| format!("its common folder: {e}"))?,
    );
    if gd != cd || gd.join("commondir").exists() {
        return Err("it is a linked worktree (its git folder is not its common folder)".into());
    }
    if gd == ws || !gd.starts_with(&ws) {
        return Err(format!("its git folder {} is not strictly inside the workspace root", gd.display()));
    }
    // No entry anywhere inside the git folder is a link (review S-02): a
    // `refs` or `objects` folder linked to another repository would make a
    // push write that repository. Walked without following links; the first
    // link refuses.
    let mut stack = vec![gd.clone()];
    while let Some(dir) = stack.pop() {
        for e in std::fs::read_dir(&dir).map_err(|e| format!("reading {}: {e}", dir.display()))?.flatten() {
            let md = std::fs::symlink_metadata(e.path()).map_err(|e| format!("reading an entry: {e}"))?;
            if md.file_type().is_symlink() {
                return Err(format!("{} inside its git folder is a link", e.path().display()));
            }
            if md.is_dir() {
                stack.push(e.path());
            }
        }
    }
    if std::fs::read_dir(gd.join("worktrees")).map(|mut d| d.next().is_some()).unwrap_or(false) {
        return Err("it has linked worktrees".into());
    }
    if gd.join("objects/info/alternates").exists() || gd.join("objects/info/http-alternates").exists() {
        return Err("it borrows objects from another repository (alternates)".into());
    }
    let (code, out) = run(&["config", "--local", "--get-regexp", "^include"])?;
    if code == Some(0) || !out.trim().is_empty() {
        return Err("its configuration includes other files".into());
    }
    let (_, out) = run(&["for-each-ref", "--format=%(symref)", "refs/heads/"])?;
    if out.lines().any(|l| !l.trim().is_empty()) {
        return Err("it has a symbolic ref below refs/heads".into());
    }
    Ok(())
}

/// A local remote has no symbolic ref at `refs/heads/<branch>`, dangling
/// or not (review P10-08): `git -C <remote> symbolic-ref -q
/// refs/heads/<branch>` exits 0 for a symbolic ref (git-symbolic-ref(1):
/// "Given one argument, reads which branch head the given symbolic ref
/// refers to"; `-q` "Do not issue an error message if the <name> is not a
/// symbolic ref but a detached HEAD; instead exit with non-zero status
/// silently"). `for-each-ref` omits a dangling one, so the push target is
/// read by name.
pub fn check_target_not_symbolic(git: &Pin, remote: &Path, branch: &str) -> std::result::Result<(), String> {
    git.verify()?;
    let o = std::process::Command::new(&git.path)
        .current_dir(remote)
        .args(["symbolic-ref", "-q", &format!("refs/heads/{branch}")])
        .env_clear()
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .stdin(std::process::Stdio::null())
        .output()
        .map_err(|e| format!("git did not start: {e}"))?;
    if o.status.success() {
        return Err(format!("refs/heads/{branch} at the remote is a symbolic ref to {}", String::from_utf8_lossy(&o.stdout).trim()));
    }
    Ok(())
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
        // The scratch remote is a real repository (review P10-02 asks git).
        std::process::Command::new("git").args(["init", "-q", "--bare"]).arg(root.join("ws/scratch/remote.git")).status().unwrap();
        let g = TestInstanceGuard { remotes: vec![root.join("ws/scratch/remote.git")], clones_dir: root.join("clones"), workspace_root: root.join("ws") };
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
    fn a_scratch_remote_must_be_the_repository_it_names() {
        let d = tempfile::tempdir().unwrap();
        let root = d.path().canonicalize().unwrap();
        let ws = root.join("ws");
        std::fs::create_dir_all(ws.join("scratch")).unwrap();
        std::process::Command::new("git").args(["init", "-q", "--bare"]).arg(ws.join("scratch/remote.git")).status().unwrap();
        std::process::Command::new("git").args(["init", "-q", "--bare"]).arg(root.join("external.git")).status().unwrap();
        let git = git_pin().unwrap().clone();
        assert_eq!(verify_local_remote(&git, &ws.join("scratch/remote.git"), &ws), Ok(()));
        // A folder whose .git file points outside the workspace (review P10-02).
        std::fs::create_dir_all(ws.join("scratch/pointer")).unwrap();
        std::fs::write(ws.join("scratch/pointer/.git"), format!("gitdir: {}\n", root.join("external.git").display())).unwrap();
        let e = verify_local_remote(&git, &ws.join("scratch/pointer"), &ws).unwrap_err();
        assert!(e.contains("not strictly inside"), "{e}");
        let g = TestInstanceGuard { remotes: vec![ws.join("scratch/pointer")], clones_dir: root.join("clones"), workspace_root: ws.clone() };
        assert!(g.check_git(&["push", &ws.join("scratch/pointer").to_string_lossy(), "x:refs/heads/main"]).is_err());
        // Alternates, includes and a symbolic ref below refs/heads.
        let r = ws.join("scratch/remote.git");
        std::fs::write(r.join("objects/info/alternates"), format!("{}/objects\n", root.join("external.git").display())).unwrap();
        assert!(verify_local_remote(&git, &r, &ws).unwrap_err().contains("alternates"));
        std::fs::remove_file(r.join("objects/info/alternates")).unwrap();
        std::process::Command::new("git").arg("--git-dir").arg(&r).args(["config", "include.path", "/etc/elsewhere"]).status().unwrap();
        assert!(verify_local_remote(&git, &r, &ws).unwrap_err().contains("includes"));
        std::process::Command::new("git").arg("--git-dir").arg(&r).args(["config", "--unset", "include.path"]).status().unwrap();
        assert_eq!(check_target_not_symbolic(&git, &r, "nucleus/run-1"), Ok(()));
        std::process::Command::new("git").arg("--git-dir").arg(&r).args(["symbolic-ref", "refs/heads/nucleus/run-1", "refs/heads/release"]).status().unwrap();
        assert!(check_target_not_symbolic(&git, &r, "nucleus/run-1").is_err(), "a dangling symbolic ref is found by name");
        // Review S-02: a scratch remote whose refs/heads and objects folders
        // are links to an outside repository is refused (git's answers alone
        // pass it, and a push writes the outside repository).
        let linked = ws.join("scratch/linked.git");
        std::process::Command::new("git").args(["init", "-q", "--bare"]).arg(&linked).status().unwrap();
        for sub in ["refs/heads", "objects"] {
            std::fs::remove_dir_all(linked.join(sub)).unwrap();
            std::os::unix::fs::symlink(root.join("external.git").join(sub), linked.join(sub)).unwrap();
        }
        let e = verify_local_remote(&git, &linked, &ws).unwrap_err();
        assert!(e.contains("is a link"), "{e}");
        // The same check before a command that names it, in the guard.
        let g = TestInstanceGuard { remotes: vec![linked.clone()], clones_dir: root.join("clones"), workspace_root: ws.clone() };
        assert!(g.check_git(&["push", &linked.to_string_lossy(), "x:refs/heads/nucleus/run-1"]).unwrap_err().contains("is a link"));
    }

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
                // (The doctor's per-repository probes, review S-03, start
                // through `git::run_command` since the Linux sandbox fix
                // 69cd53c1: no start of their own.)
                // (The run's clean-up, review P11-01, starts no process: it
                // reads process records through proc_pidinfo and sysctl on
                // macOS and /proc on Linux.)
                // The repository's own test command (`sh -c`, or the
                // sandbox tool around it), not git or gh.
                "git.rs:Command::new(",
                // The secret guard script (`bash`), not git or gh.
                "publish.rs:Command::new(",
                // The scratch remote's verification (review P10-02) and the
                // push target's symbolic-ref check (review P10-08): the
                // pinned git with fixed arguments, the configured scratch
                // path and the code-owned run branch name.
                "tools.rs:Command::new(",
                "tools.rs:std::process::Command",
                "tools.rs:Command::new(",
                "tools.rs:std::process::Command",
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

/// An act's program did not finish within its maximum: the whole process
/// group, and every process carrying its marker, was ended; the act is not
/// completed (ADR-049 S3 fix round, S3-02).
#[derive(Debug)]
pub struct NotCompleted(pub String);

impl std::fmt::Display for NotCompleted {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "not-completed: {}", self.0)
    }
}
impl std::error::Error for NotCompleted {}

/// Run an act inside a private Linux PID namespace. When its init process
/// ends, the kernel ends the remaining processes in that namespace.
fn contain_command(cmd: &tokio::process::Command) -> Result<tokio::process::Command> {
    use crate::sandbox::command::Mechanism;
    let mechanism = crate::sandbox::command::mechanism();
    let Some(mechanism @ Mechanism::Bwrap(_)) = mechanism else {
        anyhow::bail!("this machine cannot contain a timed outward command");
    };
    let original = cmd.as_std();
    let runner = mechanism.program()?;
    let mut contained = tokio::process::Command::new(&runner);
    contained.args(["--unshare-user", "--disable-userns", "--unshare-pid",
        "--as-pid-1", "--die-with-parent", "--bind", "/", "/", "--proc", "/proc", "--"]);
    contained.arg(original.get_program()).args(original.get_args()).stdin(std::process::Stdio::null());
    if let Some(cwd) = original.get_current_dir() {
        contained.current_dir(cwd);
    }
    for (key, value) in original.get_envs() {
        if let Some(value) = value {
            contained.env(key, value);
        } else {
            contained.env_remove(key);
        }
    }
    Ok(contained)
}

/// Run `cmd` (made by [`Pin::start`]) in its own process group with a P11
/// marker ([`crate::work::git::COMMAND_MARKER`]) and collect its output.
/// When `limit` passes first, every process of the group and every process
/// carrying the marker (one that left the group) is ended, and this returns
/// only when none of them is left (at most 10 s more): a helper child (git's
/// `remote-https` and `send-pack`, a gh request) cannot finish the act after
/// the permit. The result is then [`NotCompleted`].
pub async fn output_in_group(cmd: tokio::process::Command, limit: std::time::Duration, what: &str) -> anyhow::Result<std::process::Output> {
    output_with_containment(cmd, limit, what, false).await
}

pub async fn output_with_containment(mut cmd: tokio::process::Command, limit: std::time::Duration, what: &str, contain: bool) -> anyhow::Result<std::process::Output> {
    use anyhow::Context;
    if contain {
        cmd = contain_command(&cmd)?;
    }
    use tokio::io::AsyncReadExt;
    let token = crate::sandbox::command::new_token();
    cmd.env(crate::work::git::COMMAND_MARKER, &token)
        .process_group(0)
        .kill_on_drop(true)
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    let mut child = cmd.spawn().with_context(|| format!("starting {what}"))?;
    let pgid = child.id().map(|p| p as i32);
    let mut out_r = child.stdout.take().context("no stdout")?;
    let mut err_r = child.stderr.take().context("no stderr")?;
    let out_t = tokio::spawn(async move {
        let mut b = Vec::new();
        let _ = out_r.read_to_end(&mut b).await;
        b
    });
    let err_t = tokio::spawn(async move {
        let mut b = Vec::new();
        let _ = err_r.read_to_end(&mut b).await;
        b
    });
    // The child stays held while the group is ended: its tree is read
    // before its leader ends.
    let status = tokio::time::timeout(limit, child.wait()).await;
    if let Some(g) = pgid {
        end_all(g, &token).await;
    }
    match status {
        Ok(st) => {
            let status = st.with_context(|| format!("running {what}"))?;
            Ok(std::process::Output { status, stdout: out_t.await.unwrap_or_default(), stderr: err_t.await.unwrap_or_default() })
        }
        Err(_) => {
            let _ = child.kill().await;
            let _ = child.wait().await;
            out_t.abort();
            err_t.abort();
            Err(anyhow::Error::new(NotCompleted(format!("{what} did not finish within {} s; every process of it was ended", limit.as_secs()))))
        }
    }
}

/// End the group `pgid` and every process whose start environment carries
/// `token`, and wait until none is left (at most 10 s).
async fn end_all(pgid: i32, token: &str) {
    let marker = format!("{}={token}", crate::work::git::COMMAND_MARKER);
    let marked = || -> Vec<i32> { crate::proc_tree::processes().into_iter().filter(|(_, _, env)| env.iter().any(|e| e == &marker)).map(|(p, _, _)| p).collect() };
    // The leader's descendants, read before anything ends (a child that
    // left the group keeps its parent link until its parent ends).
    let mut tree = crate::proc_tree::descendants(pgid);
    let end = tokio::time::Instant::now() + std::time::Duration::from_secs(10);
    loop {
        // SAFETY: killpg and kill send SIGKILL to the group this code created
        // and to the processes that carry this run's own random marker.
        unsafe { libc::killpg(pgid, libc::SIGKILL) };
        let mut left = marked();
        tree.retain(|p| crate::proc_tree::process_is_live(*p));
        left.extend(tree.iter().copied());
        for p in &left {
            unsafe { libc::kill(*p, libc::SIGKILL) };
        }
        if (!crate::proc_tree::group_is_live(pgid) && left.is_empty()) || tokio::time::Instant::now() >= end {
            return;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
}

#[cfg(test)]
mod group_tests {
    use super::*;
    use std::time::Duration;

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn a_timed_outward_program_has_its_own_namespace_init() {
        let mut command = tokio::process::Command::new("/bin/sh");
        command.args(["-c", r#"printf '%s' "$$""#]);
        let out = output_with_containment(command, Duration::from_secs(5), "namespace probe", true).await.unwrap();
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
        assert_eq!(out.stdout, b"1");
    }

    /// S3-02: a program whose children outlive it (one ignores the end of
    /// its parent, one leaves the process group) does not finish its act
    /// after the limit: nothing of it runs on, and the result is
    /// "not completed". A program that ends in time gives its output.
    #[tokio::test]
    async fn an_act_past_its_limit_ends_with_every_process_of_it() {
        let d = tempfile::tempdir().unwrap();
        let late = d.path().join("late");
        let left = d.path().join("left");
        let script = format!(
            "(trap '' HUP TERM; sleep 2; touch {l}) & perl -e 'use POSIX; POSIX::setsid(); sleep 2; open(F, \">\", \"{g}\")' & wait",
            l = late.display(),
            g = left.display()
        );
        let mut cmd = tokio::process::Command::new("/bin/sh");
        cmd.arg("-c").arg(&script).stdout(std::process::Stdio::null()).stderr(std::process::Stdio::null());
        let started = std::time::Instant::now();
        let e = output_in_group(cmd, Duration::from_millis(500), "test program").await.unwrap_err();
        assert!(e.downcast_ref::<NotCompleted>().is_some(), "{e:#}");
        assert!(started.elapsed() < Duration::from_secs(5));
        tokio::time::sleep(Duration::from_secs(3)).await;
        assert!(!late.exists(), "the child that ignored its parent's end did not finish");
        assert!(!left.exists(), "the child that left the group did not finish");
        let mut ok = tokio::process::Command::new("/bin/sh");
        ok.arg("-c").arg("echo done");
        let out = output_in_group(ok, Duration::from_secs(5), "echo").await.unwrap();
        assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "done");
    }
}
