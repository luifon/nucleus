//! Sandboxed repository commands (package "sandboxed commands"; review
//! P9-01): the build check and the test run execute code that a builder
//! agent wrote, so they run inside the operating system's sandbox with a
//! default-deny view of the file system.
//!
//! The mechanisms are the ones the session sandbox (ADR-041 layer 2)
//! depends on:
//! - macOS: Seatbelt through `/usr/bin/sandbox-exec -p <profile> -D
//!   key=value … <command>` (`sandbox-exec(1)`: "-p profile-string Specify
//!   the profile to be used on the command line", "-D key=value Set the
//!   profile parameter key to value").
//! - Linux: bubblewrap (`bwrap`, the tool `nucleus sandbox doctor` checks):
//!   `--unshare-all` (new namespaces, the network among them), `--share-net`
//!   only when the repository allows the network, `--die-with-parent`,
//!   `--new-session`, `--ro-bind` of the system folders and the listed
//!   paths, `--bind` of the checkout and the private folder, `--proc`,
//!   `--dev`, `--chdir`.
//!
//! What the command gets: write access to the checkout it runs in and to a
//! private folder made for this run (`TMPDIR`, `XDG_CACHE_HOME`), removed
//! afterwards; read access to the system folders and to the toolchain paths
//! the repository lists (`[[work.repos]] sandbox_read_paths`); nothing else
//! of the home folder; no network unless `sandbox_network = true`.
//!
//! Before every command the same sandbox runs a probe that tries to create a
//! file outside the allowed folders; the command runs as sandboxed only when
//! that write was refused (the sandbox applied). Only this code sets
//! `CommandRun::sandboxed`.

use std::path::{Path, PathBuf};
use std::process::Stdio;

use anyhow::{bail, Context, Result};

/// The repository's command policy.
#[derive(Debug, Clone, Default)]
pub struct CommandPolicy {
    /// Toolchain paths the command may read (absolute).
    pub read_paths: Vec<PathBuf>,
    /// The command may use the network.
    pub network: bool,
    /// When no sandbox can be set up, the command may run unsandboxed (only
    /// for results that are not merged). Default false: it does not run.
    pub allow_unsandboxed: bool,
}

/// The sandbox could not be set up and the repository does not allow
/// unsandboxed commands: the command was not started.
#[derive(Debug)]
pub struct SandboxRefused(pub String);

impl std::fmt::Display for SandboxRefused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "sandbox-unavailable: {}; the command was not started (allow_unsandboxed_commands = false)", self.0)
    }
}
impl std::error::Error for SandboxRefused {}

/// The platform's sandbox tool.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Mechanism {
    Seatbelt,
    Bwrap(PathBuf),
}

#[cfg(test)]
thread_local! {
    /// Tests replace the mechanism (`Some(None)`: no sandbox on this machine).
    pub(crate) static MECHANISM_OVERRIDE: std::cell::RefCell<Option<Option<Mechanism>>> = const { std::cell::RefCell::new(None) };
    /// Tests add folders a sandboxed command may write (their marker files).
    pub(crate) static EXTRA_WRITE: std::cell::RefCell<Vec<PathBuf>> = const { std::cell::RefCell::new(Vec::new()) };
}

/// The sandbox tool of this machine, `None` when there is none.
pub fn mechanism() -> Option<Mechanism> {
    #[cfg(test)]
    if let Some(m) = MECHANISM_OVERRIDE.with(|o| o.borrow().clone()) {
        return m;
    }
    if cfg!(target_os = "macos") {
        Path::new("/usr/bin/sandbox-exec").is_file().then_some(Mechanism::Seatbelt)
    } else {
        std::env::var_os("PATH").and_then(|p| std::env::split_paths(&p).map(|d| d.join("bwrap")).find(|b| b.is_file())).map(Mechanism::Bwrap)
    }
}

/// System folders a command may read.
const SYSTEM_READ: &[&str] = &[
    "/usr", "/bin", "/sbin", "/lib", "/lib64", "/etc", "/System", "/Library", "/private/etc", "/opt/homebrew", "/usr/local",
    "/private/var/db/timezone", "/private/var/select",
];

/// The Seatbelt profile: deny by default; processes may fork, execute and
/// signal only processes of the same sandbox; read the system folders (the
/// keychains excluded) and the parameters `READ<n>`; read and write
/// `CHECKOUT`, `PRIVATE` and `WRITE<n>`; the network only when `network`.
pub fn seatbelt_profile(reads: usize, writes: usize, network: bool) -> String {
    let mut p = String::from("(version 1)\n(deny default)\n(allow process-fork)\n(allow process-exec)\n");
    p.push_str("(allow signal (target same-sandbox))\n(allow sysctl-read)\n(allow file-read-metadata)\n");
    p.push_str("(allow file-read* (literal \"/\")");
    for s in SYSTEM_READ {
        p.push_str(&format!(" (subpath \"{s}\")"));
    }
    p.push_str(" (subpath \"/dev\"))\n");
    p.push_str("(deny file-read* (subpath \"/Library/Keychains\"))\n");
    for i in 0..reads {
        p.push_str(&format!("(allow file-read* (subpath (param \"READ{i}\")))\n"));
    }
    p.push_str("(allow file-read* file-write* (subpath (param \"CHECKOUT\")) (subpath (param \"PRIVATE\")))\n");
    for i in 0..writes {
        p.push_str(&format!("(allow file-read* file-write* (subpath (param \"WRITE{i}\")))\n"));
    }
    p.push_str("(allow file-write* (literal \"/dev/null\") (literal \"/dev/zero\") (literal \"/dev/tty\"))\n");
    if network {
        p.push_str("(allow network*)\n");
    }
    p
}

/// The program and arguments that run `/bin/sh -c <command>` inside the
/// sandbox.
pub fn wrapped(m: &Mechanism, checkout: &Path, private: &Path, policy: &CommandPolicy, extra_write: &[PathBuf], command: &str) -> (PathBuf, Vec<String>) {
    let s = |p: &Path| p.to_string_lossy().into_owned();
    match m {
        Mechanism::Seatbelt => {
            let mut a = vec!["-p".to_string(), seatbelt_profile(policy.read_paths.len(), extra_write.len(), policy.network)];
            a.extend(["-D".into(), format!("CHECKOUT={}", s(checkout)), "-D".into(), format!("PRIVATE={}", s(private))]);
            for (i, r) in policy.read_paths.iter().enumerate() {
                a.extend(["-D".into(), format!("READ{i}={}", s(r))]);
            }
            for (i, w) in extra_write.iter().enumerate() {
                a.extend(["-D".into(), format!("WRITE{i}={}", s(w))]);
            }
            a.extend(["/bin/sh".into(), "-c".into(), command.into()]);
            (PathBuf::from("/usr/bin/sandbox-exec"), a)
        }
        Mechanism::Bwrap(bin) => {
            let mut a: Vec<String> = vec!["--unshare-all".into()];
            if policy.network {
                a.push("--share-net".into());
            }
            a.extend(["--die-with-parent".into(), "--new-session".into()]);
            for d in SYSTEM_READ {
                a.extend(["--ro-bind-try".into(), (*d).into(), (*d).into()]);
            }
            for r in &policy.read_paths {
                a.extend(["--ro-bind".into(), s(r), s(r)]);
            }
            a.extend(["--proc".into(), "/proc".into(), "--dev".into(), "/dev".into()]);
            for w in std::iter::once(checkout).chain(std::iter::once(private)).chain(extra_write.iter().map(PathBuf::as_path)) {
                a.extend(["--bind".into(), s(w), s(w)]);
            }
            a.extend(["--chdir".into(), s(checkout), "--".into(), "/bin/sh".into(), "-c".into(), command.into()]);
            (bin.clone(), a)
        }
    }
}

/// The private folder of one command, next to its checkout, with `tmp` and
/// `cache`; removed when dropped.
pub struct Private(pub PathBuf);

impl Private {
    pub fn new(checkout: &Path) -> Result<Private> {
        let name = format!("{}.sbx-{}", checkout.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default(), uuid::Uuid::new_v4().simple());
        let dir = checkout.parent().context("the checkout has no parent")?.join(name);
        std::fs::create_dir_all(dir.join("tmp"))?;
        std::fs::create_dir_all(dir.join("cache"))?;
        Ok(Private(dir.canonicalize()?))
    }
}

impl Drop for Private {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// Check that the sandbox applies: inside it, creating a file next to the
/// private folder (outside every allowed folder) must fail, and the shell
/// must start. `Ok(())` when it applied.
pub async fn probe(m: &Mechanism, checkout: &Path, private: &Path, policy: &CommandPolicy) -> Result<()> {
    let outside = private.with_extension("probe");
    let _ = std::fs::remove_file(&outside);
    let cmd = format!("if : > '{}' 2>/dev/null; then exit 3; else exit 0; fi", outside.display());
    let (prog, args) = wrapped(m, checkout, private, policy, &[], &cmd);
    let st = tokio::process::Command::new(&prog).args(&args).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).status().await;
    let created = outside.exists();
    let _ = std::fs::remove_file(&outside);
    match st {
        Ok(s) if s.code() == Some(0) && !created => Ok(()),
        Ok(s) if s.code() == Some(3) || created => bail!("the sandbox did not apply (a write outside the allowed folders succeeded)"),
        Ok(s) => bail!("the sandbox did not start ({:?})", s.code()),
        Err(e) => bail!("the sandbox tool {} did not start: {e}", prog.display()),
    }
}

/// Paths a sandboxed command must never read or write, whatever the
/// settings say: a `sandbox_read_paths` entry inside one of them, or
/// containing one, is refused at load.
pub fn forbidden_paths(workspace_root: &Path, clones_dir: &Path, home: &Path) -> Vec<PathBuf> {
    let mut v = vec![workspace_root.to_path_buf(), clones_dir.to_path_buf(), home.to_path_buf()];
    for rel in [
        ".claude", ".claude.json", ".config/claude", ".ssh", ".git-credentials", ".gitconfig", ".config/git", ".config/gh", ".config/nucleus",
        ".config/commit-guard", ".gnupg", ".netrc", ".aws", ".docker", ".kube", "Library/Keychains", ".codex",
    ] {
        v.push(home.join(rel));
    }
    v
}

/// Why `entry` may not be a `sandbox_read_paths` entry: it is one of the
/// forbidden paths, inside one (other than the home folder, which only may
/// not be listed whole) or contains one.
pub fn read_path_refusal(entry: &Path, forbidden: &[PathBuf], home: &Path) -> Option<String> {
    if !entry.is_absolute() {
        return Some(format!("{} is not an absolute path", entry.display()));
    }
    for f in forbidden {
        let inside = entry.starts_with(f) && f != home;
        let contains = f.starts_with(entry);
        if inside || contains || entry == f {
            return Some(format!("{} would expose {} to repository commands", entry.display(), f.display()));
        }
    }
    None
}

/// `nucleus sandbox doctor`'s line for command sandboxing: whether a
/// command sandbox can be set up and applies on this machine.
pub async fn doctor_line() -> (bool, String) {
    let Some(m) = mechanism() else {
        return (false, "no sandbox tool (macOS: /usr/bin/sandbox-exec; Linux: bwrap) — repository commands run only where allow_unsandboxed_commands is set".into());
    };
    let dir = match tempfile::tempdir() {
        Ok(d) => d,
        Err(e) => return (false, format!("temporary folder: {e}")),
    };
    let checkout = dir.path().join("checkout");
    if let Err(e) = std::fs::create_dir_all(&checkout) {
        return (false, format!("{e}"));
    }
    let checkout = checkout.canonicalize().unwrap_or(checkout);
    let private = match Private::new(&checkout) {
        Ok(p) => p,
        Err(e) => return (false, format!("{e:#}")),
    };
    match probe(&m, &checkout, &private.0, &CommandPolicy::default()).await {
        Ok(()) => (true, format!("repository commands run sandboxed ({m:?}); a write outside the allowed folders was refused")),
        Err(e) => (false, format!("{e:#}")),
    }
}

/// Kill every process of this user that belongs to one of the run's
/// folders (`prefixes`: its checkouts and clones), including one that left
/// its process group: a process whose working folder is under a prefix
/// (`lsof -a -d cwd -u <uid> -Fpn` on macOS, `/proc/<pid>/cwd` on Linux),
/// or, on Linux, whose environment carries [`crate::work::git::COMMAND_MARKER`] with such a
/// folder. A process that changed its working folder elsewhere and, on
/// macOS, any process outside the prefixes is not found (the sandbox of the
/// package "sandboxed commands" closes that). Returns the number killed.
pub fn kill_marked(prefixes: &[PathBuf]) -> usize {
    let me = std::process::id();
    let prefixes: Vec<PathBuf> = prefixes.iter().map(|p| crate::work::git::canonical_lenient(p)).collect();
    let under = |p: &Path| {
        let c = crate::work::git::canonical_lenient(p);
        prefixes.iter().any(|x| c.starts_with(x))
    };
    let mut pids: Vec<u32> = Vec::new();
    if cfg!(target_os = "linux") {
        if let Ok(rd) = std::fs::read_dir("/proc") {
            for e in rd.flatten() {
                let Ok(pid) = e.file_name().to_string_lossy().parse::<u32>() else { continue };
                let by_cwd = std::fs::read_link(e.path().join("cwd")).is_ok_and(|c| under(&c));
                let by_env = std::fs::read(e.path().join("environ")).is_ok_and(|env| {
                    String::from_utf8_lossy(&env).split('\0').filter_map(|kv| kv.strip_prefix(&format!("{}=", crate::work::git::COMMAND_MARKER))).any(|v| under(Path::new(v)))
                });
                if by_cwd || by_env {
                    pids.push(pid);
                }
            }
        }
    } else {
        // SAFETY: getuid has no preconditions.
        let uid = unsafe { libc::getuid() };
        if let Ok(out) = std::process::Command::new("/usr/sbin/lsof").args(["-a", "-d", "cwd", "-u", &uid.to_string(), "-Fpn"]).output() {
            let mut pid: Option<u32> = None;
            for line in String::from_utf8_lossy(&out.stdout).lines() {
                if let Some(p) = line.strip_prefix('p') {
                    pid = p.parse().ok();
                } else if let (Some(n), Some(p)) = (line.strip_prefix('n'), pid) {
                    if under(Path::new(n)) {
                        pids.push(p);
                    }
                }
            }
        }
    }
    pids.sort_unstable();
    pids.dedup();
    let mut n = 0;
    for pid in pids.into_iter().filter(|p| *p != me) {
        // SAFETY: kill sends a signal to a process of this user whose working
        // folder is a folder of the run.
        if unsafe { libc::kill(pid as i32, libc::SIGKILL) } == 0 {
            n += 1;
        }
    }
    n
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::work::git::run_command;
    use std::time::Duration;

    /// A layout outside the checkout: a workspace with its database and
    /// settings, a toolchain folder, another folder.
    struct Layout {
        _d: tempfile::TempDir,
        root: PathBuf,
        checkout: PathBuf,
    }

    fn layout() -> Option<Layout> {
        if mechanism().is_none() {
            eprintln!("skipped: no sandbox tool on this machine (macOS: /usr/bin/sandbox-exec; Linux: bwrap)");
            return None;
        }
        let d = tempfile::tempdir().unwrap();
        let root = d.path().canonicalize().unwrap();
        for p in ["checkout", "ws/memory", "toolchain", "other"] {
            std::fs::create_dir_all(root.join(p)).unwrap();
        }
        std::fs::write(root.join("ws/memory/work.db"), "DB").unwrap();
        std::fs::write(root.join("ws/nucleus.toml"), "SETTINGS").unwrap();
        std::fs::write(root.join("toolchain/tool.txt"), "TOOL").unwrap();
        std::fs::write(root.join("other/x.txt"), "OTHER").unwrap();
        Some(Layout { checkout: root.join("checkout"), root, _d: d })
    }

    async fn run(l: &Layout, cmd: &str, policy: &CommandPolicy) -> crate::work::git::CommandRun {
        run_command(&l.checkout, Some(cmd), Duration::from_secs(20), &[], policy).await.unwrap()
    }

    #[tokio::test]
    async fn a_sandboxed_command_reaches_only_its_checkout_its_cache_and_listed_paths() {
        let Some(l) = layout() else { return };
        let p = CommandPolicy::default();
        let r = &l.root;
        // Writes its checkout, its private temporary and cache folders.
        let ok = run(&l, "echo a > ok.txt && echo b > \"$XDG_CACHE_HOME/c\" && echo t > \"$TMPDIR/t\" && cat ok.txt", &p).await;
        assert_eq!((ok.status, ok.sandboxed), ("passed", true), "{}", ok.output);
        // Cannot write work.db, read the settings, read the home folder or
        // another folder.
        for (cmd, what) in [
            (format!("printf x >> '{}'", r.join("ws/memory/work.db").display()), "write work.db"),
            (format!("cat '{}'", r.join("ws/nucleus.toml").display()), "read the settings"),
            ("ls \"$HOME\"".to_string(), "read the home folder"),
            (format!("cat '{}'", r.join("other/x.txt").display()), "read another folder"),
            (format!("cat '{}'", r.join("toolchain/tool.txt").display()), "read an unlisted toolchain"),
        ] {
            let res = run(&l, &cmd, &p).await;
            assert_eq!(res.status, "failed", "{what}: {}", res.output);
        }
        assert_eq!(std::fs::read_to_string(r.join("ws/memory/work.db")).unwrap(), "DB");
        // A listed toolchain path is readable.
        let listed = CommandPolicy { read_paths: vec![r.join("toolchain")], ..Default::default() };
        let res = run(&l, &format!("cat '{}'", r.join("toolchain/tool.txt").display()), &listed).await;
        assert_eq!((res.status, res.output.trim()), ("passed", "TOOL"));
    }

    #[tokio::test]
    async fn a_sandboxed_command_cannot_reach_sockets_signal_outside_or_stay_behind() {
        let Some(l) = layout() else { return };
        let p = CommandPolicy::default();
        // A unix socket outside.
        let sock = l.root.join("other/s.sock");
        let _listener = std::os::unix::net::UnixListener::bind(&sock).unwrap();
        let res = run(&l, &format!("/usr/bin/nc -U -z '{}'", sock.display()), &p).await;
        assert_eq!(res.status, "failed", "{}", res.output);
        // A process outside.
        let mut outside = std::process::Command::new("sleep").arg("30").spawn().unwrap();
        let res = run(&l, &format!("kill -0 {}", outside.id()), &p).await;
        assert_eq!(res.status, "failed", "{}", res.output);
        let _ = outside.kill();
        let _ = outside.wait();
        // A background process ends with the command.
        let res = run(&l, "(sleep 2; touch late.txt) &", &p).await;
        assert_eq!(res.status, "passed");
        tokio::time::sleep(Duration::from_secs(3)).await;
        assert!(!l.checkout.join("late.txt").exists(), "no process stayed behind");
    }

    #[tokio::test]
    async fn the_network_is_refused_by_default_and_allowed_by_the_setting() {
        let Some(l) = layout() else { return };
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let cmd = format!("/usr/bin/nc -z -w 2 127.0.0.1 {port}");
        assert_eq!(run(&l, &cmd, &CommandPolicy::default()).await.status, "failed");
        let open = CommandPolicy { network: true, ..Default::default() };
        assert_eq!(run(&l, &cmd, &open).await.status, "passed");
    }

    #[tokio::test]
    async fn without_a_sandbox_the_command_runs_only_when_allowed_and_is_not_sandboxed() {
        let d = tempfile::tempdir().unwrap();
        MECHANISM_OVERRIDE.with(|o| *o.borrow_mut() = Some(None));
        let e = run_command(d.path(), Some("true"), Duration::from_secs(5), &[], &CommandPolicy::default()).await.unwrap_err();
        assert!(e.downcast_ref::<SandboxRefused>().is_some(), "{e:#}");
        let allowed = CommandPolicy { allow_unsandboxed: true, ..Default::default() };
        let r = run_command(d.path(), Some("true"), Duration::from_secs(5), &[], &allowed).await.unwrap();
        assert_eq!((r.status, r.sandboxed), ("passed", false));
        MECHANISM_OVERRIDE.with(|o| *o.borrow_mut() = None);
    }

    #[tokio::test]
    async fn the_doctor_reports_command_sandboxing() {
        let (ok, detail) = doctor_line().await;
        assert_eq!(ok, mechanism().is_some(), "{detail}");
    }

    #[test]
    fn read_paths_that_expose_protected_folders_are_refused() {
        let home = Path::new("/home/u");
        let f = forbidden_paths(Path::new("/srv/ws"), Path::new("/srv/clones"), home);
        for bad in ["/home/u", "/home/u/.ssh", "/home/u/.ssh/keys", "/srv/ws", "/srv/ws/memory", "/srv", "/home/u/.config/nucleus", "/home/u/Library/Keychains", "relative"] {
            assert!(read_path_refusal(Path::new(bad), &f, home).is_some(), "{bad}");
        }
        for ok in ["/home/u/.rustup", "/home/u/.cargo", "/opt/node"] {
            assert_eq!(read_path_refusal(Path::new(ok), &f, home), None, "{ok}");
        }
    }
}
