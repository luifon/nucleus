//! The client side of the broker socket.
//!
//! Registered code paths call [`value`] in their own process (the broker
//! checks that process's executable), so no command-line tool prints a
//! value. `nucleus broker login` calls [`request`] with the `login` verb
//! and merges the returned storage state into the ADR-022 file.
//!
//! The unlock (`nucleus broker unlock`) sends the master password only
//! through [`request_to_broker`], which first checks that the socket is the
//! broker's: its directory chain cannot be written by anyone but root and
//! the socket's owner, the owner is neither root nor the calling user, and
//! the connected peer runs as that owner (review M2).

use super::protocol::{OutRequest, Response};
use anyhow::{Context, Result, bail};
use std::path::Path;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::UnixStream;

/// Default socket path. The OS user setup creates the directory.
pub const DEFAULT_SOCKET: &str = "/var/run/nucleus-broker/broker.sock";

pub async fn request(socket: &Path, req: &OutRequest<'_>) -> Result<Response> {
    let stream = UnixStream::connect(socket).await.with_context(|| format!("connecting to {}", socket.display()))?;
    exchange(stream, req).await
}

/// The OS user of the broker behind `socket`, after checking that nobody
/// else could have put a socket there: the socket's owner is neither root
/// nor the calling user, and the socket's directory and every directory
/// above it are owned by root or that owner and not writable by others.
pub fn broker_uid(socket: &Path) -> Result<u32> {
    use std::os::unix::fs::{FileTypeExt, MetadataExt};
    let meta = std::fs::symlink_metadata(socket).with_context(|| format!("reading {}", socket.display()))?;
    if !meta.file_type().is_socket() {
        bail!("{} is not a socket", socket.display());
    }
    let owner = meta.uid();
    // SAFETY: getuid has no failure mode.
    let me = unsafe { libc::getuid() };
    if owner == 0 || owner == me {
        bail!("{} belongs to uid {owner}; the broker runs as its own OS user", socket.display());
    }
    let dir = socket.parent().ok_or_else(|| anyhow::anyhow!("{} has no directory", socket.display()))?;
    let dir = std::fs::canonicalize(dir)?;
    super::allowlist::check_protected_dirs(&dir, &[0, owner])?;
    Ok(owner)
}

/// One request to the broker running as `broker_uid`: refused before
/// anything is sent unless the connected peer runs as that user.
pub async fn request_to_broker(socket: &Path, broker_uid: u32, req: &OutRequest<'_>) -> Result<Response> {
    let stream = UnixStream::connect(socket).await.with_context(|| format!("connecting to {}", socket.display()))?;
    let peer = stream.peer_cred()?.uid();
    if peer != broker_uid {
        bail!("the process behind {} runs as uid {peer}, not as the broker's user {broker_uid}", socket.display());
    }
    exchange(stream, req).await
}

async fn exchange(mut stream: UnixStream, req: &OutRequest<'_>) -> Result<Response> {
    let mut line = zeroize::Zeroizing::new(serde_json::to_vec(req)?);
    line.push(b'\n');
    stream.write_all(&line).await?;
    let mut reader = BufReader::new(stream);
    let mut resp = zeroize::Zeroizing::new(String::new());
    reader.read_line(&mut resp).await?;
    serde_json::from_str(&resp).context("the broker's response is not valid")
}

/// The value of `reference`, for a registered executable.
pub async fn value(socket: &Path, reference: &str) -> Result<super::secret::Secret> {
    let resp = request_to_broker(socket, broker_uid(socket)?, &OutRequest::Value { reference }).await?;
    match resp.value {
        Some(v) if resp.ok => Ok(super::secret::Secret::new(v)),
        _ => bail!(
            "the broker refused: {} ({})",
            resp.error.unwrap_or_default(),
            resp.message.unwrap_or_default()
        ),
    }
}
