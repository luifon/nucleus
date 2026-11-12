//! The broker's Unix socket.
//!
//! Each connection carries one request line and one response line. The
//! caller is identified by the socket's peer credentials (uid and pid, set
//! by the kernel) and the process chain read from the pid
//! ([`super::peer::read_chain`]). A connection without a peer pid is
//! refused.

use super::peer::{ProcessInfo, read_chain_as};
use super::protocol::{MAX_REQUEST_BYTES, Request, Response};
use super::service::{Broker, Caller};
use anyhow::{Context, Result, bail};
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{UnixListener, UnixStream};

pub const READ_TIMEOUT: Duration = Duration::from_secs(10);

/// Bind the socket at `path` with `mode` (for example 0660, group of the
/// client users). An existing socket file is replaced; any other file there
/// is an error.
pub fn bind(path: &Path, mode: u32) -> Result<UnixListener> {
    use std::os::unix::fs::{FileTypeExt, PermissionsExt};
    if let Ok(meta) = std::fs::symlink_metadata(path) {
        if !meta.file_type().is_socket() {
            bail!("{} exists and is not a socket", path.display());
        }
        std::fs::remove_file(path)?;
    }
    let listener = UnixListener::bind(path).with_context(|| format!("binding {}", path.display()))?;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode))?;
    Ok(listener)
}

/// Serve requests until the listener fails.
pub async fn serve(listener: UnixListener, broker: Arc<Broker>, procs: Arc<dyn ProcessInfo>) -> Result<()> {
    loop {
        let (stream, _) = listener.accept().await?;
        let broker = broker.clone();
        let procs = procs.clone();
        tokio::spawn(async move {
            if let Err(e) = connection(stream, broker, procs).await {
                tracing::warn!(target: "nucleus::broker", "connection: {e}");
            }
        });
    }
}

async fn connection(mut stream: UnixStream, broker: Arc<Broker>, procs: Arc<dyn ProcessInfo>) -> Result<()> {
    let cred = stream.peer_cred()?;
    let resp = match cred.pid() {
        None => Response::refuse("not_allowed", "the caller's pid is unknown"),
        Some(pid) => match tokio::time::timeout(READ_TIMEOUT, read_request(&mut stream)).await {
            Err(_) => Response::refuse("bad_request", "no request within the time limit"),
            Ok(Err(e)) => Response::refuse("bad_request", e.to_string()),
            Ok(Ok(req)) => {
                // Review L7: the process table must give the pid the
                // socket's peer uid too.
                let uid = cred.uid();
                let chain = tokio::task::spawn_blocking(move || read_chain_as(procs.as_ref(), pid, uid)).await?;
                broker.handle(&Caller { uid: cred.uid(), chain }, req).await
            }
        },
    };
    let mut resp = resp;
    // A value response is serialized into a buffer reserved up front (no
    // reallocation leaves a copy behind) and zeroed after the write, and so
    // is the response's own copy of the value (review L5).
    let reserve = 4096 + resp.value.as_ref().map(|v| v.len() * 6).unwrap_or(0);
    let mut out = zeroize::Zeroizing::new(Vec::with_capacity(reserve));
    serde_json::to_writer(&mut *out, &resp)?;
    if let Some(v) = resp.value.as_mut() {
        zeroize::Zeroize::zeroize(v);
    }
    out.push(b'\n');
    let written = stream.write_all(&out).await;
    drop(out);
    written?;
    stream.shutdown().await?;
    Ok(())
}

/// Read one request line into a buffer reserved up front and zeroed when it
/// is dropped (it can hold the master password); no intermediate buffer.
async fn read_request(stream: &mut UnixStream) -> Result<Request> {
    let mut buf = zeroize::Zeroizing::new(vec![0u8; MAX_REQUEST_BYTES + 1]);
    let mut len = 0;
    loop {
        if len > MAX_REQUEST_BYTES {
            bail!("the request is too long");
        }
        let n = stream.read(&mut buf[len..]).await?;
        if n == 0 {
            break;
        }
        let had = len;
        len += n;
        if buf[had..len].contains(&b'\n') {
            break;
        }
    }
    let line = &buf[..len];
    let end = line.iter().position(|b| *b == b'\n').unwrap_or(len);
    if end > MAX_REQUEST_BYTES {
        bail!("the request is too long");
    }
    serde_json::from_slice(&line[..end]).map_err(|e| anyhow::anyhow!("the request is not valid: {}", e.classify_name()))
}

trait ClassifyName {
    fn classify_name(&self) -> &'static str;
}

impl ClassifyName for serde_json::Error {
    /// The error class only: a serde message may quote request text.
    fn classify_name(&self) -> &'static str {
        match self.classify() {
            serde_json::error::Category::Io => "io",
            serde_json::error::Category::Syntax => "syntax",
            serde_json::error::Category::Data => "unknown verb or field",
            serde_json::error::Category::Eof => "incomplete",
        }
    }
}
