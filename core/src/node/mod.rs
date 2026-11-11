//! Nucleus nodes (ADR-047 stage 2): one daemon per machine, reachable over
//! the tailnet, that runs worker sessions for the control plane.
//!
//! - [`server`]: `nucleus node serve`. Starts worker sessions with the same
//!   Session code and posture as a local task worker
//!   (`crate::tasks::worker_profile`, CLAUDE.md Rule 4), types into them,
//!   returns their transcripts, reports capabilities and health.
//! - [`client`]: the control plane's side; the task worker drives a remote
//!   session through it.
//! - [`identity`] + [`sign`]: every call is checked twice. The connection's
//!   tailnet peer (tailscaled `whois`) must be the caller's configured
//!   machine, and the request must carry a valid Ed25519 signature by that
//!   caller's key, fresh and never seen before. The client checks the node's
//!   tailnet identity the same way before it sends anything.
//! - [`capabilities`] + [`placement`]: what each node offers, and which node
//!   a task goes to.
//!
//! Everything is behind `[nodes] enabled` (default false): with it off no
//! task gets a host and the daemon refuses to start.
//!
//! - [`signer`]: the signer broker. The control plane's signing key is held
//!   by `nucleus node signer`, running as its own OS user; it signs only the
//!   task worker's own requests (review M1). The workspace user's sessions
//!   cannot read the key. Residual: the broker trusts tasks.db, which that
//!   user can write (ADR-033: not isolation).

pub mod capabilities;
pub mod client;
pub mod identity;
pub mod placement;
pub mod server;
pub mod sign;
pub mod signer;

use serde::{Deserialize, Serialize};

/// Start a worker session for a task (`POST /v1/sessions`). The node builds
/// the session's posture itself from `profile`; the caller cannot pass a
/// system prompt, tools or environment.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SpawnWorker {
    /// The task's full id (32 hex characters).
    pub task_id: String,
    /// `agentic`, `read-only` or `code` (`crate::tasks::WorkerProfile`).
    pub profile: String,
    /// Absolute directory on the node, inside `[nodes] workdir_roots`.
    /// `None`: the node's workspace root.
    #[serde(default)]
    pub workdir: Option<String>,
    /// Digest of the worker posture the caller would give this profile
    /// locally (`crate::tasks::worker_posture`). The node refuses a start
    /// when its own differs (review L5).
    #[serde(default)]
    pub posture: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Spawned {
    pub session_id: String,
    pub tmux_target: String,
    /// The transcript's path on the node (for the record only).
    pub transcript_path: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TypeText {
    pub text: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Submitted {
    /// Byte offset of the transcript before the prompt; read from here.
    pub offset: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AskRequest {
    pub text: String,
    pub max_wait_secs: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Asked {
    pub reply: String,
}

/// Transcript bytes from an offset (`GET /v1/sessions/{id}/transcript`).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct TranscriptChunk {
    /// Complete JSONL lines appended past the offset (possibly none).
    pub chunk: String,
    /// The offset to ask for next.
    pub end: u64,
    /// The transcript was truncated or replaced since the session started.
    pub replaced: bool,
    /// The session's tmux window still exists.
    pub alive: bool,
    /// Approval asks of the session waiting for the control plane
    /// (`GET /v1/sessions/{id}/approvals`, ADR-040 on ADR-047).
    #[serde(default)]
    pub pending_asks: u32,
}

/// Error body of every refused or failed call.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ErrorBody {
    pub error: String,
}

/// Is `id` a full task id (32 lowercase hex characters)?
pub fn is_task_id(id: &str) -> bool {
    id.len() == 32 && id.chars().all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase())
}

/// Is `id` a Claude session id (a UUID)?
pub fn is_session_id(id: &str) -> bool {
    uuid::Uuid::parse_str(id).is_ok() && id.len() == 36
}
