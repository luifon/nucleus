//! Approvals for task workers on another machine (ADR-040 on ADR-047).
//!
//! A node daemon (`nucleus node serve`) runs worker sessions for the control
//! plane, as its own user, with `NUCLEUS_NODE_WORKER=<node>` in their start
//! environment. The approval hook and git's pre-push check run on the node,
//! but the node's own `memory/approvals.db` is never used for such a session:
//!
//! 1. **On the node**, the hook (or the pre-push check, or a delete guard
//!    request) of a session whose process tree carries the node marker
//!    sends the **call itself** as a [`NodeAsk`] to the daemon's local
//!    socket (`memory/node/approvals.sock`, mode 0600), then waits for the
//!    answer. Any failure refuses the action. It never sends a resolved
//!    identity: whatever writes on the socket could send any identity
//!    (review H1, M3).
//! 2. **The daemon** checks the asking process from its peer credentials and
//!    process tree: the session must be one it runs for a control plane, for
//!    that task. It **builds the identity itself** ([`resolve_on_node`]):
//!    a tool call through the hook's own resolver (a call whose resolution
//!    differs from the hook's, a file changed in between, is refused), a
//!    delete through `super::delete_identity`, with the session, agent and
//!    a note naming the node set by the daemon. It holds the ask **in
//!    memory only** while the hook waits; nothing is written, and a restart
//!    of the daemon drops every ask (the hook's connection breaks and the
//!    action is refused). The transcript read reports how many asks wait
//!    (`pending_asks`).
//! 3. **The task's own worker on the control plane** lists them through the
//!    signed channel (`GET /v1/sessions/{id}/approvals`, which the signer
//!    broker signs only for that task's running worker), checks that each
//!    belongs to the task's session ([`decide`]), and records and decides it
//!    in the **control plane's** store exactly as a local worker's hook does
//!    (`hook::submit_local`): a background request, its WhatsApp notice, the
//!    ADR-046 line, the dashboard. The answer goes back through
//!    `POST /v1/sessions/{id}/approvals/{ask}`, bound to the session (and so
//!    the task) by the route and to the action by its action hash, which the
//!    daemon recomputes before it hands the answer to the waiting hook.
//! 4. A one-time grant is used in the control plane's store when the
//!    session runs the same action again: the store marks it `used` and the
//!    worker answers `granted` for that one ask. The node never holds a
//!    grant it could use again. The decision message (approved, denied,
//!    expired) is typed into the session by the same worker through the
//!    daemon's `submit` route (`Delivery::Task`), never by the tick.
//!
//! **Residual (same user, not isolation, as ADR-033).** The worker runs as
//! the daemon's user and could replace the socket file with its own
//! listener. The hook refuses a socket served by a process inside a Nucleus
//! or Claude session ([`check_daemon_origin`]); a listener started detached
//! with the session variables removed is not caught. The ADR-041 sandbox
//! (`denyWrite` on `memory/node/`) closes it. Any process of a worker
//! session can write on the socket; the daemon resolves what it sends like
//! a call the session runs, so it gets nothing running the call would not.

use super::hook::CallerContext;
use super::identity::{action_hash, manifest_hash, ActionIdentity};
use super::store::{self, Outcome};
use super::{Delivery, Route};
use crate::config::ApprovalsConfig;
use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::time::Duration;

/// The daemon's approvals socket, relative to the node's workspace root.
pub const SOCKET: &str = "memory/node/approvals.sock";

/// How long the hook and the pre-push check wait for the control plane
/// (below the hook's own 60 s limit).
pub const HOOK_WAIT: Duration = Duration::from_secs(30);
/// How long a delete guard request waits (the guard gives its program 10 s).
pub const DELETE_WAIT: Duration = Duration::from_secs(8);
/// Longest wait a daemon holds an ask.
pub const MAX_WAIT: Duration = Duration::from_secs(45);
/// Largest ask line on the socket.
pub const MAX_ASK_BYTES: usize = 1024 * 1024;

pub fn socket_path(workspace_root: &Path) -> PathBuf {
    workspace_root.join(SOCKET)
}

/// What a node worker's hook writes on the daemon's socket: the call, never
/// an identity. The daemon resolves it ([`resolve_on_node`]).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum NodeAsk {
    /// A tool call the PreToolUse hook found in scope.
    Tool {
        tool: String,
        input: serde_json::Value,
        cwd: String,
        /// [`resolution_hash`] of the hook's own resolution: the daemon
        /// refuses the call when its resolution differs (the hook runs the
        /// approved command on its copies of the files it resolved).
        resolution: String,
    },
    /// A delete the ADR-041 guard escalated (its request, as the local
    /// `nucleus approvals request --kind delete` reads it).
    Delete { request: super::DeleteRequest },
    /// git's pre-push check: the remote, its URL, the repository and the
    /// ref update lines git reported.
    PrePush { remote: String, url: String, repo: String, updates: Vec<String> },
}

/// What the control plane lists and decides: the identity the daemon built.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum RemoteAsk {
    /// An action the daemon resolved (or a delete the guard escalated).
    Action {
        identity: ActionIdentity,
        #[serde(default)]
        manifest: Option<Vec<String>>,
        #[serde(default)]
        carried: Option<i64>,
    },
    /// git's pre-push check: the remote, its URL, the repository and the
    /// ref update lines git reported.
    PrePush { remote: String, url: String, repo: String, updates: Vec<String> },
}

/// One line the hook writes on the daemon's socket.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HookAsk {
    pub ask: NodeAsk,
    /// How long the hook waits; the daemon holds the ask at most this long.
    pub wait_secs: u64,
}

/// An ask waiting on a node, as the control plane lists it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ListedAsk {
    /// 32 hex characters, random per ask.
    pub id: String,
    pub ask: RemoteAsk,
}

/// The control plane's answer to one ask.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RemoteAnswer {
    /// `granted`, `pending` or `refused`.
    pub outcome: String,
    #[serde(default)]
    pub request: Option<i64>,
    /// The text the session reads (the refusal, with "waiting for approval
    /// #N" for a pending request). Code-written on the control plane.
    #[serde(default)]
    pub message: String,
    /// For an action: the action hash the control plane's store recorded.
    /// The daemon refuses an answer whose hash is not its ask's.
    #[serde(default)]
    pub action_hash: Option<String>,
    #[serde(default)]
    pub manifest_hash: Option<String>,
}

impl RemoteAnswer {
    pub fn refused(message: impl Into<String>) -> RemoteAnswer {
        RemoteAnswer { outcome: "refused".into(), request: None, message: message.into(), action_hash: None, manifest_hash: None }
    }

    /// The store outcome the node-side caller sees.
    pub fn outcome(&self) -> Outcome {
        match (self.outcome.as_str(), self.request) {
            ("granted", r) => Outcome::Granted { request: r, rule: None },
            ("pending", Some(n)) => Outcome::Pending { request: n, created: false },
            (_, r) => Outcome::Refused { request: r, reason: self.message.clone() },
        }
    }
}

/// Is `id` an ask id (32 lowercase hex characters)?
pub fn is_ask_id(id: &str) -> bool {
    crate::node::is_task_id(id)
}

/// The note the daemon adds to every action it forwards: the operator sees
/// where the action runs, and it is part of the action hash.
pub fn node_note(node: &str) -> String {
    format!("runs on node {node} (ADR-047)")
}

/// The hash of what a resolution decided for a call (everything of the
/// identity but who asks): the hook's and the daemon's must agree.
pub fn resolution_hash(identity: &ActionIdentity) -> String {
    let mut id = identity.clone();
    id.session_id = String::new();
    id.agent = String::new();
    id.automation = None;
    action_hash(&id)
}

/// The prefix of the [`node_note`]; a note of any other origin may not
/// carry it (review L6).
const NODE_NOTE_PREFIX: &str = "runs on node ";

/// Build the identity of a worker session's ask on the node (review H1):
/// the session is the one the daemon identified from the process tree, the
/// agent is the task worker's, there is no automation, and the identity
/// comes from the call through the hook's own resolver (`cfg` is the node's
/// approval scope). Err: the refusal text. Blocking (the resolver runs git
/// and reads files).
pub fn resolve_on_node(
    cfg: &ApprovalsConfig,
    node: &str,
    session_id: &str,
    transcript: Option<&Path>,
    ask: NodeAsk,
) -> std::result::Result<RemoteAsk, String> {
    let mut cfg = cfg.clone();
    cfg.hook_scope = Default::default();
    let agent = crate::tasks::TASKS_AGENT_LABEL;
    let refuse = |why: &str| format!("Refused (ADR-040): {why}; the action was not run.");
    let ask = match ask {
        NodeAsk::Tool { tool, input, cwd, resolution } => {
            let env = super::resolve::Env {
                cfg: &cfg,
                cwd: Path::new(&cwd),
                transcript,
                operator_emails: cfg.operator_emails.iter().map(|e| e.to_ascii_lowercase()).collect(),
            };
            let r = match super::resolve::resolve(&tool, &input, &env) {
                super::resolve::Resolution::Action(r) => r,
                super::resolve::Resolution::NotInScope => {
                    return Err(refuse("the node daemon finds no action that needs the operator in this call"))
                }
                super::resolve::Resolution::Unresolvable { reason, .. } => {
                    return Err(refuse(&format!("the node daemon cannot resolve this call: {reason}")))
                }
            };
            let mut identity = ActionIdentity {
                kind: r.kind,
                tool,
                input,
                destinations: r.destinations,
                payload: r.payload,
                cwd,
                session_id: session_id.to_string(),
                agent: agent.to_string(),
                site: r.site,
                fields_hash: r.fields_hash,
                notes: r.notes,
                automation: None,
            };
            if resolution_hash(&identity) != resolution {
                return Err(refuse("the action changed while it was checked (the node daemon resolved it differently); run it again"));
            }
            identity.notes.push(node_note(node));
            RemoteAsk::Action { identity, manifest: None, carried: None }
        }
        NodeAsk::Delete { mut request } => {
            request.session_id = Some(session_id.to_string());
            let (mut identity, manifest) = super::delete_identity(&request, agent, None);
            identity.notes.retain(|n| !n.starts_with(NODE_NOTE_PREFIX));
            identity.notes.push(node_note(node));
            RemoteAsk::Action { identity, manifest: Some(manifest), carried: request.request }
        }
        NodeAsk::PrePush { remote, url, repo, updates } => RemoteAsk::PrePush { remote, url, repo, updates },
    };
    Ok(ask)
}

/// The hashes an answer must carry for `ask` (an action's action hash and
/// manifest hash; nothing for a pre-push check, bound by its ask id).
pub fn ask_hashes(ask: &RemoteAsk) -> (Option<String>, Option<String>) {
    match ask {
        RemoteAsk::Action { identity, manifest, .. } => (Some(action_hash(identity)), manifest.as_deref().map(manifest_hash)),
        RemoteAsk::PrePush { .. } => (None, None),
    }
}

// ── node side: the hook asks the daemon ─────────────────────────────────

/// The socket must be served by the daemon, not by a process a session
/// started: a server inside a Nucleus or Claude Code session is refused.
pub fn check_daemon_origin(o: &crate::proc_tree::Origin) -> Result<()> {
    use crate::proc_tree::Origin;
    match o {
        Origin::Terminal | Origin::Detached => Ok(()),
        Origin::Nucleus(_) | Origin::OperatorSession { .. } => {
            bail!("the approvals socket is served by a process inside a session, not by the node daemon")
        }
        Origin::Unknown(why) => bail!("the approvals socket's server could not be identified: {why}"),
    }
}

/// How the hook checks the socket's server: its uid must be `uid`, and the
/// process tree `origin_of` reads for its pid must pass
/// [`check_daemon_origin`].
#[derive(Clone)]
pub struct ServerCheck {
    pub uid: u32,
    pub origin_of: std::sync::Arc<dyn Fn(i32) -> crate::proc_tree::Origin + Send + Sync>,
}

impl ServerCheck {
    /// The real check: this process's uid, the live process tree.
    pub fn live() -> ServerCheck {
        ServerCheck { uid: crate::node::signer::current_uid(), origin_of: std::sync::Arc::new(crate::proc_tree::origin_of) }
    }

    /// Check the server of `s` from its peer credentials.
    pub async fn check(&self, s: &tokio::net::UnixStream) -> Result<()> {
        let cred = s.peer_cred().context("reading the approvals socket's credentials")?;
        if cred.uid() != self.uid {
            bail!("the approvals socket is served by another user (uid {})", cred.uid());
        }
        let Some(pid) = cred.pid().filter(|p| *p > 0) else { bail!("the approvals socket's server is unknown") };
        let f = self.origin_of.clone();
        let origin = tokio::task::spawn_blocking(move || f(pid)).await?;
        check_daemon_origin(&origin)
    }
}

/// Send `ask` to the node daemon of `workspace_root` and wait for the
/// control plane's answer.
pub async fn ask_daemon(workspace_root: &Path, ask: &NodeAsk, wait: Duration) -> Result<RemoteAnswer> {
    let check = if cfg!(test) {
        // Unit tests serve the socket from the test process itself, which
        // may run inside a session: the uid is checked, the tree is not.
        ServerCheck { origin_of: std::sync::Arc::new(|_| crate::proc_tree::Origin::Detached), ..ServerCheck::live() }
    } else {
        ServerCheck::live()
    };
    ask_at(&socket_path(workspace_root), ask, wait, &check).await
}

/// [`ask_daemon`] on a given socket, with the server checked by `check`.
pub async fn ask_at(path: &Path, ask: &NodeAsk, wait: Duration, check: &ServerCheck) -> Result<RemoteAnswer> {
    use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt};
    let s = tokio::net::UnixStream::connect(path)
        .await
        .with_context(|| format!("connecting to the node daemon's approvals socket {}", path.display()))?;
    check.check(&s).await?;
    let (r, mut w) = s.into_split();
    let mut line = serde_json::to_vec(&HookAsk { ask: ask.clone(), wait_secs: wait.as_secs().max(1) })?;
    if line.len() > MAX_ASK_BYTES {
        bail!("the action is too large to send to the control plane ({} bytes)", line.len());
    }
    line.push(b'\n');
    w.write_all(&line).await?;
    let mut out = String::new();
    let mut reader = tokio::io::BufReader::new(r.take(256 * 1024));
    let read = reader.read_line(&mut out);
    tokio::time::timeout(wait + Duration::from_secs(2), read)
        .await
        .context("the control plane did not answer in time")??;
    if out.trim().is_empty() {
        bail!("the node daemon closed the connection without an answer");
    }
    serde_json::from_str(out.trim()).context("the node daemon's answer is not an approval answer")
}

/// The refusal a node worker gets when its ask cannot reach the control
/// plane.
pub fn unreachable_text(e: &anyhow::Error) -> String {
    format!(
        "This action needs the operator's approval (ADR-040). This session runs on a node, and its request could not \
         reach the control plane through the node daemon ({e:#}). The action was not run and no request was recorded \
         on this machine."
    )
}

// ── control plane side ──────────────────────────────────────────────────

/// The task an ask must belong to: what the control plane knows, not what
/// the node says.
#[derive(Debug, Clone)]
pub struct TaskSide<'a> {
    pub task_id: &'a str,
    /// The task's recorded session on the node.
    pub session_id: &'a str,
    /// The node the task is placed on.
    pub node: &'a str,
    /// The agent label the task's worker runs as.
    pub agent: &'a str,
}

/// The caller context of a remote task's requests on the control plane: a
/// background request whose decision message the task's worker types.
pub fn task_context(side: &TaskSide) -> CallerContext {
    CallerContext {
        route: Route::Background,
        agent: side.agent.to_string(),
        delivery: Delivery::Task(side.task_id.to_string()),
        operator: false,
        automation: None,
        tree_session: None,
        terminal: false,
    }
}

/// Why an action ask does not belong to the task, if it does not.
pub fn foreign(side: &TaskSide, identity: &ActionIdentity) -> Option<String> {
    if identity.session_id != side.session_id {
        return Some("it names another session than the task's".into());
    }
    if identity.agent != side.agent {
        return Some(format!("it names agent {:?}, not the task's worker", identity.agent));
    }
    if identity.automation.is_some() {
        return Some("it names an automation; a task worker has none".into());
    }
    if identity.notes.last().map(String::as_str) != Some(node_note(side.node).as_str()) {
        return Some(format!("it was not forwarded by node {}", side.node));
    }
    if identity.notes[..identity.notes.len() - 1].iter().any(|n| n.starts_with(NODE_NOTE_PREFIX)) {
        return Some("it carries a second node note".into());
    }
    // What the node's resolver can produce (review M3): a push's targets are
    // its destinations, a delete is the guard's Bash command.
    match identity.kind {
        super::ActionKind::GitPush if !super::prepush::targets_consistent(identity) => {
            return Some("its push targets are not the destinations the operator is shown".into())
        }
        super::ActionKind::Delete if identity.tool != "Bash" => return Some("a delete that is not a Bash command".into()),
        _ => {}
    }
    if identity.tool.is_empty() || identity.tool == "git pre-push" {
        return Some("it names no tool the hook resolves".into());
    }
    None
}

/// Record and decide one ask of a remote task in the control plane's store
/// (the hook's own path), and build the answer. Never fails: an error is a
/// refusal, so the node's action is not run.
pub async fn decide(
    workspace_root: &Path,
    cfg: &ApprovalsConfig,
    public_url: Option<&str>,
    side: &TaskSide<'_>,
    ask: &RemoteAsk,
) -> RemoteAnswer {
    match decide_inner(workspace_root, cfg, public_url, side, ask).await {
        Ok(a) => a,
        Err(e) => RemoteAnswer::refused(format!(
            "This action needs the operator's approval (ADR-040), and the control plane could not record the request \
             ({e:#}). The action was not run."
        )),
    }
}

async fn decide_inner(
    workspace_root: &Path,
    cfg: &ApprovalsConfig,
    public_url: Option<&str>,
    side: &TaskSide<'_>,
    ask: &RemoteAsk,
) -> Result<RemoteAnswer> {
    if !cfg.enabled {
        // The node asks because its own approvals are on; the control plane
        // cannot record the request, so the action does not run.
        return Ok(RemoteAnswer::refused(
            "This action needs the operator's approval on the node, and approvals are off on the control plane \
             ([approvals] enabled = false), so no request can be recorded. The action was not run.",
        ));
    }
    let ctx = task_context(side);
    match ask {
        RemoteAsk::Action { identity, manifest, carried } => {
            if let Some(why) = foreign(side, identity) {
                tracing::warn!(task = side.task_id, node = side.node, why = %why, "approvals: refused a node's request");
                return Ok(RemoteAnswer::refused(format!(
                    "Refused (ADR-040): the node's approval request does not belong to this task ({why}). The action \
                     was not run."
                )));
            }
            let (ah, mh) = ask_hashes(ask);
            let outcome =
                super::hook::submit_local(workspace_root, cfg, public_url, identity, manifest.as_deref(), *carried, &ctx).await?;
            Ok(match outcome {
                Outcome::Granted { request, .. } => {
                    RemoteAnswer { outcome: "granted".into(), request, message: String::new(), action_hash: ah, manifest_hash: mh }
                }
                Outcome::Pending { request, .. } => RemoteAnswer {
                    outcome: "pending".into(),
                    request: Some(request),
                    message: super::hook::pending_text(cfg, identity, request, Route::Background),
                    action_hash: ah,
                    manifest_hash: mh,
                },
                Outcome::Refused { request, reason } => {
                    RemoteAnswer { outcome: "refused".into(), request, message: reason, action_hash: ah, manifest_hash: mh }
                }
            })
        }
        RemoteAsk::PrePush { remote, url, repo, updates } => {
            let updates = super::prepush::parse_updates(&updates.join("\n"));
            // Bound to the task's session (review M1): the request records
            // it, so the worker waits on it (M2), and only this session's
            // own hook grant covers the push (L5).
            let at = super::prepush::Pushing { session: Some(side.session_id), node: Some(side.node) };
            let verdict =
                super::prepush::check_local(workspace_root, cfg, &ctx, Path::new(repo), remote, url, &updates, at).await?;
            Ok(match verdict {
                super::prepush::Verdict::Pass => {
                    RemoteAnswer { outcome: "granted".into(), request: None, message: String::new(), action_hash: None, manifest_hash: None }
                }
                super::prepush::Verdict::Refuse(msg) => {
                    let request = super::route::waiting_request_of(&msg);
                    RemoteAnswer {
                        outcome: if request.is_some() { "pending" } else { "refused" }.into(),
                        request,
                        message: msg,
                        action_hash: None,
                        manifest_hash: None,
                    }
                }
            })
        }
    }
}

/// Decision messages due for the sessions of task `task_id` (`Delivery::Task`),
/// for its worker to type through the node: `(request, text)`.
pub async fn due_messages(workspace_root: &Path, cfg: &ApprovalsConfig, task_id: &str) -> Result<Vec<(i64, String)>> {
    if !workspace_root.join(super::APPROVALS_DB_PATH).exists() {
        return Ok(Vec::new());
    }
    let pool = store::open(workspace_root).await?;
    let ep = super::epoch::current(workspace_root)?;
    // Expired and revoked requests get their message too.
    store::close_due(&pool, &ep.token).await?;
    let rows = store::due_notifications(&pool).await?;
    pool.close().await;
    Ok(rows
        .into_iter()
        .filter(|r| r.delivery() == Delivery::Task(task_id.to_string()))
        .filter_map(|r| super::route::decision_message(cfg, &r).map(|t| (r.id, t)))
        .collect())
}

/// One typing attempt of request `n`'s decision message ended.
pub async fn mark_typed(workspace_root: &Path, n: i64, error: Option<&str>) -> Result<()> {
    let pool = store::open(workspace_root).await?;
    let r = store::mark_notified(&pool, n, error).await;
    pool.close().await;
    r
}

#[cfg(test)]
pub(crate) mod tests;
