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
//! [`Chain::session_ancestor`] decides "does the ancestry include a Claude
//! session": an ancestor (or the caller) whose executable is a `claude`
//! binary ([`crate::proc_tree::is_claude_exec`]). A chain that cannot be
//! read to the root, or with an ancestor whose executable cannot be read,
//! counts as one (fail closed).
//!
//! Residual (ADR-028 §2, ADR-045 Consequences): a process of the workspace
//! user that detaches from its session (double fork, `setsid`) is
//! re-parented to launchd and has no `claude` ancestor, and a process that
//! runs or injects into a registered executable is that executable. The
//! check refuses what a session starts directly; it does not isolate a
//! same-user attacker. The broker cannot read the `NUCLEUS_SESSION` marker
//! of another user's process (macOS hides the environment of other users'
//! processes), so the marker is not used here.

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

impl Chain {
    /// The first process of the chain that is, or may be, a Claude
    /// session; `None` only when the whole chain was read and none is.
    pub fn session_ancestor(&self) -> Option<String> {
        if !self.complete {
            return Some("the process ancestry could not be read".into());
        }
        for p in std::iter::once(&self.caller).chain(&self.ancestors) {
            let Some(exe) = &p.exe else {
                return Some(format!("the executable of process {} could not be read", p.pid));
            };
            let path = exe.to_string_lossy();
            if crate::proc_tree::is_claude_exec("", &path) {
                return Some(format!("process {} is a Claude session", p.pid));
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

/// The kernel.
pub struct SystemProcessInfo;

#[cfg(target_os = "macos")]
impl ProcessInfo for SystemProcessInfo {
    fn parent(&self, pid: i32) -> Option<i32> {
        // proc_bsdshortinfo (sys/proc_info.h), readable for every process.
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
        const PROC_PIDT_SHORTBSDINFO: libc::c_int = 13;
        let mut s = ShortInfo::default();
        let size = std::mem::size_of::<ShortInfo>() as libc::c_int;
        // SAFETY: the buffer is a ShortInfo of the size passed.
        let n = unsafe { libc::proc_pidinfo(pid, PROC_PIDT_SHORTBSDINFO, 0, &mut s as *mut _ as *mut libc::c_void, size) };
        (n == size && s.pid as i32 == pid).then_some(s.ppid as i32)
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
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
impl ProcessInfo for SystemProcessInfo {
    fn parent(&self, _: i32) -> Option<i32> {
        None
    }
    fn exe(&self, _: i32) -> Option<PathBuf> {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::broker::testing::FakeProcs;

    #[test]
    fn claude_ancestor_is_found() {
        let procs = FakeProcs::new(&[(10, 1, "/usr/sbin/cron"), (20, 10, "/Users/u/.local/share/claude/versions/2.1.300"), (30, 20, "/bin/zsh"), (40, 30, "/usr/local/libexec/nucleus/backup")]);
        let c = read_chain(&procs, 40);
        assert!(c.complete);
        assert!(c.session_ancestor().unwrap().contains("process 20"));
        assert_eq!(read_chain(&procs, 10).session_ancestor(), None);
    }

    #[test]
    fn unreadable_or_changing_chains_fail_closed() {
        let procs = FakeProcs::new(&[(10, 1, "/usr/sbin/cron"), (40, 10, "/usr/local/libexec/nucleus/backup")]);
        procs.hide_exe(10);
        assert!(read_chain(&procs, 40).session_ancestor().unwrap().contains("could not be read"));
        let procs = FakeProcs::new(&[(40, 99, "/x")]);
        assert!(!read_chain(&procs, 40).complete, "parent 99 does not exist");
        let procs = FakeProcs::new(&[(10, 1, "/usr/sbin/cron"), (40, 10, "/x")]);
        procs.change_exe_after_reads(40, 1, "/y");
        assert!(!read_chain(&procs, 40).complete, "pid reused between reads");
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
}
