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
    let line = request_line(req)?;
    stream.write_all(&line).await?;
    let mut reader = BufReader::new(stream);
    let mut resp = zeroize::Zeroizing::new(String::new());
    reader.read_line(&mut resp).await?;
    serde_json::from_str(&resp).context("the broker's response is not valid")
}

/// A buffer of fixed capacity that refuses to grow: a growing `Vec` leaves
/// the freed copies of what it held (the master password) on the heap
/// (review M5).
struct Fixed(zeroize::Zeroizing<Vec<u8>>);

impl std::io::Write for Fixed {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        if self.0.len() + buf.len() > self.0.capacity() {
            return Err(std::io::Error::other("the request is too large"));
        }
        self.0.extend_from_slice(buf);
        Ok(buf.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// The request as one line, in one zeroed allocation that never moved.
pub fn request_line(req: &OutRequest<'_>) -> Result<zeroize::Zeroizing<Vec<u8>>> {
    let mut out = Fixed(zeroize::Zeroizing::new(Vec::with_capacity(super::protocol::MAX_REQUEST_BYTES + 1)));
    serde_json::to_writer(&mut out, req).context("the request is too large")?;
    std::io::Write::write_all(&mut out, b"\n").context("the request is too large")?;
    Ok(out.0)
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

#[cfg(test)]
mod tests {
    use super::*;

    /// Review M5: the line is written into its first allocation (the
    /// capacity never changed, so nothing was copied and freed), and an
    /// oversized request is refused rather than grown.
    #[test]
    fn the_request_line_never_reallocates() {
        let master = "m".repeat(4000);
        let line = request_line(&OutRequest::Unlock { master: &master }).unwrap();
        assert_eq!(line.capacity(), super::super::protocol::MAX_REQUEST_BYTES + 1);
        assert!(line.ends_with(b"\n") && line.len() > 4000);
        let huge = "m".repeat(super::super::protocol::MAX_REQUEST_BYTES);
        assert!(request_line(&OutRequest::Unlock { master: &huge }).is_err());
    }
}
