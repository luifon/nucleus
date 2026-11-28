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
//! - [`clones`]: an item's clone on a node (ADR-049 §3.2, runs package
//!   P4): the control plane sends a git bundle of the base, the node makes
//!   the clone inside `[nodes] workdir_roots`, runs the repository's
//!   configured command in it, collects the agent's work with the same
//!   import walk as the control plane and returns it as a bundle, which
//!   the control plane verifies before any object enters its mirror
//!   (`crate::work::bundle`).
//! - [`signer`]: the signer broker. The control plane's signing key is held
//!   by `nucleus node signer`, running as its own OS user; it signs only the
//!   task worker's own requests (review M1). The workspace user's sessions
//!   cannot read the key. Residual: the broker trusts tasks.db, which that
//!   user can write (ADR-033: not isolation).

pub mod capabilities;
pub mod client;
pub mod clones;
pub mod identity;
pub mod placement;
pub mod server;
pub mod sign;
pub mod signer;
#[cfg(target_os = "macos")]
pub mod signer_caller;
pub mod signer_role;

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
    /// The task's recorded runner (ADR-049 C3, `crate::models::RUNNER_LINK`);
    /// `None`: Claude Code. The node starts exactly it or refuses with
    /// `task-choice-on-node:`; a node of an older build ignores the field, so
    /// the control plane sends a non-default choice only to a node that
    /// reports the runner in [`capabilities::Capabilities::runners`].
    #[serde(default)]
    pub runner: Option<String>,
    /// The task's recorded model; `None`: the program's default.
    #[serde(default)]
    pub model: Option<String>,
    /// The dispatcher-recorded provider; nodes use their own table and .env.
    #[serde(default)]
    pub provider: Option<String>,
}

/// The state of a windowless run on a node (`GET
/// /v1/sessions/{id}/result`, ADR-049 C3): `running`, `done` (the bounded
/// result in `text`) or `failed` (the named reason in `text`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunResult {
    pub state: String,
    #[serde(default)]
    pub text: Option<String>,
}

/// The original task's bounded display and delivery metadata, needed
/// when the new primary has not received any copy of its ledger row yet.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct AdoptionTask {
    pub kind: String,
    pub title: String,
    pub origin: String,
    pub origin_ref: Option<String>,
    pub requested_by: String,
    pub profile: String,
    pub created_at: String,
}

impl From<&crate::tasks::Task> for AdoptionTask {
    fn from(task: &crate::tasks::Task) -> Self {
        Self {
            kind: task.kind.clone(), title: task.title.clone(), origin: task.origin.clone(),
            origin_ref: task.origin_ref.clone(), requested_by: task.requested_by.clone(),
            profile: task.profile.clone(), created_at: task.created_at.clone(),
        }
    }
}

#[derive(serde::Serialize, serde::Deserialize)]
pub(crate) struct SessionStart {
    #[serde(flatten)]
    pub worker: SpawnWorker,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub adoption: Option<AdoptionTask>,
}

/// One session a primary can attach to after a takeover. The offset is
/// returned by the original submit; an absent offset means no brief was
/// confirmed and the new driver must not submit a second one.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct SessionOverview {
    pub session_id: String,
    pub task_id: String,
    pub tmux_target: String,
    pub alive: bool,
    pub submitted_offset: Option<u64>,
    #[serde(default)]
    pub task: Option<AdoptionTask>,
}

/// An authenticated primary has durably recorded delivery of this task.
#[derive(serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct SessionResultRecorded {
    pub task_id: String,
    pub status: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub result: Option<String>,
}

#[derive(Clone, serde::Serialize, serde::Deserialize)]
pub(crate) struct SessionDelivery {
    pub session_id: String,
    pub task_id: String,
    pub status: String,
    pub recorded_at: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub result: Option<String>,
}

#[derive(serde::Serialize, serde::Deserialize)]
pub(crate) struct SessionInventory {
    pub sessions: Vec<SessionOverview>,
    pub owned: Vec<OwnedTaskSummary>,
    pub after: Option<String>,
}

#[derive(serde::Serialize, serde::Deserialize)]
pub(crate) struct OwnedTaskSummary {
    pub id: String,
    pub terminal: bool,
}

#[derive(serde::Serialize, serde::Deserialize)]
pub(crate) struct ResultReceipt {
    pub sha256: String,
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

// ── clones (ADR-049 §3.2, package P4) ───────────────────────────────────

/// Reserve a clone on the node (`POST /v1/clones`). The node answers which
/// of `candidates` (commits of the control plane's mirror) its own mirror of
/// the repository already has, so the bundle of the base can leave them out.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CloneCreate {
    /// The task the clone is made for (32 hex characters). The node names
    /// the clone [`clone_id_for_task`] of it and refuses a second clone for
    /// the same task; the signer signs a clone route only for the clone of
    /// the task the request names (ADR-049 P8 fix round, M1).
    pub task_id: String,
    /// `owner/name`.
    pub repo: String,
    /// The commit the clone starts from.
    pub base_sha: String,
    /// Commits the node's mirror may have (prerequisites of the bundle).
    #[serde(default)]
    pub candidates: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CloneCreated {
    /// 32 lowercase hex characters, chosen by the node.
    pub clone_id: String,
    /// Where the clone will be (the working directory of its tasks).
    pub path: String,
    /// The node's mirror already holds `base_sha`: no bundle is needed.
    pub has_base: bool,
    /// The candidates the node's mirror holds.
    pub have: Vec<String>,
}

/// One part of a bundle (`POST /v1/clones/{id}/bundle` upward,
/// `GET /v1/clones/{id}/bundle?offset=N` downward). `data` is base64.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BundleChunk {
    pub offset: u64,
    pub data: String,
    /// Downward only: this part ends the bundle.
    #[serde(default)]
    pub last: bool,
}

/// Make the clone from the uploaded bundle (`POST /v1/clones/{id}/prepare`).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ClonePrepare {
    /// Length and SHA-256 of the uploaded bundle (0 and empty when the node
    /// already had the base).
    pub bundle_len: u64,
    #[serde(default)]
    pub bundle_sha256: String,
    /// A branch to create at the base in the clone.
    #[serde(default)]
    pub branch: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ClonePrepared {
    pub path: String,
    pub base_sha: String,
}

/// The import limits (`[work] import_max_*` of the control plane).
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
pub struct CloneLimits {
    pub max_files: usize,
    pub max_file_bytes: u64,
    pub max_total_bytes: u64,
    pub max_ignore_bytes: u64,
    pub max_entries: usize,
}

/// Collect the clone (`POST /v1/clones/{id}/collect`): the node imports the
/// clone's file tree into its own mirror as one commit on the base, with
/// this identity and message, and keeps a bundle of that one commit.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CloneCollect {
    pub author_name: String,
    pub author_email: String,
    pub message: String,
    pub limits: CloneLimits,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CloneCollected {
    /// The commit, or `None` when the clone's tree equals the base.
    pub commit: Option<String>,
    pub bundle_len: u64,
    #[serde(default)]
    pub bundle_sha256: String,
    /// The import refused the clone (a limit, a file type, a submodule
    /// change): retrying cannot fix it.
    #[serde(default)]
    pub refused: Option<String>,
}

/// Run a command of the clone's repository in the clone
/// (`POST /v1/clones/{id}/run`), with the rules of the control plane's
/// test run (`crate::work::git::run_command`). The request names only the
/// repository and the kind of command; the node reads the command from its
/// own settings (`[[work.repos]]`) and refuses when it has none. A request
/// that carries any other field (a command text) is refused.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CloneRun {
    /// `owner/name`: must be the clone's repository.
    pub repo: String,
    pub kind: CommandKind,
    pub timeout_secs: u64,
}

/// Which configured command of a repository a clone runs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum CommandKind {
    /// The build check before a join (ADR-049 §3.2).
    Build,
    /// The repository's tests.
    Tests,
}

/// The command of `kind` for `repo` in `repos` (a node's own
/// `[[work.repos]]`), with that repository's `env_pass` names. `build` is
/// `WorkRepo::build_check_command` (`build_command`, else `test_command`,
/// runs ruling Q4); `tests` is `test_command`. `None`: the node has no
/// such command.
pub fn configured_command(repos: &[crate::config::WorkRepo], repo: &str, kind: CommandKind) -> Option<(String, Vec<String>)> {
    let r = repos.iter().find(|r| r.repo == repo)?;
    let cmd = match kind {
        CommandKind::Build => r.build_check_command(),
        CommandKind::Tests => r.test_command.as_deref().map(str::trim).filter(|c| !c.is_empty()),
    };
    cmd.map(|c| (c.to_string(), r.env_pass.clone()))
}

/// The state of a clone's run (`POST` starts it, `GET
/// /v1/clones/{id}/run` reads it).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RunStatus {
    pub running: bool,
    #[serde(default)]
    pub result: Option<CloneRan>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CloneRan {
    /// `passed`, `failed` or `timeout`.
    pub status: String,
    /// The end of the output.
    pub output: String,
    /// A build run: the collected commit it ran on, in a fresh checkout
    /// (ADR-049 P8 fix round, H1). The control plane requires it to be the
    /// commit it collected.
    #[serde(default)]
    pub commit: Option<String>,
    /// The node's statement that its wrapper started the command sandbox
    /// and saw it apply (package "sandboxed commands"); the control plane
    /// records it as the node's statement.
    #[serde(default)]
    pub sandboxed: bool,
    /// The sandbox proof version of this node's build
    /// ([`crate::work::gates::SANDBOX_PROOF_VERSION`], review P11-03); a node
    /// whose build does not state it (an older build) gives `None`, and its
    /// `sandboxed` does not count.
    #[serde(default)]
    pub sandbox_rule: Option<i64>,
}

/// Is `id` a clone id (32 lowercase hex characters)?
pub fn is_clone_id(id: &str) -> bool {
    is_task_id(id)
}

/// The id of the clone made for task `task_id` (ADR-049 P8 fix round, M1):
/// the first 32 hex characters of SHA-256 over a fixed prefix and the task
/// id. The node uses it when it reserves the clone, and the signer signs a
/// clone route only when the route's clone id equals it for the task the
/// request names. `None` for a value that is not a task id.
pub fn clone_id_for_task(task_id: &str) -> Option<String> {
    use sha2::{Digest, Sha256};
    if !is_task_id(task_id) {
        return None;
    }
    let digest = Sha256::digest(format!("nucleus-node-clone-v1\n{task_id}").as_bytes());
    Some(digest.iter().take(16).map(|b| format!("{b:02x}")).collect())
}

/// SHA-256 (hex) of a configured command's text: how a node reports which
/// build command it would run, so the control plane can require the same
/// command (ADR-049 P8 fix round, M4 and L5).
pub fn command_digest(command: &str) -> String {
    use sha2::{Digest, Sha256};
    Sha256::digest(command.trim().as_bytes()).iter().map(|b| format!("{b:02x}")).collect()
}
