//! One check of a watched service (ADR-049 C13). Nucleus code with a fixed
//! behaviour; it runs as the job's user, in no session:
//!
//! - `http`: one GET of the listed URL (http or https; its host is the one
//!   the list entry names, and no redirect is followed, so no other host
//!   is reached), with [`TIMEOUT`], no credentials (no cookies, no
//!   authorization header, a URL with user information is refused at
//!   load), no body, no proxy; at most [`BODY_BYTES`] of the response are
//!   read. It passes when the status is the expected one.
//! - `tcp`: one connection to the listed host and port, closed at once; it
//!   passes when the connection is accepted within [`TIMEOUT`].
//!
//! A check can reach anything the machine can reach: the list is written
//! by the operator, and that is the control. A test instance checks only
//! targets on localhost, refused by code before any connection
//! ([`super::check_allowed`]).
//!
//! The result is outside text (a response body, an error): bounded to
//! [`RESULT_CHARS`], control characters removed, and only ever put inside
//! the data fence of the diagnosing task's brief.

use super::Target;
use std::time::Duration;

pub const TIMEOUT: Duration = Duration::from_secs(10);
pub const BODY_BYTES: usize = 2048;
pub const RESULT_CHARS: usize = 1000;

/// The outcome of one check.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Checked {
    pub up: bool,
    /// What was seen, bounded outside text.
    pub detail: String,
}

fn bounded(s: &str) -> String {
    s.chars().filter(|c| !c.is_control() || *c == '\n').take(RESULT_CHARS).collect()
}

/// Package S3, reason (d): a check of a loopback or tailnet address (a
/// tailnet IP, a `*.ts.net` name, `localhost`) is a read of a local tailnet
/// peer for health and takes no permit. Any other target is a read that
/// takes a permit with maximum 0 and keeps [`TIMEOUT`].
pub fn tailnet_or_local(target: &Target) -> bool {
    tailnet_or_local_with(target, std::env::var("NUCLEUS_TAILNET_SUFFIX").ok().as_deref())
}

/// S3 fix round, L-6: a name counts as a tailnet peer only under the
/// operator's own tailnet suffix (`NUCLEUS_TAILNET_SUFFIX` in `.env`, for
/// example `example-tailnet.ts.net`); any other `*.ts.net` name may be a
/// public Funnel name and takes a read permit. Without the suffix only a
/// tailnet address or loopback counts.
fn tailnet_or_local_with(target: &Target, suffix: Option<&str>) -> bool {
    let host = match target {
        Target::Http { url, .. } => reqwest::Url::parse(url).ok().and_then(|u| u.host_str().map(str::to_string)).unwrap_or_default(),
        Target::Tcp { host, .. } => host.clone(),
    };
    let h = host.trim_start_matches('[').trim_end_matches(']').to_ascii_lowercase();
    let own = suffix.map(|s| s.trim().trim_start_matches('.').to_ascii_lowercase()).filter(|s| !s.is_empty());
    if h == "localhost" || own.is_some_and(|s| h.ends_with(&format!(".{s}"))) {
        return true;
    }
    h.parse::<std::net::IpAddr>().is_ok_and(|ip| ip.is_loopback() || crate::node::identity::is_tailnet_ip(ip))
}

/// Run one check of `target`. Never an error: a failure to reach the
/// target is a failed check. `None`: the check waited at the send gate
/// (package S3) and did not run; nothing is recorded.
pub async fn run(ws: &std::path::Path, target: &Target, test_instance: bool) -> Option<Checked> {
    if let Err(e) = super::check_allowed(target, test_instance) {
        return Some(Checked { up: false, detail: e.to_string() });
    }
    let _permit = if tailnet_or_local(target) {
        None
    } else {
        Some(crate::swarm::gate::permit(ws, &crate::swarm::gate::Action::read()).ok()?)
    };
    Some(run_checked(target).await)
}

async fn run_checked(target: &Target) -> Checked {
    match target {
        Target::Http { url, expect, .. } => http(url, *expect).await,
        Target::Tcp { host, port } => tcp(host, *port).await,
    }
}

async fn http(url: &str, expect: u16) -> Checked {
    let client = match reqwest::Client::builder().no_proxy().redirect(reqwest::redirect::Policy::none()).timeout(TIMEOUT).build() {
        Ok(c) => c,
        Err(e) => return Checked { up: false, detail: bounded(&format!("client: {e}")) },
    };
    let mut resp = match client.get(url).send().await {
        Ok(r) => r,
        Err(e) => return Checked { up: false, detail: bounded(&format!("no answer: {e}")) },
    };
    let status = resp.status().as_u16();
    let mut body: Vec<u8> = Vec::new();
    while body.len() < BODY_BYTES {
        match tokio::time::timeout(TIMEOUT, resp.chunk()).await {
            Ok(Ok(Some(c))) => body.extend_from_slice(&c[..c.len().min(BODY_BYTES - body.len())]),
            _ => break,
        }
    }
    drop(resp);
    let text = String::from_utf8_lossy(&body);
    Checked { up: status == expect, detail: bounded(&format!("status {status} (expected {expect}); body: {text}")) }
}

async fn tcp(host: &str, port: u16) -> Checked {
    match tokio::time::timeout(TIMEOUT, tokio::net::TcpStream::connect((host, port))).await {
        Ok(Ok(s)) => {
            drop(s);
            Checked { up: true, detail: "connected".into() }
        }
        Ok(Err(e)) => Checked { up: false, detail: bounded(&format!("connection refused or failed: {e}")) },
        Err(_) => Checked { up: false, detail: format!("no connection within {} s", TIMEOUT.as_secs()) },
    }
}

#[cfg(test)]
mod gate_tests {
    use super::*;
    use crate::swarm::test_support::{ws, Gate, PRIMARY};

    /// Package S3: a check of a public target is a read that waits without
    /// a permit (None: nothing recorded); a loopback or tailnet target is
    /// reason (d) and runs whatever the gate says.
    #[tokio::test]
    async fn a_public_check_waits_and_a_local_one_runs() {
        tokio::time::timeout(std::time::Duration::from_secs(30), async {
            let public = Target::Http { url: "http://example.invalid:9/health".into(), host: "example.invalid".into(), expect: 200 };
            let local = Target::Tcp { host: "127.0.0.1".into(), port: 9 };
            assert!(run(ws(Gate::NotPrimary).path(), &public, false).await.is_none());
            assert!(run(ws(Gate::NotPrimary).path(), &local, true).await.is_some(), "reason (d)");
            for g in [Gate::Off, PRIMARY] {
                assert!(run(ws(g).path(), &public, false).await.is_some(), "{g:?}");
            }
            assert!(tailnet_or_local(&Target::Tcp { host: "100.64.0.10".into(), port: 1 }));
            let peer = Target::Http { url: "https://box.example-tailnet.ts.net/x".into(), host: "box.example-tailnet.ts.net".into(), expect: 200 };
            assert!(tailnet_or_local_with(&peer, Some("example-tailnet.ts.net")));
            // L-6: another tailnet's (or a Funnel) name is not a peer.
            assert!(!tailnet_or_local_with(&peer, Some("other.ts.net")));
            assert!(!tailnet_or_local_with(&peer, None));
            assert!(!tailnet_or_local(&public));
        })
        .await
        .unwrap();
    }
}
