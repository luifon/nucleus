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

    /// Send a command and wait for its result.
    pub async fn send(&self, method: &str, params: Value, session: Option<&str>) -> Result<Value, String> {
        let (id, msg) = self.message(method, params, session);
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
