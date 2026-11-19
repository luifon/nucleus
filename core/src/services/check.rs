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

/// Run one check of `target`. Never an error: a failure to reach the
/// target is a failed check.
pub async fn run(target: &Target, test_instance: bool) -> Checked {
    if let Err(e) = super::check_allowed(target, test_instance) {
        return Checked { up: false, detail: e.to_string() };
    }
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
