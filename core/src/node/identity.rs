//! Tailnet identity of a peer (ADR-047 §1): who is at the other end of a
//! connection, as tailscaled knows it.
//!
//! Tailscale's WireGuard layer authenticates every packet, so the source
//! address of a connection that arrived over the tailnet belongs to the node
//! tailscaled says it does. The daemon asks tailscaled for that node
//! (`whois`) on every request and compares it with the caller's entry in
//! `[[nodes.callers]]`; the client does the same for the node it calls,
//! before it sends anything. A signed request (`super::sign`) is required on
//! top: the identity says which machine, the key says that the caller is the
//! Nucleus control plane on it.
//!
//! Two providers read tailscaled: [`LocalApi`] (its LocalAPI socket, the
//! default on Linux) and [`Cli`] (`tailscale whois --json`, for the macOS
//! app, whose LocalAPI is not a plain socket). Tests use [`Fixed`].

use anyhow::{bail, Context, Result};
use async_trait::async_trait;
use std::collections::HashMap;
use std::net::SocketAddr;
use std::path::PathBuf;

/// A tailnet peer as tailscaled describes it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PeerIdentity {
    /// MagicDNS name, without the trailing dot (`host.tailnet.ts.net`). It
    /// is `Node.Name`, assigned by the coordination server; a device cannot
    /// choose it by renaming itself.
    pub node: String,
    /// `Node.StableID`, assigned by the coordination server and kept across
    /// renames. Empty when tailscaled did not report one.
    pub stable_id: String,
    /// The short machine name the device reports about itself
    /// (`ComputedName` / `Hostinfo.Hostname`). For logs only: it never
    /// decides who a peer is.
    pub host: String,
    /// The login of the node's owner; `None` for a tagged node.
    pub login: Option<String>,
    pub tags: Vec<String>,
}

/// What a configured caller or peer must be on the tailnet. Every field is
/// assigned by the coordination server, never self-reported by the device.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Expected<'a> {
    /// The full MagicDNS name (`host.tailnet.ts.net`).
    pub node: &'a str,
    /// `Node.StableID`, when configured.
    pub stable_id: Option<&'a str>,
    /// The owner's login (an untagged node).
    pub login: Option<&'a str>,
    /// A tag the node must carry (a tagged node).
    pub tag: Option<&'a str>,
}

/// Is `name` a full MagicDNS name (`host.tailnet.ts.net`)? A short machine
/// name is refused: it is what a device reports about itself.
pub fn is_full_node_name(name: &str) -> bool {
    let n = name.trim().trim_end_matches('.');
    n.split('.').count() >= 3 && n.split('.').all(|l| !l.is_empty())
}

impl PeerIdentity {
    /// Does `name` (a configured `tailscale_node`) name this peer? Only the
    /// full MagicDNS name (`Node.Name`) counts, compared case-insensitively;
    /// the short, self-reported host name never does.
    pub fn is(&self, name: &str) -> bool {
        let name = name.trim().trim_end_matches('.');
        is_full_node_name(name) && self.node.eq_ignore_ascii_case(name)
    }

    /// Does this peer match `want` in every configured part? The node name
    /// always; the stable id, login and tag when configured. A tagged peer
    /// has no login, so a caller configured by login refuses it; a caller
    /// configured by tag refuses an untagged peer.
    pub fn matches(&self, want: &Expected<'_>) -> bool {
        if !self.is(want.node) {
            return false;
        }
        if let Some(id) = want.stable_id {
            if id.is_empty() || self.stable_id != id {
                return false;
            }
        }
        if let Some(login) = want.login {
            if self.login.as_deref() != Some(login) {
                return false;
            }
        }
        if let Some(tag) = want.tag {
            if !self.tags.iter().any(|t| t == tag) {
                return false;
            }
        }
        true
    }
}

#[async_trait]
pub trait IdentityProvider: Send + Sync {
    /// The tailnet peer at `addr`. `Ok(None)`: tailscaled knows no peer
    /// there (the connection did not come over the tailnet).
    async fn whois(&self, addr: SocketAddr) -> Result<Option<PeerIdentity>>;
}

/// Parse tailscaled's `whois` answer (`apitype.WhoIsResponse`).
pub fn parse_whois(json: &str) -> Result<PeerIdentity> {
    let v: serde_json::Value = serde_json::from_str(json).context("whois answer is not JSON")?;
    let node = &v["Node"];
    let name = node["Name"].as_str().unwrap_or("").trim_end_matches('.').to_string();
    if name.is_empty() {
        bail!("whois answer has no node name");
    }
    let stable_id = node["StableID"].as_str().unwrap_or("").to_string();
    let host = node["ComputedName"]
        .as_str()
        .or_else(|| node["Hostinfo"]["Hostname"].as_str())
        .map(str::to_string)
        .unwrap_or_else(|| name.split('.').next().unwrap_or("").to_string());
    let tags: Vec<String> = node["Tags"]
        .as_array()
        .map(|a| a.iter().filter_map(|t| t.as_str().map(str::to_string)).collect())
        .unwrap_or_default();
    // A tagged node's profile is the shared "tagged-devices" one: no login.
    let login = if tags.is_empty() {
        v["UserProfile"]["LoginName"].as_str().filter(|s| !s.is_empty()).map(str::to_string)
    } else {
        None
    };
    Ok(PeerIdentity { node: name, stable_id, host, login, tags })
}

/// tailscaled's LocalAPI over its Unix socket.
pub struct LocalApi {
    pub socket: PathBuf,
}

const WHOIS_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);
const WHOIS_MAX_BYTES: usize = 1024 * 1024;

#[async_trait]
impl IdentityProvider for LocalApi {
    async fn whois(&self, addr: SocketAddr) -> Result<Option<PeerIdentity>> {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let work = async {
            let mut s = tokio::net::UnixStream::connect(&self.socket)
                .await
                .with_context(|| format!("connecting to tailscaled at {}", self.socket.display()))?;
            // HTTP/1.0: the answer ends when the connection closes, never chunked.
            let req = format!(
                "GET /localapi/v0/whois?addr={addr} HTTP/1.0\r\nHost: local-tailscaled.sock\r\n\
                 Sec-Tailscale: localapi\r\n\r\n"
            );
            s.write_all(req.as_bytes()).await?;
            let mut buf = Vec::new();
            s.take(WHOIS_MAX_BYTES as u64 + 1).read_to_end(&mut buf).await?;
            if buf.len() > WHOIS_MAX_BYTES {
                bail!("tailscaled's whois answer is too large");
            }
            Ok::<_, anyhow::Error>(buf)
        };
        let buf = tokio::time::timeout(WHOIS_TIMEOUT, work).await.context("tailscaled whois timed out")??;
        let text = String::from_utf8_lossy(&buf);
        let (head, body) = text.split_once("\r\n\r\n").context("malformed LocalAPI answer")?;
        let status: u16 = head
            .lines()
            .next()
            .and_then(|l| l.split_whitespace().nth(1))
            .and_then(|c| c.parse().ok())
            .context("LocalAPI answer has no status")?;
        match status {
            200 => parse_whois(body).map(Some),
            404 => Ok(None),
            s => bail!("tailscaled whois answered {s}: {}", body.trim()),
        }
    }
}

/// `tailscale whois --json <addr>`.
pub struct Cli {
    pub bin: String,
}

#[async_trait]
impl IdentityProvider for Cli {
    async fn whois(&self, addr: SocketAddr) -> Result<Option<PeerIdentity>> {
        let out = tokio::time::timeout(
            WHOIS_TIMEOUT,
            tokio::process::Command::new(&self.bin)
                .args(["whois", "--json", &addr.ip().to_string()])
                .kill_on_drop(true)
                .output(),
        )
        .await
        .context("tailscale whois timed out")?
        .with_context(|| format!("running {} whois", self.bin))?;
        if !out.status.success() {
            let err = String::from_utf8_lossy(&out.stderr);
            if err.contains("no match") || err.contains("not found") {
                return Ok(None);
            }
            bail!("tailscale whois failed: {}", err.trim());
        }
        parse_whois(&String::from_utf8_lossy(&out.stdout)).map(Some)
    }
}

/// A fixed table of peers by IP address (tests).
#[derive(Default)]
pub struct Fixed {
    pub peers: HashMap<std::net::IpAddr, PeerIdentity>,
}

#[async_trait]
impl IdentityProvider for Fixed {
    async fn whois(&self, addr: SocketAddr) -> Result<Option<PeerIdentity>> {
        Ok(self.peers.get(&addr.ip()).cloned())
    }
}

/// The provider `[nodes] identity` names.
pub fn from_config(cfg: &crate::config::NodesConfig) -> Result<Box<dyn IdentityProvider>> {
    match cfg.identity.as_str() {
        "localapi" => Ok(Box::new(LocalApi { socket: PathBuf::from(&cfg.tailscale_socket) })),
        "cli" => Ok(Box::new(Cli { bin: cfg.tailscale_bin.clone() })),
        other => bail!("[nodes] identity = {other:?}: expected \"localapi\" or \"cli\""),
    }
}

/// Is `ip` a Tailscale address? (100.64.0.0/10 or fd7a:115c:a1e0::/48.)
pub fn is_tailnet_ip(ip: std::net::IpAddr) -> bool {
    match ip {
        std::net::IpAddr::V4(v4) => {
            let o = v4.octets();
            o[0] == 100 && (o[1] & 0xc0) == 64
        }
        std::net::IpAddr::V6(v6) => {
            let s = v6.segments();
            s[0] == 0xfd7a && s[1] == 0x115c && s[2] == 0xa1e0
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn whois_answers() {
        let user = r#"{"Node":{"Name":"box.example-tailnet.ts.net.","ComputedName":"box","Tags":null},
                       "UserProfile":{"LoginName":"someone@example.com"}}"#;
        let p = parse_whois(user).unwrap();
        assert_eq!(p.node, "box.example-tailnet.ts.net");
        assert_eq!(p.host, "box");
        assert_eq!(p.login.as_deref(), Some("someone@example.com"));
        // Only the full MagicDNS name counts; the short host name never does.
        assert!(p.is("BOX.example-tailnet.ts.net.") && !p.is("box") && !p.is("other") && !p.is(""));
        let tagged = r#"{"Node":{"Name":"srv.example-tailnet.ts.net.","Tags":["tag:server"]},
                         "UserProfile":{"LoginName":"tagged-devices"}}"#;
        let p = parse_whois(tagged).unwrap();
        assert_eq!(p.login, None);
        assert_eq!(p.host, "srv");
        assert_eq!(p.tags, vec!["tag:server"]);
        assert!(parse_whois(r#"{"Node":{}}"#).is_err());
        assert!(parse_whois("nope").is_err());
    }

    /// Review M3: a device that names itself like the caller (Hostinfo.Hostname
    /// = "mac") is not the caller; only Node.Name, the stable id, the login and
    /// the tag decide.
    #[test]
    fn self_reported_host_names_never_match() {
        let spoof = r#"{"Node":{"Name":"phone-1.example-tailnet.ts.net.","StableID":"nSPOOF",
                        "Hostinfo":{"Hostname":"mac"}},"UserProfile":{"LoginName":"guest@example.com"}}"#;
        let p = parse_whois(spoof).unwrap();
        assert_eq!(p.host, "mac");
        assert!(!p.is("mac"));
        assert!(!p.matches(&Expected { node: "mac", ..Default::default() }));
        assert!(!p.matches(&Expected { node: "mac.example-tailnet.ts.net", ..Default::default() }));

        let real = r#"{"Node":{"Name":"mac.example-tailnet.ts.net.","StableID":"nREAL","ComputedName":"mac"},
                       "UserProfile":{"LoginName":"op@example.com"}}"#;
        let p = parse_whois(real).unwrap();
        assert_eq!(p.stable_id, "nREAL");
        let base = Expected { node: "mac.example-tailnet.ts.net", ..Default::default() };
        assert!(p.matches(&Expected { login: Some("op@example.com"), ..base.clone() }));
        assert!(!p.matches(&Expected { login: Some("other@example.com"), ..base.clone() }));
        assert!(p.matches(&Expected { stable_id: Some("nREAL"), login: Some("op@example.com"), ..base.clone() }));
        assert!(!p.matches(&Expected { stable_id: Some("nOTHER"), ..base.clone() }));
        // An untagged peer against a caller configured by tag.
        assert!(!p.matches(&Expected { tag: Some("tag:nucleus"), ..base.clone() }));

        let tagged = r#"{"Node":{"Name":"srv.example-tailnet.ts.net.","Tags":["tag:nucleus"]},
                         "UserProfile":{"LoginName":"tagged-devices"}}"#;
        let t = parse_whois(tagged).unwrap();
        let srv = Expected { node: "srv.example-tailnet.ts.net", ..Default::default() };
        assert!(t.matches(&Expected { tag: Some("tag:nucleus"), ..srv.clone() }));
        assert!(!t.matches(&Expected { tag: Some("tag:other"), ..srv.clone() }));
        // A tagged peer has no login: a caller configured by login refuses it.
        assert!(!t.matches(&Expected { login: Some("tagged-devices"), ..srv.clone() }));
        assert!(is_full_node_name("a.b.ts.net") && !is_full_node_name("mac") && !is_full_node_name("a..b"));
    }

    #[test]
    fn tailnet_addresses() {
        let ip = |s: &str| s.parse::<std::net::IpAddr>().unwrap();
        assert!(is_tailnet_ip(ip("100.64.0.1")));
        assert!(is_tailnet_ip(ip("100.127.255.254")));
        assert!(!is_tailnet_ip(ip("100.128.0.1")));
        assert!(!is_tailnet_ip(ip("100.63.0.1")));
        assert!(!is_tailnet_ip(ip("0.0.0.0")));
        assert!(!is_tailnet_ip(ip("127.0.0.1")));
        assert!(is_tailnet_ip(ip("fd7a:115c:a1e0::1")));
        assert!(!is_tailnet_ip(ip("::")));
    }

    #[tokio::test]
    async fn localapi_over_a_socket() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let dir = tempfile::tempdir().unwrap();
        let sock = dir.path().join("ts.sock");
        let listener = tokio::net::UnixListener::bind(&sock).unwrap();
        tokio::spawn(async move {
            for answer in [
                "HTTP/1.0 200 OK\r\nContent-Type: application/json\r\n\r\n{\"Node\":{\"Name\":\"a.t.ts.net.\",\"ComputedName\":\"a\"},\"UserProfile\":{\"LoginName\":\"x@example.com\"}}",
                "HTTP/1.0 404 Not Found\r\n\r\nno match for IP:port",
            ] {
                let (mut s, _) = listener.accept().await.unwrap();
                let mut buf = vec![0u8; 4096];
                let n = s.read(&mut buf).await.unwrap();
                let req = String::from_utf8_lossy(&buf[..n]);
                assert!(req.starts_with("GET /localapi/v0/whois?addr=100.64.0.5:4000 "), "{req}");
                assert!(req.contains("Host: local-tailscaled.sock"));
                s.write_all(answer.as_bytes()).await.unwrap();
            }
        });
        let api = LocalApi { socket: sock };
        let addr: SocketAddr = "100.64.0.5:4000".parse().unwrap();
        assert_eq!(api.whois(addr).await.unwrap().unwrap().host, "a");
        assert_eq!(api.whois(addr).await.unwrap(), None);
    }
}
