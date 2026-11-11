//! Who is calling the broker (ADR-045 §3, ADR-028 §2).
//!
//! The server reads the caller's uid and pid from the socket's peer
//! credentials, which the kernel sets and the caller cannot choose. From the
//! pid it reads the caller's process chain: the executable path of the
//! caller and of every ancestor up to launchd/init, by facts readable for
//! another user's processes (`proc_pidinfo` short info and `proc_pidpath` on
//! macOS, `/proc` on Linux). The chain is read twice; a change between the
//! reads (the caller exited and its pid was reused) refuses the call.
//!
//! [`Chain::session_ancestor`] decides "does the ancestry include an agent
//! session": an ancestor (or the caller) whose executable is an agent
//! executable ([`SessionExecutables`]: `claude`, a Claude Code install,
//! `codex`, and `node`/`bun`/`deno`, which run Claude Code installed through
//! npm and cannot be told apart from it without the script path, which
//! another user's process does not show). A chain that cannot be read to the
//! root, or with an ancestor whose executable cannot be read, counts as one
//! (fail closed).
//!
//! The ancestry check is a second layer. The first is the OS user: the
//! `value` verb serves only a consumer that runs as its own OS user, and the
//! unlock and lock come only from the operator's OS user; no process of the
//! workspace user can do either, whatever its ancestry (a `tmux new-window`,
//! a reminder condition and a double fork all leave the ancestry without a
//! session but keep the uid). The broker cannot read the `NUCLEUS_SESSION`
//! marker of another user's process (macOS hides the environment of other
//! users' processes), so the marker is not used here.

use std::path::PathBuf;

/// One process of a chain.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Proc {
    pub pid: i32,
    /// Executable path; `None` when it could not be read.
    pub exe: Option<PathBuf>,
}

/// The caller and its ancestors, nearest first, up to (not including) pid 1.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Chain {
    pub caller: Proc,
    pub ancestors: Vec<Proc>,
    /// False when the chain could not be read to pid 1.
    pub complete: bool,
}

/// The executables that count as an agent session.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SessionExecutables {
    /// Basenames beyond [`DEFAULT_SESSION_BASENAMES`].
    basenames: Vec<String>,
    /// Absolute directory prefixes (ending in `/`) beyond
    /// [`DEFAULT_SESSION_DIRS`].
    dirs: Vec<String>,
}

/// Agent executables by basename. `node`, `bun` and `deno` run Claude Code
/// installed through npm (`…/node_modules/@anthropic-ai/claude-code/cli.js`)
/// and Codex; the script path of another user's process is not readable, so
/// every such runtime counts.
pub const DEFAULT_SESSION_BASENAMES: &[&str] = &["claude", "codex", "node", "bun", "deno"];
/// Path fragments of agent installs.
pub const DEFAULT_SESSION_DIRS: &[&str] =
    &["/claude/versions/", "/@anthropic-ai/claude-code/", "/@openai/codex/", "/.codex/", "/codex/bin/"];

impl SessionExecutables {
    /// From the allowlist's `session_executables`: a basename (`codex`) or
    /// an absolute directory (`/opt/agents/`).
    pub fn new(entries: &[String]) -> anyhow::Result<Self> {
        let mut out = Self::default();
        for e in entries {
            let e = e.trim();
            if e.is_empty() {
                anyhow::bail!("session_executables: empty entry");
            }
            if e.starts_with('/') {
                out.dirs.push(if e.ends_with('/') { e.to_string() } else { format!("{e}/") });
            } else if e.contains('/') {
                anyhow::bail!("session_executables: {e:?} is neither a basename nor an absolute directory");
            } else {
                out.basenames.push(e.to_string());
            }
        }
        Ok(out)
    }

    /// Is `exe` an agent executable?
    pub fn matches(&self, exe: &std::path::Path) -> bool {
        let path = exe.to_string_lossy();
        let base = path.rsplit('/').next().unwrap_or("");
        DEFAULT_SESSION_BASENAMES.contains(&base)
            || self.basenames.iter().any(|b| b == base)
            || DEFAULT_SESSION_DIRS.iter().any(|d| path.contains(d))
            || self.dirs.iter().any(|d| path.starts_with(d.as_str()))
            || crate::proc_tree::is_claude_exec("", &path)
    }
}

impl Chain {
    /// The first process of the chain that is, or may be, an agent
    /// session; `None` only when the whole chain was read and none is.
    pub fn session_ancestor(&self, execs: &SessionExecutables) -> Option<String> {
        if !self.complete {
            return Some("the process ancestry could not be read".into());
        }
        for p in std::iter::once(&self.caller).chain(&self.ancestors) {
            let Some(exe) = &p.exe else {
                return Some(format!("the executable of process {} could not be read", p.pid));
            };
            if execs.matches(exe) {
                return Some(format!("process {} is an agent session", p.pid));
            }
        }
        None
    }
}

/// Reads process facts. The system implementation reads the kernel; tests
/// use a table.
pub trait ProcessInfo: Send + Sync {
    fn parent(&self, pid: i32) -> Option<i32>;
    fn exe(&self, pid: i32) -> Option<PathBuf>;
    /// The effective uid of `pid` (review L7).
    fn uid(&self, pid: i32) -> Option<u32>;
}

const MAX_DEPTH: usize = 256;

/// Read the chain of `pid` once.
fn read_once(info: &dyn ProcessInfo, pid: i32) -> Chain {
    let caller = Proc { pid, exe: info.exe(pid) };
    let mut ancestors = Vec::new();
    let mut complete = true;
    let mut cur = info.parent(pid);
    if cur.is_none() {
        complete = false;
    }
    while let Some(p) = cur {
        if p <= 1 {
            break;
        }
        if ancestors.len() >= MAX_DEPTH {
            complete = false;
            break;
        }
        ancestors.push(Proc { pid: p, exe: info.exe(p) });
        cur = info.parent(p);
        if cur.is_none() {
            complete = false;
        }
    }
    Chain { caller, ancestors, complete }
}

/// Read the chain of `pid` twice; when the reads differ the chain is
/// marked incomplete (refused).
pub fn read_chain(info: &dyn ProcessInfo, pid: i32) -> Chain {
    let a = read_once(info, pid);
    let b = read_once(info, pid);
    if a == b {
        a
    } else {
        Chain { complete: false, ..a }
    }
}

/// [`read_chain`] for a socket peer: the process table must also give
/// `pid` the peer's uid (`getpeereid`) in both reads, so a pid that a
/// process of another user took over between the connection and the reads
/// is refused (review L7). A pid reused by a process of the same user is
/// still detected only as a changed chain.
pub fn read_chain_as(info: &dyn ProcessInfo, pid: i32, uid: u32) -> Chain {
    let before = info.uid(pid);
    let c = read_chain(info, pid);
    let after = info.uid(pid);
    if before == Some(uid) && after == Some(uid) {
        c
    } else {
        Chain { complete: false, ..c }
    }
}

/// The kernel.
pub struct SystemProcessInfo;

/// proc_bsdshortinfo (sys/proc_info.h), readable for every process.
#[cfg(target_os = "macos")]
#[repr(C)]
#[derive(Default)]
struct ShortInfo {
    pid: u32,
    ppid: u32,
    pgid: u32,
    status: u32,
    comm: [u8; 16],
    flags: u32,
    uid: u32,
    gid: u32,
    ruid: u32,
    rgid: u32,
    svuid: u32,
    svgid: u32,
    rfu: u32,
}

#[cfg(target_os = "macos")]
fn short_info(pid: i32) -> Option<ShortInfo> {
    const PROC_PIDT_SHORTBSDINFO: libc::c_int = 13;
    let mut s = ShortInfo::default();
    let size = std::mem::size_of::<ShortInfo>() as libc::c_int;
    // SAFETY: the buffer is a ShortInfo of the size passed.
    let n = unsafe { libc::proc_pidinfo(pid, PROC_PIDT_SHORTBSDINFO, 0, &mut s as *mut _ as *mut libc::c_void, size) };
    (n == size && s.pid as i32 == pid).then_some(s)
}

#[cfg(target_os = "macos")]
impl ProcessInfo for SystemProcessInfo {
    fn parent(&self, pid: i32) -> Option<i32> {
        short_info(pid).map(|s| s.ppid as i32)
    }

    fn uid(&self, pid: i32) -> Option<u32> {
        short_info(pid).map(|s| s.uid)
    }

    fn exe(&self, pid: i32) -> Option<PathBuf> {
        let mut buf = vec![0u8; 4096];
        // SAFETY: the buffer holds 4096 bytes (PROC_PIDPATHINFO_MAXSIZE).
        let n = unsafe { libc::proc_pidpath(pid, buf.as_mut_ptr() as *mut libc::c_void, buf.len() as u32) };
        if n <= 0 {
            return None;
        }
        buf.truncate(n as usize);
        Some(PathBuf::from(String::from_utf8(buf).ok()?))
    }
}

#[cfg(target_os = "linux")]
impl ProcessInfo for SystemProcessInfo {
    fn parent(&self, pid: i32) -> Option<i32> {
        let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
        let rest = &stat[stat.rfind(')')? + 2..];
        rest.split_whitespace().nth(1)?.parse().ok()
    }

    /// Needs the broker to be allowed to read another user's
    /// `/proc/<pid>/exe` (CAP_SYS_PTRACE); without it every chain is
    /// incomplete and the value verb refuses.
    fn exe(&self, pid: i32) -> Option<PathBuf> {
        std::fs::read_link(format!("/proc/{pid}/exe")).ok()
    }

    /// The effective uid: the second field of `Uid:` in
    /// `/proc/<pid>/status`.
    fn uid(&self, pid: i32) -> Option<u32> {
        let status = std::fs::read_to_string(format!("/proc/{pid}/status")).ok()?;
        status.lines().find_map(|l| l.strip_prefix("Uid:"))?.split_whitespace().nth(1)?.parse().ok()
    }
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
impl ProcessInfo for SystemProcessInfo {
    fn parent(&self, _: i32) -> Option<i32> {
        None
    }
    fn exe(&self, _: i32) -> Option<PathBuf> {
        None
    }
    fn uid(&self, _: i32) -> Option<u32> {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::broker::testing::FakeProcs;

    #[test]
    fn claude_ancestor_is_found() {
        let procs = FakeProcs::new(&[(10, 1, "/usr/sbin/cron"), (20, 10, "/opt/u/.local/share/claude/versions/2.1.300"), (30, 20, "/bin/zsh"), (40, 30, "/usr/local/libexec/nucleus/backup")]);
        let c = read_chain(&procs, 40);
        assert!(c.complete);
        let ex = SessionExecutables::default();
        assert!(c.session_ancestor(&ex).unwrap().contains("process 20"));
        assert_eq!(read_chain(&procs, 10).session_ancestor(&ex), None);
    }

    /// Review M1: Codex, Claude Code installed through npm (`node`), and
    /// executables named in the allowlist count as sessions.
    #[test]
    fn codex_node_and_listed_executables_are_sessions() {
        let ex = SessionExecutables::new(&["agentx".into(), "/opt/agents".into()]).unwrap();
        for exe in [
            "/opt/homebrew/bin/codex",
            "/opt/u/.nvm/versions/node/v22.1.0/bin/node",
            "/usr/local/lib/node_modules/@anthropic-ai/claude-code/vendor/rg",
            "/opt/u/.codex/bin/helper",
            "/usr/local/bin/agentx",
            "/opt/agents/runner",
            "/opt/u/.local/bin/claude",
        ] {
            let procs = FakeProcs::new(&[(10, 1, "/usr/sbin/launchd-helper"), (20, 10, exe), (30, 20, "/bin/zsh"), (40, 30, "/usr/local/bin/nucleus")]);
            assert!(read_chain(&procs, 40).session_ancestor(&ex).is_some(), "{exe}");
        }
        let procs = FakeProcs::new(&[(10, 1, "/usr/bin/login"), (30, 10, "/bin/zsh"), (40, 30, "/usr/local/bin/nucleus")]);
        assert_eq!(read_chain(&procs, 40).session_ancestor(&ex), None);
        assert!(SessionExecutables::new(&["bin/x".into()]).is_err());
    }

    #[test]
    fn unreadable_or_changing_chains_fail_closed() {
        let procs = FakeProcs::new(&[(10, 1, "/usr/sbin/cron"), (40, 10, "/usr/local/libexec/nucleus/backup")]);
        procs.hide_exe(10);
        assert!(read_chain(&procs, 40).session_ancestor(&SessionExecutables::default()).unwrap().contains("could not be read"));
        let procs = FakeProcs::new(&[(40, 99, "/x")]);
        assert!(!read_chain(&procs, 40).complete, "parent 99 does not exist");
        let procs = FakeProcs::new(&[(10, 1, "/usr/sbin/cron"), (40, 10, "/x")]);
        procs.change_exe_after_reads(40, 1, "/y");
        assert!(!read_chain(&procs, 40).complete, "pid reused between reads");
        // Review L7: the pid belongs to another uid than the socket's peer.
        let procs = FakeProcs::new(&[(40, 30, "/usr/bin/x"), (30, 1, "/sbin/launchd")]);
        assert!(read_chain_as(&procs, 40, crate::broker::testing::current_uid()).complete);
        procs.set_uid(40, 4242);
        assert!(!read_chain_as(&procs, 40, crate::broker::testing::current_uid()).complete);
    }

    #[test]
    fn system_reads_this_process() {
        let me = std::process::id() as i32;
        let c = read_chain(&SystemProcessInfo, me);
        assert!(c.complete, "{c:?}");
        assert_eq!(
            c.caller.exe.and_then(|p| p.canonicalize().ok()),
            std::env::current_exe().ok().and_then(|p| p.canonicalize().ok())
        );
        assert!(!c.ancestors.is_empty());
    }

    /// The macOS peer path against a scratch socket: another process (`nc`,
    /// a child of this test) connects, and the server side reads its uid
    /// (`getpeereid`), its pid (`LOCAL_PEERPID`) and its chain
    /// (`proc_pidinfo`, `proc_pidpath`) as the broker does. A pid that has
    /// exited reads as an incomplete chain (refused).
    #[cfg(target_os = "macos")]
    #[tokio::test]
    async fn macos_peer_of_another_process_on_a_scratch_socket() {
        let dir = tempfile::tempdir().unwrap();
        let sock = dir.path().join("peer.sock");
        let listener = tokio::net::UnixListener::bind(&sock).unwrap();
        let mut child = std::process::Command::new("/usr/bin/nc")
            .arg("-U")
            .arg(&sock)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .unwrap();
        let (stream, _) = tokio::time::timeout(std::time::Duration::from_secs(10), listener.accept()).await.unwrap().unwrap();
        let cred = stream.peer_cred().unwrap();
        // SAFETY: getuid has no preconditions.
        assert_eq!(cred.uid(), unsafe { libc::getuid() });
        let pid = cred.pid().expect("LOCAL_PEERPID gives the peer's pid");
        assert_eq!(pid, child.id() as i32);
        let chain = tokio::task::spawn_blocking(move || read_chain(&SystemProcessInfo, pid)).await.unwrap();
        assert!(chain.complete, "{chain:?}");
        assert_eq!(chain.caller.exe.as_deref(), Some(std::path::Path::new("/usr/bin/nc")));
        let me = std::process::id() as i32;
        assert_eq!(chain.ancestors.first().map(|p| p.pid), Some(me), "{chain:?}");
        let test_exe = std::env::current_exe().unwrap().canonicalize().unwrap();
        assert_eq!(chain.ancestors[0].exe.as_ref().and_then(|p| p.canonicalize().ok()).as_ref(), Some(&test_exe));
        // Every ancestor's executable is readable up to launchd.
        assert!(chain.ancestors.iter().all(|p| p.exe.is_some()), "{chain:?}");
        // The test binary's directory as a session directory: the ancestry
        // check names this test process.
        let dirs = SessionExecutables::new(&[test_exe.parent().unwrap().to_string_lossy().into_owned()]).unwrap();
        assert_eq!(chain.session_ancestor(&dirs), Some(format!("process {me} is an agent session")));
        // Review L7: the process table gives the peer pid the socket's
        // uid; another uid is refused.
        let uid = cred.uid();
        assert!(read_chain_as(&SystemProcessInfo, pid, uid).complete);
        assert!(!read_chain_as(&SystemProcessInfo, pid, uid.wrapping_add(1)).complete);
        drop(stream);
        drop(child.stdin.take());
        let _ = child.kill();
        child.wait().unwrap();
        let gone = read_chain(&SystemProcessInfo, pid);
        assert!(!gone.complete && gone.caller.exe.is_none(), "{gone:?}");
        assert!(!read_chain_as(&SystemProcessInfo, pid, uid).complete);
        assert!(gone.session_ancestor(&SessionExecutables::default()).is_some(), "an exited peer fails closed");
    }
}
