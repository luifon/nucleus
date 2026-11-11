//! The broker's Unix socket.
//!
//! Each connection carries one request line and one response line. The
//! caller is identified by the socket's peer credentials (uid and pid, set
//! by the kernel) and the process chain read from the pid
//! ([`super::peer::read_chain`]). A connection without a peer pid is
//! refused.

use super::peer::{ProcessInfo, read_chain};
use super::protocol::{MAX_REQUEST_BYTES, Request, Response};
use super::service::{Broker, Caller};
use anyhow::{Context, Result, bail};
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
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
                let chain = tokio::task::spawn_blocking(move || read_chain(procs.as_ref(), pid)).await?;
                broker.handle(&Caller { uid: cred.uid(), chain }, req).await
            }
        },
    };
    let mut out = serde_json::to_vec(&resp)?;
    out.push(b'\n');
    stream.write_all(&out).await?;
    stream.shutdown().await?;
    Ok(())
}

async fn read_request(stream: &mut UnixStream) -> Result<Request> {
    let mut reader = BufReader::new(stream).take(MAX_REQUEST_BYTES as u64 + 1);
    let mut line = zeroize::Zeroizing::new(String::new());
    reader.read_line(&mut line).await?;
    if line.len() > MAX_REQUEST_BYTES {
        bail!("the request is too long");
    }
    serde_json::from_str(line.trim_end()).map_err(|e| anyhow::anyhow!("the request is not valid: {}", e.classify_name()))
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
