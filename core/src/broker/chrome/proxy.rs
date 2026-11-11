//! The egress proxy of one login's browser (ADR-045 §3), a second layer
//! under the request interception.
//!
//! The browser is started with this proxy for every scheme, loopback
//! included (`--proxy-bypass-list=<-loopback>`), and with WebRTC limited to
//! proxied TCP. Interception does not see WebSocket handshakes, WebRTC,
//! DNS prefetches or requests of targets it is not attached to; all of them
//! leave through the proxy, which accepts only `CONNECT` to the host and
//! port of a permitted HTTPS origin and refuses everything else (plain HTTP
//! included). Host names are resolved here, so the browser resolves no name
//! itself.

use crate::broker::origin::HttpsOrigin;
use std::sync::{Arc, Mutex};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

const MAX_HEAD: usize = 8 * 1024;
/// A client that has not sent its request head by then is dropped, and at
/// most this many connections are open at once (review L8: any local user
/// can connect to the port during a login).
pub const HEAD_TIMEOUT: std::time::Duration =
    if cfg!(test) { std::time::Duration::from_millis(1500) } else { std::time::Duration::from_secs(5) };
pub const MAX_CONNECTIONS: usize = 64;

pub struct Proxy {
    pub port: u16,
    /// The permitted origins; empty (everything refused) until the login
    /// sets them.
    pub permitted: Arc<Mutex<Vec<HttpsOrigin>>>,
    /// `host:port` of every refused connection (audit).
    pub refused: Arc<Mutex<Vec<String>>>,
    task: tokio::task::JoinHandle<()>,
}

impl Drop for Proxy {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl Proxy {
    pub async fn start() -> std::io::Result<Self> {
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let port = listener.local_addr()?.port();
        let permitted: Arc<Mutex<Vec<HttpsOrigin>>> = Arc::default();
        let refused: Arc<Mutex<Vec<String>>> = Arc::default();
        let (p, r) = (permitted.clone(), refused.clone());
        let slots = Arc::new(tokio::sync::Semaphore::new(MAX_CONNECTIONS));
        let task = tokio::spawn(async move {
            loop {
                let Ok((sock, _)) = listener.accept().await else { return };
                // Past the cap the connection is closed at once.
                let Ok(slot) = slots.clone().try_acquire_owned() else { continue };
                let (p, r) = (p.clone(), r.clone());
                tokio::spawn(async move {
                    let _ = connection(sock, p, r).await;
                    drop(slot);
                });
            }
        });
        Ok(Self { port, permitted, refused, task })
    }
}

/// `CONNECT host:port HTTP/1.1` → the origin it would reach.
fn connect_target(head: &str) -> Option<HttpsOrigin> {
    let mut parts = head.lines().next()?.split_whitespace();
    if parts.next()? != "CONNECT" {
        return None;
    }
    let authority = parts.next()?;
    let url = url::Url::parse(&format!("https://{authority}/")).ok()?;
    // An authority without a port is not a CONNECT target.
    if !authority.rsplit_once(':').is_some_and(|(_, p)| p.chars().all(|c| c.is_ascii_digit())) {
        return None;
    }
    HttpsOrigin::of(&url)
}

async fn connection(mut sock: TcpStream, permitted: Arc<Mutex<Vec<HttpsOrigin>>>, refused: Arc<Mutex<Vec<String>>>) -> std::io::Result<()> {
    let mut head = Vec::new();
    let mut buf = [0u8; 1024];
    let deadline = tokio::time::Instant::now() + HEAD_TIMEOUT;
    while !head.windows(4).any(|w| w == b"\r\n\r\n") {
        let Ok(n) = tokio::time::timeout_at(deadline, sock.read(&mut buf)).await else { return Ok(()) };
        let n = n?;
        if n == 0 || head.len() + n > MAX_HEAD {
            return Ok(());
        }
        head.extend_from_slice(&buf[..n]);
    }
    let text = String::from_utf8_lossy(&head).into_owned();
    let target = connect_target(&text);
    let allowed = target.as_ref().is_some_and(|t| permitted.lock().unwrap().contains(t));
    if !allowed {
        let what = text.lines().next().and_then(|l| l.split_whitespace().nth(1)).unwrap_or("?");
        // A request line can hold a URL with a query: only scheme and
        // authority go to the audit list.
        let shown = url::Url::parse(what).ok().map(|u| format!("{}://{}", u.scheme(), u.host_str().unwrap_or("?"))).unwrap_or_else(|| what.chars().take(200).collect());
        refused.lock().unwrap().push(shown);
        sock.write_all(b"HTTP/1.1 403 Forbidden\r\ncontent-length: 0\r\nconnection: close\r\n\r\n").await?;
        return Ok(());
    }
    let t = target.expect("allowed implies a target");
    let host = t.host.trim_start_matches('[').trim_end_matches(']').to_string();
    let mut up = match TcpStream::connect((host.as_str(), t.port)).await {
        Ok(u) => u,
        Err(_) => {
            sock.write_all(b"HTTP/1.1 502 Bad Gateway\r\ncontent-length: 0\r\nconnection: close\r\n\r\n").await?;
            return Ok(());
        }
    };
    // Anything the client sent after the head belongs to the tunnel.
    let end = head.windows(4).position(|w| w == b"\r\n\r\n").expect("head end") + 4;
    sock.write_all(b"HTTP/1.1 200 Connection Established\r\n\r\n").await?;
    if end < head.len() {
        up.write_all(&head[end..]).await?;
    }
    tokio::io::copy_bidirectional(&mut sock, &mut up).await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn ask(port: u16, line: &str) -> String {
        let mut s = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
        s.write_all(line.as_bytes()).await.unwrap();
        let mut out = vec![0u8; 256];
        let n = s.read(&mut out).await.unwrap();
        String::from_utf8_lossy(&out[..n]).into_owned()
    }

    #[tokio::test]
    async fn only_connect_to_a_permitted_origin_passes() {
        // An upstream that answers "hello" on connect.
        let up = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let up_port = up.local_addr().unwrap().port();
        tokio::spawn(async move {
            while let Ok((mut s, _)) = up.accept().await {
                let _ = s.write_all(b"hello").await;
            }
        });
        let p = Proxy::start().await.unwrap();
        let line = format!("CONNECT 127.0.0.1:{up_port} HTTP/1.1\r\nHost: x\r\n\r\n");
        // Nothing permitted yet: refused (fail closed).
        assert!(ask(p.port, &line).await.starts_with("HTTP/1.1 403"));
        *p.permitted.lock().unwrap() = vec![HttpsOrigin::parse(&format!("https://127.0.0.1:{up_port}")).unwrap()];
        let r = ask(p.port, &line).await;
        assert!(r.starts_with("HTTP/1.1 200"), "{r}");
        // Another port, another host, an IP literal for a permitted name,
        // plain HTTP and a WebSocket upgrade without CONNECT are refused.
        for bad in [
            format!("CONNECT 127.0.0.1:{} HTTP/1.1\r\n\r\n", up_port.wrapping_add(1)),
            format!("CONNECT localhost:{up_port} HTTP/1.1\r\n\r\n"),
            "CONNECT 127.0.0.1 HTTP/1.1\r\n\r\n".to_string(),
            format!("GET http://127.0.0.1:{up_port}/?pw=x HTTP/1.1\r\n\r\n"),
            format!("GET ws://127.0.0.1:{up_port}/ HTTP/1.1\r\nUpgrade: websocket\r\n\r\n"),
        ] {
            assert!(ask(p.port, &bad).await.starts_with("HTTP/1.1 403"), "{bad}");
        }
        let refused = p.refused.lock().unwrap().clone();
        assert!(refused.iter().all(|r| !r.contains("pw=")), "{refused:?}");
    }

    /// Review L8: idle clients are dropped after the head timeout, and
    /// connections past the cap are closed at once.
    #[tokio::test]
    async fn idle_clients_time_out_and_connections_are_capped() {
        let p = Proxy::start().await.unwrap();
        let mut idle = Vec::new();
        for _ in 0..MAX_CONNECTIONS {
            idle.push(TcpStream::connect(("127.0.0.1", p.port)).await.unwrap());
        }
        tokio::task::yield_now().await;
        // One past the cap: closed without an answer.
        let mut extra = TcpStream::connect(("127.0.0.1", p.port)).await.unwrap();
        let mut b = [0u8; 16];
        assert_eq!(tokio::time::timeout(std::time::Duration::from_millis(500), extra.read(&mut b)).await.unwrap().unwrap_or(0), 0);
        // After the head timeout the idle ones are closed and slots free up.
        tokio::time::sleep(HEAD_TIMEOUT + std::time::Duration::from_millis(100)).await;
        assert_eq!(idle[0].read(&mut b).await.unwrap_or(0), 0);
        assert!(ask(p.port, "CONNECT 127.0.0.1:1 HTTP/1.1\r\n\r\n").await.starts_with("HTTP/1.1 403"));
    }
}
