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

    /// Verify the executable hash and log the arguments for a work command.
    pub fn start(&self, tool: Tool, args: &[&str]) -> Result<tokio::process::Command> {
        self.verify().map_err(|why| anyhow::Error::new(ToolChanged(why)))?;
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

#[cfg(test)]
mod tests {
    use super::*;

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
