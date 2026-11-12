//! A Chrome DevTools Protocol connection over a pipe (ADR-045 §3).
//!
//! Chrome started with `--remote-debugging-pipe` reads commands from file
//! descriptor 3 and writes responses and events to descriptor 4, each
//! message a JSON object followed by a NUL byte. Only the broker holds the
//! other ends: there is no TCP debugging port another process could attach
//! to. Sessions are flat (`sessionId` on each message).
//!
//! The connection is generic over the byte stream, so the tests run it
//! against a scripted peer ([`super::fake_cdp`]).

use serde_json::{Value, json};
use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::sync::{Mutex, mpsc, oneshot};

/// Time limit of one command.
pub const COMMAND_TIMEOUT: Duration = Duration::from_secs(30);
/// The string that stands for a secret in the params of
/// [`Cdp::send_secret`]; the secret itself is written only into the
/// message bytes.
pub const SECRET_SLOT: &str = "\u{0}nucleus-secret-slot\u{0}";
/// Largest message accepted from the browser.
const MAX_MESSAGE: usize = 64 * 1024 * 1024;

#[derive(Debug, Clone)]
pub struct Event {
    pub method: String,
    pub params: Value,
    pub session: Option<String>,
}

type Pending = Arc<Mutex<HashMap<u64, oneshot::Sender<Result<Value, String>>>>>;

pub struct Cdp {
    out: mpsc::UnboundedSender<zeroize::Zeroizing<Vec<u8>>>,
    pending: Pending,
    next: AtomicU64,
}

impl Cdp {
    /// Start the reader and writer tasks. Events go to the returned
    /// receiver, in order; when the browser side closes, pending commands
    /// fail and the receiver ends.
    pub fn start<R, W>(reader: R, writer: W) -> (Arc<Self>, mpsc::UnboundedReceiver<Event>)
    where
        R: AsyncRead + Unpin + Send + 'static,
        W: AsyncWrite + Unpin + Send + 'static,
    {
        let (out, mut out_rx) = mpsc::unbounded_channel::<zeroize::Zeroizing<Vec<u8>>>();
        let (ev_tx, ev_rx) = mpsc::unbounded_channel();
        let pending: Pending = Arc::new(Mutex::new(HashMap::new()));
        tokio::spawn(async move {
            let mut w = writer;
            while let Some(msg) = out_rx.recv().await {
                if w.write_all(&msg).await.is_err() || w.write_all(&[0]).await.is_err() || w.flush().await.is_err() {
                    break;
                }
            }
        });
        let p = pending.clone();
        tokio::spawn(async move {
            let mut r = BufReader::new(reader);
            loop {
                // Messages may carry a typed value echoed back (they do not
                // in this protocol use), so the buffer is zeroed anyway.
                let mut buf = zeroize::Zeroizing::new(Vec::new());
                match r.read_until(0, &mut buf).await {
                    Ok(0) | Err(_) => break,
                    Ok(_) => {}
                }
                if buf.last() == Some(&0) {
                    buf.pop();
                }
                if buf.len() > MAX_MESSAGE {
                    break;
                }
                let Ok(msg) = serde_json::from_slice::<Value>(&buf) else { continue };
                if let Some(id) = msg.get("id").and_then(Value::as_u64) {
                    if let Some(tx) = p.lock().await.remove(&id) {
                        let r = match msg.get("error") {
                            Some(e) => Err(e.get("message").and_then(Value::as_str).unwrap_or("CDP error").to_string()),
                            None => Ok(msg.get("result").cloned().unwrap_or(Value::Null)),
                        };
                        let _ = tx.send(r);
                    }
                } else if let Some(method) = msg.get("method").and_then(Value::as_str) {
                    let _ = ev_tx.send(Event {
                        method: method.to_string(),
                        params: msg.get("params").cloned().unwrap_or(Value::Null),
                        session: msg.get("sessionId").and_then(Value::as_str).map(str::to_string),
                    });
                }
            }
            // The browser is gone: fail everything still waiting.
            for (_, tx) in p.lock().await.drain() {
                let _ = tx.send(Err("the browser closed the connection".into()));
            }
        });
        (Arc::new(Self { out, pending, next: AtomicU64::new(1) }), ev_rx)
    }

    fn message(&self, method: &str, params: Value, session: Option<&str>) -> (u64, zeroize::Zeroizing<Vec<u8>>) {
        let id = self.next.fetch_add(1, Ordering::SeqCst);
        let mut m = json!({ "id": id, "method": method, "params": params });
        if let Some(s) = session {
            m["sessionId"] = json!(s);
        }
        (id, zeroize::Zeroizing::new(serde_json::to_vec(&m).expect("JSON")))
    }

    /// The message of a command whose params hold [`SECRET_SLOT`] once:
    /// the slot is replaced by `secret` as a JSON string, written into a
    /// buffer sized before the first byte, so no unzeroed copy of the
    /// secret is left behind by a reallocation (review L5). The params
    /// themselves never hold the secret.
    fn secret_message(&self, method: &str, params: Value, session: Option<&str>, secret: &str) -> Result<(u64, zeroize::Zeroizing<Vec<u8>>), String> {
        let (id, plain) = self.message(method, params, session);
        let slot = serde_json::to_vec(SECRET_SLOT).expect("JSON");
        let at: Vec<usize> = plain.windows(slot.len()).enumerate().filter(|(_, w)| *w == slot.as_slice()).map(|(i, _)| i).collect();
        let [at] = at.as_slice() else {
            return Err("the command must hold the secret slot exactly once".into());
        };
        let mut out = zeroize::Zeroizing::new(Vec::with_capacity(plain.len() - slot.len() + 2 + secret.len() * 6));
        let cap = out.capacity();
        out.extend_from_slice(&plain[..*at]);
        out.push(b'"');
        for c in secret.chars() {
            match c {
                '"' => out.extend_from_slice(b"\\\""),
                '\\' => out.extend_from_slice(b"\\\\"),
                c if (c as u32) < 0x20 => {
                    let hex = b"0123456789abcdef";
                    out.extend_from_slice(b"\\u00");
                    out.push(hex[(c as usize) >> 4]);
                    out.push(hex[(c as usize) & 0xf]);
                }
                c => {
                    let mut b = [0u8; 4];
                    out.extend_from_slice(c.encode_utf8(&mut b).as_bytes());
                    zeroize::Zeroize::zeroize(&mut b);
                }
            }
        }
        out.push(b'"');
        out.extend_from_slice(&plain[at + slot.len()..]);
        debug_assert_eq!(out.capacity(), cap, "the secret message was reallocated");
        Ok((id, out))
    }

    /// Send a command whose params hold [`SECRET_SLOT`] once, replaced by
    /// `secret` only in the zeroed message bytes (review L5).
    pub async fn send_secret(&self, method: &str, params: Value, session: Option<&str>, secret: &str) -> Result<Value, String> {
        let (id, msg) = self.secret_message(method, params, session, secret)?;
        self.send_message(method, id, msg).await
    }

    /// Send a command and wait for its result.
    pub async fn send(&self, method: &str, params: Value, session: Option<&str>) -> Result<Value, String> {
        let (id, msg) = self.message(method, params, session);
        self.send_message(method, id, msg).await
    }

    async fn send_message(&self, method: &str, id: u64, msg: zeroize::Zeroizing<Vec<u8>>) -> Result<Value, String> {
        let (tx, rx) = oneshot::channel();
        self.pending.lock().await.insert(id, tx);
        if self.out.send(msg).is_err() {
            self.pending.lock().await.remove(&id);
            return Err("the browser connection is closed".into());
        }
        match tokio::time::timeout(COMMAND_TIMEOUT, rx).await {
            Ok(Ok(r)) => r,
            Ok(Err(_)) => Err("the browser connection is closed".into()),
            Err(_) => {
                self.pending.lock().await.remove(&id);
                Err(format!("{method}: no answer within {} s", COMMAND_TIMEOUT.as_secs()))
            }
        }
    }

    /// Send a command without waiting for its result (request decisions,
    /// which must not wait behind other commands).
    pub fn send_nowait(&self, method: &str, params: Value, session: Option<&str>) {
        let (_, msg) = self.message(method, params, session);
        let _ = self.out.send(msg);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Review L5: the secret reaches only the zeroed message bytes, as a
    /// valid JSON string, whatever characters it holds; a command without
    /// the slot, or with it twice, is not sent.
    #[tokio::test]
    async fn a_secret_is_written_only_into_the_message_bytes() {
        let (_r, w) = tokio::io::duplex(1024);
        let (r2, _w2) = tokio::io::duplex(1024);
        let (cdp, _ev) = Cdp::start(r2, w);
        let _ = _r;
        for secret in ["plain", "quo\"te\\back", "ctl\u{1}\n\t", "ünï😀"] {
            let params = json!({ "arguments": [ { "value": SECRET_SLOT }, { "value": "start" } ] });
            let (_, msg) = cdp.secret_message("Runtime.callFunctionOn", params.clone(), Some("s"), secret).unwrap();
            let v: Value = serde_json::from_slice(&msg).unwrap();
            assert_eq!(v["params"]["arguments"][0]["value"], json!(secret));
            assert_eq!(v["params"]["arguments"][1]["value"], json!("start"));
            assert!(!params.to_string().contains(secret));
        }
        assert!(cdp.secret_message("X", json!({}), None, "s").is_err());
        assert!(cdp.secret_message("X", json!([SECRET_SLOT, SECRET_SLOT]), None, "s").is_err());
    }
}
