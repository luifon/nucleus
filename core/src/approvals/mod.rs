//! "Ask me first" approvals (ADR-040).
//!
//! ADR-003 has two levels for a tool call: allowed and denied. This module is
//! the third: an action in ADR-040's scope (sending email, bulk mail moves and
//! deletes, calendar invites to others, form submissions on configured sites,
//! `git push` outside the work pipeline, the deletes ADR-041 escalates, and
//! a reminder command a session sets, ADR-041 M7) is held until the
//! operator answers.
//!
//! **Flow.** The `PreToolUse` hook ([`hook`]) recognises an action and
//! resolves it ([`resolve`]) into an [`identity::ActionIdentity`]: the tool
//! and its full input, every destination, a hash of every file the action
//! reads, the working folder, the session and the agent. The store
//! ([`store`]) hashes that identity itself (the **action hash**) and, for a
//! delete, the dry-run manifest (the **manifest hash**). The first attempt is
//! refused and records a request; the refusal tells the session to end its
//! turn with "waiting for approval #N". The operator answers in the session's
//! chat (an interactive session), on WhatsApp through the ADR-036
//! interpreter, on the dashboard (behind the ADR-040 §6 confirmation), or
//! with `nucleus approvals allow|deny` in a terminal. An approval is a
//! one-time grant: the hook lets the same action pass once within
//! `grant_minutes`, only when the action, resolved again, hashes to the
//! approved hash (and, for a delete, the dry run gives the approved
//! manifest hash). Nucleus then types a code-written message into the
//! waiting session ([`route`]).
//!
//! **Write ownership (ADR-020).** `memory/approvals.db` is written only
//! through [`store`], inside the `nucleus` binary (the hook, the CLI, the
//! work tick, the dashboard). Every state change is one `BEGIN IMMEDIATE`
//! transaction whose `WHERE` clause re-checks the state it moves from.
//!
//! **Authorization epoch (ADR-043 §4).** Every request and grant records the
//! epoch it was made in ([`epoch`]). A grant from another epoch is never
//! used, and a pending request from another epoch is closed. A restore of
//! database snapshots bumps the epoch (`nucleus approvals epoch bump`), so a
//! grant consumed after the snapshot cannot come back with the restored rows.
//!
//! **Delete guard integration (ADR-041).** The delete guard is a separate
//! hook binary. It calls `nucleus approvals request --kind delete` with the
//! command, the working folder, the session and the dry-run manifest, and
//! reads back `granted`, `pending` or `refused` ([`request_delete`]); see
//! `docs/ADR-040-implementation-notes.md`.

pub mod command_files;
pub mod device;
pub mod epoch;
pub mod expand;
pub mod hook;
pub mod identity;
pub mod outward;
pub mod resolve;
pub mod prepush;
pub mod remote;
pub mod route;
pub mod seal;
pub mod shell;
pub mod store;
pub mod passkey;
pub mod totp;

pub use identity::{ActionIdentity, ActionKind, PayloadPart, ReminderCommand};
pub use store::{Outcome, Request};

use crate::config::ApprovalsConfig;
use anyhow::Result;
use std::path::Path;

/// Relative to the workspace root.
pub const APPROVALS_DB_PATH: &str = "memory/approvals.db";

/// An automation identity a saved rule can bind to: `reminder:<id>` or
/// `task:<id>` (review M5).
pub fn is_automation_id(s: &str) -> bool {
    match s.split_once(':') {
        Some(("reminder" | "task", id)) => !id.is_empty() && id.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_'),
        _ => false,
    }
}

/// `n` random bytes as hex, from the system's random source.
pub fn random_hex(n: usize) -> Result<String> {
    use anyhow::Context;
    use std::io::Read;
    let mut buf = vec![0u8; n];
    std::fs::File::open("/dev/urandom").context("opening /dev/urandom")?.read_exact(&mut buf)?;
    Ok(buf.iter().map(|b| format!("{b:02x}")).collect())
}

/// The text a session ends its turn with while it waits (ADR-040 §2.2).
pub fn waiting_line(n: i64) -> String {
    format!("waiting for approval #{n}")
}

/// Who made a request and where its answer goes (ADR-040 §4).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Route {
    /// An interactive session the operator works in: its chat first,
    /// WhatsApp after `chat_whatsapp_after_minutes`.
    Chat,
    /// Bots, reminder fires, tasks, pipeline steps: the operator's WhatsApp
    /// DM and the dashboard at once.
    Background,
}

impl Route {
    pub fn as_str(self) -> &'static str {
        match self {
            Route::Chat => "chat",
            Route::Background => "background",
        }
    }
}

/// Where the code-written decision message is typed (ADR-021, ADR-033).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Delivery {
    /// A tmux pane (`TMUX_PANE` of the session's `claude`) and the socket of
    /// its tmux server (from `TMUX`), when known. A message is typed only
    /// when that socket is the default server's (review L2).
    Pane(String, Option<String>),
    /// The operator's WhatsApp DM chat session: through the bot's inbox
    /// (the turn engine owns that window, ADR-033).
    WhatsappDm,
    /// A worker session a node daemon runs for task `<id>` (ADR-047): the
    /// task's own worker on the control plane types the message through the
    /// daemon's signed channel ([`remote`]). On the node, the hook of such a
    /// session sends its requests to the daemon instead of a store.
    Task(String),
    /// Nowhere Nucleus can type into (an interactive session outside tmux).
    None,
}

impl Delivery {
    pub fn to_column(&self) -> Option<String> {
        match self {
            Delivery::Pane(p, None) => Some(format!("pane:{p}")),
            Delivery::Pane(p, Some(sock)) => Some(format!("pane:{p}|{sock}")),
            Delivery::WhatsappDm => Some("whatsapp-dm".into()),
            Delivery::Task(id) => Some(format!("task:{id}")),
            Delivery::None => None,
        }
    }

    pub fn from_column(s: Option<&str>) -> Delivery {
        match s {
            Some("whatsapp-dm") => Delivery::WhatsappDm,
            Some(t) if t.strip_prefix("task:").is_some_and(crate::node::is_task_id) => Delivery::Task(t[5..].to_string()),
            Some(p) => match p.strip_prefix("pane:") {
                Some(p) if !p.is_empty() => match p.split_once('|') {
                    Some((pane, sock)) => Delivery::Pane(pane.to_string(), Some(sock.to_string()).filter(|s| !s.is_empty())),
                    None => Delivery::Pane(p.to_string(), None),
                },
                _ => Delivery::None,
            },
            None => Delivery::None,
        }
    }
}

/// What the delete guard (or any other in-process caller) sends for a delete
/// escalation (ADR-041 §1.5).
#[derive(Debug, Clone, PartialEq, Eq, serde::Deserialize, serde::Serialize)]
pub struct DeleteRequest {
    /// The Bash command, without the guard's token comment.
    pub command: String,
    pub cwd: String,
    pub session_id: Option<String>,
    /// The dry-run list, one line per item.
    pub manifest: Vec<String>,
    /// The request number an attempt after an approval carries, if any.
    #[serde(default)]
    pub request: Option<i64>,
    /// Why the delete needs the operator (the guard's cases), one line each;
    /// shown on the dashboard.
    #[serde(default)]
    pub reasons: Vec<String>,
}

/// The stable integration point of ADR-041: decide a delete that needs the
/// operator. The store computes the action hash and the manifest hash from
/// the fields itself, so what the operator sees is exactly what is hashed.
pub async fn request_delete(
    workspace_root: &Path,
    cfg: &ApprovalsConfig,
    req: &DeleteRequest,
    ctx: &hook::CallerContext,
) -> Result<Outcome> {
    // A worker a node daemon runs (ADR-047): the daemon builds the identity
    // from this request itself and the control plane decides it.
    if let Delivery::Task(_) = ctx.delivery {
        let ask = remote::NodeAsk::Delete { request: req.clone() };
        return Ok(match remote::ask_daemon(workspace_root, &ask, remote::DELETE_WAIT).await {
            Ok(a) => a.outcome(),
            Err(e) => Outcome::Refused { request: None, reason: remote::unreachable_text(&e) },
        });
    }
    let (identity, manifest) = delete_identity(req, &ctx.agent, ctx.automation.clone());
    hook::submit(workspace_root, cfg, &identity, Some(&manifest), req.request, ctx).await
}

/// The identity and the sorted manifest of a delete request: the one
/// builder of the local path and of a node daemon (`remote`).
pub fn delete_identity(req: &DeleteRequest, agent: &str, automation: Option<String>) -> (ActionIdentity, Vec<String>) {
    let mut manifest = req.manifest.clone();
    manifest.sort();
    manifest.dedup();
    let identity = ActionIdentity {
        kind: ActionKind::Delete,
        tool: "Bash".into(),
        input: serde_json::json!({ "command": req.command }),
        destinations: Vec::new(),
        payload: Vec::new(),
        cwd: req.cwd.clone(),
        session_id: req.session_id.clone().unwrap_or_default(),
        agent: agent.to_string(),
        site: None,
        fields_hash: None,
        notes: req.reasons.clone(),
        automation,
    };
    (identity, manifest)
}
