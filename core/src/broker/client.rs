//! The client side of the broker socket.
//!
//! Registered code paths call [`value`] in their own process (the broker
//! checks that process's executable), so no command-line tool prints a
//! value. `nucleus broker login` calls [`request`] with the `login` verb
//! and merges the returned storage state into the ADR-022 file.

use super::protocol::{OutRequest, Response};
use anyhow::{Context, Result, bail};
use std::path::Path;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::UnixStream;

/// Default socket path. The OS user setup creates the directory.
pub const DEFAULT_SOCKET: &str = "/var/run/nucleus-broker/broker.sock";

pub async fn request(socket: &Path, req: &OutRequest<'_>) -> Result<Response> {
    let mut stream = UnixStream::connect(socket).await.with_context(|| format!("connecting to {}", socket.display()))?;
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
    let resp = request(socket, &OutRequest::Value { reference }).await?;
    match resp.value {
        Some(v) if resp.ok => Ok(super::secret::Secret::new(v)),
        _ => bail!(
            "the broker refused: {} ({})",
            resp.error.unwrap_or_default(),
            resp.message.unwrap_or_default()
        ),
    }
}
