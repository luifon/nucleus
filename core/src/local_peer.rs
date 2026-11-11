//! Who reached the dashboard's broker routes (ADR-045 §4, §6; ADR-040 §6).
//!
//! The routes that lock the login broker, unlock it, or drive its live
//! login view are served only on the dashboard's **proxy socket**: a Unix
//! socket that the tailnet proxy connects to (`reverse_proxy unix//…`). A
//! request is accepted only on positive evidence ([`proxy_refusal`]):
//!
//! 1. it came over that socket, and the socket's peer credentials name one
//!    of the proxy's uids (root for Caddy). The loopback TCP listener never
//!    serves these routes, so a process of any user that connects to the
//!    dashboard's port directly is refused, whatever its ancestry;
//! 2. the client the proxy forwarded (the last `X-Forwarded-For` entry,
//!    which the proxy writes) is not an address of this machine. A process
//!    on this machine that goes through the proxy (`curl
//!    $NUCLEUS_PUBLIC_URL/broker/api/lock`) arrives from the machine's own
//!    tailnet or loopback address and is refused (review M1).
//!
//! So the live view and the lock are used from another device (the
//! operator's phone or laptop on the tailnet), never from the machine that
//! runs the sessions. This replaces the earlier loopback-ancestry check,
//! which a process outside a session's ancestry, or any request through the
//! proxy, passed (review M1, M2).

use std::net::IpAddr;

/// The peer of a request that arrived on the proxy socket.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ProxyConn {
    /// The peer's uid from the socket's credentials; `None` when they
    /// could not be read (refused).
    pub uid: Option<u32>,
}

/// The client the proxy forwarded: the last entry of the last
/// `X-Forwarded-For` header (the one the proxy itself appended or wrote;
/// anything before it came from the client and is not trusted).
pub fn forwarded_client(values: &[&str]) -> Option<IpAddr> {
    let last = values.last()?.rsplit(',').next()?.trim();
    // `[v6]:port`, `v4:port` and bare addresses.
    if let Ok(sa) = last.parse::<std::net::SocketAddr>() {
        return Some(sa.ip());
    }
    last.trim_start_matches('[').trim_end_matches(']').parse().ok()
}

/// Why a request to a covered broker route is refused, or `None`.
///
/// - `conn`: `None` when the request did not come over the proxy socket;
/// - `forwarded`: the request's `X-Forwarded-For` header values, in order;
/// - `proxy_uids`: the uids the proxy runs as;
/// - `local`: this machine's addresses ([`local_addresses`]).
pub fn proxy_refusal(conn: Option<ProxyConn>, forwarded: &[&str], proxy_uids: &[u32], local: &[IpAddr]) -> Option<String> {
    let Some(conn) = conn else {
        return Some("the broker routes are served only through the tailnet proxy's socket".into());
    };
    let Some(uid) = conn.uid else {
        return Some("the proxy socket's peer could not be identified".into());
    };
    if !proxy_uids.contains(&uid) {
        return Some(format!("uid {uid} is not the tailnet proxy"));
    }
    let Some(client) = forwarded_client(forwarded) else {
        return Some("the proxy did not name the client (X-Forwarded-For)".into());
    };
    let client = match client {
        IpAddr::V6(v6) => v6.to_ipv4_mapped().map(IpAddr::V4).unwrap_or(IpAddr::V6(v6)),
        v4 => v4,
    };
    if client.is_loopback() || client.is_unspecified() || local.contains(&client) {
        return Some(format!("the request comes from this machine ({client}); use another device"));
    }
    None
}

/// The addresses of this machine's network interfaces (loopback included).
/// An error reads as no address, and loopback is refused regardless.
pub fn local_addresses() -> Vec<IpAddr> {
    let mut out = Vec::new();
    let mut head: *mut libc::ifaddrs = std::ptr::null_mut();
    // SAFETY: getifaddrs writes a list head we free with freeifaddrs.
    if unsafe { libc::getifaddrs(&mut head) } != 0 {
        return out;
    }
    let mut cur = head;
    while !cur.is_null() {
        // SAFETY: cur is a node of the list getifaddrs returned.
        let ifa = unsafe { &*cur };
        if !ifa.ifa_addr.is_null() {
            // SAFETY: ifa_addr points to a sockaddr of the family it names.
            let family = unsafe { (*ifa.ifa_addr).sa_family } as i32;
            if family == libc::AF_INET {
                // SAFETY: the family is AF_INET.
                let sin = unsafe { &*(ifa.ifa_addr as *const libc::sockaddr_in) };
                out.push(IpAddr::V4(std::net::Ipv4Addr::from(u32::from_be(sin.sin_addr.s_addr))));
            } else if family == libc::AF_INET6 {
                // SAFETY: the family is AF_INET6.
                let sin6 = unsafe { &*(ifa.ifa_addr as *const libc::sockaddr_in6) };
                out.push(IpAddr::V6(std::net::Ipv6Addr::from(sin6.sin6_addr.s6_addr)));
            }
        }
        cur = ifa.ifa_next;
    }
    // SAFETY: head came from getifaddrs.
    unsafe { libc::freeifaddrs(head) };
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    const TAILNET_SELF: &str = "100.64.0.7";

    fn local() -> Vec<IpAddr> {
        vec!["127.0.0.1".parse().unwrap(), TAILNET_SELF.parse().unwrap(), "fd7a:115c:a1e0::7".parse().unwrap()]
    }

    /// Review M1: only the proxy's socket, the proxy's uid and a client on
    /// another device pass. A process of this machine that goes through the
    /// proxy arrives from this machine's own address and is refused; so is
    /// any direct connection (no proxy socket), any other uid, and a
    /// missing or unreadable forwarded client. A client-sent
    /// `X-Forwarded-For` entry before the proxy's own does not count.
    #[test]
    fn only_another_device_through_the_proxy_passes() {
        let proxy = Some(ProxyConn { uid: Some(0) });
        let phone = ["100.64.0.9"];
        assert_eq!(proxy_refusal(proxy, &phone, &[0], &local()), None);
        assert_eq!(proxy_refusal(proxy, &["[fd7a:115c:a1e0::9]:52000"], &[0], &local()), None);
        for (conn, fwd, why) in [
            (None, vec!["100.64.0.9"], "a direct connection to the dashboard"),
            (Some(ProxyConn { uid: None }), vec!["100.64.0.9"], "unreadable peer"),
            (Some(ProxyConn { uid: Some(501) }), vec!["100.64.0.9"], "the workspace user on the socket"),
            (proxy, vec![], "no forwarded client"),
            (proxy, vec!["not-an-ip"], "unreadable forwarded client"),
            (proxy, vec![TAILNET_SELF], "a session through the proxy: this machine's tailnet address"),
            (proxy, vec!["127.0.0.1"], "loopback"),
            (proxy, vec!["::ffff:100.64.0.7"], "this machine, v4-mapped"),
            (proxy, vec!["[fd7a:115c:a1e0::7]:443"], "this machine, v6"),
            (proxy, vec!["100.64.0.9, 100.64.0.7"], "a forged first entry, the proxy saw this machine"),
            (proxy, vec!["100.64.0.9", "100.64.0.7"], "a forged first header, the proxy's own says this machine"),
        ] {
            assert!(proxy_refusal(conn, &fwd, &[0], &local()).is_some(), "{why}");
        }
    }

    #[test]
    fn this_machine_has_a_loopback_address() {
        assert!(local_addresses().iter().any(|a| a.is_loopback()));
    }
}
