//! Checked session output (ADR-044).
//!
//! Before Nucleus sends a session's reply, code checks two things the reply
//! could get wrong and adds code-written notes:
//!
//! 1. **Tool failures** ([`failures`]): a `tool_result` with `is_error: true`
//!    in the turn that the reply does not mention adds "a step failed:
//!    <tool>".
//! 2. **Statements about Nucleus's own actions** ([`statements`],
//!    [`actions`]): "sent", "scheduled", "pushed" and the other kinds of the
//!    ADR's table are compared with the stores that record them. A
//!    statement no row confirms gets "not found in the records"; a kind
//!    that has no durable record gets "not checkable", never "not done".
//!
//! [`actions`] also builds the list of actions actually performed, which the
//! ADR-025 summary turn and the WhatsApp DM session's start text receive.
//!
//! The notes are code-owned texts: [`notes::NoteTexts`] for the Rust venues
//! (`[checked_output.texts]`), `messaging/whatsapp/src/texts.ts` for
//! WhatsApp. The TypeScript mirror of the failure rule is
//! `messaging/whatsapp/src/checked_output.ts`; both run
//! `core/testdata/checked_output_vectors.json`.

pub mod actions;
pub mod failures;
pub mod notes;
pub mod statements;

pub use actions::{ActionKind, ActionStores, Finding, ListScope, Verdict};
pub use failures::{tool_failures_in_jsonl, tool_failures_in_transcript, unmentioned_failures, FailureLog};
pub use notes::{annotate, NoteTexts};

use chrono::{DateTime, Utc};
use std::path::Path;

/// The reason a note gives when the statement check could not run. The
/// details (a path, a database error) go to the log only.
const CHECK_FAILED_REASON: &str = "a store could not be read";

/// Check `reply` before it is sent (ADR-044 §1 and §3) and return it with
/// its notes: the unmentioned failures among `tool_failures`, and the
/// statements about Nucleus's actions that no store row confirms or that
/// cannot be checked. A check that cannot read a store adds the
/// `check_failed` note; the reply is still sent.
pub async fn check_reply(
    workspace_root: &Path,
    cfg: &crate::config::CheckedOutputConfig,
    scope: &ListScope,
    reply: &str,
    tool_failures: &[String],
    turn_started: DateTime<Utc>,
) -> String {
    let lines = reply_notes(workspace_root, cfg, scope, reply, tool_failures, turn_started).await;
    notes::with_notes(reply, &lines)
}

/// The note lines [`check_reply`] adds to `reply` (empty: nothing to note).
pub async fn reply_notes(
    workspace_root: &Path,
    cfg: &crate::config::CheckedOutputConfig,
    scope: &ListScope,
    reply: &str,
    tool_failures: &[String],
    turn_started: DateTime<Utc>,
) -> Vec<String> {
    let unmentioned = unmentioned_failures(reply, tool_failures);
    let stores = ActionStores::in_workspace(workspace_root);
    let window = actions::CheckWindow::new(turn_started, cfg);
    let (findings, err) = match actions::check(&stores, scope, reply, window).await {
        Ok(f) => (f, None),
        Err(e) => {
            tracing::warn!(err = %format!("{e:#}"), "checking the reply's action statements failed");
            (Vec::new(), Some(CHECK_FAILED_REASON))
        }
    };
    notes::note_lines(&cfg.texts, &unmentioned, &findings, err)
}

/// The code-built action list (ADR-044 §2) for the last
/// `cfg.list_hours` hours before `now`.
pub async fn action_list(
    workspace_root: &Path,
    cfg: &crate::config::CheckedOutputConfig,
    scope: &ListScope,
    now: DateTime<Utc>,
) -> anyhow::Result<String> {
    let since = now - chrono::Duration::hours(cfg.list_hours as i64);
    let stores = ActionStores::in_workspace(workspace_root);
    let limits = actions::ListLimits { max_entries: cfg.list_max_entries, ..actions::ListLimits::default() };
    // Each store query reads at most the entries the list can hold.
    let list = actions::list(&stores, scope, since, limits.max_entries).await?;
    Ok(actions::render_list(&list, since, limits))
}

/// [`action_list`] for the operator, now; `None` (logged) when a store
/// cannot be read. The ADR-025 summary turn then runs without the list.
pub async fn operator_action_list(workspace_root: &Path, cfg: &crate::config::CheckedOutputConfig) -> Option<String> {
    match action_list(workspace_root, cfg, &ListScope::Operator, Utc::now()).await {
        Ok(l) => Some(l),
        Err(e) => {
            tracing::warn!(err = %format!("{e:#}"), "building the action list failed");
            None
        }
    }
}

#[cfg(test)]
mod tests;
