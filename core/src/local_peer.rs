//! Which local process is the other end of a loopback TCP connection, and
//! whether it is an agent session (ADR-045 §4, §6; ADR-040 §6).
//!
//! The dashboard listens on the loopback interface. The operator's browser
//! reaches it through the tailnet proxy, which runs as another OS user; a
//! session of the workspace user can reach it directly with `curl`. For the
//! routes that unlock the login broker or drive its live login view, the
//! dashboard refuses a connection whose peer is a process of its own OS user
//! with an agent session in its ancestry ([`session_reason`]), before the
//! operator confirmation is even checked. This is a second layer: the
//! confirmation cookie is the first, and a session that detaches a process
//! from its ancestry (a `tmux` window, `launchctl`) is not seen here.
//!
//! The owner of the peer socket is found among the processes of this OS
//! user only:
//!
//! - Linux: `/proc/net/tcp{,6}` gives the socket's uid and inode; a socket of
//!   another uid is another user's process; for this uid, the process whose
//!   `/proc/<pid>/fd` holds the inode.
//! - macOS: `lsof -a -u <this uid>` for the peer's local port, this process
//!   excluded; no match is another user's process.
//!
//! A socket of this uid whose process cannot be found, and any failure to
//! read, is refused (fail closed).

use crate::broker::peer::{Chain, SessionExecutables, SystemProcessInfo, read_chain};
use std::net::SocketAddr;

/// Who holds the peer end of a connection.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PeerOwner {
    /// A process of another OS user (a proxy, the operator's own account).
    OtherUser,
    /// A process of this OS user.
    Pid(i32),
    /// Not decided; the reason.
    Unknown(String),
}

/// The process holding the peer end of the connection from `peer` to this
/// process's listening port `local_port` on the loopback interface.
pub fn owner(peer: SocketAddr, local_port: u16) -> PeerOwner {
    if !peer.ip().is_loopback() {
        return PeerOwner::OtherUser;
    }
    imp::owner(peer, local_port)
}

/// Why the peer of a loopback connection counts as an agent session, or
/// `None` when it does not. `peer` is `None` when the server did not record
/// it (refused).
pub fn session_reason(peer: Option<SocketAddr>, local_port: u16) -> Option<String> {
    let Some(peer) = peer else {
        return Some("the connection's peer is unknown".into());
    };
    match owner(peer, local_port) {
        PeerOwner::OtherUser => None,
        PeerOwner::Unknown(why) => Some(format!("the connection's peer could not be identified: {why}")),
        PeerOwner::Pid(pid) => session_in_chain(&read_chain(&SystemProcessInfo, pid), &SessionExecutables::default()),
    }
}

/// An agent session among the readable processes of `chain`. Ancestors
/// whose executable cannot be read belong to other OS users (root's
/// launchd or init, a terminal's login) and are not sessions of this user;
/// a chain that changed between its two reads is refused.
pub fn session_in_chain(chain: &Chain, execs: &SessionExecutables) -> Option<String> {
    if chain.caller.exe.is_none() {
        return Some(format!("the executable of process {} could not be read", chain.caller.pid));
    }
    for p in std::iter::once(&chain.caller).chain(&chain.ancestors) {
        if p.exe.as_ref().is_some_and(|e| execs.matches(e)) {
            return Some(format!("process {} is an agent session", p.pid));
        }
    }
    // Incomplete: a parent could not be read, or the pid was reused between
    // the two reads.
    if !chain.complete {
        return Some("the connection's process ancestry could not be read".into());
    }
    None
}

#[cfg(target_os = "linux")]
mod imp {
    use super::PeerOwner;
    use std::net::{IpAddr, SocketAddr};

    /// `/proc/net/tcp` writes an address as hex in host byte order per
    /// 32-bit word, then the port.
    fn parse_addr(s: &str) -> Option<(IpAddr, u16)> {
        let (ip, port) = s.split_once(':')?;
        let port = u16::from_str_radix(port, 16).ok()?;
        let ip = match ip.len() {
            8 => IpAddr::from(u32::from_str_radix(ip, 16).ok()?.to_le_bytes()),
            32 => {
                let mut b = [0u8; 16];
                for w in 0..4 {
                    let word = u32::from_str_radix(&ip[w * 8..w * 8 + 8], 16).ok()?;
                    b[w * 4..w * 4 + 4].copy_from_slice(&word.to_le_bytes());
                }
                let v6 = std::net::Ipv6Addr::from(b);
                v6.to_ipv4_mapped().map(IpAddr::V4).unwrap_or(IpAddr::V6(v6))
            }
            _ => return None,
        };
        Some((ip, port))
    }

    /// (uid, inode) of the socket with local address `peer` connected to
    /// port `local_port`.
    fn socket_of(peer: SocketAddr, local_port: u16) -> Result<Option<(u32, u64)>, String> {
        let mut read_any = false;
        for table in ["/proc/net/tcp", "/proc/net/tcp6"] {
            let Ok(text) = std::fs::read_to_string(table) else { continue };
            read_any = true;
            for line in text.lines().skip(1) {
                let f: Vec<&str> = line.split_whitespace().collect();
                if f.len() < 10 {
                    continue;
                }
                let (Some(l), Some(r)) = (parse_addr(f[1]), parse_addr(f[2])) else { continue };
                let local_ip_matches = match (l.0, peer.ip()) {
                    (IpAddr::V4(a), IpAddr::V6(b)) | (IpAddr::V6(b), IpAddr::V4(a)) => b.to_ipv4_mapped() == Some(a),
                    (a, b) => a == b,
                };
                if l.1 == peer.port() && local_ip_matches && r.1 == local_port && r.0.is_loopback() {
                    let uid = f[7].parse().map_err(|_| "unreadable uid".to_string())?;
                    let inode = f[9].parse().map_err(|_| "unreadable inode".to_string())?;
                    return Ok(Some((uid, inode)));
                }
            }
        }
        if read_any { Ok(None) } else { Err("/proc/net/tcp is not readable".into()) }
    }

    pub fn owner(peer: SocketAddr, local_port: u16) -> PeerOwner {
        let (uid, inode) = match socket_of(peer, local_port) {
            Ok(Some(s)) => s,
            Ok(None) => return PeerOwner::Unknown("no such connection".into()),
            Err(e) => return PeerOwner::Unknown(e),
        };
        // SAFETY: geteuid has no failure mode.
        if uid != unsafe { libc::geteuid() } {
            return PeerOwner::OtherUser;
        }
        let needle = format!("socket:[{inode}]");
        let Ok(procs) = std::fs::read_dir("/proc") else { return PeerOwner::Unknown("/proc is not readable".into()) };
        // The inode is the peer's own socket (this process's end has
        // another), so whoever holds it is the peer.
        for e in procs.flatten() {
            let Some(pid) = e.file_name().to_str().and_then(|n| n.parse::<i32>().ok()) else { continue };
            let Ok(fds) = std::fs::read_dir(format!("/proc/{pid}/fd")) else { continue };
            for fd in fds.flatten() {
                if std::fs::read_link(fd.path()).is_ok_and(|t| t.as_os_str() == needle.as_str()) {
                    return PeerOwner::Pid(pid);
                }
            }
        }
        PeerOwner::Unknown("no process of this user holds the connection".into())
    }
}

#[cfg(target_os = "macos")]
mod imp {
    use super::PeerOwner;
    use std::net::SocketAddr;

    /// `lsof` lists the processes of this OS user that have a TCP socket
    /// with the peer's address; the dashboard's own end is excluded.
    pub fn owner(peer: SocketAddr, _local_port: u16) -> PeerOwner {
        // SAFETY: geteuid has no failure mode.
        let uid = unsafe { libc::geteuid() };
        let out = std::process::Command::new("/usr/sbin/lsof")
            .args(["-nP", "-a", "-u", &uid.to_string(), "-sTCP:ESTABLISHED", "-Fp"])
            .arg(format!("-iTCP@{}:{}", peer.ip(), peer.port()))
            .output();
        let out = match out {
            Ok(o) => o,
            Err(e) => return PeerOwner::Unknown(format!("lsof: {e}")),
        };
        // lsof exits 1 when nothing matches.
        if !out.status.success() && !(out.status.code() == Some(1) && out.stdout.is_empty()) {
            return PeerOwner::Unknown("lsof failed".into());
        }
        let me = std::process::id() as i32;
        let pids: Vec<i32> = String::from_utf8_lossy(&out.stdout)
            .lines()
            .filter_map(|l| l.strip_prefix('p')?.parse().ok())
            .filter(|p| *p != me)
            .collect();
        match pids.as_slice() {
            [] => PeerOwner::OtherUser,
            [pid] => PeerOwner::Pid(*pid),
            _ => PeerOwner::Unknown("several processes hold the connection".into()),
        }
    }
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
mod imp {
    use super::PeerOwner;
    pub fn owner(_: std::net::SocketAddr, _: u16) -> PeerOwner {
        PeerOwner::Unknown("not supported on this system".into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::broker::peer::Proc;
    use std::path::PathBuf;

    fn p(pid: i32, exe: Option<&str>) -> Proc {
        Proc { pid, exe: exe.map(PathBuf::from) }
    }

    #[test]
    fn sessions_in_the_chain_are_found_and_other_users_ancestors_ignored() {
        let ex = SessionExecutables::default();
        let curl_from_claude = Chain {
            caller: p(40, Some("/usr/bin/curl")),
            ancestors: vec![p(30, Some("/bin/zsh")), p(20, Some("/opt/u/.local/share/claude/versions/2.1.300")), p(10, None)],
            complete: true,
        };
        assert!(session_in_chain(&curl_from_claude, &ex).unwrap().contains("process 20"));
        let node = Chain { caller: p(41, Some("/opt/u/.nvm/versions/node/v22/bin/node")), ancestors: vec![], complete: true };
        assert!(session_in_chain(&node, &ex).is_some(), "node counts (Claude Code through npm, and the Vite proxy)");
        let browser = Chain {
            caller: p(50, Some("/Applications/Google Chrome.app/Contents/MacOS/Google Chrome")),
            ancestors: vec![p(1, None)],
            complete: true,
        };
        assert_eq!(session_in_chain(&browser, &ex), None);
        let hidden = Chain { caller: p(60, None), ancestors: vec![], complete: true };
        assert!(session_in_chain(&hidden, &ex).is_some());
    }

    /// The resolver finds the process at the other end of a loopback
    /// connection (here this test process, connected to itself) and refuses
    /// an address nobody holds.
    #[cfg(target_os = "linux")]
    #[test]
    fn finds_the_process_behind_a_loopback_connection() {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = l.local_addr().unwrap().port();
        let c = std::net::TcpStream::connect(("127.0.0.1", port)).unwrap();
        let (_s, peer) = l.accept().unwrap();
        assert_eq!(peer, c.local_addr().unwrap());
        assert_eq!(owner(peer, port), PeerOwner::Pid(std::process::id() as i32));
        assert!(matches!(owner("127.0.0.1:1".parse().unwrap(), port), PeerOwner::Unknown(_)));
        assert!(session_reason(None, port).is_some());
        assert!(session_reason(Some("127.0.0.1:1".parse().unwrap()), port).unwrap().contains("could not be identified"));
        assert_eq!(owner("192.0.2.7:4000".parse().unwrap(), port), PeerOwner::OtherUser);
    }
}
