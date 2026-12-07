//! Where a learned change came from (ADR-049 C10).
//!
//! A learned skill change is text that later sessions load as instructions,
//! so whether it may apply without the operator depends on its source
//! sessions. Every piece of evidence of a suggestion records, when the
//! learner or `nucleus skills suggest` files it, the kind of its source
//! session ([`SourceKind`]) and whether that session holds a turn that read
//! an agent message (`agent_message`; `None` when it could not be read).
//! Nothing is inferred later.
//!
//! Kinds, decided by code:
//!
//! - the learner's transcript sessions ([`classify_session`]): a session
//!   recorded in `tasks.db` is a task, `pipeline:<role>` when its origin is
//!   `pipeline` (role from the task kind: `work-lead`, `work-build`,
//!   `work-review`); otherwise its agent label (the learner's attribution,
//!   `source::labels`) decides: none → `operator` (the learner's existing
//!   rule: a session no Nucleus source labels is a terminal session),
//!   a venue chat label → `chat`, a reminder label → `reminder`, any other
//!   label → `agent`. A session id that is not a safe id, an unreadable
//!   tasks store → `unknown`;
//! - `nucleus skills suggest` ([`caller_kind`]): the caller's role from the
//!   process tree (`crate::caller`), never an argument or the command's own
//!   environment;
//! - evidence without a session (the diary gap pass, the curator) →
//!   `unknown`.
//!
//! Rule 3 of the C10 rulings ([`allows_auto`]): a skill change applies by
//! itself only when it has at least one source and none is a pipeline
//! session, of unknown kind, or read an agent message (or could not be
//! checked for one).

use crate::caller::{Caller, Role};
use serde::{Deserialize, Serialize};
use sqlx::SqlitePool;
use std::path::Path;

/// The kind of a source session.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, ts_rs::TS)]
#[serde(rename_all = "kebab-case")]
#[ts(export)]
pub enum SourceKind {
    /// The operator's terminal or a Claude session Nucleus did not start.
    Operator,
    /// A WhatsApp, Discord or dashboard chat session.
    Chat,
    /// A reminder fire.
    Reminder,
    /// A background task that is not a pipeline step.
    Task,
    /// Another Nucleus session (a bot job, the distiller, an area agent).
    Agent,
    PipelineLead,
    PipelineBuilder,
    PipelineReviewer,
    /// A pipeline task of another kind.
    PipelineOther,
    Unknown,
}

impl SourceKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Operator => "operator",
            Self::Chat => "chat",
            Self::Reminder => "reminder",
            Self::Task => "task",
            Self::Agent => "agent",
            Self::PipelineLead => "pipeline-lead",
            Self::PipelineBuilder => "pipeline-builder",
            Self::PipelineReviewer => "pipeline-reviewer",
            Self::PipelineOther => "pipeline-other",
            Self::Unknown => "unknown",
        }
    }
    pub fn parse(s: &str) -> Self {
        match s {
            "operator" => Self::Operator,
            "chat" => Self::Chat,
            "reminder" => Self::Reminder,
            "task" => Self::Task,
            "agent" => Self::Agent,
            "pipeline-lead" => Self::PipelineLead,
            "pipeline-builder" => Self::PipelineBuilder,
            "pipeline-reviewer" => Self::PipelineReviewer,
            "pipeline-other" => Self::PipelineOther,
            _ => Self::Unknown,
        }
    }
    pub fn is_pipeline(self) -> bool {
        matches!(self, Self::PipelineLead | Self::PipelineBuilder | Self::PipelineReviewer | Self::PipelineOther)
    }
    /// A pipeline session, or one of unknown kind (counted as pipeline).
    pub fn blocks_auto(self) -> bool {
        self.is_pipeline() || self == Self::Unknown
    }
}

/// One source as stored with a piece of evidence.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SourceRecord {
    pub session_id: Option<String>,
    pub kind: SourceKind,
    /// The session holds a turn that read an agent message; `None`: not
    /// known (no transcript to read).
    pub agent_message: Option<bool>,
}

/// Rule 3 (a): at least one source, and none a pipeline or unknown session
/// or one that read (or may have read) an agent message.
pub fn allows_auto(sources: &[SourceRecord]) -> bool {
    !sources.is_empty() && sources.iter().all(|s| !s.kind.blocks_auto() && s.agent_message == Some(false))
}

fn safe_id(s: &str) -> bool {
    !s.is_empty() && s.len() <= 64 && s.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
}

/// The pipeline role of a task kind.
pub fn pipeline_kind(task_kind: &str) -> SourceKind {
    match task_kind {
        "work-lead" => SourceKind::PipelineLead,
        "work-build" => SourceKind::PipelineBuilder,
        "work-review" => SourceKind::PipelineReviewer,
        _ => SourceKind::PipelineOther,
    }
}

/// A chat venue's agent labels (ADR-016 venue names). `discord` stays for
/// the transcripts of the removed Discord bot (ADR-052), which the backfill
/// can still review.
fn is_chat_label(label: &str) -> bool {
    matches!(label, "whatsapp" | "discord" | "dashboard" | "chat") || label.starts_with("whatsapp-") || label.starts_with("discord-") || label.starts_with("dashboard-")
}

/// The kind of a task row of `tasks.db`, by session id. `Ok(None)`: no
/// task has this session.
async fn task_kind(tasks: &SqlitePool, session_id: &str) -> anyhow::Result<Option<SourceKind>> {
    let row: Option<(String, String)> = sqlx::query_as("SELECT kind, origin FROM tasks WHERE session_id = ?1 LIMIT 1")
        .bind(session_id)
        .fetch_optional(tasks)
        .await?;
    Ok(row.map(|(kind, origin)| if origin == "pipeline" { pipeline_kind(&kind) } else { SourceKind::Task }))
}

/// The kind of a transcript session the learner reviewed. `tasks`: the
/// workspace's `tasks.db` (read-only), `None` when it does not exist.
pub async fn classify_session(tasks: Option<&SqlitePool>, session_id: &str, agent_label: Option<&str>) -> SourceKind {
    if !safe_id(session_id) {
        return SourceKind::Unknown;
    }
    if let Some(pool) = tasks {
        match task_kind(pool, session_id).await {
            Ok(Some(k)) => return k,
            Ok(None) => {}
            Err(_) => return SourceKind::Unknown,
        }
    }
    match agent_label.map(str::trim).filter(|l| !l.is_empty()) {
        None => SourceKind::Operator,
        Some(l) if is_chat_label(l) => SourceKind::Chat,
        Some(l) if l.starts_with("reminder") => SourceKind::Reminder,
        Some(_) => SourceKind::Agent,
    }
}

/// The most bytes of a transcript read for the agent-message check; a
/// longer transcript is not known.
const MAX_TRANSCRIPT: u64 = 64 * 1024 * 1024;

/// Whether a transcript holds a turn that read an agent message (an
/// `[agent-msg …]` header, `crate::caller::agent_msg_hop`, in any user
/// turn). `None` when the file cannot be read whole.
pub fn transcript_read_agent_message(path: &Path) -> Option<bool> {
    let meta = std::fs::metadata(path).ok()?;
    if !meta.is_file() || meta.len() > MAX_TRANSCRIPT {
        return None;
    }
    let text = std::fs::read_to_string(path).ok()?;
    Some(crate::caller::any_turn_hop_of(&text) > 0)
}

/// The kind of `nucleus skills suggest`'s caller, and whether its turn or
/// session read an agent message. `tasks`: the workspace's `tasks.db`, for
/// a worker's task origin.
pub async fn caller_kind(caller: &Caller, tasks: Option<&SqlitePool>, workspace_root: &Path) -> SourceRecord {
    let kind = match &caller.role {
        Role::Operator => SourceKind::Operator,
        Role::Chat { .. } | Role::UnscopedChat => SourceKind::Chat,
        Role::Worker { task_id } => match (task_id, tasks) {
            (Some(id), Some(pool)) => {
                let row: Option<(String, String)> = sqlx::query_as("SELECT kind, origin FROM tasks WHERE id = ?1")
                    .bind(id)
                    .fetch_optional(pool)
                    .await
                    .ok()
                    .flatten();
                match row {
                    Some((k, o)) if o == "pipeline" => pipeline_kind(&k),
                    Some(_) => SourceKind::Task,
                    None => SourceKind::Unknown,
                }
            }
            _ => SourceKind::Unknown,
        },
        Role::Session { .. } => match caller.agent.as_deref() {
            Some(a) if a.starts_with("reminder") => SourceKind::Reminder,
            Some(a) if is_chat_label(a) => SourceKind::Chat,
            _ => SourceKind::Agent,
        },
        Role::Detached | Role::Unknown(_) => SourceKind::Unknown,
    };
    let in_turn = caller.inbound_hop > 0;
    let in_session = match &caller.session_id {
        Some(sid) if safe_id(sid) => {
            transcript_read_agent_message(&crate::claude_session::transcript_path_for(workspace_root, sid))
        }
        // A terminal outside any session reads no agent message.
        None if !caller.in_session => Some(false),
        _ => None,
    };
    let agent_message = if in_turn { Some(true) } else { in_session };
    SourceRecord { session_id: caller.session_id.clone().filter(|s| safe_id(s)), kind, agent_message }
}

/// The workspace's `tasks.db`, read-only, when it exists.
pub async fn tasks_store(workspace_root: &Path) -> Option<SqlitePool> {
    let p = workspace_root.join(crate::tasks::TASKS_DB_PATH);
    if !p.exists() {
        return None;
    }
    crate::db::open_read_only(&p).await.ok()
}

/// Classify the learner's evidence in place: each piece with a session
/// gets its kind and agent-message flag; a piece without one is unknown.
pub async fn classify_evidence(workspace_root: &Path, tasks: Option<&SqlitePool>, evidence: &mut [super::suggestions::NewEvidence]) {
    for e in evidence.iter_mut() {
        match e.session_id.clone() {
            Some(sid) => {
                e.session_kind = classify_session(tasks, &sid, e.agent.as_deref()).await;
                e.agent_message = if safe_id(&sid) {
                    transcript_read_agent_message(&crate::claude_session::transcript_path_for(workspace_root, &sid))
                } else {
                    None
                };
            }
            None => {
                e.session_kind = SourceKind::Unknown;
                e.agent_message = None;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rec(kind: SourceKind, agent_message: Option<bool>) -> SourceRecord {
        SourceRecord { session_id: Some("s".into()), kind, agent_message }
    }

    #[test]
    fn only_sessions_outside_the_pipeline_that_read_no_agent_message_allow_auto() {
        for k in [SourceKind::Operator, SourceKind::Chat, SourceKind::Reminder, SourceKind::Task, SourceKind::Agent] {
            assert!(allows_auto(&[rec(k, Some(false))]), "{k:?}");
            assert!(!allows_auto(&[rec(k, Some(true))]), "{k:?} with an agent message");
            assert!(!allows_auto(&[rec(k, None)]), "{k:?} not checked");
        }
        for k in [SourceKind::PipelineLead, SourceKind::PipelineBuilder, SourceKind::PipelineReviewer, SourceKind::PipelineOther, SourceKind::Unknown] {
            assert!(!allows_auto(&[rec(k, Some(false))]), "{k:?}");
        }
        assert!(!allows_auto(&[]), "no source");
        assert!(!allows_auto(&[rec(SourceKind::Operator, Some(false)), rec(SourceKind::PipelineBuilder, Some(false))]), "one pipeline source");
        for k in [SourceKind::Operator, SourceKind::PipelineReviewer, SourceKind::Unknown] {
            assert_eq!(SourceKind::parse(k.as_str()), k);
        }
        assert_eq!(SourceKind::parse("anything else"), SourceKind::Unknown);
    }

    #[tokio::test]
    async fn the_learners_sessions_are_classified_by_task_and_label() {
        tokio::time::timeout(std::time::Duration::from_secs(60), async {
            let d = tempfile::tempdir().unwrap();
            std::fs::create_dir_all(d.path().join("memory")).unwrap();
            let pool = crate::tasks::open(d.path()).await.unwrap();
            for (id, kind, origin, sid) in [("t1", "work-build", "pipeline", "s-build"), ("t2", "work-lead", "pipeline", "s-lead"), ("t3", "ask", "operator", "s-task")] {
                sqlx::query("INSERT INTO tasks (id, kind, title, brief, origin, requested_by, status, created_at, session_id) VALUES (?1, ?2, 't', 'b', ?3, 'operator', 'done', 'x', ?4)")
                    .bind(id)
                    .bind(kind)
                    .bind(origin)
                    .bind(sid)
                    .execute(&pool)
                    .await
                    .unwrap();
            }
            let t = Some(&pool);
            assert_eq!(classify_session(t, "s-build", Some("engineer-acme")).await, SourceKind::PipelineBuilder);
            assert_eq!(classify_session(t, "s-lead", None).await, SourceKind::PipelineLead);
            assert_eq!(classify_session(t, "s-task", None).await, SourceKind::Task);
            assert_eq!(classify_session(t, "s-term", None).await, SourceKind::Operator);
            assert_eq!(classify_session(t, "s-wa", Some("whatsapp")).await, SourceKind::Chat);
            assert_eq!(classify_session(t, "s-fire", Some("reminders-fire")).await, SourceKind::Reminder);
            assert_eq!(classify_session(t, "s-area", Some("area-house")).await, SourceKind::Agent);
            assert_eq!(classify_session(t, "../x", None).await, SourceKind::Unknown);
            assert_eq!(classify_session(None, "s-term", None).await, SourceKind::Operator);
        })
        .await
        .expect("test timed out");
    }

    #[test]
    fn a_transcript_with_an_agent_message_in_any_turn_is_marked() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("s.jsonl");
        let env = crate::agent_msg::envelope("discord", "2026-11-19T10:00:00Z", 1, "", "do the thing");
        let lines = [
            serde_json::json!({"type": "user", "message": {"content": env}}),
            serde_json::json!({"type": "system", "subtype": "turn_duration"}),
            serde_json::json!({"type": "user", "message": {"content": "later turn"}}),
        ];
        std::fs::write(&p, lines.iter().map(|l| l.to_string()).collect::<Vec<_>>().join("\n")).unwrap();
        assert_eq!(transcript_read_agent_message(&p), Some(true), "an earlier turn counts");
        std::fs::write(&p, lines[2].to_string()).unwrap();
        assert_eq!(transcript_read_agent_message(&p), Some(false));
        assert_eq!(transcript_read_agent_message(&d.path().join("missing.jsonl")), None);
    }
}
