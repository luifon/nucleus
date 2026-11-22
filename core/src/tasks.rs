//! Task ledger and background workers (ADR-033).
//!
//! A task is one row in `memory/tasks.db` plus one worker: a detached
//! `nucleus tasks run <id>` process that drives a one-shot Claude session in
//! its own window of the `nucleus-tasks` tmux session until the session's
//! work is complete, then records the result and delivers it to the task's
//! origin.
//!
//! The ledger is venue-agnostic. `origin` says where a task came from and
//! where its result goes (`whatsapp-dm`, `discord-home`, `cli`, `dashboard`,
//! `pipeline`); `origin_ref` names the exact chat for `whatsapp-dm`; `kind`,
//! `parent_id` and `task_links` let later producers (the issue pipeline)
//! chain tasks and attach external references without schema changes.
//!
//! **Write ownership (ADR-020, as clarified there).** Every write to tasks.db
//! goes through this module, and this module only runs inside the `nucleus`
//! binary: the `nucleus tasks` subcommands, the detached `nucleus tasks run`
//! worker, and the dashboard's cancel endpoint. These are overlapping
//! invocations of one program, so every lifecycle transition is one
//! `BEGIN IMMEDIATE` transaction whose `WHERE` clause re-checks the state it
//! transitions from: two writers can never both finish, cancel or reap the
//! same task. The WhatsApp bot never opens tasks.db; it runs
//! `nucleus tasks sweep`. The dashboard's read paths use [`open_read_only`].
//!
//! **Lifecycle.** `queued` → `running` → `done` | `failed` | `cancelled`;
//! `interrupted` when the worker process disappeared (machine restart, crash)
//! without finishing. There is no automatic resume: an interrupted task is
//! reported to its origin once, and the operator decides. A worker keeps
//! running across WhatsApp bot restarts (it is a separate process in its own
//! tmux session).
//!
//! **Delivery** is at-least-once and idempotent: a finished task is claimed
//! for delivery, its WhatsApp row is inserted under a unique key, and
//! [`sweep`] retries every finished task whose delivery did not complete.
//! For a WhatsApp task the result first goes to the origin chat session,
//! whose reply (a short digest for the operator's phone) is the message the
//! operator gets; when the session gives no digest, a code-owned notice
//! replaces it under the same key ([`confirm_whatsapp`]). `delivered_at` is
//! set only when the destination has the message: when the WhatsApp bot
//! marked the outbound row `sent` (a row that failed for good is replaced by
//! a notice under a new key), or when Discord returned the message, sent
//! through the `task_outbox` row that is written before the send.
//!
//! **Access.** [`Scope`] limits what a caller sees: the operator sees every
//! task, a WhatsApp chat session only the tasks its chat started (see
//! `crate::caller`).

use crate::claude_session::{infra_failure_description, Session};
use crate::config::{Settings, TasksConfig};
use crate::session_profile::{ProfileContext, SessionProfile};
use crate::turn_tracker::{TrackEvent, TurnTracker};
use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use sqlx::SqlitePool;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

/// Relative to the workspace root.
pub const TASKS_DB_PATH: &str = "memory/tasks.db";
/// Default tmux session that hosts every worker window (`[tasks]
/// tmux_session` overrides it).
pub const TASKS_TMUX_SESSION: &str = "nucleus-tasks";
/// Registry agent name (agents.toml) and run-log label.
pub const TASKS_AGENT_LABEL: &str = "tasks";

/// Where a task may come from. Result delivery is keyed on this value.
pub const ORIGINS: &[&str] = &["whatsapp-dm", "discord-home", "cli", "dashboard", "pipeline"];
/// Who asked for a task.
pub const REQUESTERS: &[&str] = &["model", "operator", "pipeline", "cli"];

/// Largest accepted brief. A brief is instructions, not data: anything larger
/// belongs in a file the brief names.
pub const MAX_BRIEF_CHARS: usize = 32_000;
pub const MAX_TITLE_CHARS: usize = 200;

/// A worker writes a heartbeat this often; `sweep` treats a task whose
/// heartbeat is older than [`STALE_AFTER`] and whose worker process is gone
/// as interrupted.
const HEARTBEAT_EVERY: Duration = Duration::from_secs(30);
const STALE_AFTER: Duration = Duration::from_secs(180);
/// How often a queued worker re-checks for a free slot.
const CAP_POLL: Duration = Duration::from_secs(15);
/// A delivery claim older than this is considered abandoned (the deliverer
/// died) and may be taken again.
const DELIVERY_CLAIM_TTL: Duration = Duration::from_secs(300);
/// Deliveries are retried by `sweep` until this many attempts failed, and
/// only for tasks that finished within [`DELIVERY_RETRY_WINDOW`].
const DELIVERY_MAX_FAILURES: i64 = 5;
const DELIVERY_RETRY_WINDOW: Duration = Duration::from_secs(7 * 24 * 3600);
/// Largest result text copied into the Discord message's source text and
/// into the chat session's digest request. The ledger keeps the full text;
/// the request names the command that prints it.
const DELIVERY_MAX_CHARS: usize = 12_000;
const INJECT_MAX_CHARS: usize = 6_000;
const DISCORD_MAX_CHARS: usize = 1_900;
/// Discord's own limit for one message; the body after redaction must fit.
const DISCORD_HARD_LIMIT: usize = 2_000;
/// ADR-044: the most note lines and characters of notes a delivered result
/// message carries; the rest are counted in one line that names
/// `nucleus tasks output`, which prints them all.
const DELIVERED_NOTES_MAX_LINES: usize = 6;
const DELIVERED_NOTES_MAX_CHARS: usize = 600;
/// The most note lines stored with a result.
const STORED_NOTES_MAX_LINES: usize = 60;

/// The first lines of `lines` that fit `max_lines` and `max_chars`, and how
/// many were left out (a line that does not fit is left out whole, never
/// cut).
fn fit_lines(lines: &[String], max_lines: usize, max_chars: usize) -> (Vec<String>, usize) {
    let mut kept = Vec::new();
    let mut chars = 0;
    for l in lines {
        let n = l.chars().count() + 1;
        if kept.len() < max_lines && chars + n <= max_chars {
            chars += n;
            kept.push(l.clone());
        }
    }
    let left = lines.len() - kept.len();
    (kept, left)
}

/// The notes of a result as stored: at most `STORED_NOTES_MAX_LINES`, then
/// one line counting the rest.
fn stored_notes(lines: &[String], texts: &crate::config::TaskTexts) -> Vec<String> {
    let (mut kept, left) = fit_lines(lines, STORED_NOTES_MAX_LINES - 1, usize::MAX);
    if left > 0 {
        kept.push(texts.notes_dropped.replace("{n}", &left.to_string()));
    }
    kept
}

/// The notes a delivered result message carries: bounded by
/// `DELIVERED_NOTES_MAX_*`, so a result can always be delivered; the rest
/// are counted in a line that names `nucleus tasks output {id}`.
fn delivered_notes(stored: Option<&str>, t: &Task, texts: &crate::config::TaskTexts) -> Vec<String> {
    let lines: Vec<String> =
        stored.unwrap_or_default().lines().filter(|l| !l.trim().is_empty()).map(str::to_string).collect();
    let more = |n: usize| texts.notes_more.replace("{n}", &n.to_string()).replace("{id}", t.short_id());
    let (mut kept, left) = fit_lines(&lines, DELIVERED_NOTES_MAX_LINES, DELIVERED_NOTES_MAX_CHARS);
    if left > 0 {
        // Room for the count line: drop kept lines until it fits.
        let budget = DELIVERED_NOTES_MAX_CHARS.saturating_sub(more(lines.len()).chars().count() + 1);
        while kept.len() >= DELIVERED_NOTES_MAX_LINES
            || kept.iter().map(|l| l.chars().count() + 1).sum::<usize>() > budget
        {
            if kept.pop().is_none() {
                break;
            }
        }
        kept.push(more(lines.len() - kept.len()));
    }
    kept
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TaskStatus {
    Queued,
    Running,
    Done,
    Failed,
    Cancelled,
    Interrupted,
}

impl TaskStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Queued => "queued",
            Self::Running => "running",
            Self::Done => "done",
            Self::Failed => "failed",
            Self::Cancelled => "cancelled",
            Self::Interrupted => "interrupted",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        Some(match s {
            "queued" => Self::Queued,
            "running" => Self::Running,
            "done" => Self::Done,
            "failed" => Self::Failed,
            "cancelled" => Self::Cancelled,
            "interrupted" => Self::Interrupted,
            _ => return None,
        })
    }

    pub fn is_terminal(self) -> bool {
        !matches!(self, Self::Queued | Self::Running)
    }
}

/// One ledger row. `status` is the text form of [`TaskStatus`]; the
/// dashboard narrows it to a union.
#[derive(Debug, Clone, Serialize, Deserialize, sqlx::FromRow, ts_rs::TS)]
#[ts(export)]
pub struct Task {
    pub id: String,
    pub kind: String,
    pub title: String,
    pub brief: String,
    pub origin: String,
    /// Venue-specific pointer back to where the task was requested; for
    /// `whatsapp-dm`, the exact chat the result goes to.
    pub origin_ref: Option<String>,
    pub parent_id: Option<String>,
    /// `model`, `operator`, `pipeline` or `cli`.
    pub requested_by: String,
    pub status: String,
    pub created_at: String,
    pub started_at: Option<String>,
    pub finished_at: Option<String>,
    pub heartbeat_at: Option<String>,
    /// Unused since cancel became an immediate transition; kept because the
    /// v1 schema has the column.
    pub cancel_requested_at: Option<String>,
    #[ts(type = "number | null")]
    pub runner_pid: Option<i64>,
    pub session_id: Option<String>,
    pub tmux_window: Option<String>,
    pub transcript_path: Option<String>,
    pub result: Option<String>,
    pub error: Option<String>,
    pub delivered_at: Option<String>,
    /// Set while one process delivers the result; see [`deliver`].
    pub delivery_claimed_at: Option<String>,
    /// WhatsApp: the result's outbound row was queued at this time and the
    /// bot has not reported it sent yet. `delivered_at` is set when it is.
    pub delivery_queued_at: Option<String>,
    /// The delivery was given up at this time and is not attempted again:
    /// its outcome is unknown (the send failed after the message may have
    /// reached the destination), or it failed [`DELIVERY_MAX_FAILURES`]
    /// times. The operator gets one note. `delivered_at` can still be set
    /// later, when the bot learns the message did arrive.
    pub delivery_failed_at: Option<String>,
    /// Why the delivery was given up.
    pub delivery_error: Option<String>,
    /// Directory the worker session runs in; `None` = the workspace root.
    /// Set only by in-process producers (the issue pipeline, ADR-036), never
    /// from the CLI.
    pub workdir: Option<String>,
    /// The worker's tool posture ([`WorkerProfile`]): `agentic`,
    /// `read-only` or `code`.
    pub profile: String,
    /// The agent profile the worker session runs as (ADR-042): its label
    /// for the run log and usage attribution (ADR-016, ADR-034). `None`:
    /// the generic `tasks` label.
    pub agent_label: Option<String>,
    /// The node the task runs on (ADR-047), set when the worker places it.
    /// `None`: this machine, as before nodes (always so while `[nodes]
    /// enabled` is false).
    pub host: Option<String>,
    /// The node the operator pinned the task to, if any.
    pub host_pin: Option<String>,
    /// The task's requirements as JSON ([`crate::node::placement::Requirements`]);
    /// `None`: none.
    pub requirements: Option<String>,
}

/// What a worker session may do. The Settings denylist always applies; a
/// profile only adds refusals.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WorkerProfile {
    /// Every tool the Settings posture allows (the default; chat and
    /// operator tasks).
    Agentic,
    /// Reads files only: no Bash, no file writes, no web access, no
    /// subagents. The leads and reviewers of work runs.
    ReadOnly,
    /// Edits files and runs local commands in its working directory; no web
    /// tools and no commands that reach a remote (push, fetch, gh, curl…).
    /// The issue pipeline's implementation agent. Nucleus code does every
    /// network step (ADR-036).
    Code,
}

impl WorkerProfile {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Agentic => "agentic",
            Self::ReadOnly => "read-only",
            Self::Code => "code",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        Some(match s {
            "agentic" => Self::Agentic,
            "read-only" => Self::ReadOnly,
            "code" => Self::Code,
            _ => return None,
        })
    }

    /// Tool patterns the profile refuses, on top of the Settings denylist
    /// and the worker denylist. A denylist is not isolation: a `code`
    /// session can still write a script that opens a socket. The OS write
    /// sandbox is ADR-041 layer 2 ([`Self::write_profile`], off until
    /// `[sandbox] enabled`); these refusals stop the ordinary paths.
    pub fn disallowed_tools(self) -> Vec<String> {
        match self {
            Self::Agentic => vec![],
            Self::ReadOnly => {
                ["Bash", "Edit", "MultiEdit", "Write", "NotebookEdit", "WebFetch", "WebSearch", "Task", "Agent"]
                    .iter()
                    .map(|s| s.to_string())
                    .collect()
            }
            Self::Code => {
                let mut v: Vec<String> = ["WebFetch", "WebSearch"].iter().map(|s| s.to_string()).collect();
                for cmd in [
                    "git push",
                    "git fetch",
                    "git pull",
                    "git remote",
                    "git clone",
                    "git submodule",
                    "gh",
                    "curl",
                    "wget",
                    "ssh",
                    "scp",
                    "rsync",
                    "nc",
                    "npm publish",
                    "cargo publish",
                ] {
                    v.push(format!("Bash({cmd}:*)"));
                }
                v
            }
        }
    }

    /// The write sandbox lists of the profile (ADR-041 layer 2): an
    /// agentic worker writes where skill fires do, a code worker only in
    /// its clone and the build tool folders, a read-only worker has no Bash.
    pub fn write_profile(self) -> crate::sandbox::WriteProfile {
        match self {
            Self::Agentic => crate::sandbox::WriteProfile::Agentic,
            Self::ReadOnly => crate::sandbox::WriteProfile::NoBash,
            Self::Code => crate::sandbox::WriteProfile::Code,
        }
    }

    /// Profile-specific instructions appended to the worker prompt.
    fn prompt(self) -> &'static str {
        match self {
            Self::Agentic => "",
            Self::ReadOnly => {
                "\n\nThis session is read-only: you can read and search files; you cannot run \
                 commands, edit files or use the web. Answer from what you read."
            }
            Self::Code => {
                "\n\nYou work in a local git checkout. Edit files and run local commands (build, \
                 tests). Do not reach the network: no push, fetch, pull, gh, curl or web tools. \
                 Nucleus pushes and opens the pull request after you finish."
            }
        }
    }
}

impl Task {
    pub fn short_id(&self) -> &str {
        &self.id[..8.min(self.id.len())]
    }

    pub fn status(&self) -> TaskStatus {
        TaskStatus::parse(&self.status).unwrap_or(TaskStatus::Failed)
    }
}

/// One progress-log entry.
#[derive(Debug, Clone, Serialize, sqlx::FromRow, ts_rs::TS)]
#[ts(export)]
pub struct TaskEvent {
    #[ts(type = "number")]
    pub id: i64,
    pub task_id: String,
    pub at: String,
    /// created | queued_for_slot | started | progress | background |
    /// runtime_guard | done | failed | cancelled | interrupted |
    /// delivery_queued | digest_requested | digest_queued | digest_missing |
    /// delivered | delivery_failed | delivery_given_up | delivery_noted |
    /// placed | placement
    pub kind: String,
    pub message: String,
}

/// A reference from a task to something else: another task, an issue, a
/// pull request, a file. `rel` is free text (`blocks`, `issue`, `pr`, …).
#[derive(Debug, Clone, Serialize, sqlx::FromRow, ts_rs::TS)]
#[ts(export)]
pub struct TaskLink {
    pub task_id: String,
    pub rel: String,
    pub target: String,
    pub created_at: String,
}

/// Input for [`create`].
#[derive(Debug, Clone)]
pub struct NewTask {
    pub kind: String,
    pub title: String,
    pub brief: String,
    pub origin: String,
    pub origin_ref: Option<String>,
    pub parent_id: Option<String>,
    pub requested_by: String,
    pub links: Vec<(String, String)>,
    /// Working directory of the worker session (`None`: the workspace root).
    /// Must be an existing absolute directory, unless `host_pin` names
    /// another node: then it is a folder on that node (an item's clone made
    /// there, ADR-049 §3.2), the task runs only on that node, and the node
    /// checks the folder against its `[nodes] workdir_roots`.
    pub workdir: Option<PathBuf>,
    pub profile: WorkerProfile,
    /// The agent profile the worker runs as (ADR-042). Set only by
    /// in-process producers (the issue pipeline), never from the CLI.
    pub agent: Option<TaskAgent>,
    /// Pin the task to a node (ADR-047). Needs `[nodes] enabled`.
    pub host_pin: Option<String>,
    /// What the task needs from the node it runs on (ADR-047).
    pub requirements: crate::node::placement::Requirements,
}

/// The agent profile of a task's worker (ADR-042 §3.6, §7).
#[derive(Debug, Clone)]
pub struct TaskAgent {
    /// The run-log and usage label (`engineer-<name>`): a lowercase
    /// kebab-case name.
    pub label: String,
    /// Text appended to the worker's system prompt (the profile's
    /// knowledge, wrapped by code). At most [`MAX_AGENT_CONTEXT_CHARS`].
    pub context: String,
}

/// The system prompt of a task's worker session: the worker rules, the
/// profile's rules, and the agent profile's context (ADR-042) when the task
/// runs as one.
pub fn worker_system_prompt(profile: WorkerProfile, agent_context: Option<&str>) -> String {
    format!("{WORKER_PROMPT}{}{}", profile.prompt(), agent_context.map(|c| format!("\n\n{c}")).unwrap_or_default())
}

/// Longest agent context a task carries. The knowledge file's own limit
/// (`[agents] knowledge_max_chars`) is lower; this bounds the column.
pub const MAX_AGENT_CONTEXT_CHARS: usize = 64_000;

/// Which tasks a caller may see and act on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Scope {
    /// Every task (a shell, the dashboard, an interactive session).
    Operator,
    /// Only tasks with this origin and origin_ref (a WhatsApp chat session).
    Origin { origin: String, origin_ref: String },
}

impl Scope {
    pub fn allows(&self, t: &Task) -> bool {
        match self {
            Scope::Operator => true,
            Scope::Origin { origin, origin_ref } => {
                &t.origin == origin && t.origin_ref.as_deref() == Some(origin_ref.as_str())
            }
        }
    }
}

// ── storage ──────────────────────────────────────────────────────────────

const SCHEMA_V1: &str = "
CREATE TABLE IF NOT EXISTS tasks (
    id                  TEXT PRIMARY KEY,
    kind                TEXT NOT NULL,
    title               TEXT NOT NULL,
    brief               TEXT NOT NULL,
    origin              TEXT NOT NULL,
    origin_ref          TEXT,
    parent_id           TEXT REFERENCES tasks(id),
    requested_by        TEXT NOT NULL,
    status              TEXT NOT NULL,
    created_at          TEXT NOT NULL,
    started_at          TEXT,
    finished_at         TEXT,
    heartbeat_at        TEXT,
    cancel_requested_at TEXT,
    runner_pid          INTEGER,
    session_id          TEXT,
    tmux_window         TEXT,
    transcript_path     TEXT,
    result              TEXT,
    error               TEXT,
    delivered_at        TEXT
);
CREATE INDEX IF NOT EXISTS idx_tasks_status_created ON tasks(status, created_at DESC);
CREATE INDEX IF NOT EXISTS idx_tasks_parent ON tasks(parent_id);
CREATE TABLE IF NOT EXISTS task_events (
    id      INTEGER PRIMARY KEY AUTOINCREMENT,
    task_id TEXT NOT NULL REFERENCES tasks(id),
    at      TEXT NOT NULL,
    kind    TEXT NOT NULL,
    message TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_task_events_task ON task_events(task_id, id);
CREATE TABLE IF NOT EXISTS task_links (
    task_id    TEXT NOT NULL REFERENCES tasks(id),
    rel        TEXT NOT NULL,
    target     TEXT NOT NULL,
    created_at TEXT NOT NULL,
    PRIMARY KEY (task_id, rel, target)
)";

/// v2: one deliverer at a time ([`deliver`]), and scoped lookups by origin.
const SCHEMA_V2: &str = "
ALTER TABLE tasks ADD COLUMN delivery_claimed_at TEXT;
CREATE INDEX IF NOT EXISTS idx_tasks_origin ON tasks(origin, origin_ref, created_at DESC);
CREATE INDEX IF NOT EXISTS idx_tasks_session ON tasks(session_id)";

/// v3: the worker's one-time run token; WhatsApp delivery confirmed by the
/// outbound row's status; the Discord outbox.
const SCHEMA_V3: &str = "
ALTER TABLE tasks ADD COLUMN run_token_sha256 TEXT;
ALTER TABLE tasks ADD COLUMN delivery_queued_at TEXT;
ALTER TABLE tasks ADD COLUMN delivery_ref INTEGER;
ALTER TABLE tasks ADD COLUMN delivery_redrives INTEGER NOT NULL DEFAULT 0;
CREATE TABLE IF NOT EXISTS task_outbox (
    key        TEXT PRIMARY KEY,
    task_id    TEXT NOT NULL REFERENCES tasks(id),
    channel    TEXT NOT NULL,
    body       TEXT NOT NULL,
    status     TEXT NOT NULL,
    message_id TEXT,
    attempts   INTEGER NOT NULL DEFAULT 0,
    last_error TEXT,
    created_at TEXT NOT NULL,
    sent_at    TEXT
)";

/// v4: a delivery given up (its outcome is unknown, or it failed too often)
/// is recorded and never sent again; the operator gets one note about it.
const SCHEMA_V4: &str = "
ALTER TABLE tasks ADD COLUMN delivery_failed_at TEXT;
ALTER TABLE tasks ADD COLUMN delivery_error TEXT;
ALTER TABLE tasks ADD COLUMN delivery_noted_at TEXT";

/// v5: the worker's working directory and tool profile (ADR-036: the issue
/// pipeline runs its agents in a checkout of the target repo).
const SCHEMA_V5: &str = "
ALTER TABLE tasks ADD COLUMN workdir TEXT;
ALTER TABLE tasks ADD COLUMN profile TEXT NOT NULL DEFAULT 'agentic'";

/// v6: a WhatsApp result goes to the chat session first; the session's
/// digest is the operator's message. `delivery_inbox_ref` is the
/// `session_inbox` row of the request while no outbound row exists yet.
const SCHEMA_V6: &str = "
ALTER TABLE tasks ADD COLUMN delivery_inbox_ref INTEGER";

/// v7: code-written notes on a result (ADR-044): tool failures the result
/// does not mention and statements about Nucleus's actions no store
/// confirms. One note per line; NULL for none. Delivered with the result
/// (below the WhatsApp digest, the notice and the Discord message).
const SCHEMA_V7: &str = "
ALTER TABLE tasks ADD COLUMN result_notes TEXT";

/// v8: the agent profile a worker runs as (ADR-042): its label, and the
/// text appended to its system prompt (an engineer's knowledge).
const SCHEMA_V8: &str = "
ALTER TABLE tasks ADD COLUMN agent_label TEXT;
ALTER TABLE tasks ADD COLUMN agent_context TEXT";

/// v9: the node a task runs on, its pin and its requirements (ADR-047).
/// NULL host: this machine, as every task before nodes.
const SCHEMA_V9: &str = "
ALTER TABLE tasks ADD COLUMN host TEXT;
ALTER TABLE tasks ADD COLUMN host_pin TEXT;
ALTER TABLE tasks ADD COLUMN requirements TEXT";

/// v10: the runner a task's session actually started with (review P9-06),
/// written by the worker when the session starts. NULL: not recorded (a
/// task on a node, or before v10).
const SCHEMA_V10: &str = "ALTER TABLE tasks ADD COLUMN runner TEXT";

/// v11 (ADR-049 C2, the model table): `model`, the model the task's
/// session was started with (`default`: the program's default), written
/// with `runner` at the start; `answered_model`, the model named by the
/// session's first assistant record in its transcript.
const SCHEMA_V11: &str = "ALTER TABLE tasks ADD COLUMN model TEXT;
ALTER TABLE tasks ADD COLUMN answered_model TEXT;";

/// Migration 12 (ADR-049 C11 fix round, review C11-01): one task per intake
/// arrival, enforced by the store. A duplicate link a race could leave
/// before this migration keeps only its oldest row.
const SCHEMA_V12: &str = "DELETE FROM task_links WHERE rel = 'intake'
   AND rowid NOT IN (SELECT MIN(rowid) FROM task_links WHERE rel = 'intake' GROUP BY target);
CREATE UNIQUE INDEX idx_task_links_intake ON task_links(target) WHERE rel = 'intake';";

/// Migration 13 (ADR-049 C3 fix round, review C3-05): a windowless run's
/// process group record (marker, group, leader start time) in the task's
/// row, written by its worker, instead of a file under `memory/`.
const SCHEMA_V13: &str = "ALTER TABLE tasks ADD COLUMN run_group TEXT;";

/// The columns of [`Task`], in order. Reads name them instead of `SELECT *`:
/// a connection that prepared a statement before a migration added a column
/// would otherwise see a different column count than the row it steps.
const TASK_COLUMNS: &str = "id, kind, title, brief, origin, origin_ref, parent_id, requested_by, \
    status, created_at, started_at, finished_at, heartbeat_at, cancel_requested_at, runner_pid, \
    session_id, tmux_window, transcript_path, result, error, delivered_at, delivery_claimed_at, \
    delivery_queued_at, delivery_failed_at, delivery_error, workdir, profile, agent_label, host, host_pin, requirements";

/// Versioned migrations (ADR-020).
pub const MIGRATIONS: &[crate::migrate::Migration] = &[
    crate::migrate::Migration {
        version: 1,
        name: "baseline tasks ledger",
        step: crate::migrate::Step::Sql(SCHEMA_V1),
    },
    crate::migrate::Migration {
        version: 2,
        name: "delivery claim, origin and session indexes",
        step: crate::migrate::Step::Sql(SCHEMA_V2),
    },
    crate::migrate::Migration {
        version: 3,
        name: "run token, confirmed whatsapp delivery, discord outbox",
        step: crate::migrate::Step::Sql(SCHEMA_V3),
    },
    crate::migrate::Migration {
        version: 4,
        name: "delivery given up, operator note",
        step: crate::migrate::Step::Sql(SCHEMA_V4),
    },
    crate::migrate::Migration {
        version: 5,
        name: "worker directory and profile",
        step: crate::migrate::Step::Sql(SCHEMA_V5),
    },
    crate::migrate::Migration {
        version: 6,
        name: "result digest by the chat session",
        step: crate::migrate::Step::Sql(SCHEMA_V6),
    },
    crate::migrate::Migration {
        version: 7,
        name: "checked result notes",
        step: crate::migrate::Step::Sql(SCHEMA_V7),
    },
    crate::migrate::Migration {
        version: 8,
        name: "agent profile of a worker",
        step: crate::migrate::Step::Sql(SCHEMA_V8),
    },
    crate::migrate::Migration {
        version: 9,
        name: "task host, pin and requirements (nodes)",
        step: crate::migrate::Step::Sql(SCHEMA_V9),
    },
    crate::migrate::Migration {
        version: 10,
        name: "the runner a task's session started with",
        step: crate::migrate::Step::Sql(SCHEMA_V10),
    },
    crate::migrate::Migration {
        version: 11,
        name: "the model a task's session started with and the one that answered",
        step: crate::migrate::Step::Sql(SCHEMA_V11),
    },
    crate::migrate::Migration {
        version: 12,
        name: "one task per intake arrival",
        step: crate::migrate::Step::Sql(SCHEMA_V12),
    },
    crate::migrate::Migration {
        version: 13,
        name: "a windowless run's process group",
        step: crate::migrate::Step::Sql(SCHEMA_V13),
    },
    crate::migrate::Migration {
        version: 14,
        name: "returning run task transfers",
        step: crate::migrate::Step::Sql("CREATE TABLE swarm_object_transfers (
            head TEXT PRIMARY KEY, node TEXT NOT NULL, term INTEGER NOT NULL,
            record TEXT NOT NULL UNIQUE, completed_at INTEGER
        )"),
    },
];

/// This database and its migrations (ADR-043).
pub const SCHEMA: crate::migrate::Schema = crate::migrate::Schema { db: TASKS_DB_PATH, migrations: MIGRATIONS };

/// Open (creating and migrating) tasks.db. Writers only.
pub async fn open(workspace_root: &Path) -> Result<SqlitePool> {
    let pool = crate::db::open(&workspace_root.join(TASKS_DB_PATH)).await?;
    crate::migrate::migrate(&pool, &SCHEMA)
    .await
    .context("migrating tasks.db")?;
    Ok(pool)
}

/// Open an existing tasks.db read-only (dashboard reads).
pub async fn open_read_only(workspace_root: &Path) -> Result<SqlitePool> {
    crate::db::open_read_only(&workspace_root.join(TASKS_DB_PATH)).await
}

fn ago(d: Duration) -> String {
    let t = chrono::Utc::now() - chrono::Duration::from_std(d).unwrap_or_default();
    t.to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
}

async fn add_event_on(
    conn: &mut sqlx::SqliteConnection,
    task_id: &str,
    kind: &str,
    message: &str,
) -> Result<()> {
    sqlx::query("INSERT INTO task_events (task_id, at, kind, message) VALUES (?1, ?2, ?3, ?4)")
        .bind(task_id)
        .bind(crate::timestamp::now())
        .bind(kind)
        .bind(message)
        .execute(&mut *conn)
        .await?;
    Ok(())
}

/// Store a running task's result notes (ADR-044), before its terminal
/// transition.
async fn set_result_notes(pool: &SqlitePool, task_id: &str, notes: &str) -> Result<()> {
    sqlx::query("UPDATE tasks SET result_notes = ?2 WHERE id = ?1 AND status = 'running'")
        .bind(task_id)
        .bind(notes)
        .execute(pool)
        .await?;
    Ok(())
}

/// A task's result notes (ADR-044), one per line; `None` for none.
pub async fn result_notes(pool: &SqlitePool, task_id: &str) -> Result<Option<String>> {
    let v: Option<Option<String>> = sqlx::query_scalar("SELECT result_notes FROM tasks WHERE id = ?1")
        .bind(task_id)
        .fetch_optional(pool)
        .await?;
    Ok(v.flatten().filter(|n| !n.trim().is_empty()))
}

pub async fn add_event(pool: &SqlitePool, task_id: &str, kind: &str, message: &str) -> Result<()> {
    let mut conn = pool.acquire().await?;
    add_event_on(&mut conn, task_id, kind, message).await
}

/// whatsapp.db in the directory of tasks.db (both live in `memory/`).
fn sibling_whatsapp_db(pool: &SqlitePool) -> PathBuf {
    let opts = pool.connect_options();
    opts.get_filename().with_file_name("whatsapp.db")
}

/// Validate and canonicalize a new task. Pure except the DM allowlist read
/// for a `whatsapp-dm` origin_ref (already checked against the operator's
/// LIDs by [`create`]).
fn validate(t: &mut NewTask) -> Result<()> {
    if !ORIGINS.contains(&t.origin.as_str()) {
        bail!("unknown origin {:?} (expected one of: {})", t.origin, ORIGINS.join(", "));
    }
    if !REQUESTERS.contains(&t.requested_by.as_str()) {
        bail!(
            "unknown requester {:?} (expected one of: {})",
            t.requested_by,
            REQUESTERS.join(", ")
        );
    }
    t.title = t.title.trim().to_string();
    t.brief = t.brief.trim().to_string();
    t.kind = t.kind.trim().to_string();
    if t.title.is_empty() {
        bail!("a task needs a title");
    }
    if t.title.chars().count() > MAX_TITLE_CHARS {
        bail!("the title is longer than {MAX_TITLE_CHARS} characters");
    }
    if t.brief.is_empty() {
        bail!("a task needs a brief");
    }
    if let Some(a) = &t.agent {
        // A label is a profile name with its kind prefix (`engineer-`), so
        // it has its own limit: a valid name always gives a valid label.
        if !crate::agents::profiles::valid_label(&a.label) {
            bail!(
                "the agent label {:?} is not lowercase kebab-case of at most {} characters",
                a.label,
                crate::agents::profiles::MAX_LABEL_CHARS
            );
        }
        if a.context.chars().count() > MAX_AGENT_CONTEXT_CHARS {
            bail!("the agent context is longer than {MAX_AGENT_CONTEXT_CHARS} characters");
        }
    }
    let n = t.brief.chars().count();
    if n > MAX_BRIEF_CHARS {
        bail!(
            "the brief has {n} characters; the limit is {MAX_BRIEF_CHARS}. Put large inputs in a \
             file and name the file in the brief"
        );
    }
    if t.kind.is_empty() {
        t.kind = "general".into();
    }
    t.origin_ref = match (t.origin.as_str(), t.origin_ref.take()) {
        ("whatsapp-dm", Some(r)) if r.trim().ends_with("@lid") => Some(r),
        ("whatsapp-dm", Some(r)) => Some(crate::whatsapp_queue::canonical_dm_chat(&r)?),
        (_, r) => r.map(|r| r.trim().to_string()).filter(|r| !r.is_empty()),
    };
    t.host_pin = t.host_pin.take().map(|h| h.trim().to_string()).filter(|h| !h.is_empty());
    if let Some(dir) = &t.workdir {
        // A working directory with a pin may be a folder on the pinned node
        // (checked there, and here again when the pin turns out to be this
        // machine); without a pin it is on this machine and must exist.
        if !dir.is_absolute() || (t.host_pin.is_none() && !dir.is_dir()) {
            bail!("the task's working directory {} is not an existing absolute directory", dir.display());
        }
        if dir.components().any(|c| matches!(c, std::path::Component::ParentDir)) {
            bail!("the task's working directory {} contains ..", dir.display());
        }
    }
    if let Some(h) = &t.host_pin {
        if !h.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_') || h.len() > 64 {
            bail!("node name {h:?} is not valid (letters, digits, - and _)");
        }
    }
    Ok(())
}

/// Insert a new task in `queued` state, with its links and `created` event,
/// in one transaction. `scope` is the caller's: a parent task is looked up
/// among the tasks the caller may see. Does not start a worker; see
/// [`launch_worker`].
/// The task links only the run dispatcher writes (review C2-03): a
/// session's level, runner, model and provider. [`create`] refuses them
/// from every caller; [`create_dispatched`] writes them.
pub const CHOICE_LINKS: [&str; 4] =
    [crate::work::levels::LEVEL_LINK, crate::models::RUNNER_LINK, crate::models::MODEL_LINK, crate::models::PROVIDER_LINK];

/// Create a task. Refuses the links of [`CHOICE_LINKS`] (named error
/// `task-link-reserved`).
pub async fn create(pool: &SqlitePool, t: NewTask, scope: &Scope) -> Result<Task> {
    if let Some((rel, _)) = t.links.iter().find(|(r, _)| CHOICE_LINKS.contains(&r.as_str())) {
        bail!("task-link-reserved: the link {rel} records a run session's choice and is written only by the run dispatcher");
    }
    if t.links.iter().any(|(r, _)| r == INTAKE_LINK) {
        bail!("task-link-reserved: the link {INTAKE_LINK} records an intake arrival's task and is written only by intake's start");
    }
    create_with(pool, t, scope, &[]).await
}

/// The task link intake's start writes (`intake = arrival-<id>`, ADR-049
/// C11 fix round, review C11-03): reserved like the choice links.
pub const INTAKE_LINK: &str = "intake";

/// Intake's task for arrival `target` (`arrival-<id>`): the link is written
/// in the task's own transaction, and the unique index of tasks.db
/// migration 12 refuses a second task for the same arrival (review C11-01).
pub(crate) async fn create_for_intake(pool: &SqlitePool, t: NewTask, target: &str) -> Result<Task> {
    if t.links.iter().any(|(r, _)| r == INTAKE_LINK || CHOICE_LINKS.contains(&r.as_str())) {
        bail!("task-link-reserved: intake's task carries only its own link");
    }
    create_with(pool, t, &Scope::Operator, &[(INTAKE_LINK.to_string(), target.to_string())]).await
}

/// Whether `e` is the store's refusal of a second task for one arrival.
pub fn is_duplicate_intake(e: &anyhow::Error) -> bool {
    e.chain().any(|c| c.to_string().contains("UNIQUE constraint failed: task_links.target"))
}

/// The run dispatcher's task (ADR-049 C2): a pipeline task with the level
/// and the choice recorded in its links (`choice` from
/// [`crate::models::Choice::links`]).
pub(crate) async fn create_dispatched(pool: &SqlitePool, t: NewTask, choice: &[(String, String)]) -> Result<Task> {
    if t.origin != "pipeline" || t.requested_by != "pipeline" {
        bail!("a dispatched task is a pipeline task");
    }
    if let Some((rel, _)) = choice.iter().find(|(r, _)| !CHOICE_LINKS.contains(&r.as_str())) {
        bail!("{rel} is not a choice link");
    }
    if let Some((rel, _)) = t.links.iter().find(|(r, _)| CHOICE_LINKS.contains(&r.as_str())) {
        bail!("task-link-reserved: the link {rel} goes in the choice");
    }
    create_with(pool, t, &Scope::Operator, choice).await
}

async fn create_with(pool: &SqlitePool, mut t: NewTask, scope: &Scope, choice: &[(String, String)]) -> Result<Task> {
    // ADR-036: a task from the operator's DM in LID form is accepted when
    // the LID is in WHATSAPP_OPERATOR_LIDS or the bot verified it through
    // the live mapping recently (whatsapp.db next to tasks.db).
    if t.origin == "whatsapp-dm" {
        if let Some(r) = t.origin_ref.take() {
            let lids = crate::whatsapp_queue::accepted_operator_lids(&sibling_whatsapp_db(pool)).await;
            t.origin_ref = Some(crate::whatsapp_queue::canonical_dm_chat_with(&r, &lids)?);
        }
    }
    validate(&mut t)?;
    let parent = match &t.parent_id {
        Some(p) => Some(get(pool, p, scope).await.context("resolving --parent")?.id),
        None => None,
    };
    let id = uuid::Uuid::new_v4().simple().to_string();
    let now = crate::timestamp::now();
    let mut tx = pool.begin_with("BEGIN IMMEDIATE").await?;
    sqlx::query(
        "INSERT INTO tasks (id, kind, title, brief, origin, origin_ref, parent_id, requested_by,
                            status, created_at, workdir, profile, agent_label, agent_context, host_pin, requirements)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, 'queued', ?9, ?10, ?11, ?12, ?13, ?14, ?15)",
    )
    .bind(&id)
    .bind(&t.kind)
    .bind(&t.title)
    .bind(&t.brief)
    .bind(&t.origin)
    .bind(&t.origin_ref)
    .bind(&parent)
    .bind(&t.requested_by)
    .bind(&now)
    .bind(t.workdir.as_ref().map(|d| d.to_string_lossy().into_owned()))
    .bind(t.profile.as_str())
    .bind(t.agent.as_ref().map(|a| a.label.clone()))
    .bind(t.agent.as_ref().map(|a| a.context.clone()))
    .bind(&t.host_pin)
    .bind(if t.requirements.is_empty() { None } else { Some(serde_json::to_string(&t.requirements)?) })
    .execute(&mut *tx)
    .await?;
    for (rel, target) in t.links.iter().chain(choice) {
        // A plain INSERT: the unique index of an intake link must refuse,
        // not ignore, a second task for the arrival (review C11-01).
        sqlx::query(
            "INSERT INTO task_links (task_id, rel, target, created_at)
             VALUES (?1, ?2, ?3, ?4)",
        )
        .bind(&id)
        .bind(rel)
        .bind(target)
        .bind(&now)
        .execute(&mut *tx)
        .await?;
    }
    add_event_on(&mut tx, &id, "created", &format!("requested by {} via {}", t.requested_by, t.origin))
        .await?;
    tx.commit().await?;
    get(pool, &id, &Scope::Operator).await
}

/// The task journal and, for a run task, the completed parent run are
/// both required before a transferred row is available to an actor.
pub(crate) async fn transfer_hides(conn: &mut sqlx::SqliteConnection, path: &Path, task: &str) -> Result<bool> {
    let journal: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE name='swarm_object_transfers')"
    ).fetch_one(&mut *conn).await?;
    if !journal {
        return Ok(false);
    }
    let row: Option<(bool, Option<String>, Option<String>)> = sqlx::query_as(
        "SELECT j.completed_at IS NOT NULL, t.origin, t.origin_ref
         FROM swarm_object_transfers j LEFT JOIN tasks t ON t.id=j.head WHERE j.head=?1
         ORDER BY (j.completed_at IS NULL) DESC LIMIT 1",
    ).bind(task).fetch_optional(&mut *conn).await?;
    let Some((complete, origin, reference)) = row else { return Ok(false) };
    if !complete {
        return Ok(true);
    }
    let Some(run_id) = reference.as_deref().and_then(|tag| tag.strip_prefix("work:"))
        .and_then(|id| id.parse::<i64>().ok()).filter(|_| origin.as_deref() == Some("pipeline")) else {
        return Ok(false);
    };
    let Some(workspace) = path.parent().and_then(Path::parent) else { return Ok(true) };
    if !workspace.join(crate::work::WORK_DB_PATH).exists() {
        return Ok(true);
    }
    let work = crate::work::store::open_read_only(workspace).await?;
    Ok(crate::work::store::run(&work, run_id).await.is_err())
}

pub(crate) async fn session_hidden_by_transfer(workspace: &Path, sid: &str) -> Result<bool> {
    let path = workspace.join(TASKS_DB_PATH);
    if !path.exists() {
        return Ok(false);
    }
    let pool = open_read_only(workspace).await?;
    let mut conn = pool.acquire().await?;
    let id: Option<String> = sqlx::query_scalar("SELECT id FROM tasks WHERE session_id=?1")
        .bind(sid).fetch_optional(&mut *conn).await?;
    match id {
        Some(id) => transfer_hides(&mut conn, &path, &id).await,
        None => Ok(false),
    }
}

async fn task_transfer_visibility(pool: &SqlitePool, rows: Vec<Task>) -> Result<Vec<Task>> {
    let options = pool.connect_options();
    let mut conn = pool.acquire().await?;
    let mut visible = Vec::with_capacity(rows.len());
    for task in rows {
        if !transfer_hides(&mut conn, options.get_filename(), &task.id).await? {
            visible.push(task);
        }
    }
    Ok(visible)
}

/// Look a task up by full id or by a unique prefix of at least 4 characters,
/// among the tasks `scope` may see. A task outside the scope does not exist
/// for the caller.
pub async fn get(pool: &SqlitePool, id_or_prefix: &str, scope: &Scope) -> Result<Task> {
    let key = id_or_prefix.trim().trim_start_matches('#').to_lowercase();
    if key.len() < 4 || !key.chars().all(|c| c.is_ascii_hexdigit()) {
        bail!("task id {id_or_prefix:?} is not valid (use at least 4 characters of the id)");
    }
    let rows: Vec<Task> = sqlx::query_as(&format!("SELECT {TASK_COLUMNS} FROM tasks WHERE id LIKE ?1 || '%' AND NOT EXISTS (SELECT 1 FROM swarm_object_transfers j WHERE j.head = tasks.id AND j.completed_at IS NULL)"))
        .bind(&key)
        .fetch_all(pool)
        .await?;
    let rows: Vec<Task> = task_transfer_visibility(pool, rows).await?.into_iter().filter(|t| scope.allows(t)).collect();
    match rows.len() {
        0 => bail!("no task with id {id_or_prefix:?}"),
        1 => Ok(rows.into_iter().next().unwrap()),
        _ => bail!("task id prefix {id_or_prefix:?} matches more than one task"),
    }
}

/// Newest first, among the tasks `scope` may see. `active_only` keeps queued
/// and running tasks.
pub async fn list(pool: &SqlitePool, active_only: bool, limit: i64, scope: &Scope) -> Result<Vec<Task>> {
    let status = if active_only { "AND status IN ('queued','running')" } else { "" };
    let rows: Vec<Task> = match scope {
        Scope::Operator => {
            sqlx::query_as(&format!(
                "SELECT {TASK_COLUMNS} FROM tasks WHERE NOT EXISTS (SELECT 1 FROM swarm_object_transfers j WHERE j.head = tasks.id AND j.completed_at IS NULL) {status} ORDER BY created_at DESC LIMIT ?1"
            ))
            .bind(limit)
            .fetch_all(pool)
            .await?
        }
        Scope::Origin { origin, origin_ref } => {
            sqlx::query_as(&format!(
                "SELECT {TASK_COLUMNS} FROM tasks WHERE origin = ?2 AND origin_ref = ?3 AND NOT EXISTS (SELECT 1 FROM swarm_object_transfers j WHERE j.head = tasks.id AND j.completed_at IS NULL) {status}
                  ORDER BY created_at DESC LIMIT ?1"
            ))
            .bind(limit)
            .bind(origin)
            .bind(origin_ref)
            .fetch_all(pool)
            .await?
        }
    };
    task_transfer_visibility(pool, rows).await
}

pub async fn events(pool: &SqlitePool, task_id: &str) -> Result<Vec<TaskEvent>> {
    Ok(sqlx::query_as("SELECT * FROM task_events WHERE task_id = ?1 ORDER BY id")
        .bind(task_id)
        .fetch_all(pool)
        .await?)
}

pub async fn links(pool: &SqlitePool, task_id: &str) -> Result<Vec<TaskLink>> {
    Ok(sqlx::query_as("SELECT * FROM task_links WHERE task_id = ?1 ORDER BY created_at")
        .bind(task_id)
        .fetch_all(pool)
        .await?)
}

/// Terminal transition plus its event, in one transaction. Only moves a
/// non-terminal row; returns false when another writer finished the task
/// first.
async fn finish(
    pool: &SqlitePool,
    id: &str,
    status: TaskStatus,
    result: Option<&str>,
    error: Option<&str>,
) -> Result<bool> {
    finish_if(pool, id, status, result, error, None).await
}

/// [`finish`], additionally requiring the task's last sign of life
/// (`COALESCE(heartbeat_at, created_at)`) to still equal `last_seen`: a sweep
/// that read a stale heartbeat does not interrupt a worker that wrote a new
/// one in between.
async fn finish_if(
    pool: &SqlitePool,
    id: &str,
    status: TaskStatus,
    result: Option<&str>,
    error: Option<&str>,
    last_seen: Option<&str>,
) -> Result<bool> {
    debug_assert!(status.is_terminal());
    let mut tx = pool.begin_with("BEGIN IMMEDIATE").await?;
    // The schema fence (ADR-049 C1): a worker of an earlier build does not
    // end a task in a tasks.db that a newer build has migrated.
    crate::migrate::fence_tx(&mut *tx, &SCHEMA).await?;
    let done = sqlx::query(
        "UPDATE tasks SET status = ?2, finished_at = ?3, result = COALESCE(?4, result),
                          error = COALESCE(?5, error)
          WHERE id = ?1 AND status IN ('queued','running')
            AND (?6 IS NULL OR COALESCE(heartbeat_at, created_at) = ?6)",
    )
    .bind(id)
    .bind(status.as_str())
    .bind(crate::timestamp::now())
    .bind(result)
    .bind(error)
    .bind(last_seen)
    .execute(&mut *tx)
    .await?
    .rows_affected()
        == 1;
    if done {
        let msg = match (error, result) {
            (Some(e), _) => e.to_string(),
            (None, Some(r)) => format!("{} characters of result", r.chars().count()),
            _ => String::new(),
        };
        add_event_on(&mut tx, id, status.as_str(), &msg).await?;
    }
    tx.commit().await?;
    Ok(done)
}

/// Test support for other modules (the issue pipeline): end a task the way
/// its worker would, without a session.
#[cfg(test)]
pub(crate) async fn finish_for_tests(
    pool: &SqlitePool,
    id: &str,
    status: TaskStatus,
    result: Option<&str>,
    error: Option<&str>,
) -> Result<bool> {
    finish(pool, id, status, result, error).await
}

/// Stop a task: the transition to `cancelled` happens here, at once and
/// atomically, for a queued or a running task; then the task's session
/// windows are killed and the origin is told. A running worker sees the
/// terminal status within a second and exits without writing.
pub async fn request_cancel(
    workspace_root: &Path,
    pool: &SqlitePool,
    cfg: &TasksConfig,
    id: &str,
    scope: &Scope,
) -> Result<Task> {
    let task = get(pool, id, scope).await?;
    if task.status().is_terminal() {
        bail!("task {} is already {}", task.short_id(), task.status);
    }
    let reason = match task.status() {
        TaskStatus::Queued => "cancelled before it started",
        _ => "cancelled",
    };
    if !finish(pool, &task.id, TaskStatus::Cancelled, None, Some(reason)).await? {
        let now = get(pool, &task.id, &Scope::Operator).await?;
        bail!("task {} is already {}", now.short_id(), now.status);
    }
    kill_task_windows(&cfg.tmux_session, &task).await;
    let t = get(pool, &task.id, &Scope::Operator).await?;
    deliver(workspace_root, pool, cfg, &t).await;
    Ok(t)
}

enum Claim {
    Claimed,
    NoSlot(i64),
    NotQueued(String),
}

/// Move `id` from queued to running if a slot is free. Serialized across
/// processes by `BEGIN IMMEDIATE`, so two workers cannot both take the last
/// slot.
async fn claim(pool: &SqlitePool, id: &str, pid: u32, cap: i64) -> Result<Claim> {
    let mut tx = pool.begin_with("BEGIN IMMEDIATE").await?;
    crate::migrate::fence_tx(&mut *tx, &SCHEMA).await?;
    let status: Option<String> = sqlx::query_scalar("SELECT status FROM tasks WHERE id = ?1")
        .bind(id)
        .fetch_optional(&mut *tx)
        .await?;
    let status = status.context("task disappeared")?;
    if status != "queued" {
        return Ok(Claim::NotQueued(status));
    }
    let running: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM tasks WHERE status = 'running'")
        .fetch_one(&mut *tx)
        .await?;
    if running >= cap {
        return Ok(Claim::NoSlot(running));
    }
    let now = crate::timestamp::now();
    sqlx::query(
        "UPDATE tasks SET status = 'running', started_at = ?2, heartbeat_at = ?2, runner_pid = ?3
          WHERE id = ?1 AND status = 'queued'",
    )
    .bind(id)
    .bind(&now)
    .bind(pid as i64)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(Claim::Claimed)
}

async fn heartbeat(pool: &SqlitePool, id: &str, pid: u32) -> Result<()> {
    sqlx::query(
        "UPDATE tasks SET heartbeat_at = ?2, runner_pid = ?3
          WHERE id = ?1 AND status IN ('queued','running')",
    )
    .bind(id)
    .bind(crate::timestamp::now())
    .bind(pid as i64)
    .execute(pool)
    .await?;
    Ok(())
}

fn age(stamp: &str) -> Option<Duration> {
    let t = chrono::DateTime::parse_from_rfc3339(stamp).ok()?;
    (chrono::Utc::now() - t.with_timezone(&chrono::Utc)).to_std().ok()
}

/// True when `pid` is alive and is the worker of `task_id`
/// (`nucleus tasks run <task_id>`). A reused pid belongs to another command
/// and does not count.
pub fn worker_alive(pid: Option<i64>, task_id: &str) -> bool {
    let Some(pid) = pid.filter(|p| *p > 0) else { return false };
    // SAFETY: kill with signal 0 only checks that the process exists.
    if unsafe { libc::kill(pid as libc::pid_t, 0) } != 0 {
        return false;
    }
    std::process::Command::new("ps")
        .args(["-p", &pid.to_string(), "-o", "command="])
        .output()
        .map(|o| {
            let cmd = String::from_utf8_lossy(&o.stdout);
            cmd.contains("tasks run") && cmd.contains(task_id)
        })
        .unwrap_or(false)
}

/// Kill every tmux window of `task`: the recorded window id, and any window
/// named `task-<short id>` in the tasks tmux session (a worker stopped while
/// its session was still booting had not recorded its window yet).
async fn kill_task_windows(tmux_session: &str, task: &Task) {
    use tokio::process::Command;
    let mut targets: Vec<String> = Vec::new();
    if let Some(w) = task.tmux_window.as_deref().filter(|w| is_window_id(w)) {
        targets.push(w.to_string());
    }
    let name = format!("task-{}", task.short_id());
    if let Ok(out) = Command::new("tmux")
        .args(["list-windows", "-t", tmux_session, "-F", "#{window_id} #{window_name}"])
        .output()
        .await
    {
        for line in String::from_utf8_lossy(&out.stdout).lines() {
            if let Some((id, n)) = line.split_once(' ') {
                if n == name && is_window_id(id) && !targets.iter().any(|t| t == id) {
                    targets.push(id.to_string());
                }
            }
        }
    }
    for t in targets {
        let _ = Command::new("tmux").args(["kill-window", "-t", &t]).output().await;
    }
}

fn is_window_id(s: &str) -> bool {
    s.len() > 1 && s.starts_with('@') && s[1..].chars().all(|c| c.is_ascii_digit())
}

#[path = "tasks/takeover.rs"]
mod takeover;
pub(crate) use takeover::{session_delivery_recorded, ack_owned_result, owned_result, owned_results, stamp_demoted_workers, refresh as refresh_after_takeover, run_adopted};
pub use takeover::sweep_for_settings;

/// Mark tasks whose worker process is gone as interrupted, stop their
/// sessions, and report each one to its origin once; then settle queued
/// WhatsApp deliveries and retry every delivery that did not complete. A task is interrupted only when its
/// worker process is not running AND its last heartbeat is older than
/// [`STALE_AFTER`]; the transition re-checks that heartbeat, so a worker that
/// was only asleep (a closed laptop) and wrote a heartbeat meanwhile is left
/// alone. Returns the tasks it marked.
pub async fn sweep(workspace_root: &Path, pool: &SqlitePool, cfg: &TasksConfig) -> Result<Vec<Task>> {
    let unprotected = std::collections::HashSet::new();
    sweep_except(workspace_root, pool, cfg, &unprotected, &unprotected).await
}

async fn sweep_except(
    workspace_root: &Path,
    pool: &SqlitePool,
    cfg: &TasksConfig,
    protected: &std::collections::HashSet<String>,
    delivery_unconfirmed: &std::collections::HashSet<String>,
) -> Result<Vec<Task>> {
    let candidates: Vec<Task> =
        sqlx::query_as(&format!("SELECT {TASK_COLUMNS} FROM tasks WHERE status IN ('queued','running')"))
            .fetch_all(pool)
            .await?;
    let candidates = task_transfer_visibility(pool, candidates).await?;
    let mut marked = Vec::new();
    for t in candidates {
        let last = t.heartbeat_at.clone().unwrap_or_else(|| t.created_at.clone());
        let stale = age(&last).map(|a| a > STALE_AFTER).unwrap_or(true);
        if !stale || protected.contains(&t.id) || worker_alive(t.runner_pid, &t.id) {
            continue;
        }
        let by_install = was_stopped_by_install(workspace_root, &t.id);
        let reason = if by_install {
            INTERRUPTED_BY_INSTALL
        } else {
            "the worker process stopped before the task finished (machine or process \
                      restart); not resumed"
        };
        if finish_if(pool, &t.id, TaskStatus::Interrupted, None, Some(reason), Some(&last)).await? {
            if by_install {
                let _ = std::fs::remove_file(workspace_root.join(STOPPED_BY_INSTALL_DIR).join(&t.id));
            }
            kill_task_windows(&cfg.tmux_session, &t).await;
            // A windowless run's group, when its worker died (ADR-049 C3),
            // from the task's row (review C3-05).
            end_task_group(pool, &t.id).await;
            let t = get(pool, &t.id, &Scope::Operator).await?;
            deliver(workspace_root, pool, cfg, &t).await;
            marked.push(t);
        }
    }
    if let Err(e) = settle_digest_requests(workspace_root, pool, cfg).await {
        tracing::warn!(err = %format!("{e:#}"), "tasks: settling digest requests failed");
    }
    if let Err(e) = confirm_whatsapp(workspace_root, pool).await {
        tracing::warn!(err = %format!("{e:#}"), "tasks: reading whatsapp delivery status failed");
    }
    retry_deliveries(workspace_root, pool, cfg, delivery_unconfirmed).await?;
    if let Err(e) = note_given_up_deliveries(workspace_root, pool, cfg).await {
        tracing::warn!(err = %format!("{e:#}"), "tasks: noting given-up deliveries failed");
    }
    Ok(marked)
}

/// Deliver finished tasks whose delivery never completed (the deliverer died,
/// or the destination was unavailable).
async fn retry_deliveries(
    workspace_root: &Path,
    pool: &SqlitePool,
    cfg: &TasksConfig,
    delivery_unconfirmed: &std::collections::HashSet<String>,
) -> Result<()> {
    let pending: Vec<Task> = sqlx::query_as(&format!(
        "SELECT {TASK_COLUMNS} FROM tasks t
          WHERE status IN ('done','failed','cancelled','interrupted') AND NOT EXISTS (SELECT 1 FROM swarm_object_transfers j WHERE j.head = t.id AND j.completed_at IS NULL)
            AND delivered_at IS NULL AND delivery_queued_at IS NULL AND delivery_failed_at IS NULL
            AND origin IN ('whatsapp-dm','discord-home')
            AND finished_at > ?1
            AND (SELECT COUNT(*) FROM task_events e
                  WHERE e.task_id = t.id AND e.kind = 'delivery_failed') < ?2"
    ))
    .bind(ago(DELIVERY_RETRY_WINDOW))
    .bind(DELIVERY_MAX_FAILURES)
    .fetch_all(pool)
    .await?;
    for t in pending {
        if !delivery_unconfirmed.contains(&t.id) {
            deliver(workspace_root, pool, cfg, &t).await;
        }
    }
    Ok(())
}

// ── worker ───────────────────────────────────────────────────────────────

/// Code-owned instructions for every worker session.
const WORKER_PROMPT: &str = "\
You are a Nucleus background worker. You run one task, unattended. No one \
watches this session and no one will answer a question.

- Do the whole task described in the brief. Use the tools you need.
- Your final message is the task result. It is stored in the task ledger as \
you write it. When the task came from a chat, the chat session reads it and \
sends the operator a short summary; the full text stays available. Start with \
the result itself, with no preamble. Make it as long as the result needs and \
no longer, and follow the result format the brief asks for. Write in the \
language of the brief.
- If something blocks you, finish what you can, then state what you finished, \
what blocked you, and what the operator must decide.
- Do not send messages to the operator or to any chat, and do not start, \
cancel or inspect background tasks: the tasks CLI and session-send refuse \
worker sessions. Delivery is automatic.
- Wait for every command you start to finish before you end your turn. If you \
run a command in the background, wait for its completion notice before you \
write the final message.";

/// Tool patterns a worker may not use, on top of the Settings denylist. The
/// CLIs also refuse worker callers (`crate::caller`); this list stops the
/// usual spellings before they run.
fn worker_denylist() -> Vec<String> {
    let mut out = Vec::new();
    for bin in ["./target/release/nucleus", "./target/debug/nucleus", "nucleus"] {
        out.push(format!("Bash({bin} tasks:*)"));
        out.push(format!("Bash({bin} session-send:*)"));
    }
    out
}

pub(crate) fn worker_message(task: &Task) -> String {
    format!(
        "[Nucleus background task {} — {:?}, kind {}, requested by {} via {}]\n\n{}",
        task.short_id(),
        task.title,
        task.kind,
        task.requested_by,
        task.origin,
        task.brief
    )
}

/// Start the detached worker process for `task_id`, and record its pid.
///
/// `nucleus tasks run <id>` is internal, and only the process started here
/// may run it: a one-time run token is generated, its SHA-256 is stored on
/// the queued task, and the token itself reaches the worker on its stdin —
/// not in its arguments or environment, which other processes of the same
/// user can read. The worker consumes the token when it takes the task
/// ([`consume_run_token`]); `tasks run` without it is refused.
///
/// The worker runs in its own session (`setsid`), so it survives the process
/// that started it — a chat session's Bash tool call, the dashboard, a
/// pipeline step, a restart of the WhatsApp bot. It does not inherit the
/// caller's session variables ([`crate::proc_tree::SESSION_VARS`]): it is
/// not the caller, and a tmux server it starts must not carry them either.
pub async fn launch_worker(workspace_root: &Path, pool: &SqlitePool, task_id: &str) -> Result<u32> {
    let token = run_token();
    let armed = sqlx::query("UPDATE tasks SET run_token_sha256 = ?2 WHERE id = ?1 AND status = 'queued'")
        .bind(task_id)
        .bind(crate::caller::scope_token_hash(&token))
        .execute(pool)
        .await?
        .rows_affected();
    if armed != 1 {
        bail!("task {task_id} is not queued");
    }
    let pid = spawn_worker_process(workspace_root, task_id, &token, false)?;
    sqlx::query("UPDATE tasks SET runner_pid = ?2, heartbeat_at = ?3 WHERE id = ?1 AND status = 'queued'")
        .bind(task_id)
        .bind(pid as i64)
        .bind(crate::timestamp::now())
        .execute(pool)
        .await?;
    Ok(pid)
}

fn run_token() -> String {
    format!("{}{}", uuid::Uuid::new_v4().simple(), uuid::Uuid::new_v4().simple())
}

fn spawn_worker_process(workspace_root: &Path, task_id: &str, token: &str, adopt: bool) -> Result<u32> {
    let scope = worker_scope(workspace_root, task_id, std::env::var_os("INVOCATION_ID").is_some(), SYSTEMD_RUN);
    if scope.is_none() {
        return Ok(spawn_worker_with(workspace_root, task_id, token, adopt, None)?.id());
    }
    let mut child = spawn_worker_with(workspace_root, task_id, token, adopt, scope)?;
    // A scope that systemd refused (no user manager reachable) ends
    // systemd-run within moments; the worker then starts directly, with the
    // same run token (only the worker consumes it).
    let until = std::time::Instant::now() + std::time::Duration::from_millis(500);
    while std::time::Instant::now() < until {
        match child.try_wait() {
            Ok(Some(st)) if !st.success() => {
                tracing::warn!(task = task_id, status = %st, "tasks: the worker's transient scope could not be made; starting it directly");
                return Ok(spawn_worker_with(workspace_root, task_id, token, adopt, None)?.id());
            }
            Ok(Some(_)) | Err(_) => break,
            Ok(None) => std::thread::sleep(std::time::Duration::from_millis(50)),
        }
    }
    Ok(child.id())
}

fn spawn_worker_with(workspace_root: &Path, task_id: &str, token: &str, adopt: bool, scope: Option<Vec<String>>) -> Result<std::process::Child> {
    use std::io::Write;
    use std::os::unix::process::CommandExt;
    let exe = std::env::current_exe().context("locating the nucleus binary")?;
    let log_dir = workspace_root.join("memory/logs/tasks");
    std::fs::create_dir_all(&log_dir)?;
    let log_path = log_dir.join(format!("{task_id}.log"));
    let log = std::fs::OpenOptions::new().create(true).append(true).open(&log_path)?;
    let mut cmd = match &scope {
        Some(args) => {
            let mut c = std::process::Command::new(&args[0]);
            c.args(&args[1..]).arg(&exe);
            c
        }
        None => std::process::Command::new(&exe),
    };
    cmd.args(["tasks", "run", task_id]);
    if adopt {
        cmd.arg("--adopt");
    }
    cmd.arg("--workspace-root")
        .arg(workspace_root)
        .current_dir(workspace_root)
        .stdin(std::process::Stdio::piped())
        .stdout(log.try_clone()?)
        .stderr(log);
    for var in crate::proc_tree::SESSION_VARS {
        cmd.env_remove(var);
    }
    // SAFETY: setsid is async-signal-safe and touches no Rust state.
    unsafe {
        cmd.pre_exec(|| {
            if libc::setsid() == -1 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let mut child = cmd.spawn().context("spawning the task worker")?;
    {
        let mut stdin = child.stdin.take().context("the worker's stdin")?;
        stdin.write_all(format!("{token}\n").as_bytes()).context("passing the run token")?;
    }
    Ok(child)
}

/// systemd's tool for transient units, at the path systemd installs it.
const SYSTEMD_RUN: &str = "/usr/bin/systemd-run";

/// The command prefix that starts a worker in its own transient scope unit
/// (review of the first real run, M3), or `None` to start it directly.
///
/// A worker runs in its own session (`setsid`), which outlives the process
/// that started it everywhere but inside a systemd unit: the unit's cgroup
/// holds it, and at the end of a oneshot service (the work tick) or a stop
/// or restart of a service (the dashboard) systemd kills everything left
/// there. Inside a unit (`INVOCATION_ID` set, Linux, `systemd-run` present)
/// the worker therefore starts as `systemd-run --user --scope` in a scope
/// named `<unit prefix>-task-<id>` (`instance::systemd_unit_prefix`, so a
/// test instance's scopes carry its prefix). `systemd-run --scope` registers
/// the scope and then executes the worker in its own process, so the pid,
/// stdin (the run token) and the log stay the worker's. The tick's unit
/// keeps systemd's default kill mode and its own children (git, gh, the
/// test run) end with it; a stop of the scope ends the worker and what it
/// started outside tmux. The tmux server and its session windows are not in
/// the scope when the server ran before it.
fn worker_scope(workspace_root: &Path, task_id: &str, in_unit: bool, systemd_run: &str) -> Option<Vec<String>> {
    if !cfg!(target_os = "linux") || !in_unit || !Path::new(systemd_run).is_file() {
        return None;
    }
    let prefix = crate::instance::systemd_unit_prefix(crate::instance::instance_prefix(workspace_root).as_deref());
    let id: String = task_id.chars().filter(|c| c.is_ascii_alphanumeric() || *c == '-').collect();
    Some(vec![
        systemd_run.to_string(),
        "--user".into(),
        "--scope".into(),
        "--quiet".into(),
        "--collect".into(),
        format!("--unit={prefix}-task-{id}"),
        "--description=Nucleus task worker".into(),
        "--".into(),
    ])
}

/// Take the worker role for `task_id` with the run token [`launch_worker`]
/// passed. The token is cleared in the same statement, so it works once.
pub async fn consume_run_token(pool: &SqlitePool, task_id: &str, token: &str) -> Result<()> {
    let token = token.trim();
    if token.is_empty() {
        bail!(
            "`tasks run` is internal: only the worker `tasks start` launches may run a task (no \
             run token on stdin)"
        );
    }
    let took = sqlx::query(
        "UPDATE tasks SET run_token_sha256 = NULL
          WHERE id = ?1 AND status = 'queued' AND run_token_sha256 = ?2",
    )
    .bind(task_id)
    .bind(crate::caller::scope_token_hash(token))
    .execute(pool)
    .await?
    .rows_affected();
    if took != 1 {
        bail!(
            "`tasks run` refused: the run token does not match task {task_id} (it was used \
             already, or this process was not launched by `tasks start`)"
        );
    }
    Ok(())
}

/// The worker body behind `nucleus tasks run <id>` (after the run token is
/// consumed). Waits for a free slot,
/// runs the session to completion, records the outcome, delivers it.
pub async fn run_worker(
    settings: &Settings,
    workspace_root: &Path,
    task_id: &str,
    run_token: &str,
) -> Result<()> {
    let r = run_worker_steps(settings, workspace_root, task_id, run_token).await;
    if let Err(e) = &r {
        if stopped_by_install(e) {
            note_stopped_by_install(workspace_root, task_id);
        }
    }
    r
}

// ── tasks stopped by an install (ADR-049 C1 fix round M2) ────────────────

/// The `error` of a task whose worker an install stopped (the schema fence
/// or the install gate refused it); the sweep sets it, and the work
/// pipeline starts such a task's step again without counting an attempt
/// or a refusal.
pub const INTERRUPTED_BY_INSTALL: &str =
    "the worker stopped because an install of a new Nucleus build was in progress or migrated the task database; the step starts again";

/// Where a worker records that an install stopped it: one empty file per
/// task id. The worker cannot write tasks.db at that point (the fence or
/// the gate refuses it); the sweep reads the file when it marks the task.
pub const STOPPED_BY_INSTALL_DIR: &str = "memory/tasks-stopped-by-install";

/// The error is the schema fence's or the install gate's.
pub fn stopped_by_install(e: &anyhow::Error) -> bool {
    e.chain().any(|c| c.is::<crate::migrate::SchemaAhead>() || c.is::<crate::restore_gate::InstallInProgress>())
}

fn plain_task_id(id: &str) -> bool {
    !id.is_empty() && id.len() <= 64 && id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
}

/// Record that an install stopped the worker of `task_id`.
pub fn note_stopped_by_install(workspace_root: &Path, task_id: &str) {
    if !plain_task_id(task_id) {
        return;
    }
    let dir = workspace_root.join(STOPPED_BY_INSTALL_DIR);
    let _ = std::fs::create_dir_all(&dir).and_then(|()| std::fs::write(dir.join(task_id), b""));
}

fn was_stopped_by_install(workspace_root: &Path, task_id: &str) -> bool {
    plain_task_id(task_id) && workspace_root.join(STOPPED_BY_INSTALL_DIR).join(task_id).exists()
}

/// The task ended because an install stopped its worker.
pub fn ended_by_install(t: &Task) -> bool {
    t.status() == TaskStatus::Interrupted && t.error.as_deref() == Some(INTERRUPTED_BY_INSTALL)
}

/// The `error` of a task whose session start or prompt waited at the send
/// gate (package S3): this node held no permit then. The work pipeline
/// starts such a task's step again without counting an attempt or a
/// refusal, as for an install; no result is delivered.
pub const INTERRUPTED_BY_SEND_GATE: &str =
    "the session did not start: this node held no permit of the send gate; the step starts again";

/// The task ended without running because of an install or the send gate:
/// its step starts again without counting (package S3).
pub fn ended_to_restart(t: &Task) -> bool {
    t.status() == TaskStatus::Interrupted && matches!(t.error.as_deref(), Some(INTERRUPTED_BY_INSTALL) | Some(INTERRUPTED_BY_SEND_GATE))
}

/// A per-machine record of work already owned by a worker process. It
/// sits outside the shared database and survives a demotion or restart.
const OWNED_TASK_DIR: &str = "memory/swarm/owned-tasks";

#[derive(Serialize, Deserialize)]
pub(crate) struct OwnedTask {
    pub task: Task,
    pub result_notes: Option<String>,
}

impl OwnedTask {
    fn path(ws: &Path, id: &str) -> Result<PathBuf> {
        anyhow::ensure!(plain_task_id(id), "invalid owned task id");
        Ok(ws.join(OWNED_TASK_DIR).join(id))
    }

    fn save(&self, ws: &Path) -> Result<()> {
        let path = Self::path(ws, &self.task.id)?;
        let dir = ws.join(OWNED_TASK_DIR);
        std::fs::create_dir_all(&dir)?;
        let mut tmp = tempfile::NamedTempFile::new_in(&dir)?;
        serde_json::to_writer(tmp.as_file_mut(), self)?;
        tmp.as_file().sync_all()?;
        tmp.persist(path)?;
        std::fs::File::open(dir)?.sync_all()?;
        Ok(())
    }

    fn remove(&self, ws: &Path) -> Result<()> {
        let path = Self::path(ws, &self.task.id)?;
        match std::fs::remove_file(&path.with_extension("owner")) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e.into()),
        }
        match std::fs::remove_file(path) {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(e.into()),
        }
    }
}

async fn run_worker_steps(
    settings: &Settings,
    workspace_root: &Path,
    task_id: &str,
    run_token: &str,
) -> Result<()> {
    let pool = open(workspace_root).await?;
    let task = get(&pool, task_id, &Scope::Operator).await?;
    consume_run_token(&pool, &task.id, run_token).await?;
    let pid = std::process::id();
    let cap = settings.tasks.max_concurrent.max(1) as i64;

    // 1. Wait for a slot. While waiting, reap tasks whose worker died, so a
    //    crashed worker does not hold a slot until someone runs a command.
    let mut logged_wait = false;
    loop {
        match claim(&pool, &task.id, pid, cap).await? {
            Claim::Claimed => break,
            Claim::NotQueued(s) => {
                tracing::info!(task = task.short_id(), status = s, "task no longer queued — worker exits");
                return Ok(());
            }
            Claim::NoSlot(running) => {
                if !logged_wait {
                    tracing::warn!(
                        task = task.short_id(),
                        running,
                        cap,
                        "tasks: concurrent-worker cap reached — task waits for a slot"
                    );
                    add_event(
                        &pool,
                        &task.id,
                        "queued_for_slot",
                        &format!("{running} workers running (limit {cap}); waiting for a slot"),
                    )
                    .await?;
                    logged_wait = true;
                }
                heartbeat(&pool, &task.id, pid).await?;
                match sweep(workspace_root, &pool, &settings.tasks).await {
                    Ok(marked) => close_remote_sessions(settings, &marked).await,
                    Err(e) => tracing::warn!(err = %e, "tasks: sweep while waiting for a slot failed"),
                }
                tokio::time::sleep(CAP_POLL).await;
            }
        }
    }
    // The runtime limit counts from the claim, so a slow spawn or a long
    // brief is inside it.
    let mut sup = Supervisor::new(&settings.tasks, &task.id, pid);
    add_event(&pool, &task.id, "started", &format!("worker pid {pid}")).await?;
    if settings.swarm.enabled {
        sup.bind_owner(workspace_root, &pool).await?;
    }

    // 2. Place the task (ADR-047; this machine while nodes are off), then
    //    run the session; any error becomes a failed task.
    let outcome = match place_task(settings, &pool, &task).await {
        Err(e) => Ok(Outcome::Failed(format!("placement: {e:#}"))),
        Ok(None) => drive_session(settings, workspace_root, &pool, &task, &mut sup).await,
        Ok(Some(client)) => {
            if let Some((ws, record)) = sup.owned.as_mut() {
                record.task.host = Some(client.node().into());
                record.save(ws)?;
            }
            let posture = WorkerProfile::parse(&task.profile).map(|p| worker_posture(settings, p)).unwrap_or_default();
            let approvals = RemoteApprovals { cfg: settings.approvals.clone(), public_url: settings.public_urls.nucleus.clone() };
            drive_remote(workspace_root, &pool, &task, &mut sup, &client, posture, &approvals).await
        }
    };
    settle_worker_outcome(settings, workspace_root, &pool, &task, &mut sup, outcome).await
}

async fn settle_worker_outcome(
    settings: &Settings,
    workspace_root: &Path,
    pool: &SqlitePool,
    task: &Task,
    sup: &mut Supervisor,
    outcome: Result<Outcome>,
) -> Result<()> {
    let mut result_notes = None;
    let (status, result, error) = match outcome {
        Ok(Outcome::Superseded) => {
            if let Some((ws, record)) = sup.owned.as_ref() {
                record.remove(ws)?;
            }
            tracing::info!(task = task.short_id(), "task finished by another process — worker exits");
            return Ok(());
        }
        Ok(Outcome::Done { text, tool_failures }) => {
            // ADR-044: check the result before it is delivered; the notes
            // are stored before the terminal transition, so every delivery
            // (the worker's or a sweep's) carries them.
            let notes = crate::checked_output::reply_notes(
                workspace_root,
                &settings.checked_output,
                &crate::checked_output::ListScope::Operator,
                &text,
                &tool_failures,
                sup.claimed_at,
            )
            .await;
            if !notes.is_empty() {
                let notes = stored_notes(&notes, &settings.tasks.texts);
                result_notes = Some(notes.join("\n"));
            }
            (TaskStatus::Done, Some(text), None)
        }
        Ok(Outcome::Failed(e)) => (TaskStatus::Failed, None, Some(e)),
        // Package S3: a session start, prompt or node call that waited at
        // the send gate is not a failure: the task ends interrupted with a
        // code-owned reason and its step starts again.
        Err(e) if crate::swarm::gate::waits(&e).is_some() => (TaskStatus::Interrupted, None, Some(INTERRUPTED_BY_SEND_GATE.to_string())),
        // A recorded model that could not start: its named reason first
        // (review C2F-02). A failed session start reports its named reason in
        // code-owned English first (ADR-049 package "runner"), then the
        // error chain.
        Err(e) => match e.chain().find_map(|c| c.downcast_ref::<crate::models::RecordedModelUnavailable>()) {
            Some(u) => (TaskStatus::Failed, None, Some(u.to_string())),
            None => (TaskStatus::Failed, None, Some(failure_text(&e))),
        },
    };
    if let Some((ws, record)) = sup.owned.as_mut() {
        record.task.status = status.as_str().into();
        record.task.finished_at = Some(crate::timestamp::now());
        record.task.result = result.clone();
        record.task.error = error.clone();
        record.result_notes = result_notes.clone();
        record.save(ws)?;
    }
    if sup.demoted() {
        return Ok(());
    }
    let publish = async {
        if let Some(notes) = &result_notes {
            set_result_notes(&pool, &task.id, notes).await?;
        }
        finish(&pool, &task.id, status, result.as_deref(), error.as_deref()).await
    }
    .await;
    let done = match publish {
        Err(e) if sup.demoted() && is_read_only(&e) => return Ok(()),
        other => other?,
    };
    if let Some((ws, record)) = sup.owned.as_ref() {
        record.remove(ws)?;
    }
    if done {
        let t = get(&pool, &task.id, &Scope::Operator).await?;
        // A task that waited at the send gate delivers nothing (no alert).
        if error.as_deref() != Some(INTERRUPTED_BY_SEND_GATE) {
            deliver(workspace_root, &pool, &settings.tasks, &t).await;
            if let Err(e) = takeover::notify_session_delivery(settings, &pool, &t).await {
                tracing::warn!(task = t.id, error = %format!("{e:#}"), "tasks: session delivery receipt awaits retry");
            }
        }
    }
    Ok(())
}

#[derive(Debug)]
enum Outcome {
    /// The final text, and the tools whose failed calls in the task's turns
    /// no later success answered (ADR-044).
    Done { text: String, tool_failures: Vec<String> },
    Failed(String),
    /// Another process finished the task (cancel, sweep): stop, write nothing.
    Superseded,
}

/// Cancel, runtime and heartbeat checks, run every second from the claim on
/// — during the session spawn, while the brief is typed, and while the
/// transcript is followed.
struct Supervisor {
    task_id: String,
    pid: u32,
    started: Instant,
    /// Wall-clock time of the claim: the ADR-044 statement check matches
    /// the result's statements with rows recorded since then.
    claimed_at: chrono::DateTime<chrono::Utc>,
    limit: Duration,
    limit_hours: u32,
    last_beat: Instant,
    owned: Option<(PathBuf, OwnedTask)>,
}

pub(crate) const WINDOWLESS_MAX_HOURS: u32 = 12;

impl Supervisor {
    fn cap_windowless(&mut self) {
        self.limit_hours = self.limit_hours.min(WINDOWLESS_MAX_HOURS);
        self.limit = self.limit.min(Duration::from_secs(u64::from(WINDOWLESS_MAX_HOURS) * 3600));
    }

    fn new(cfg: &TasksConfig, task_id: &str, pid: u32) -> Self {
        Self {
            task_id: task_id.to_string(),
            pid,
            started: Instant::now(),
            claimed_at: chrono::Utc::now(),
            limit: Duration::from_secs(cfg.max_runtime_hours.max(1) as u64 * 3600),
            limit_hours: cfg.max_runtime_hours.max(1),
            last_beat: Instant::now(),
            owned: None,
        }
    }

    async fn bind_owner(&mut self, ws: &Path, pool: &SqlitePool) -> Result<()> {
        let mut task = get(pool, &self.task_id, &Scope::Operator).await?;
        anyhow::ensure!(task.status() == TaskStatus::Running && task.runner_pid == Some(i64::from(self.pid)), "worker no longer owns its task");
        let _lock = crate::swarm::state::role_lock(ws)?;
        if task.host.is_none() && !crate::swarm::switch::role_now(ws).acts() {
            task.host = Some(crate::swarm::role::Local::load(ws)?.node);
        }
        let record = OwnedTask { task, result_notes: None };
        record.save(ws)?;
        self.owned = Some((ws.to_path_buf(), record));
        Ok(())
    }

    fn demoted(&self) -> bool {
        self.owned.as_ref().is_some_and(|(ws, _)| !crate::swarm::switch::role_now(ws).acts())
    }

    /// `Some(outcome)` when the worker must stop.
    async fn check(&mut self, pool: &SqlitePool) -> Result<Option<Outcome>> {
        if !self.demoted() {
            let status: Option<String> = sqlx::query_scalar("SELECT status FROM tasks WHERE id = ?1")
                .bind(&self.task_id)
                .fetch_optional(pool)
                .await?;
            if status.as_deref() != Some("running") && !self.demoted() {
                return Ok(Some(Outcome::Superseded));
            }
        }
        if self.started.elapsed() > self.limit {
            tracing::warn!(task = %self.task_id, "tasks: runtime guard hit — stopping the worker");
            if !self.demoted() {
                let event = add_event(
                    pool,
                    &self.task_id,
                    "runtime_guard",
                    &format!("stopped after {} h (tasks.max_runtime_hours)", self.limit_hours),
                )
                .await;
                if let Err(e) = event {
                    if !(is_read_only(&e) && self.demoted()) {
                        return Err(e);
                    }
                }
            }
            return Ok(Some(Outcome::Failed(format!(
                "stopped by the {} h runtime limit",
                self.limit_hours
            ))));
        }
        if self.last_beat.elapsed() >= HEARTBEAT_EVERY {
            self.last_beat = Instant::now();
            if !self.demoted() {
                if let Err(e) = heartbeat(pool, &self.task_id, self.pid).await {
                    if !(is_read_only(&e) && self.demoted()) {
                        return Err(e);
                    }
                }
            }
            if let Some((ws, record)) = self.owned.as_mut() {
                record.task.heartbeat_at = Some(crate::timestamp::now());
                record.save(ws)?;
            }
        }
        Ok(None)
    }
}

/// Side records in the shared ledger are skipped after a worker has lost
/// write admission. Transcript processing and its terminal result continue.
async fn worker_write<T>(
    supervisor: Option<&Supervisor>,
    write: impl std::future::Future<Output = Result<T>>,
) -> Result<()> {
    let demoted = || supervisor.is_some_and(Supervisor::demoted);
    if demoted() {
        return Ok(());
    }
    match write.await {
        Err(e) if is_read_only(&e) && demoted() => Ok(()),
        other => other.map(|_| ()),
    }
}

fn is_read_only(error: &anyhow::Error) -> bool {
    error.chain().any(|e| {
        matches!(e.downcast_ref::<sqlx::Error>(), Some(sqlx::Error::Database(db)) if
            db.code().and_then(|n| n.parse::<i32>().ok()).is_some_and(|n| n & 0xff == 8))
    })
}

/// The session posture of a task worker: the worker prompt, the worker and
/// profile denylists on top of the Settings posture, and the worker markers
/// in the `claude` start environment (`NUCLEUS_SESSION=worker`,
/// `NUCLEUS_TASK_WORKER=<id>`) that the process-tree caller checks read. A
/// local worker and a node daemon (ADR-047) build it with this one function,
/// so a remote session has exactly the posture of a local one.
///
/// `remote_node`: the node daemon's name when it runs the session for the
/// control plane; the worker is told it is not on the control plane.
pub fn worker_profile(
    settings: &Settings,
    workspace_root: &Path,
    workdir: &Path,
    task_id: &str,
    profile: WorkerProfile,
    remote_node: Option<&str>,
) -> SessionProfile {
    worker_profile_as(settings, workspace_root, workdir, task_id, profile, remote_node, None)
}

/// The agent profile a worker runs as (ADR-042): its label and the text
/// appended to its system prompt (an engineer's knowledge, in a data fence).
#[derive(Debug, Clone, Copy)]
pub struct WorkerAgent<'a> {
    pub label: &'a str,
    pub context: Option<&'a str>,
}

/// [`worker_profile`] for a worker that runs as an agent profile (ADR-042):
/// its label, its knowledge in the system prompt, and the file tools denied
/// under `.nucleus/agents/`. A remote worker (ADR-047) never carries one:
/// pipeline tasks run where their clone is.
pub fn worker_profile_as(
    settings: &Settings,
    workspace_root: &Path,
    workdir: &Path,
    task_id: &str,
    profile: WorkerProfile,
    remote_node: Option<&str>,
    agent: Option<WorkerAgent<'_>>,
) -> SessionProfile {
    let ctx = ProfileContext {
        workspace_root: workdir,
        claude: &settings.claude,
        tmux_session: &settings.tasks.tmux_session,
        agent_label: agent.map(|a| a.label).unwrap_or(TASKS_AGENT_LABEL),
    };
    let mut denied = worker_denylist();
    denied.extend(profile.disallowed_tools());
    if agent.is_some() {
        denied.extend(crate::agents::profiles::worker_denied_paths(workspace_root));
    }
    let remote = match remote_node {
        Some(n) => format!("{REMOTE_WORKER_NOTE}{n}.\n"),
        None => String::new(),
    };
    let mut p = SessionProfile::one_shot_agentic(&ctx)
        .system_prompt(format!("{}{remote}", worker_system_prompt(profile, agent.and_then(|a| a.context))))
        .window_name(format!("task-{}", &task_id[..8.min(task_id.len())]))
        .env(crate::proc_tree::ENV_SESSION, crate::proc_tree::SESSION_WORKER)
        .env(crate::caller::ENV_TASK_WORKER, task_id.to_string());
    // A node's worker asks the control plane for approvals through the
    // daemon (ADR-040 on ADR-047): the hook reads this from the process tree.
    if let Some(n) = remote_node {
        p = p.env(crate::proc_tree::ENV_NODE_WORKER, n.to_string());
    }
    // Claude Code's folder trust screen is confirmed only for a folder
    // Nucleus created for its sessions (a run's clone, a profile's question
    // folder); every other working folder fails the start at that screen.
    p.state_root(workspace_root)
        .trust_folder(crate::runner::trust::TrustableFolder::of(settings, workspace_root, workdir))
        .extend_disallowed_tools(denied)
        .sandbox_profile(profile.write_profile())
}

/// Told to a worker that a node daemon runs for the control plane.
const REMOTE_WORKER_NOTE: &str = "\n\nThis session runs on a node, not on the control plane: \
the control plane's databases (reminders, tasks, WhatsApp, work items) and the vault are not \
here, and a write to this machine's copies is lost. Do not schedule reminders or write notes; \
put what the operator should keep in your final message. Node: ";

/// A digest of the worker posture `profile` gets from these settings: the
/// permission mode, the denied and allowed tools, the tool switch and the
/// system prompt (without the remote note). The control plane sends it with
/// a remote start; a node whose digest differs refuses (review L5).
pub fn worker_posture(settings: &Settings, profile: WorkerProfile) -> String {
    use sha2::{Digest, Sha256};
    let probe = "0".repeat(32);
    let ws = Path::new("/");
    let p = worker_profile(settings, ws, ws, &probe, profile, None);
    let spawn = p.spawn_options();
    let mut denied = spawn.disallowed_tools.clone();
    denied.sort();
    denied.dedup();
    let mut allowed = spawn.allowed_tools.clone();
    allowed.sort();
    allowed.dedup();
    let text = format!(
        "posture-v1\n{:?}\n{}\n{}\n{}\n{}",
        spawn.permission_mode,
        denied.join("\u{1f}"),
        allowed.join("\u{1f}"),
        spawn.no_tools,
        spawn.append_system_prompt.as_deref().unwrap_or_default()
    );
    Sha256::digest(text.as_bytes()).iter().map(|b| format!("{b:02x}")).collect()
}

/// A run task records the runner and model chosen at dispatch in its links
/// (ADR-049 C2, `crate::models`): its session starts with exactly those. A
/// task that records a runner this build cannot run is refused with the
/// named reason, never started on another runner. Other tasks keep
/// `profile`.
async fn with_recorded_choice(pool: &SqlitePool, task_id: &str, profile: SessionProfile) -> Result<SessionProfile> {
    let links = choice_links(pool, task_id).await?;
    Ok(match crate::models::recorded(&links)? {
        Some((runner, model)) => profile.runner_and_model(runner, model).provider(links.iter().find(|(k,_)| k == crate::models::PROVIDER_LINK).map(|(_,v)|v.clone())),
        None => profile,
    })
}

/// The choice links of task `task_id`, read only for a pipeline task (the
/// dispatcher's; review C2-03).
async fn choice_links(pool: &SqlitePool, task_id: &str) -> Result<Vec<(String, String)>> {
    Ok(sqlx::query_as(
        "SELECT l.rel, l.target FROM task_links l JOIN tasks t ON t.id = l.task_id
          WHERE l.task_id = ?1 AND t.origin = 'pipeline' AND t.requested_by = 'pipeline' AND l.rel IN (?2, ?3, ?4, ?5)",
    )
    .bind(task_id)
    .bind(crate::work::levels::LEVEL_LINK)
    .bind(crate::models::RUNNER_LINK)
    .bind(crate::models::MODEL_LINK)
    .bind(crate::models::PROVIDER_LINK)
    .fetch_all(pool)
    .await?)
}


/// What a session start records in the task's row (review C2-08, M3): the
/// runner, the model (`default` for the program's default), and whether
/// they are a run task's recorded choice.
fn start_record(profile: &SessionProfile) -> (&'static str, String, bool) {
    let o = profile.spawn_options();
    (o.runner.as_str(), o.model.clone().unwrap_or_else(|| crate::models::DEFAULT_MODEL.into()), o.recorded_choice)
}

/// Read the model that answered from a transcript part (review C2-08, M4):
/// record it once in `tasks.answered_model`; `Ok(None)` when the part names
/// none yet. For a recorded choice (`requested`) another model ends the
/// task at its start (review C2-01).
async fn note_answered(pool: &SqlitePool, task_id: &str, chunk: &str, requested: Option<&str>, sup: Option<&Supervisor>) -> Result<Option<Option<Outcome>>> {
    let Some(m) = answered_model(chunk) else { return Ok(None) };
    worker_write(sup, async {
        sqlx::query("UPDATE tasks SET answered_model = ?2 WHERE id = ?1 AND answered_model IS NULL")
            .bind(task_id)
            .bind(&m)
            .execute(pool)
            .await?;
        anyhow::Ok(())
    }).await?;
    Ok(Some(requested.filter(|r| !crate::models::answered_matches(r, &m)).map(|r| Outcome::Failed(crate::models::differs_text(r, &m)))))
}

/// The model named by the first assistant record in `chunk` (a transcript
/// part), as the usage reader reads it (`usage::claude`).
fn answered_model(chunk: &str) -> Option<String> {
    chunk.lines().find_map(|l| {
        if !l.contains("\"assistant\"") {
            return None;
        }
        let v: serde_json::Value = serde_json::from_str(l).ok()?;
        if v.get("type")?.as_str()? != "assistant" {
            return None;
        }
        v.get("message")?.get("model")?.as_str().filter(|m| !m.is_empty() && !m.starts_with('<')).map(str::to_string)
    })
}

async fn drive_session(
    settings: &Settings,
    workspace_root: &Path,
    pool: &SqlitePool,
    task: &Task,
    sup: &mut Supervisor,
) -> Result<Outcome> {
    let posture = WorkerProfile::parse(&task.profile)
        .with_context(|| format!("task {} has an unknown worker profile {:?}", task.short_id(), task.profile))?;
    // The session's working directory: the task's own (a checkout of
    // another repo, ADR-036) or the workspace root.
    let workdir: PathBuf = match &task.workdir {
        Some(d) => {
            let d = PathBuf::from(d);
            if !d.is_dir() {
                bail!("the task's working directory {} does not exist", d.display());
            }
            d
        }
        None => workspace_root.to_path_buf(),
    };
    // An engineer's question folder must be as Nucleus made it (empty,
    // this user's alone) at every start, not only when the task was
    // created (review H1).
    if workdir.parent().is_some_and(|p| p == crate::runner::trust::question_root(workspace_root)) {
        if let Some(why) = crate::runner::trust::question_folder_problem(&workdir) {
            bail!("question-folder-not-clean: {why}");
        }
    }
    let agent_context: Option<String> =
        sqlx::query_scalar("SELECT agent_context FROM tasks WHERE id = ?1").bind(&task.id).fetch_one(pool).await?;
    let agent = task.agent_label.as_deref().map(|label| WorkerAgent { label, context: agent_context.as_deref() });
    let mut profile = worker_profile_as(settings, workspace_root, &workdir, &task.id, posture, None, agent);
    profile = with_recorded_choice(pool, &task.id, profile).await?;
    let brief = worker_message(task);
    // A runner without a window (ADR-049 C3): one ask, no transcript.
    if !profile.spawn_options().runner.supports(crate::runner::Operation::Window) {
        let runner = profile.spawn_options().runner;
        let mut profile = profile.program(windowless_program(settings, workspace_root, runner).await?);
        for (k, v) in if runner == crate::runner::RunnerId::Codex { crate::runner::codex::windowless_env(&settings.agents.codex_env, settings.swarm.enabled)? } else {Vec::new()} {
            profile = profile.env(k, v);
        }
        return drive_windowless(workspace_root, pool, task, sup, profile, &brief).await;
    }

    // The runner this session starts with, recorded with the session
    // (review P9-06).
    let (runner, model, profile_recorded) = start_record(&profile);
    // Spawn and type the brief under supervision: a cancel, the runtime
    // limit or a lost row stops the setup too, and the heartbeat continues.
    let setup = async {
        let (mut session, _ask) = profile.spawn().await?;
        // The worker follows the session's window and transcript.
        let (tmux_target, transcript_path) = match session.require_window() {
            Ok((t, p)) => (t.to_string(), p.to_string_lossy().to_string()),
            Err(e) => {
                let _ = session.close().await;
                return Err(e);
            }
        };
        let recorded = sqlx::query(
            "UPDATE tasks SET session_id = ?2, tmux_window = ?3, transcript_path = ?4, runner = ?5, model = ?6 WHERE id = ?1",
        )
        .bind(&task.id)
        .bind(session.session_id())
        .bind(tmux_target)
        .bind(transcript_path)
        .bind(runner)
        .bind(&model)
        .execute(pool)
        .await;
        if let Err(e) = recorded {
            let _ = session.close().await;
            return Err(anyhow::Error::from(e));
        }
        match session.submit_typed(&brief).await {
            Ok(offset) => Ok((session, offset)),
            Err(e) => {
                let _ = session.close().await;
                Err(e)
            }
        }
    };
    tokio::pin!(setup);
    let (mut session, offset) = loop {
        tokio::select! {
            r = &mut setup => break r?,
            _ = tokio::time::sleep(Duration::from_secs(1)) => {
                if let Some(o) = sup.check(pool).await? {
                    // Dropping the setup future abandons the half-built
                    // session; its window is found by name and killed.
                    let t = get(pool, &task.id, &Scope::Operator).await?;
                    kill_task_windows(&settings.tasks.tmux_session, &t).await;
                    return Ok(o);
                }
            }
        }
    };

    // A recorded choice's model is checked against the model that answers
    // (review C2-01).
    let requested = profile_recorded.then_some(model.as_str());
    let result = follow(workspace_root, pool, task, sup, &mut session, offset, requested).await;
    let _ = session.close().await;
    result
}

/// Most characters of a windowless run's result stored as the task's result
/// (ADR-049 C3); a longer answer is cut at the end with a code-owned note.
pub const WINDOWLESS_RESULT_MAX_CHARS: usize = 60_000;

/// The record of a windowless run's process group (`<task>.command` under
/// `memory/logs/tasks/`): the sweep ends the group from it when the worker
/// died (ADR-049 C3, the P11 rule).
pub fn run_group_record(workspace_root: &Path, task_id: &str) -> PathBuf {
    crate::sandbox::command::CommandRecord::path(&workspace_root.join("memory/logs/tasks").join(task_id))
}

/// End the process group of task `task_id`'s windowless run from the
/// record in its row (review C3-05): the group only when its leader still
/// carries the run's marker, and every process with the marker.
pub async fn end_task_group(pool: &SqlitePool, task_id: &str) -> usize {
    let line: Option<String> = sqlx::query_scalar("SELECT run_group FROM tasks WHERE id = ?1").bind(task_id).fetch_optional(pool).await.ok().flatten().flatten();
    line.as_deref().and_then(crate::sandbox::command::CommandRecord::from_line).map(|r| crate::sandbox::command::end_marked_stored(&r)).unwrap_or(0)
}

/// End the process group of task `task_id`'s windowless run on a node from
/// the node's own record file, and remove the record (ADR-049 C3).
pub fn end_run_group(workspace_root: &Path, task_id: &str) -> usize {
    let path = run_group_record(workspace_root, task_id);
    let n = crate::sandbox::command::read_record(&path).map(|r| crate::sandbox::command::end_marked(&r)).unwrap_or(0);
    let _ = std::fs::remove_file(&path);
    n
}

/// The pinned program a windowless runner starts (ADR-049 C3, ruling
/// D3.1): Codex from its recorded agent pin, or the third runner from
/// its canonical settings pin. The latter refuses unsupported platforms
/// before validating the pin.
pub async fn windowless_program(settings: &Settings, workspace_root: &Path, runner: crate::runner::RunnerId) -> Result<crate::runner::Program> {
    match runner {
        crate::runner::RunnerId::Codex => {
            let learner = crate::skill_learner::open(workspace_root).await?;
            let p = crate::runner::codex::pinned(&learner, &settings.agents.codex_bin).await;
            learner.close().await;
            p
        }
        crate::runner::RunnerId::OpenCode => {
            if let Some(why)=crate::runner::opencode::platform_refusal(std::env::consts::OS) {bail!(why);}
            crate::runner::opencode::pinned(&settings.agents)
        }
        crate::runner::RunnerId::ClaudeCode => bail!("Claude Code has a window"),
    }
}

/// A runner process's private folder (`memory/runner-private/<random>`,
/// mode 0700; review C3-03): its temporary folder and its Codex home.
/// Removed with the value.
pub struct RunnerPrivate(pub PathBuf);

impl Drop for RunnerPrivate {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// The login file of the program, in the starting process's Codex home
/// (`CODEX_HOME`, default `~/.codex`), when it is a regular file.
fn codex_login_file() -> Option<PathBuf> {
    let home = std::env::var_os("CODEX_HOME").map(PathBuf::from).or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".codex")))?;
    let f = home.join("auth.json").canonicalize().ok()?;
    std::fs::symlink_metadata(&f).ok().filter(|m| m.is_file()).map(|_| f)
}

/// The sandbox of a runner process without a window (review C3-03):
/// `workdir` (the clone) and a new private folder writable; the program's
/// installation folder readable; a Codex home inside the private folder
/// with a configuration written here (no MCP servers, no hooks, no
/// approvals: the operator's own Codex configuration is not read) and the
/// login made readable, read-only, without a copy (macOS: a symbolic link
/// to the file, which the profile lets the run read; Linux: a read-only
/// bind of the file).
pub fn runner_sandbox(
    workspace_root: &Path,
    workdir: &Path,
    program: &Path,
    model: Option<&str>,
    checkout_read_only: bool,
    use_login_file: bool,
) -> Result<(crate::sandbox::command::RunnerSandbox, RunnerPrivate)> {
    use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
    // Review C3F-01 (a): on macOS only with the operator's setting.
    if cfg!(target_os = "macos") && !crate::config::windowless_runners_on_macos(workspace_root) {
        bail!(
            "task-runner-platform: a windowless runner on macOS can reach the service manager from inside the command sandbox; \
             it runs only with [agents] windowless_runners_on_macos = true"
        );
    }
    let program = program.canonicalize().unwrap_or_else(|_| program.to_path_buf());
    // Review C3F-03: the readable program folder is the program's own
    // canonical folder, refused when it is the home folder, an ancestor of
    // the workspace, or contains a place no sandboxed process may read.
    let program_dir = program.parent().map(Path::to_path_buf).context("the program has no folder")?;
    program_dir_refusal(workspace_root, &program_dir).map_or(Ok(()), |why| Err(anyhow::anyhow!("task-runner-program-folder: {why}")))?;
    let base = workspace_root.join(crate::sandbox::RUNNER_PRIVATE_DIR);
    std::fs::DirBuilder::new().recursive(true).mode(0o700).create(&base)?;
    let dir = base.join(uuid::Uuid::new_v4().simple().to_string());
    std::fs::DirBuilder::new().mode(0o700).create(&dir)?;
    let private = RunnerPrivate(dir.canonicalize()?);
    let home = private.0.join(crate::runner::codex::CODEX_HOME_DIR);
    for d in [private.0.join("tmp"), home.clone()] {
        std::fs::DirBuilder::new().mode(0o700).create(&d)?;
    }
    let checkout = workdir.canonicalize()?;
    let mut config = String::from("# Written by Nucleus for one run (ADR-049 C3 fix round): no MCP servers, no hooks.\napproval_policy = \"never\"\n");
    if let Some(m) = model {
        config.push_str(&format!("model = {}\n", toml::Value::String(m.to_string())));
    }
    // Review C3F-04: the working folder is an untrusted project, so the
    // program skips its project `.codex/` layers (configuration, hooks,
    // rules).
    config.push_str(&format!("\n[projects.{}]\ntrust_level = \"untrusted\"\n", toml::Value::String(checkout.to_string_lossy().into_owned())));
    std::fs::write(home.join("config.toml"), config)?;
    std::fs::set_permissions(home.join("config.toml"), std::fs::Permissions::from_mode(0o600))?;
    let mut ro_files = Vec::new();
    if let Some(login) = use_login_file.then(codex_login_file).flatten() {
        let dst = home.join("auth.json");
        if cfg!(target_os = "macos") {
            std::os::unix::fs::symlink(&login, &dst)?;
        } else {
            std::fs::write(&dst, b"")?;
        }
        ro_files.push((login, dst));
    }
    // A read-only run (a lead or a reviewer) reads the whole clone and writes
    // none of it (C3F-02; the coordinator's ruling at the take-in of the
    // join branch: its instruction files stay readable).
    let deny_read = runner_secret_dirs(workspace_root, &checkout)?;
    let rs = crate::sandbox::command::RunnerSandbox { checkout, private: private.0.clone(), reads: vec![program_dir], ro_files, deny_read, checkout_read_only };
    Ok((rs, private))
}

pub(crate) fn runner_secret_dirs(workspace_root: &Path, checkout: &Path) -> Result<Vec<PathBuf>> {
    #[derive(Deserialize)]
    struct ApprovalSettings {
        #[serde(default)]
        approvals: crate::config::ApprovalsConfig,
    }
    let mut approvals = match std::fs::read_to_string(workspace_root.join("nucleus.toml")) {
        Ok(text) => toml::from_str::<ApprovalSettings>(&text)?.approvals,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Default::default(),
        Err(e) => return Err(e.into()),
    };
    crate::approvals::seal::overlay(&mut approvals);
    let protected = crate::approvals::seal::Protected::for_workspace(workspace_root, &approvals);
    let home = std::env::var_os("HOME").map(PathBuf::from).unwrap_or_default();
    let workspace_secrets = [".env", "nucleus.toml", ".nucleus", "claude-config"].map(|path| workspace_root.join(path));
    let mut denied: Vec<_> = protected.secret_dirs.iter().cloned()
        .chain(workspace_secrets)
        .chain(crate::sandbox::command::runner_credentials(&home))
        .filter_map(|path| {
            let path = path.canonicalize().ok()?;
            path.starts_with(checkout).then_some(path)
        }).collect();
    denied.sort();
    denied.dedup();
    let mut masks = Vec::<PathBuf>::new();
    for path in denied {
        if !masks.iter().any(|parent| path.starts_with(parent)) {
            masks.push(path);
        }
    }
    anyhow::ensure!(!masks.iter().any(|path| path == checkout), "the runner checkout is an approvals secret directory");
    Ok(masks)
}

/// Why `dir` may not be a runner's readable program folder (review C3F-03).
pub fn program_dir_refusal(workspace_root: &Path, dir: &Path) -> Option<String> {
    let home = std::env::var_os("HOME").map(PathBuf::from).unwrap_or_default();
    let canon = |p: &Path| p.canonicalize().unwrap_or_else(|_| p.to_path_buf());
    let (dir, ws, home_c) = (canon(dir), canon(workspace_root), canon(&home));
    if dir == Path::new("/") {
        return Some("the program is at the root folder".into());
    }
    if !home.as_os_str().is_empty() && dir == home_c {
        return Some(format!("{} is the home folder", dir.display()));
    }
    if ws.starts_with(&dir) {
        return Some(format!("{} contains the workspace", dir.display()));
    }
    for f in crate::sandbox::command::runner_credentials(&home_c) {
        let protected = canon(&f);
        if protected.starts_with(&dir) || dir.starts_with(&protected) {
            return Some(format!("{} overlaps the protected path {}", dir.display(), f.display()));
        }
    }
    None
}


/// How a windowless run's answer or error becomes the task's outcome
/// (ADR-049 C3): a limit or login message of the program, from the closed
/// lists of [`crate::runner::codex::ProgramStop`], is a named reason and
/// never a result; a result is bounded and stored as text.
pub(crate) fn windowless_result(answer: Result<String>, model: Option<&str>) -> std::result::Result<String, String> {
    match windowless_outcome(answer, model) {
        Outcome::Done { text, .. } => Ok(text),
        Outcome::Failed(why) => Err(why),
        Outcome::Superseded => Err("task-runner-failed: superseded".into()),
    }
}

fn windowless_outcome(answer: Result<String>, model: Option<&str>) -> Outcome {
    use crate::runner::codex::{says_model_unavailable, CodexRunError, ProgramStop};
    match answer {
        // An answer is a result: the program's messages are read only from
        // a failed run's standard error (review C3-06).
        Ok(text) => {
            let n = text.chars().count();
            let text = if n > WINDOWLESS_RESULT_MAX_CHARS {
                let cut: String = text.chars().take(WINDOWLESS_RESULT_MAX_CHARS).collect();
                format!("{cut}\n\n[Nucleus: the result was cut at {WINDOWLESS_RESULT_MAX_CHARS} of {n} characters]")
            } else {
                text
            };
            Outcome::Done { text, tool_failures: Vec::new() }
        }
        Err(e) => {
            let program = e.chain().find_map(|c| c.downcast_ref::<CodexRunError>()).cloned();
            match program {
                Some(CodexRunError::Exited { output, .. }) | Some(CodexRunError::NoAnswer { output }) if says_model_unavailable(&output) => {
                    Outcome::Failed(crate::models::unavailable_text(model))
                }
                Some(CodexRunError::Exited { output, .. }) | Some(CodexRunError::NoAnswer { output }) if ProgramStop::of(&output).is_some() => {
                    Outcome::Failed(ProgramStop::of(&output).map(ProgramStop::reason).unwrap_or_default().to_string())
                }
                Some(CodexRunError::TimedOut { secs }) => {
                    Outcome::Failed(format!("task-runner-time-limit: the run did not end within the task's runtime limit ({secs} s)"))
                }
                Some(other) => Outcome::Failed(format!("task-runner-failed: {other}")),
                None => Outcome::Failed(failure_text(&e)),
            }
        }
    }
}

/// A task whose recorded runner has no window (ADR-049 C3): the session
/// starts with the pinned program; the brief goes in as the run's one
/// prompt (on the program's standard input, never on a command line);
/// the answer, bounded, is the result. Cancel and the runtime limit stop
/// the run and end its whole process group (and every process with its
/// marker); a run ended by the limit records `task-runner-time-limit`.
/// The heartbeat goes on from the supervisor while the run works.
async fn drive_windowless(
    workspace_root: &Path,
    pool: &SqlitePool,
    task: &Task,
    sup: &mut Supervisor,
    profile: SessionProfile,
    brief: &str,
) -> Result<Outcome> {
    sup.cap_windowless();
    let (runner_name, model, _) = start_record(&profile);
    // Inside Nucleus's own command sandbox (review C3-03).
    let program = profile.spawn_options().program.as_ref().map(|p| p.path.clone()).unwrap_or_else(|| PathBuf::from(crate::runner::codex::DEFAULT_BIN));
    let workdir = profile.spawn_options().workspace_root.clone();
    let read_only = !crate::runner::codex::writes_checkout(profile.spawn_options());
    // A runner this machine cannot start is refused with its code-owned
    // prefix first (`models::RUNNER_REFUSALS`): the choice is skipped, the
    // item counts no attempt.
    let refused = |e: &anyhow::Error| {
        let text = format!("{e:#}");
        crate::models::RUNNER_REFUSALS.iter().find_map(|p| text.find(p).map(|i| text[i..].to_string()))
    };
    let (rs, private) = match if profile.spawn_options().runner == crate::runner::RunnerId::OpenCode {
        crate::runner::opencode::sandbox(profile.spawn_options())
    } else {
        let (swarm, _, _) = crate::config::load_swarm(workspace_root)?;
        let use_login = !swarm.enabled || !profile.spawn_options().env.iter().any(|(key, _)| crate::runner::codex::provider_key(key));
        runner_sandbox(workspace_root, &workdir, &program, profile.spawn_options().model.as_deref(), read_only, use_login)
    } {
        Ok(x) => x,
        Err(e) => return refused(&e).map(Outcome::Failed).ok_or(e),
    };
    let profile = profile.runner_sandbox(rs);
    let (mut session, _) = match profile.spawn().await {
        Ok(x) => x,
        Err(e) => return refused(&e).map(Outcome::Failed).ok_or(e),
    };
    let recorded = sqlx::query("UPDATE tasks SET session_id = ?2, runner = ?3, model = ?4, run_group = ?5 WHERE id = ?1")
        .bind(&task.id)
        .bind(session.session_id())
        .bind(runner_name)
        .bind(&model)
        .bind(session.run_group().map(|g| g.to_line()))
        .execute(pool)
        .await;
    if let Err(e) = recorded {
        let _ = session.close().await;
        return Err(e.into());
    }
    worker_write(Some(sup), add_event(pool, &task.id, "windowless_run", &format!("{runner_name} run started; the brief went in on its standard input"))).await?;
    let max_wait = sup.limit.saturating_sub(sup.started.elapsed()).max(Duration::from_secs(1));
    let opts = crate::claude_session::AskOptions { max_wait, quiescent_window: Duration::from_secs(0), await_turn_complete: true };
    let outcome = {
        let ask = session.ask(brief, opts);
        tokio::pin!(ask);
        loop {
            tokio::select! {
                r = &mut ask => break windowless_outcome(r, Some(model.as_str())),
                _ = tokio::time::sleep(Duration::from_secs(1)) => {
                    if let Some(o) = sup.check(pool).await? {
                        // Cancel or the runtime limit: the run stops below.
                        break match o {
                            Outcome::Failed(why) => Outcome::Failed(format!("task-runner-time-limit: {why}")),
                            other => other,
                        };
                    }
                }
            }
        }
    };
    // The run's process and its whole group end, whatever ended it.
    let _ = session.close().await;
    end_task_group(pool, &task.id).await;
    // Only the run's usage lines are kept (review C3-07); the private
    // folder, with the rest of the program's log, goes.
    if let Err(e) = crate::usage::codex::keep_usage_lines(&private.0.join(crate::runner::codex::CODEX_HOME_DIR).join("sessions"), &workspace_root.join(crate::usage::codex::RUN_USAGE_DIR)) {
        tracing::warn!(task = task.short_id(), err = %format!("{e:#}"), "tasks: keeping the run's usage lines failed");
    }
    drop(private);
    Ok(outcome)
}

/// A failed task's error text: a failed session start's named reason in
/// code-owned English first (ADR-049 package "runner"), then the chain.
fn failure_text(e: &anyhow::Error) -> String {
    match crate::runner::start_failure_notice(e) {
        Some(notice) => format!("{notice}\n{e:#}"),
        None => format!("{e:#}"),
    }
}

/// Adds the tool names of `new` to `failures`, each once (ADR-044).
fn collect_failures<'a>(failures: &mut Vec<String>, new: impl Iterator<Item = &'a String>) {
    for f in new {
        if !failures.contains(f) {
            failures.push(f.clone());
        }
    }
}

// ── nodes (ADR-047) ─────────────────────────────────────────────────────

/// How long a remote worker tolerates a node that does not answer before
/// the task fails.
const REMOTE_UNREACHABLE_LIMIT: Duration = Duration::from_secs(120);
/// How often a remote worker reads the node's transcript.
const REMOTE_POLL: Duration = Duration::from_secs(1);

/// Decide where a claimed task runs and record it. `None`: this machine.
///
/// With `[nodes] enabled = false` every task runs here and nothing is
/// recorded; a pinned task or one with requirements other than the control
/// plane's fails (it was created while nodes were on). A task with a
/// working directory runs here, where that directory is, and only if this
/// machine meets its requirements. A task with no requirement and no pin
/// runs here, on the control plane (review H1: a task never leaves the
/// control plane unless it opts in), and so does one that needs only the
/// control plane (`needs:db`, `needs:vault`). Otherwise the reports of this
/// machine and of every configured peer that answers go to
/// [`crate::node::placement::place`].
async fn place_task(
    settings: &Settings,
    pool: &SqlitePool,
    task: &Task,
) -> Result<Option<crate::node::client::NodeClient>> {
    let cfg = &settings.nodes;
    // Clients are built only when placement can use them: a task that opts
    // out of the control plane by a pin elsewhere or a requirement of its own.
    let opts_out = task.host_pin.as_deref().is_some_and(|p| p != cfg.name)
        || task
            .requirements
            .as_deref()
            .and_then(|j| serde_json::from_str::<crate::node::placement::Requirements>(j).ok())
            .is_some_and(|r| !r.only_control_plane());
    let wants_peers = cfg.enabled && (task.workdir.is_none() || remote_workdir(cfg, task)) && !cfg.peers.is_empty() && opts_out;
    let clients = if wants_peers { crate::node::client::clients(settings) } else { Ok(Vec::new()) };
    place_with(cfg, pool, task, clients).await
}

/// The task's working directory is a folder on another node: it has a
/// working directory and a pin to a node that is not this machine
/// (ADR-049 §3.2: an item's clone made on that node).
pub fn remote_workdir(cfg: &crate::config::NodesConfig, task: &Task) -> bool {
    task.workdir.is_some() && task.host_pin.as_deref().is_some_and(|p| p != cfg.name)
}

/// This machine's report as the control plane for the work pipeline's
/// placement of an item (ADR-049 P8): the tasks queued or running here count
/// as used session slots.
pub async fn control_plane_report(cfg: &crate::config::NodesConfig, pool: &SqlitePool) -> Result<crate::node::capabilities::Capabilities> {
    let here_tasks: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM tasks WHERE status IN ('queued', 'running') AND (host IS NULL OR host = ?1)")
            .bind(&cfg.name)
            .fetch_one(pool)
            .await?;
    let cfg = cfg.clone();
    let mut here = tokio::task::spawn_blocking(move || crate::node::capabilities::detect(&cfg, here_tasks as u32)).await?;
    here.control_plane = true;
    here.vault = true;
    Ok(here)
}

/// Tasks queued or running on `node` (placement counts them as used slots
/// besides the sessions the node reports).
pub async fn tasks_on_node(pool: &SqlitePool, node: &str) -> Result<u32> {
    let n: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM tasks WHERE status IN ('queued', 'running') AND host = ?1")
        .bind(node)
        .fetch_one(pool)
        .await?;
    Ok(n as u32)
}

/// A queued task pinned to `node` whose working folder is on that node
/// (ADR-049 P8): record `node` as its host before it starts, so the signer
/// broker can bind the node requests that make its folder to it, and set
/// the folder once the node has reserved it. Only while the task is queued
/// and pinned to that node.
pub async fn set_queued_remote(pool: &SqlitePool, id: &str, node: &str, workdir: Option<&Path>) -> Result<bool> {
    if let Some(w) = workdir {
        if !w.is_absolute() || w.components().any(|c| matches!(c, std::path::Component::ParentDir)) {
            bail!("the task's working directory {} is not an absolute path without ..", w.display());
        }
    }
    let done = sqlx::query(
        "UPDATE tasks SET host = ?2, workdir = COALESCE(?3, workdir), heartbeat_at = ?4
          WHERE id = ?1 AND status = 'queued' AND host_pin = ?2",
    )
    .bind(id)
    .bind(node)
    .bind(workdir.map(|w| w.to_string_lossy().into_owned()))
    .bind(crate::timestamp::now())
    .execute(pool)
    .await?
    .rows_affected()
        == 1;
    Ok(done)
}

/// Keep a queued task from being swept as interrupted while its folder is
/// prepared on a node (the sweep reads `heartbeat_at`).
pub async fn touch_queued(pool: &SqlitePool, id: &str) -> Result<()> {
    sqlx::query("UPDATE tasks SET heartbeat_at = ?2 WHERE id = ?1 AND status = 'queued'")
        .bind(id)
        .bind(crate::timestamp::now())
        .execute(pool)
        .await?;
    Ok(())
}

/// This machine's report, as the control plane: it alone holds the
/// databases and (until the §5 sync gate) a current vault.
async fn local_report(cfg: &crate::config::NodesConfig, pool: &SqlitePool, task: &Task) -> Result<crate::node::capabilities::Capabilities> {
    let running_here: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM tasks WHERE status = 'running' AND id != ?1 AND (host IS NULL OR host = ?2)",
    )
    .bind(&task.id)
    .bind(&cfg.name)
    .fetch_one(pool)
    .await?;
    let cfg = cfg.clone();
    let mut here =
        tokio::task::spawn_blocking(move || crate::node::capabilities::detect(&cfg, running_here as u32)).await?;
    here.control_plane = true;
    here.vault = true;
    Ok(here)
}

/// [`place_task`] with the peer clients given (tests pass clients of a
/// daemon on 127.0.0.1 with a fake tailnet identity).
async fn place_with(
    cfg: &crate::config::NodesConfig,
    pool: &SqlitePool,
    task: &Task,
    clients: Result<Vec<crate::node::client::NodeClient>>,
) -> Result<Option<crate::node::client::NodeClient>> {
    use crate::node::placement::{self, Requirements};
    let reqs: Requirements = match task.requirements.as_deref() {
        Some(j) => serde_json::from_str(j).context("the task's stored requirements")?,
        None => Requirements::default(),
    };
    if !cfg.enabled {
        // This machine is the control plane: needs:db / needs:vault are met.
        if task.host_pin.is_some() || !reqs.only_control_plane() {
            bail!("the task is pinned to a node or has requirements, but [nodes] enabled is false in nucleus.toml");
        }
        return Ok(None);
    }
    let local = cfg.name.clone();
    let pin = task.host_pin.as_deref();
    // A working directory on another node: the task runs there or not at
    // all (the general path below with the pin; a pin never falls back to
    // another machine).
    if task.workdir.is_some() && !remote_workdir(cfg, task) {
        // Its requirements still hold (review L4): this machine must meet them.
        if !reqs.is_empty() {
            let missing = reqs.missing(&local_report(cfg, pool, task).await?);
            if !missing.is_empty() {
                bail!(
                    "the task's working directory is on this machine ({local}), which lacks: {}",
                    missing.join(", ")
                );
            }
        }
        record_host(pool, task, &local, "its working directory is on this machine").await?;
        return Ok(None);
    }
    if pin.is_none_or(|p| p == local) && reqs.only_control_plane() {
        let reason = if pin.is_some() {
            "pinned to the control plane"
        } else if reqs.is_empty() {
            "no requirement and no pin: the control plane (ADR-047 default)"
        } else {
            "it needs the control plane's databases or vault"
        };
        record_host(pool, task, &local, reason).await?;
        return Ok(None);
    }
    let mut candidates = vec![local_report(cfg, pool, task).await?];
    let mut unreachable: Vec<String> = Vec::new();
    let peers: Vec<_> = cfg.peers.iter().filter(|p| p.name != local).map(|p| p.name.clone()).collect();
    let clients = match clients {
        Ok(c) => c.into_iter().filter(|c| c.node() != local).collect::<Vec<_>>(),
        Err(e) => {
            tracing::warn!(err = %format!("{e:#}"), "tasks: node clients unavailable; placing on this machine only");
            add_event(pool, &task.id, "placement", &format!("node clients unavailable: {e:#}")).await?;
            unreachable.extend(peers);
            Vec::new()
        }
    };
    let reports = futures::future::join_all(clients.iter().map(|c| c.capabilities())).await;
    for (c, r) in clients.iter().zip(reports) {
        match r {
            // ADR-049 §6 step 2: only a node of this instance's kind (test or
            // live) is a candidate.
            Ok(caps) if crate::node::client::check_same_instance(c.node(), cfg.test_instance, &caps).is_err() => {
                let e = crate::node::client::check_same_instance(c.node(), cfg.test_instance, &caps).unwrap_err();
                tracing::warn!(node = c.node(), err = %format!("{e:#}"), "tasks: node of the other instance kind is not used");
                add_event(pool, &task.id, "placement", &format!("{e:#}")).await?;
                unreachable.push(c.node().to_string());
            }
            Ok(caps) => candidates.push(caps),
            Err(e) => {
                tracing::warn!(node = c.node(), err = %format!("{e:#}"), "tasks: node did not answer");
                unreachable.push(c.node().to_string());
            }
        }
    }
    let chosen = placement::place(&reqs, &candidates, pin, &unreachable)?;
    if chosen.node == local {
        record_host(pool, task, &local, &chosen.reason).await?;
        return Ok(None);
    }
    // Never a silent run here (review L4): the chosen node must have a client.
    let Some(client) = clients.iter().find(|c| c.node() == chosen.node) else {
        bail!("node {} was chosen but this machine has no client for it", chosen.node);
    };
    record_host(pool, task, &chosen.node, &chosen.reason).await?;
    Ok(Some(client.for_task(&task.id)))
}

async fn record_host(pool: &SqlitePool, task: &Task, node: &str, reason: &str) -> Result<()> {
    sqlx::query("UPDATE tasks SET host = ?2 WHERE id = ?1 AND status = 'running'")
        .bind(&task.id)
        .bind(node)
        .execute(pool)
        .await?;
    add_event(pool, &task.id, "placed", &format!("runs on {node}: {reason}")).await
}

/// Close the node sessions of tasks the sweep interrupted (review L9): the
/// local window cleanup cannot reach a window on another machine, and the
/// node would otherwise keep it until its orphan reaper fires.
pub async fn close_remote_sessions(settings: &Settings, tasks: &[Task]) {
    let remote: Vec<&Task> = tasks
        .iter()
        .filter(|t| t.session_id.is_some() && t.host.as_deref().is_some_and(|h| h != settings.nodes.name))
        .collect();
    if remote.is_empty() || !settings.nodes.enabled {
        return;
    }
    match crate::node::client::clients(settings) {
        Ok(clients) => {
            close_remote_with(&clients, &remote).await;
        }
        Err(e) => tracing::warn!(err = %format!("{e:#}"), "tasks: cannot close remote sessions of interrupted tasks"),
    }
}

/// [`close_remote_sessions`] with the clients given. Returns how many closed.
async fn close_remote_with(clients: &[crate::node::client::NodeClient], tasks: &[&Task]) -> usize {
    let mut closed = 0;
    for t in tasks {
        let (Some(host), Some(sid)) = (t.host.as_deref(), t.session_id.as_deref()) else { continue };
        let Some(c) = clients.iter().find(|c| c.node() == host) else { continue };
        match tokio::time::timeout(Duration::from_secs(20), c.for_task(&t.id).close(sid)).await {
            Ok(Ok(())) => closed += 1,
            Ok(Err(e)) => tracing::warn!(task = t.short_id(), err = %format!("{e:#}"), "tasks: closing a remote session failed"),
            Err(_) => tracing::warn!(task = t.short_id(), "tasks: closing a remote session timed out"),
        }
    }
    closed
}

/// Run the task in a worker session on another node: the node starts it
/// with the same posture as [`drive_session`], the brief is typed through
/// the node, and its transcript comes back here, into
/// `memory/logs/tasks/<id>.transcript.jsonl`, which the task records as its
/// transcript.
async fn drive_remote(
    workspace_root: &Path,
    pool: &SqlitePool,
    task: &Task,
    sup: &mut Supervisor,
    client: &crate::node::client::NodeClient,
    posture: String,
    approvals: &RemoteApprovals,
) -> Result<Outcome> {
    let node = client.node().to_string();
    let copy = workspace_root.join("memory/logs/tasks").join(format!("{}.transcript.jsonl", task.id));
    if let Some(dir) = copy.parent() {
        tokio::fs::create_dir_all(dir).await?;
    }
    let brief = worker_message(task);
    // The recorded choice goes to the node (ADR-049 C3): it starts exactly
    // it or refuses with `task-choice-on-node:`. Placement sends a
    // non-default choice only to a node that reports its runner.
    let links = choice_links(pool, &task.id).await?;
    let (runner, model) = match crate::models::recorded(&links)? {
        Some((r, m)) => (Some(r), m),
        None => (None, None),
    };
    let windowless = runner.is_some_and(|r| !r.supports(crate::runner::Operation::Window));
    // A task with a working directory reaches a node only when that folder
    // is on the node (`remote_workdir`); the node checks it against its
    // `[nodes] workdir_roots`.
    let req = crate::node::SpawnWorker {
        task_id: task.id.clone(),
        profile: task.profile.clone(),
        workdir: task.workdir.clone(),
        posture,
        runner: runner.map(|r| r.as_str().to_string()),
        model: model.clone(),
        provider: links.iter().find(|(k,_)|k==crate::models::PROVIDER_LINK).map(|(_,v)|v.clone()),
    };
    let adoption = sup.owned.as_ref().map(|_| crate::node::AdoptionTask::from(task));
    let setup = async {
        let s = client.spawn_worker_with_adoption(&req, adoption).await?;
        let recorded = sqlx::query(
            "UPDATE tasks SET session_id = ?2, tmux_window = ?3, transcript_path = ?4 WHERE id = ?1",
        )
        .bind(&task.id)
        .bind(&s.session_id)
        .bind(format!("{node}:{}", s.tmux_target))
        .bind(copy.to_string_lossy().to_string())
        .execute(pool)
        .await;
        if let Err(e) = recorded {
            let _ = client.close(&s.session_id).await;
            return Err(anyhow::Error::from(e));
        }
        match client.submit(&s.session_id, &brief).await {
            Ok(offset) => Ok((s.session_id, offset)),
            Err(e) => {
                let _ = client.close(&s.session_id).await;
                Err(e)
            }
        }
    };
    tokio::pin!(setup);
    let (sid, offset) = loop {
        tokio::select! {
            r = &mut setup => match r {
                Ok(v) => break v,
                // The node refused the recorded choice (ADR-049 C3): its
                // code-owned reason, from where it starts, so the pipeline
                // reads it as not an attempt.
                Err(e) => {
                    let t = format!("{e:#}");
                    if let Some(i) = t.find(crate::models::CHOICE_ON_NODE) {
                        return Ok(Outcome::Failed(clip(&t[i..], 600)));
                    }
                    return Err(e);
                }
            },
            _ = tokio::time::sleep(Duration::from_secs(1)) => {
                // A session the node started before the setup was dropped
                // is closed by the node once nobody reads it.
                if let Some(o) = sup.check(pool).await? {
                    return Ok(o);
                }
            }
        }
    };
    add_event(pool, &task.id, "progress", &format!("worker session {sid} started on node {node}")).await?;
    if let Some(r) = runner {
        let _ = sqlx::query("UPDATE tasks SET runner = ?2, model = ?3 WHERE id = ?1")
            .bind(&task.id)
            .bind(r.as_str())
            .bind(model.as_deref().unwrap_or(crate::models::DEFAULT_MODEL))
            .execute(pool)
            .await;
    }
    let result = if windowless {
        follow_remote_windowless(pool, sup, client, &sid).await
    } else {
        follow_remote(workspace_root, approvals, pool, task, sup, client, &sid, offset, &copy).await
    };
    if let Err(e) = client.close(&sid).await {
        tracing::warn!(node = %node, session = %sid, err = %format!("{e:#}"), "tasks: closing the remote session failed");
    }
    result
}

/// Follow a windowless run on a node (ADR-049 C3): its state every
/// [`REMOTE_POLL`] until it is done or failed; cancel and the runtime limit
/// close the session, which ends the run's process group on the node. A
/// node that does not answer for [`REMOTE_UNREACHABLE_LIMIT`] fails the task.
async fn follow_remote_windowless(
    pool: &SqlitePool,
    sup: &mut Supervisor,
    client: &crate::node::client::NodeClient,
    sid: &str,
) -> Result<Outcome> {
    let mut failing_since: Option<Instant> = None;
    loop {
        match client.run_result(sid).await {
            Ok(r) => {
                failing_since = None;
                match r.state.as_str() {
                    "done" => return Ok(Outcome::Done { text: r.text.unwrap_or_default(), tool_failures: Vec::new() }),
                    "failed" => return Ok(Outcome::Failed(r.text.unwrap_or_else(|| "task-runner-failed: the node gave no reason".into()))),
                    _ => {}
                }
            }
            Err(e) => {
                let since = *failing_since.get_or_insert_with(Instant::now);
                if since.elapsed() > REMOTE_UNREACHABLE_LIMIT {
                    return Ok(Outcome::Failed(format!("the node stopped answering for the run: {e:#}")));
                }
            }
        }
        if let Some(o) = sup.check(pool).await? {
            return Ok(match o {
                Outcome::Failed(why) => Outcome::Failed(format!("task-runner-time-limit: {why}")),
                other => other,
            });
        }

        tokio::time::sleep(REMOTE_POLL).await;
    }
}

/// The control plane's approval settings, for a remote task's requests.
#[derive(Debug, Clone, Default)]
pub struct RemoteApprovals {
    pub cfg: crate::config::ApprovalsConfig,
    pub public_url: Option<String>,
}

#[allow(clippy::too_many_arguments)]
async fn follow_remote(
    workspace_root: &Path,
    approvals: &RemoteApprovals,
    pool: &SqlitePool,
    task: &Task,
    sup: &mut Supervisor,
    client: &crate::node::client::NodeClient,
    sid: &str,
    mut offset: u64,
    copy: &Path,
) -> Result<Outcome> {
    use tokio::io::AsyncWriteExt;
    // Owner-only, like the transcripts it copies (review L8).
    let mut out = tokio::fs::OpenOptions::new().create(true).append(true).mode(0o600).open(copy).await?;
    {
        use std::os::unix::fs::PermissionsExt;
        tokio::fs::set_permissions(copy, std::fs::Permissions::from_mode(0o600)).await?;
    }
    let mut tracker = TurnTracker::new();
    let mut turns = Turns::new(sid);
    // A recorded model's first-turn "model unavailable" (review C2F-01).
    turns.recorded = match crate::models::recorded(&choice_links(pool, &task.id).await?)? {
        Some((_, m)) => Some(m.unwrap_or_else(|| crate::models::DEFAULT_MODEL.into())),
        None => None,
    };
    let mut failing_since: Option<Instant> = None;
    loop {
        match client.transcript(sid, offset).await {
            Ok(c) => {
                failing_since = None;
                if c.replaced {
                    return Ok(Outcome::Failed(format!(
                        "the session transcript on node {} was truncated or replaced while the task ran",
                        client.node()
                    )));
                }
                if !c.chunk.is_empty() {
                    out.write_all(c.chunk.as_bytes()).await?;
                    out.flush().await?;
                    offset = c.end;
                    for ev in tracker.feed(&c.chunk) {
                        if let Some(o) = turns.on(workspace_root, pool, task, ev, sup).await? {
                            return Ok(o);
                        }
                    }
                }
                // ADR-040 on ADR-047: the session's hook waits on the node
                // for this control plane to record and decide its request.
                if c.pending_asks > 0 {
                    answer_asks(workspace_root, approvals, pool, task, client, sid).await;
                }
                if !c.alive && c.chunk.is_empty() {
                    return Ok(Outcome::Failed(format!("the worker session window on node {} closed", client.node())));
                }
            }
            Err(e) => {
                let since = *failing_since.get_or_insert_with(Instant::now);
                if since.elapsed() > REMOTE_UNREACHABLE_LIMIT {
                    return Ok(Outcome::Failed(format!(
                        "node {} did not answer for {} s: {e:#}",
                        client.node(),
                        REMOTE_UNREACHABLE_LIMIT.as_secs()
                    )));
                }
            }
        }
        if let Some(o) = sup.check(pool).await? {
            return Ok(o);
        }
        // The session ended its turn waiting: type the decision message
        // (the tick cannot reach a node's session), then see whether the
        // request closed.
        if turns.waiting.is_some() && turns.last_wait_check.elapsed() >= WAIT_CHECK {
            type_decisions(workspace_root, approvals, task, client, sid).await;
        }
        if let Some(o) = turns.recheck(workspace_root).await {
            return Ok(o);
        }
        tokio::time::sleep(REMOTE_POLL).await;
    }
}

/// Record and decide every approval ask of the remote session in this
/// control plane's store, and answer each through the node. A failed list
/// or answer is retried at the next poll; the hook on the node refuses its
/// action when no answer comes in time.
async fn answer_asks(
    workspace_root: &Path,
    approvals: &RemoteApprovals,
    pool: &SqlitePool,
    task: &Task,
    client: &crate::node::client::NodeClient,
    sid: &str,
) {
    let asks = match client.approvals(sid).await {
        Ok(a) => a,
        Err(e) => {
            tracing::warn!(task = task.short_id(), err = %format!("{e:#}"), "tasks: reading the node's approval requests failed");
            return;
        }
    };
    let side = crate::approvals::remote::TaskSide {
        task_id: &task.id,
        session_id: sid,
        node: client.node(),
        // A node's worker never runs as an agent profile (ADR-042).
        agent: TASKS_AGENT_LABEL,
    };
    for a in asks {
        let answer =
            crate::approvals::remote::decide(workspace_root, &approvals.cfg, approvals.public_url.as_deref(), &side, &a.ask).await;
        let note = match (answer.outcome.as_str(), answer.request) {
            ("pending", Some(n)) => format!("approval #{n} requested from node {}", client.node()),
            ("granted", Some(n)) => format!("approval #{n} used on node {}", client.node()),
            ("granted", None) => format!("an approved action ran on node {}", client.node()),
            _ => format!("an action on node {} was refused (ADR-040)", client.node()),
        };
        if let Err(e) = client.answer(sid, &a.id, &answer).await {
            tracing::warn!(task = task.short_id(), err = %format!("{e:#}"), "tasks: answering the node's approval request failed");
            // The decision was recorded here: a grant it used is spent and
            // nothing ran (review L1). The task's log says so; the session's
            // hook refuses its action, and a retry asks again.
            if let Some(n) = answer.request {
                let note = format!(
                    "the answer to approval #{n} ({}) did not reach node {}: the action was not run{}",
                    answer.outcome,
                    client.node(),
                    if answer.outcome == "granted" { ", and the one-time grant was used" } else { "" }
                );
                let _ = add_event(pool, &task.id, "progress", &note).await;
            }
            continue;
        }
        let _ = add_event(pool, &task.id, "progress", &note).await;
    }
}

/// Type the due decision messages of this task's requests into its remote
/// session (`Delivery::Task`).
async fn type_decisions(
    workspace_root: &Path,
    approvals: &RemoteApprovals,
    task: &Task,
    client: &crate::node::client::NodeClient,
    sid: &str,
) {
    let due = match crate::approvals::remote::due_messages(workspace_root, &approvals.cfg, &task.id).await {
        Ok(d) => d,
        Err(e) => {
            tracing::warn!(task = task.short_id(), err = %format!("{e:#}"), "tasks: reading due approval messages failed");
            return;
        }
    };
    for (n, text) in due {
        let typed = client.submit(sid, &text).await;
        let err = typed.as_ref().err().map(|e| format!("{e:#}"));
        if let Err(e) = crate::approvals::remote::mark_typed(workspace_root, n, err.as_deref()).await {
            tracing::warn!(task = task.short_id(), request = n, err = %format!("{e:#}"), "tasks: recording a typed approval message failed");
        }
    }
}

/// What a worker keeps across the turns of its session, local or remote:
/// the approval the session waits on (ADR-040) and the tool failures of
/// every turn (ADR-044: the task's result answers the brief across all its
/// turns).
struct Turns {
    session_id: String,
    /// The recorded model of a run task's choice (review C2F-01): a "model
    /// unavailable" reply then ends the task with `task-model-unavailable`.
    recorded: Option<String>,
    /// The text of the turn that ended waiting for an approval, re-checked
    /// until the answer arrives or the request closes.
    waiting: Option<String>,
    last_wait_check: Instant,
    failures: Vec<String>,
}

/// How often a waiting worker re-reads its request.
const WAIT_CHECK: Duration = Duration::from_secs(5);

impl Turns {
    fn new(session_id: &str) -> Self {
        Self { session_id: session_id.to_string(), recorded: None, waiting: None, last_wait_check: Instant::now(), failures: Vec::new() }
    }

    /// One transcript event. `Some(outcome)` ends the task.
    async fn on(&mut self, workspace_root: &Path, pool: &SqlitePool, task: &Task, ev: TrackEvent, sup: &Supervisor) -> Result<Option<Outcome>> {
        if let TrackEvent::TurnEnd { final_text: Some(text), pending_bg: 0, tool_failures } = &ev {
            match crate::approvals::route::session_wait(workspace_root, &self.session_id, text).await {
                Ok(Some(crate::approvals::route::SessionWait::Waiting { request: n, tool })) => {
                    // The hook's refusal of the call that waits is not a
                    // failure: the session runs that call again after the
                    // answer (ADR-040). The turn's other failures count
                    // (ADR-044).
                    collect_failures(&mut self.failures, tool_failures.iter().filter(|f| **f != tool));
                    worker_write(Some(sup), add_event(pool, &task.id, "progress", &format!("waiting for the operator's approval #{n}"))).await?;
                    self.waiting = Some(text.clone());
                    self.last_wait_check = Instant::now();
                    return Ok(None);
                }
                Ok(Some(crate::approvals::route::SessionWait::Closed { request, why })) => {
                    return Ok(Some(Outcome::Failed(format!("approval #{request} {why}"))));
                }
                Ok(None) => {}
                Err(e) => {
                    return Ok(Some(Outcome::Failed(format!("the approval state could not be read: {e:#}"))));
                }
            }
        }
        self.waiting = None;
        if let TrackEvent::TurnEnd { tool_failures, .. } = &ev {
            collect_failures(&mut self.failures, tool_failures.iter());
        }
        Ok(on_event(pool, task, ev, self.recorded.as_deref(), Some(sup)).await?.map(|o| match o {
            Outcome::Done { text, .. } => Outcome::Done { text, tool_failures: self.failures.clone() },
            o => o,
        }))
    }

    /// While the session waits: every [`WAIT_CHECK`], whether its request
    /// closed without a way forward (`Some`: fail the task).
    async fn recheck(&mut self, workspace_root: &Path) -> Option<Outcome> {
        let text = self.waiting.as_ref()?;
        if self.last_wait_check.elapsed() < WAIT_CHECK {
            return None;
        }
        self.last_wait_check = Instant::now();
        match crate::approvals::route::session_wait(workspace_root, &self.session_id, text).await {
            Ok(Some(crate::approvals::route::SessionWait::Closed { request, why })) => {
                Some(Outcome::Failed(format!("approval #{request} {why}")))
            }
            _ => None,
        }
    }
}

async fn follow(
    workspace_root: &Path,
    pool: &SqlitePool,
    task: &Task,
    sup: &mut Supervisor,
    session: &mut Session,
    mut offset: u64,
    requested: Option<&str>,
) -> Result<Outcome> {
    let transcript: PathBuf = session.require_window()?.1.to_path_buf();
    let identity = file_identity(&transcript).await;
    let mut tracker = TurnTracker::new();
    let mut last_alive_check = Instant::now();
    let mut turns = Turns::new(session.session_id());
    turns.recorded = requested.map(str::to_string);
    let mut answered = false;
    loop {
        // Read what the session appended.
        match read_from(&transcript, offset, identity).await {
            Read::Data(chunk, end) => {
                offset = end;
                if !answered {
                    if let Some(ended) = note_answered(pool, &task.id, &chunk, requested, Some(sup)).await? {
                        answered = true;
                        if let Some(o) = ended {
                            return Ok(o);
                        }
                    }
                }
                for ev in tracker.feed(&chunk) {
                    if let Some(o) = turns.on(workspace_root, pool, task, ev, sup).await? {
                        return Ok(o);
                    }
                }
            }
            Read::Nothing => {}
            Read::Replaced => {
                return Ok(Outcome::Failed(
                    "the session transcript was truncated or replaced while the task ran; the \
                     worker cannot follow it"
                        .into(),
                ));
            }
        }

        if let Some(o) = sup.check(pool).await? {
            return Ok(o);
        }
        if let Some(o) = turns.recheck(workspace_root).await {
            return Ok(o);
        }
        if last_alive_check.elapsed() >= Duration::from_secs(10) {
            last_alive_check = Instant::now();
            if !session.is_alive().await {
                return Ok(Outcome::Failed("the worker session window closed".into()));
            }
        }
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
}

/// `recorded`: the recorded model of a run task's choice (review C2F-01).
async fn on_event(pool: &SqlitePool, task: &Task, ev: TrackEvent, recorded: Option<&str>, sup: Option<&Supervisor>) -> Result<Option<Outcome>> {
    match ev {
        TrackEvent::Progress { text } => {
            worker_write(sup, add_event(pool, &task.id, "progress", &clip(&text, 2_000))).await?;
        }
        TrackEvent::BgStarted { id, .. } => {
            worker_write(sup, add_event(pool, &task.id, "background", &format!("background command {id} started"))).await?;
        }
        TrackEvent::BgNeverStarted { id } => {
            worker_write(sup, add_event(pool, &task.id, "background", &format!("background command {id} was refused and never started"))).await?;
        }
        TrackEvent::TurnEnd { final_text, pending_bg, .. } if pending_bg > 0 => {
            // The model ended its turn while background work runs; the next
            // turn continues the task.
            let note = final_text.unwrap_or_default();
            let msg = format!("waiting for {pending_bg} background command(s). {}", clip(&note, 1_500));
            worker_write(sup, add_event(pool, &task.id, "progress", &msg)).await?;
        }
        TrackEvent::TurnEnd { final_text, .. } => {
            let Some(text) = final_text else {
                return Ok(Some(Outcome::Failed(
                    "the session ended its turn without a final message".into(),
                )));
            };
            if let Some(model) = recorded.filter(|_| crate::claude_session::reply_is_model_unavailable(&text)) {
                return Ok(Some(Outcome::Failed(crate::models::unavailable_text(Some(model)))));
            }
            if let Some(what) = infra_failure_description(&text) {
                return Ok(Some(Outcome::Failed(format!("{what}: {}", clip(&text, 300)))));
            }
            return Ok(Some(Outcome::Done { text, tool_failures: Vec::new() }));
        }
        _ => {}
    }
    Ok(None)
}

enum Read {
    Data(String, u64),
    Nothing,
    /// The file is shorter than what was already read, or is a different
    /// file than the one the worker started following.
    Replaced,
}

async fn file_identity(path: &Path) -> Option<u64> {
    use std::os::unix::fs::MetadataExt;
    tokio::fs::metadata(path).await.ok().map(|m| m.ino())
}

/// Bytes appended to `path` past `offset`, cut at the last complete line so a
/// multi-byte character is never split across reads.
async fn read_from(path: &Path, offset: u64, identity: Option<u64>) -> Read {
    use std::os::unix::fs::MetadataExt;
    use tokio::io::{AsyncReadExt, AsyncSeekExt};
    let Ok(meta) = tokio::fs::metadata(path).await else { return Read::Nothing };
    let len = meta.len();
    if len < offset || identity.map(|i| i != meta.ino()).unwrap_or(false) {
        return Read::Replaced;
    }
    if len == offset {
        return Read::Nothing;
    }
    let Ok(mut f) = tokio::fs::File::open(path).await else { return Read::Nothing };
    if f.seek(std::io::SeekFrom::Start(offset)).await.is_err() {
        return Read::Nothing;
    }
    let mut buf = Vec::with_capacity((len - offset) as usize);
    if f.take(len - offset).read_to_end(&mut buf).await.is_err() {
        return Read::Nothing;
    }
    let Some(cut) = buf.iter().rposition(|b| *b == b'\n').map(|i| i + 1) else {
        return Read::Nothing;
    };
    buf.truncate(cut);
    Read::Data(String::from_utf8_lossy(&buf).into_owned(), offset + cut as u64)
}

fn clip(s: &str, max: usize) -> String {
    let s = s.trim();
    if s.chars().count() <= max {
        return s.to_string();
    }
    let mut out: String = s.chars().take(max).collect();
    out.push('…');
    out
}

// ── delivery ─────────────────────────────────────────────────────────────

/// The Discord message of a result: the result, cut to leave room for the
/// (bounded) notes, then redacted. Redaction can lengthen the text, so the
/// length is checked after it and the result cut further until the message
/// fits Discord's limit; the notes are never cut.
fn discord_body(outcome: &str, notes: &[String], redact: impl Fn(&str) -> String) -> String {
    let note_chars = notes.iter().map(|l| l.chars().count() + 1).sum::<usize>();
    let mut room = DISCORD_MAX_CHARS.saturating_sub(note_chars + 1);
    loop {
        let body = redact(&crate::checked_output::notes::with_notes(&clip(outcome, room), notes));
        let len = body.chars().count();
        if len <= DISCORD_HARD_LIMIT || room == 0 {
            return body;
        }
        room = room.saturating_sub(len - DISCORD_HARD_LIMIT + 16);
    }
}

/// The operator-facing status line of a finished task.
fn status_line(t: &Task, texts: &crate::config::TaskTexts) -> String {
    let template = match t.status() {
        TaskStatus::Done => &texts.done,
        TaskStatus::Failed => &texts.failed,
        TaskStatus::Cancelled => &texts.cancelled,
        TaskStatus::Interrupted => &texts.interrupted,
        TaskStatus::Queued | TaskStatus::Running => &texts.failed,
    };
    template.replace("{id}", t.short_id()).replace("{title}", &t.title)
}

/// The status line and body for a finished task (the Discord message).
pub fn outcome_message(t: &Task, texts: &crate::config::TaskTexts) -> String {
    let head = status_line(t, texts);
    match (t.status(), &t.result, &t.error) {
        (TaskStatus::Done, Some(r), _) => format!("{head}\n\n{}", clip(r, DELIVERY_MAX_CHARS)),
        (TaskStatus::Failed | TaskStatus::Interrupted, _, Some(e)) => format!("{head}\n{}", clip(e, 1_000)),
        _ => head,
    }
}

/// The task's dashboard page, `<NUCLEUS_PUBLIC_URL>/tasks?task=<id>`;
/// empty when `NUCLEUS_PUBLIC_URL` is unset.
pub fn task_link(public_url: Option<&str>, id: &str) -> String {
    match public_url.map(|u| u.trim().trim_end_matches('/')).filter(|u| !u.is_empty()) {
        Some(base) => format!("{base}/tasks?task={id}"),
        None => String::new(),
    }
}

/// The body of the digest request for the originating chat session: the
/// facts only. The bot types it inside the agent-message envelope (sender
/// `task:<id>`, marked as not written by the operator, every line prefixed)
/// with its code-owned note that tells the session to write the digest; the
/// session's reply is what the operator gets.
fn digest_request_body(t: &Task, public_url: Option<&str>, notes: &[String]) -> String {
    let mut out = format!(
        "Background task {} ({:?}) ended with status {}.\nFull result: ./target/release/nucleus tasks output {}",
        t.short_id(),
        t.title,
        t.status,
        t.short_id()
    );
    let link = task_link(public_url, &t.id);
    if !link.is_empty() {
        out.push_str(&format!("\nDashboard: {link}"));
    }
    match (t.status(), &t.result, &t.error) {
        (TaskStatus::Done, Some(r), _) => {
            let r = r.trim();
            if r.chars().count() > INJECT_MAX_CHARS {
                out.push_str(&format!(
                    "\nResult, cut at {INJECT_MAX_CHARS} characters (read the full text with the command above \
                     before you summarize it):\n{}",
                    clip(r, INJECT_MAX_CHARS)
                ));
            } else {
                out.push_str(&format!("\nResult:\n{r}"));
            }
        }
        (_, _, Some(e)) => out.push_str(&format!("\nReason: {}", clip(e, 1_000))),
        _ => {}
    }
    if !notes.is_empty() {
        out.push_str(&format!(
            "\nChecks by Nucleus on this result (code-written; Nucleus adds them below your reply, so do not \
             repeat them):\n{}",
            notes.join("\n")
        ));
    }
    out
}

/// The code-owned message the operator gets when the chat session wrote no
/// digest (it could not take the request, gave no usable reply, or did not
/// answer within `[tasks] digest_timeout_mins`), and when a digest could not
/// be sent. Never carries result text.
pub fn result_notice(t: &Task, texts: &crate::config::TaskTexts, public_url: Option<&str>) -> String {
    let link = task_link(public_url, &t.id);
    texts
        .result_notice
        .replace("{status}", &status_line(t, texts))
        .replace("{id}", t.short_id())
        .replace("{link}", &if link.is_empty() { String::new() } else { format!("\n{link}") })
}

/// What one delivery attempt achieved.
enum Delivered {
    /// The destination has the message (Discord).
    Sent(String),
    /// The message is queued for the WhatsApp bot (outbound row id); it is
    /// delivered when the bot marks that row sent ([`confirm_whatsapp`]).
    Queued { outbound_id: i64, note: String },
    /// The result is queued for the chat session (inbox row id); its digest,
    /// or the notice that replaces it, becomes the outbound row
    /// ([`confirm_whatsapp`]).
    Requested { inbox_id: i64, note: String },
}

/// Deliver a finished task to its origin, at most once at a time. Never fails
/// the caller: the ledger already holds the outcome, every attempt is
/// recorded as an event, and [`sweep`] retries a delivery that did not
/// complete.
///
/// `delivered_at` means the destination has the message: for Discord, the
/// API returned the message; for WhatsApp, the bot marked the queued
/// outbound row sent.
///
/// A new message is sent only when the earlier attempt provably never left
/// this machine: a WhatsApp row the bot's drain refused before its first send
/// attempt ([`crate::whatsapp_queue::OutboundState::failed_untransmitted`]),
/// or a Discord request that got no connection or a 4xx answer
/// ([`crate::discord_sdk::NotSent`]). Such a failure is recorded
/// (`delivery_failed`) and retried until [`DELIVERY_MAX_FAILURES`]. A failure
/// after the message may have reached the destination (a timeout, a closed
/// connection, a 5xx answer) is never retried with a new message: the
/// delivery is given up (`delivery_failed_at`), and the operator gets one
/// note ([`note_given_up_deliveries`]).
pub async fn deliver(workspace_root: &Path, pool: &SqlitePool, cfg: &TasksConfig, t: &Task) {
    if !matches!(t.origin.as_str(), "whatsapp-dm" | "discord-home") || !t.status().is_terminal() {
        return;
    }
    let claimed = sqlx::query(
        "UPDATE tasks SET delivery_claimed_at = ?2
          WHERE id = ?1 AND delivered_at IS NULL AND delivery_queued_at IS NULL
            AND delivery_failed_at IS NULL
            AND (delivery_claimed_at IS NULL OR delivery_claimed_at < ?3)",
    )
    .bind(&t.id)
    .bind(crate::timestamp::now())
    .bind(ago(DELIVERY_CLAIM_TTL))
    .execute(pool)
    .await;
    match claimed {
        Ok(rows) if rows.rows_affected() == 1 => {}
        Ok(_) => return,
        Err(e) => {
            tracing::warn!(task = t.short_id(), error = %format!("{e:#}"), "tasks: delivery claim could not be stored");
            return;
        }
    }
    let res = deliver_inner(workspace_root, pool, cfg, t).await;
    let mut tx = match pool.begin_with("BEGIN IMMEDIATE").await {
        Ok(tx) => tx,
        Err(e) => {
            tracing::warn!(task = t.short_id(), err = %e, "tasks: recording the delivery failed");
            return;
        }
    };
    let recorded: Result<()> = async {
        match &res {
            Ok(Delivered::Sent(msg)) => {
                sqlx::query("UPDATE tasks SET delivered_at = ?2, delivery_claimed_at = NULL WHERE id = ?1")
                    .bind(&t.id)
                    .bind(crate::timestamp::now())
                    .execute(&mut *tx)
                    .await?;
                add_event_on(&mut tx, &t.id, "delivered", msg).await?;
            }
            Ok(Delivered::Queued { outbound_id, note }) => {
                sqlx::query(
                    "UPDATE tasks SET delivery_queued_at = ?2, delivery_ref = ?3, delivery_claimed_at = NULL
                      WHERE id = ?1",
                )
                .bind(&t.id)
                .bind(crate::timestamp::now())
                .bind(outbound_id)
                .execute(&mut *tx)
                .await?;
                add_event_on(&mut tx, &t.id, "delivery_queued", note).await?;
            }
            Ok(Delivered::Requested { inbox_id, note }) => {
                sqlx::query(
                    "UPDATE tasks SET delivery_queued_at = ?2, delivery_ref = NULL, delivery_inbox_ref = ?3,
                                      delivery_claimed_at = NULL
                      WHERE id = ?1",
                )
                .bind(&t.id)
                .bind(crate::timestamp::now())
                .bind(inbox_id)
                .execute(&mut *tx)
                .await?;
                add_event_on(&mut tx, &t.id, "digest_requested", note).await?;
            }
            // Package S3: the delivery waited at the send gate: the claim is
            // released, nothing counts as a failure, a later sweep delivers.
            Err(e) if crate::swarm::gate::waits(e).is_some() => {
                sqlx::query("UPDATE tasks SET delivery_claimed_at = NULL WHERE id = ?1").bind(&t.id).execute(&mut *tx).await?;
                add_event_on(&mut tx, &t.id, "delivery_waits", &format!("{e:#}")).await?;
            }
            Err(e) => {
                tracing::warn!(task = t.short_id(), err = %format!("{e:#}"), "tasks: delivery failed");
                sqlx::query("UPDATE tasks SET delivery_claimed_at = NULL WHERE id = ?1")
                    .bind(&t.id)
                    .execute(&mut *tx)
                    .await?;
                add_event_on(&mut tx, &t.id, "delivery_failed", &format!("{e:#}")).await?;
                if is_ambiguous(&e) {
                    give_up_on(&mut tx, &t.id, &format!("{e:#}")).await?;
                } else {
                    give_up_if_exhausted(&mut tx, &t.id, &format!("{e:#}")).await?;
                }
            }
        }
        Ok(())
    }
    .await;
    match recorded {
        Ok(()) => {
            let _ = tx.commit().await;
        }
        Err(e) => tracing::warn!(task = t.short_id(), err = %e, "tasks: recording the delivery failed"),
    }
}

/// A send whose outcome is unknown: the message may have reached the
/// destination. Never answered with a new message.
#[derive(Debug)]
struct AmbiguousSend(String);

impl std::fmt::Display for AmbiguousSend {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for AmbiguousSend {}

fn is_ambiguous(e: &anyhow::Error) -> bool {
    e.downcast_ref::<AmbiguousSend>().is_some()
}

/// Give the delivery up: it is not attempted again, and
/// [`note_given_up_deliveries`] sends the operator one note.
async fn give_up_on(tx: &mut sqlx::SqliteConnection, id: &str, reason: &str) -> Result<()> {
    let n = sqlx::query(
        "UPDATE tasks SET delivery_failed_at = ?2, delivery_error = ?3, delivery_claimed_at = NULL
          WHERE id = ?1 AND delivered_at IS NULL AND delivery_failed_at IS NULL",
    )
    .bind(id)
    .bind(crate::timestamp::now())
    .bind(clip(reason, 1_000))
    .execute(&mut *tx)
    .await?
    .rows_affected();
    if n == 1 {
        add_event_on(tx, id, "delivery_given_up", reason).await?;
    }
    Ok(())
}

/// Give the delivery up once [`DELIVERY_MAX_FAILURES`] attempts failed.
async fn give_up_if_exhausted(tx: &mut sqlx::SqliteConnection, id: &str, reason: &str) -> Result<()> {
    let failures: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM task_events WHERE task_id = ?1 AND kind = 'delivery_failed'")
            .bind(id)
            .fetch_one(&mut *tx)
            .await?;
    if failures >= DELIVERY_MAX_FAILURES {
        give_up_on(tx, id, &format!("{failures} delivery attempts failed; the last: {reason}")).await?;
    }
    Ok(())
}

/// Turn every open digest request into the task's outbound row (ADR-033).
/// The chat session's reply and the code-owned notice share one outbound
/// key (`task:<id>:<status>:message`), so the chat gets exactly one of
/// them:
///
/// - a row under the key exists: the session's digest (or a notice an
///   earlier sweep queued) is the message; it is recorded as `delivery_ref`
///   and [`confirm_whatsapp`] settles it like any queued row;
/// - no row yet, and the session cannot answer — the bot could not type
///   the request, the session's turn gave no usable reply, the request is
///   gone — or it did not answer in time (`[tasks] digest_timeout_mins`
///   after the request was queued, and again after it was typed): the
///   notice ([`result_notice`]) is queued under the key;
/// - otherwise the request is still waiting.
///
/// A reply the bot records as queued whose row is gone has an unknown
/// outcome: the delivery is given up, as for a vanished outbound row.
async fn settle_digest_requests(workspace_root: &Path, pool: &SqlitePool, cfg: &TasksConfig) -> Result<()> {
    let waiting: Vec<(String, i64, String)> = sqlx::query_as(
        "SELECT id, delivery_inbox_ref, delivery_queued_at FROM tasks
          WHERE delivered_at IS NULL AND delivery_failed_at IS NULL AND delivery_queued_at IS NOT NULL
            AND delivery_ref IS NULL AND delivery_inbox_ref IS NOT NULL",
    )
    .fetch_all(pool)
    .await?;
    if waiting.is_empty() {
        return Ok(());
    }
    let wa = crate::whatsapp_queue::open(workspace_root).await?;
    let timeout = Duration::from_secs(u64::from(cfg.digest_timeout_mins.max(1)) * 60);
    for (id, inbox, queued_at) in waiting {
        let settled: Result<()> = async {
            let t = get(pool, &id, &Scope::Operator).await?;
            let key = format!("task:{}:{}:message", t.id, t.status);
            let (outbound, kind, note) = match crate::whatsapp_queue::outbound_by_dedup(&wa, &key).await? {
                Some(o) => (o, "digest_queued", format!("whatsapp outbound #{o}: the chat session's digest")),
                None => {
                    let state = crate::whatsapp_queue::reply_request_state(&wa, inbox).await?;
                    let reason = match &state {
                        None => Some(format!("chat-session inbox #{inbox} is gone")),
                        Some(r) if r.status == "failed" => Some(format!(
                            "the chat session could not take the result: {}",
                            r.last_error.as_deref().unwrap_or("no error recorded")
                        )),
                        Some(r) if r.reply_status.as_deref() == Some("failed") => Some(format!(
                            "the chat session gave no digest: {}",
                            r.reply_error.as_deref().unwrap_or("no reason recorded")
                        )),
                        Some(r) if r.reply_status.as_deref() == Some("sent") => {
                            let reason = format!(
                                "the bot queued the chat session's digest, and no outbound row {key} exists; its \
                                 outcome is unknown"
                            );
                            let mut tx = pool.begin_with("BEGIN IMMEDIATE").await?;
                            add_event_on(&mut tx, &t.id, "delivery_failed", &reason).await?;
                            give_up_on(&mut tx, &t.id, &reason).await?;
                            tx.commit().await?;
                            return Ok(());
                        }
                        Some(r) => {
                            let typed = r.status == "delivered";
                            let since = if typed { r.delivered_at.clone().unwrap_or(queued_at.clone()) } else { queued_at.clone() };
                            // An unreadable stamp counts as late; one in the
                            // future (clock skew) does not.
                            let late = match chrono::DateTime::parse_from_rfc3339(&since) {
                                Ok(at) => (chrono::Utc::now() - at.with_timezone(&chrono::Utc))
                                    .to_std()
                                    .map(|a| a > timeout)
                                    .unwrap_or(false),
                                Err(_) => true,
                            };
                            late.then(|| {
                                format!(
                                    "the chat session gave no digest within {} minutes of {}",
                                    cfg.digest_timeout_mins.max(1),
                                    if typed { "reading the result" } else { "the result's arrival" }
                                )
                            })
                        }
                    };
                    let Some(reason) = reason else { return Ok(()) };
                    let chat = whatsapp_chat(workspace_root, &t).await?;
                    let sender = format!("task:{}", t.short_id());
                    let notes = delivered_notes(result_notes(pool, &t.id).await?.as_deref(), &t, &cfg.texts);
                    let body = crate::checked_output::notes::with_notes(
                        &result_notice(&t, &cfg.texts, crate::config::public_url_of(workspace_root).as_deref()),
                        &notes,
                    );
                    // A digest that arrives between the read above and this
                    // insert keeps the key; the notice is then not queued.
                    let o = crate::whatsapp_queue::enqueue_text_once(&wa, &chat, &body, &sender, &key).await?;
                    (o, "digest_missing", format!("{reason}; whatsapp outbound #{o} under the result key (the notice)"))
                }
            };
            let mut tx = pool.begin_with("BEGIN IMMEDIATE").await?;
            let n = sqlx::query(
                "UPDATE tasks SET delivery_ref = ?2
                  WHERE id = ?1 AND delivered_at IS NULL AND delivery_queued_at IS NOT NULL AND delivery_ref IS NULL",
            )
            .bind(&t.id)
            .bind(outbound)
            .execute(&mut *tx)
            .await?
            .rows_affected();
            if n == 1 {
                add_event_on(&mut tx, &t.id, kind, &note).await?;
            }
            tx.commit().await?;
            Ok(())
        }
        .await;
        if let Err(e) = settled {
            tracing::warn!(task = %id, err = %format!("{e:#}"), "tasks: settling the digest request failed");
        }
    }
    wa.close().await;
    Ok(())
}

/// Settle queued WhatsApp deliveries from the bot's outbound rows:
///
/// - a sent row sets `delivered_at` (also for a delivery given up earlier:
///   the bot marks a failed row sent when the server acknowledges it late);
/// - a row that failed without ever being handed to the socket is recorded
///   as `delivery_failed` and released, so [`retry_deliveries`] queues the
///   message again under a new key;
/// - a row that failed after a send attempt, or that disappeared, has an
///   unknown outcome: the delivery is given up, never sent again.
async fn confirm_whatsapp(workspace_root: &Path, pool: &SqlitePool) -> Result<()> {
    let waiting: Vec<(String, Option<i64>, Option<String>)> = sqlx::query_as(
        "SELECT id, delivery_ref, delivery_failed_at FROM tasks
          WHERE delivered_at IS NULL AND delivery_queued_at IS NOT NULL AND delivery_ref IS NOT NULL",
    )
    .fetch_all(pool)
    .await?;
    if waiting.is_empty() {
        return Ok(());
    }
    let wa_path = workspace_root.join(crate::whatsapp_queue::WHATSAPP_DB_PATH);
    if !wa_path.exists() {
        return Ok(());
    }
    let wa = crate::db::open_read_only(&wa_path).await?;
    for (id, outbound, given_up) in waiting {
        let row = match outbound {
            Some(o) => crate::whatsapp_queue::outbound_status(&wa, o).await?,
            None => None,
        };
        let outbound = outbound.unwrap_or_default();
        let mut tx = pool.begin_with("BEGIN IMMEDIATE").await?;
        match row {
            Some(r) if r.status == "sent" => {
                let n = sqlx::query(
                    "UPDATE tasks SET delivered_at = ?2
                      WHERE id = ?1 AND delivered_at IS NULL AND delivery_queued_at IS NOT NULL",
                )
                .bind(&id)
                .bind(r.sent_at.unwrap_or_else(crate::timestamp::now))
                .execute(&mut *tx)
                .await?
                .rows_affected();
                if n == 1 {
                    add_event_on(&mut tx, &id, "delivered", &format!("whatsapp outbound #{outbound} sent")).await?;
                }
            }
            // Given up already: only a late `sent` changes anything.
            _ if given_up.is_some() => {}
            Some(r) if r.status != "failed" => {}
            Some(r) if r.failed_untransmitted() => {
                let reason = format!(
                    "whatsapp outbound #{outbound} failed before any send attempt: {}",
                    r.last_error.unwrap_or_else(|| "no error recorded".into())
                );
                let n = sqlx::query(
                    "UPDATE tasks SET delivery_queued_at = NULL, delivery_ref = NULL,
                                      delivery_redrives = delivery_redrives + 1
                      WHERE id = ?1 AND delivered_at IS NULL AND delivery_queued_at IS NOT NULL",
                )
                .bind(&id)
                .execute(&mut *tx)
                .await?
                .rows_affected();
                if n == 1 {
                    add_event_on(&mut tx, &id, "delivery_failed", &reason).await?;
                    give_up_if_exhausted(&mut tx, &id, &reason).await?;
                }
            }
            other => {
                let reason = match other {
                    Some(r) => format!(
                        "whatsapp outbound #{outbound} failed after a send attempt, so the message may have \
                         arrived: {}",
                        r.last_error.unwrap_or_else(|| "no error recorded".into())
                    ),
                    None => format!("whatsapp outbound #{outbound} is gone from the queue; its outcome is unknown"),
                };
                add_event_on(&mut tx, &id, "delivery_failed", &reason).await?;
                give_up_on(&mut tx, &id, &reason).await?;
            }
        }
        tx.commit().await?;
    }
    wa.close().await;
    Ok(())
}

/// Send the operator one note for every delivery given up and not
/// delivered: the result may be missing, and it is not sent again. The note
/// goes to the task's origin under its own key, so a repeated sweep never
/// queues a second one; a Discord note that provably did not leave is tried
/// again on the next sweep.
async fn note_given_up_deliveries(workspace_root: &Path, pool: &SqlitePool, cfg: &TasksConfig) -> Result<()> {
    let tasks: Vec<Task> = sqlx::query_as(&format!(
        "SELECT {TASK_COLUMNS} FROM tasks
          WHERE delivery_failed_at IS NOT NULL AND delivery_noted_at IS NULL AND delivered_at IS NULL
            AND NOT EXISTS (SELECT 1 FROM swarm_object_transfers j WHERE j.head = tasks.id AND j.completed_at IS NULL)"
    ))
    .fetch_all(pool)
    .await?;
    for t in tasks {
        let body = cfg
            .texts
            .delivery_failed
            .replace("{id}", t.short_id())
            .replace("{title}", &t.title)
            .replace("{reason}", t.delivery_error.as_deref().unwrap_or("no reason recorded"));
        let key = format!("task:{}:{}:delivery-given-up", t.id, t.status);
        let sender = format!("task:{}", t.short_id());
        let noted: Result<bool> = async {
            match t.origin.as_str() {
                "whatsapp-dm" => {
                    let chat = whatsapp_chat(workspace_root, &t).await?;
                    let wa = crate::whatsapp_queue::open(workspace_root).await?;
                    let r = crate::whatsapp_queue::enqueue_text_once(&wa, &chat, &body, &sender, &key).await;
                    wa.close().await;
                    r?;
                    Ok(true)
                }
                "discord-home" => {
                    let channel = std::env::var("DISCORD_HOME_CHANNEL_ID")
                        .ok()
                        .filter(|c| !c.trim().is_empty())
                        .context("DISCORD_HOME_CHANNEL_ID is not set")?;
                    let ws = workspace_root.to_path_buf();
                    let res = outbox_send(pool, &format!("{key}:discord"), &t.id, "discord-home", &body, |b, nonce| {
                        async move { crate::discord_sdk::send_message_once(&ws, &channel, &b, true, &nonce).await }
                    })
                    .await;
                    match res {
                        Ok(_) => Ok(true),
                        // Unknown outcome: never a second note.
                        Err(e) if is_ambiguous(&e) => Ok(true),
                        Err(e) => Err(e),
                    }
                }
                _ => Ok(true),
            }
        }
        .await;
        match noted {
            Ok(true) => {
                let mut tx = pool.begin_with("BEGIN IMMEDIATE").await?;
                let n = sqlx::query("UPDATE tasks SET delivery_noted_at = ?2 WHERE id = ?1 AND delivery_noted_at IS NULL")
                    .bind(&t.id)
                    .bind(crate::timestamp::now())
                    .execute(&mut *tx)
                    .await?
                    .rows_affected();
                if n == 1 {
                    add_event_on(&mut tx, &t.id, "delivery_noted", &format!("the operator was told ({})", t.origin))
                        .await?;
                }
                tx.commit().await?;
            }
            Ok(false) => {}
            Err(e) => tracing::warn!(task = t.short_id(), err = %format!("{e:#}"), "tasks: the given-up note was not sent"),
        }
    }
    Ok(())
}

/// Send `body` once through the Discord outbox. The outbox row (unique
/// `key`) is written before the send and marked `sent` after it, so a retry
/// never posts a message the outbox records as sent. A failed send is tried
/// again only when the failure proves nothing was posted
/// ([`crate::discord_sdk::NotSent`]); any other failure (a timeout, a closed
/// connection, a 5xx answer) marks the row `unknown` and returns
/// [`AmbiguousSend`], and the row is never sent again. A retry after a crash
/// between the send and the mark sends again with the same Discord nonce,
/// which Discord deduplicates for a few minutes.
async fn outbox_send<F, Fut>(
    pool: &SqlitePool,
    key: &str,
    task_id: &str,
    channel: &str,
    body: &str,
    send: F,
) -> Result<String>
where
    F: FnOnce(String, String) -> Fut,
    Fut: std::future::Future<Output = Result<String>>,
{
    sqlx::query(
        "INSERT OR IGNORE INTO task_outbox (key, task_id, channel, body, status, created_at)
         VALUES (?1, ?2, ?3, ?4, 'pending', ?5)",
    )
    .bind(key)
    .bind(task_id)
    .bind(channel)
    .bind(body)
    .bind(crate::timestamp::now())
    .execute(pool)
    .await?;
    let (status, message_id, stored, last_error): (String, Option<String>, String, Option<String>) =
        sqlx::query_as("SELECT status, message_id, body, last_error FROM task_outbox WHERE key = ?1")
            .bind(key)
            .fetch_one(pool)
            .await?;
    match status.as_str() {
        "sent" => return Ok(message_id.unwrap_or_default()),
        "unknown" => {
            return Err(AmbiguousSend(format!(
                "discord outbox {key}: an earlier send may have posted the message ({}); not sent again",
                last_error.unwrap_or_default()
            ))
            .into())
        }
        _ => {}
    }
    sqlx::query("UPDATE task_outbox SET attempts = attempts + 1 WHERE key = ?1")
        .bind(key)
        .execute(pool)
        .await?;
    let nonce: String = crate::caller::scope_token_hash(key).chars().take(25).collect();
    match send(stored, nonce).await {
        Ok(id) => {
            sqlx::query(
                "UPDATE task_outbox SET status = 'sent', message_id = ?2, sent_at = ?3, last_error = NULL
                  WHERE key = ?1",
            )
            .bind(key)
            .bind(&id)
            .bind(crate::timestamp::now())
            .execute(pool)
            .await?;
            Ok(id)
        }
        // Package S3: the send waited at the send gate and was not
        // attempted: the attempt is not counted.
        Err(e) if crate::swarm::gate::waits(&e).is_some() => {
            sqlx::query("UPDATE task_outbox SET attempts = MAX(attempts - 1, 0) WHERE key = ?1").bind(key).execute(pool).await?;
            Err(e)
        }
        Err(e) if crate::discord_sdk::not_sent(&e) => {
            sqlx::query("UPDATE task_outbox SET last_error = ?2 WHERE key = ?1")
                .bind(key)
                .bind(format!("{e:#}"))
                .execute(pool)
                .await?;
            Err(e)
        }
        Err(e) => {
            sqlx::query("UPDATE task_outbox SET status = 'unknown', last_error = ?2 WHERE key = ?1")
                .bind(key)
                .bind(format!("{e:#}"))
                .execute(pool)
                .await?;
            Err(e.context(AmbiguousSend(format!("discord outbox {key}: the send failed after it may have posted"))))
        }
    }
}

/// The WhatsApp chat of a task's messages: the exact chat the task came
/// from, re-validated against the DM allowlist and the operator's LIDs (an
/// operator LID whose verification expired falls back to his phone JID);
/// without one (a task started from a shell), the bot's operator-DM
/// resolution, which the bot uses for the inbox and the outbound queue
/// alike.
async fn whatsapp_chat(workspace_root: &Path, t: &Task) -> Result<String> {
    match &t.origin_ref {
        Some(r) => crate::whatsapp_queue::task_result_chat(
            r,
            &crate::whatsapp_queue::accepted_operator_lids(&workspace_root.join(crate::whatsapp_queue::WHATSAPP_DB_PATH))
                .await,
        ),
        None => Ok(crate::whatsapp_queue::INBOX_CHAT_OPERATOR_DM.to_string()),
    }
}

#[derive(Serialize, Deserialize)]
struct WhatsappResultPlan {
    chat: String,
    body: String,
    sender: String,
    notes: String,
    since: String,
}

async fn stage_whatsapp_result(
    pool: &SqlitePool,
    task: &str,
    key: &str,
    plan: &WhatsappResultPlan,
) -> Result<WhatsappResultPlan> {
    // Stage the result in the task's own durable outbox with its intent.
    // The WhatsApp transport queue is a separate, independently cloned DB.
    let mut tx = pool.begin_with("BEGIN IMMEDIATE").await?;
    let changed = sqlx::query(
        "INSERT OR IGNORE INTO task_outbox (key, task_id, channel, body, status, created_at)
         VALUES (?1, ?2, 'whatsapp-dm', ?3, 'pending', ?4)",
    )
    .bind(key).bind(task).bind(serde_json::to_string(plan)?).bind(crate::timestamp::now())
    .execute(&mut *tx).await?.rows_affected();
    if changed != 0 {
        add_event_on(&mut tx, task, "delivery_intent", "the WhatsApp result is staged for the bot's queue").await?;
    }
    let stored: String = sqlx::query_scalar("SELECT body FROM task_outbox WHERE key=?1 AND task_id=?2 AND channel='whatsapp-dm'")
        .bind(key).bind(task).fetch_one(&mut *tx).await?;
    let plan = serde_json::from_str(&stored).context("reading the staged WhatsApp result")?;
    tx.commit().await?;
    Ok(plan)
}

async fn deliver_inner(
    workspace_root: &Path,
    pool: &SqlitePool,
    cfg: &TasksConfig,
    t: &Task,
) -> Result<Delivered> {
    let key = format!("task:{}:{}", t.id, t.status);
    let sender = format!("task:{}", t.short_id());
    // ADR-044: code-written notes on the result go out with every message
    // that carries or replaces it.
    let notes = delivered_notes(result_notes(pool, &t.id).await?.as_deref(), t, &cfg.texts);
    match t.origin.as_str() {
        "whatsapp-dm" => {
            let chat = whatsapp_chat(workspace_root, t).await?;
            let redrives: i64 = sqlx::query_scalar("SELECT delivery_redrives FROM tasks WHERE id = ?1")
                .bind(&t.id)
                .fetch_one(pool)
                .await?;
            let public_url = crate::config::public_url_of(workspace_root);
            let body = if redrives > 0 {
                crate::checked_output::notes::with_notes(&result_notice(t, &cfg.texts, public_url.as_deref()), &notes)
            } else {
                digest_request_body(t, public_url.as_deref(), &notes)
            };
            let plan = WhatsappResultPlan {
                chat, body, sender, notes: notes.join("\n"),
                // The digest's statements are checked from the task's start.
                since: t.started_at.as_ref().unwrap_or(&t.created_at).clone(),
            };
            let staged = if crate::config::load_swarm(workspace_root)?.0.enabled {
                stage_whatsapp_result(pool, &t.id, &format!("{key}:whatsapp:r{redrives}"), &plan).await?
            } else {
                plan
            };
            let wa = crate::whatsapp_queue::open(workspace_root).await?;
            let _permit = crate::swarm::gate::act(workspace_root, &crate::swarm::gate::Action {
                kind: crate::swarm::gate::ActionKind::WhatsAppSend,
                max: Duration::from_secs(10),
            })?;
            let res = if redrives > 0 {
                // The earlier message failed without leaving the machine.
                // Its notice has a new code-owned key.
                let key = format!("{key}:message:r{redrives}");
                crate::whatsapp_queue::enqueue_text_once(&wa, &staged.chat, &staged.body, &staged.sender, &key)
                    .await
                    .map(|q| Delivered::Queued { outbound_id: q, note: format!("whatsapp outbound #{q} (notice)") })
            } else {
                crate::whatsapp_queue::enqueue_reply_request(
                    &wa,
                    &staged.chat,
                    &staged.sender,
                    &staged.body,
                    &staged.sender,
                    &format!("{key}:context"),
                    &format!("{key}:message"),
                    crate::whatsapp_queue::ReplyCheck { notes: Some(&staged.notes), since: Some(&staged.since) },
                )
                .await
                .map(|i| Delivered::Requested { inbox_id: i, note: format!("chat-session inbox #{i}: digest requested") })
            };
            wa.close().await;
            res
        }
        "discord-home" => {
            let channel = std::env::var("DISCORD_HOME_CHANNEL_ID")
                .ok()
                .filter(|c| !c.trim().is_empty())
                .context("DISCORD_HOME_CHANNEL_ID is not set")?;
            let rules = crate::secret_filter::CredentialRules::from_workspace(workspace_root);
            let body = discord_body(&outcome_message(t, &cfg.texts), &notes, |b| rules.redact(b).text);
            let ws = workspace_root.to_path_buf();
            let id = outbox_send(pool, &format!("{key}:discord"), &t.id, "discord-home", &body, |b, nonce| {
                let channel = channel.clone();
                let ws = ws.clone();
                async move { crate::discord_sdk::send_message_once(&ws, &channel, &b, true, &nonce).await }
            })
            .await?;
            Ok(Delivered::Sent(format!("discord message {id}")))
        }
        o => bail!("origin {o} has no delivery"),
    }
}

#[cfg(test)]
mod tests {
    /// Review of the first real run, M3: inside a systemd unit a worker
    /// starts in its own transient scope named with the instance's unit
    /// prefix; outside a unit, or without systemd-run, it starts directly.
    #[test]
    fn a_worker_started_inside_a_systemd_unit_gets_its_own_scope() {
        let t = tempfile::tempdir().unwrap();
        let tool = t.path().join("systemd-run");
        std::fs::write(&tool, "").unwrap();
        let tool = tool.to_string_lossy().into_owned();
        let ws = t.path().join("ws");
        std::fs::create_dir_all(&ws).unwrap();
        std::fs::write(ws.join(".env"), "NUCLEUS_LAUNCHD_PREFIX=test.nucleus\n").unwrap();
        assert_eq!(worker_scope(&ws, "ab12-cd", false, &tool), None, "not inside a unit");
        assert_eq!(worker_scope(&ws, "ab12-cd", true, "/nonexistent/systemd-run"), None, "no systemd-run");
        if std::env::var_os("NUCLEUS_LAUNCHD_PREFIX").is_some() || !cfg!(target_os = "linux") {
            return;
        }
        let args = worker_scope(&ws, "ab12-cd", true, &tool).unwrap();
        assert_eq!(args[0], tool);
        for a in ["--user", "--scope", "--collect", "--unit=test-nucleus-task-ab12-cd", "--"] {
            assert!(args.iter().any(|x| x == a), "{a}: {args:?}");
        }
        assert_eq!(args.last().map(String::as_str), Some("--"), "the worker's own command follows");
        assert!(!args.iter().any(|a| a.contains("KillMode")), "the scope keeps the default kill mode");
    }

    use super::*;

    /// The one DM allowlist value every test in this crate uses (tests share
    /// the process environment).
    pub(crate) const TEST_DM: &str = "5511999999999";

    async fn temp_pool() -> (tempfile::TempDir, SqlitePool) {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("memory")).unwrap();
        let pool = open(dir.path()).await.unwrap();
        (dir, pool)
    }

    fn cfg() -> TasksConfig {
        TasksConfig { tmux_session: "nucleus-test-tasks-unit".into(), ..TasksConfig::default() }
    }

    /// M8: however many notes a result has, its message fits the
    /// transport. A worker with many failed tools stores at most
    /// `STORED_NOTES_MAX_LINES`; a delivery carries a bounded part and counts
    /// the rest; the Discord body fits 2 000 characters after a redaction
    /// that lengthens the text.
    #[test]
    fn result_notes_never_make_a_result_undeliverable() {
        let texts = crate::config::TaskTexts::default();
        let many: Vec<String> = (0..500).map(|i| format!("⚠️ A step failed: mcp__server_{i}__a_rather_long_tool_name")).collect();
        let stored = stored_notes(&many, &texts);
        assert_eq!(stored.len(), STORED_NOTES_MAX_LINES);
        assert_eq!(stored.last().unwrap(), &format!("ℹ️ {} more checks by Nucleus were not kept", 500 - (STORED_NOTES_MAX_LINES - 1)));

        let mut t = sample_task();
        t.id = "ab12cd34ef567890".into();
        let delivered = delivered_notes(Some(&stored.join("\n")), &t, &texts);
        let chars: usize = delivered.iter().map(|l| l.chars().count() + 1).sum();
        assert!(delivered.len() <= DELIVERED_NOTES_MAX_LINES && chars <= DELIVERED_NOTES_MAX_CHARS, "{delivered:?}");
        let left = STORED_NOTES_MAX_LINES - (delivered.len() - 1);
        assert_eq!(delivered.last().unwrap(), &format!("ℹ️ {left} more checks by Nucleus: `nucleus tasks output ab12cd34`"));
        // A few notes go out whole, without a count line.
        let few = vec!["⚠️ A step failed: Bash".to_string()];
        assert_eq!(delivered_notes(Some(&few.join("\n")), &t, &texts), few);

        // A long result, a redaction that lengthens every `x` to 10
        // characters: the body still fits, with every note whole.
        let outcome = "x".repeat(10_000);
        let body = discord_body(&outcome, &delivered, |b| b.replace('x', "[REDACTED]"));
        assert!(body.chars().count() <= DISCORD_HARD_LIMIT, "{}", body.chars().count());
        assert!(body.ends_with(&delivered.join("\n")), "{body}");
    }

    /// ADR-049 C2: the runner and model recorded in a task's links at
    /// dispatch reach the session start exactly; a task with only a level
    /// link (from before the table) starts as before; a task without links
    /// keeps its profile; a recorded runner this build cannot run is refused
    /// with the named reason and nothing is started on another runner.
    #[tokio::test]
    async fn the_recorded_choice_reaches_the_session_start_and_an_unrunnable_runner_is_refused() {
        let (_d, pool) = temp_pool().await;
        let mk = |links: Vec<(&str, &str)>| NewTask {
            kind: "work-build".into(),
            title: "t".into(),
            brief: "b".into(),
            origin: "pipeline".into(),
            origin_ref: None,
            parent_id: None,
            requested_by: "pipeline".into(),
            links: links.into_iter().map(|(a, b)| (a.to_string(), b.to_string())).collect(),
            workdir: None,
            profile: WorkerProfile::Code,
            agent: None,
            host_pin: None,
            requirements: Default::default(),
        };
        use crate::models::{MODEL_LINK, RUNNER_LINK};
        use crate::work::levels::LEVEL_LINK;
        let links = |l: Vec<(&str, &str)>| l.into_iter().map(|(a, b)| (a.to_string(), b.to_string())).collect::<Vec<_>>();
        let chosen = create_dispatched(&pool, mk(vec![]), &links(vec![(LEVEL_LINK, "hard"), (RUNNER_LINK, "claude-code"), (MODEL_LINK, "model-of-hard")])).await.unwrap();
        let default = create_dispatched(&pool, mk(vec![]), &links(vec![(LEVEL_LINK, "simple"), (RUNNER_LINK, "claude-code"), (MODEL_LINK, "default")])).await.unwrap();
        let level_only = create_dispatched(&pool, mk(vec![]), &links(vec![(LEVEL_LINK, "hard")])).await.unwrap();
        let without = create(&pool, mk(vec![]), &Scope::Operator).await.unwrap();
        let unknown = create_dispatched(&pool, mk(vec![]), &links(vec![(LEVEL_LINK, "hard"), (RUNNER_LINK, "a-runner-of-a-later-build"), (MODEL_LINK, "m")])).await.unwrap();
        let no_tasks = create_dispatched(&pool, mk(vec![]), &links(vec![(LEVEL_LINK, "hard"), (RUNNER_LINK, "codex"), (MODEL_LINK, "m")])).await.unwrap();
        let ws = std::path::PathBuf::from("/tmp/ws");
        let claude = crate::config::ClaudeConfig {
            binary: "claude".into(),
            permission_mode: "auto".into(),
            disallowed_tools: vec![],
            sandbox: Default::default(),
        };
        let ctx = crate::session_profile::ProfileContext { workspace_root: &ws, claude: &claude, tmux_session: "nucleus-test", agent_label: "test" };
        let start = |id: String| {
            let pool = pool.clone();
            let p = SessionProfile::one_shot_utility(&ctx);
            async move { with_recorded_choice(&pool, &id, p).await.map(|p| p.into_parts().0) }
        };
        let s = start(chosen.id.clone()).await.unwrap();
        assert_eq!((s.runner, s.model.as_deref()), (crate::runner::RunnerId::ClaudeCode, Some("model-of-hard")));
        assert!(s.recorded_choice, "a recorded choice never falls back to another model (review C2-01)");
        assert!(!start(without.id.clone()).await.unwrap().recorded_choice);
        let s = start(default.id.clone()).await.unwrap();
        assert_eq!((s.runner, s.model), (crate::runner::RunnerId::ClaudeCode, None));
        let s = start(level_only.id.clone()).await.unwrap();
        assert_eq!((s.runner, s.model), (crate::runner::RunnerId::ClaudeCode, None));
        let s = start(without.id.clone()).await.unwrap();
        assert_eq!((s.runner, s.model), (crate::runner::RunnerId::ClaudeCode, None));
        let Err(e) = start(unknown.id.clone()).await else { panic!("an unknown runner is refused") };
        assert!(format!("{e:#}").starts_with("task-runner-unknown:"), "{e:#}");
        // A runner without a window runs task sessions (ADR-049 C3).
        let s = start(no_tasks.id.clone()).await.unwrap();
        assert_eq!((s.runner, s.model.as_deref(), s.recorded_choice), (crate::runner::RunnerId::Codex, Some("m"), true));
        assert_eq!(
            answered_model("{\"type\":\"user\"}\n{\"type\":\"assistant\",\"message\":{\"model\":\"m-1\",\"content\":[]}}\n").as_deref(),
            Some("m-1")
        );
        assert_eq!(answered_model("{\"type\":\"assistant\",\"message\":{\"model\":\"<synthetic>\"}}\n"), None);
    }

    /// Review C2-08 (M3, M4): the start records the recorded model; the
    /// answered model is written once, and another model than the recorded
    /// one ends the task with the named reason.
    #[tokio::test]
    async fn the_start_records_the_model_and_the_answer_is_checked_against_it() {
        let (_d, pool) = temp_pool().await;
        let mut nt = new_task("build");
        nt.origin = "pipeline".into();
        nt.requested_by = "pipeline".into();
        let choice = vec![("runner".to_string(), "claude-code".to_string()), ("model".to_string(), "m-hard".to_string())];
        let t = create_dispatched(&pool, nt, &choice).await.unwrap();
        let ws = std::path::PathBuf::from("/tmp/ws");
        let claude = crate::config::ClaudeConfig { binary: "claude".into(), permission_mode: "auto".into(), disallowed_tools: vec![], sandbox: Default::default() };
        let ctx = crate::session_profile::ProfileContext { workspace_root: &ws, claude: &claude, tmux_session: "nucleus-test", agent_label: "test" };
        let p = with_recorded_choice(&pool, &t.id, SessionProfile::one_shot_utility(&ctx)).await.unwrap();
        assert_eq!(start_record(&p), ("claude-code", "m-hard".to_string(), true));
        assert_eq!(start_record(&SessionProfile::one_shot_utility(&ctx)), ("claude-code", "default".to_string(), false));
        let line = |m: &str| format!("{{\"type\":\"assistant\",\"message\":{{\"model\":\"{m}\",\"content\":[]}}}}\n");
        assert!(note_answered(&pool, &t.id, "{\"type\":\"user\"}\n", Some("m-hard"), None).await.unwrap().is_none());
        assert!(matches!(note_answered(&pool, &t.id, &line("m-hard"), Some("m-hard"), None).await.unwrap(), Some(None)));
        let read = |pool: SqlitePool, id: String| async move {
            sqlx::query_scalar::<_, Option<String>>("SELECT answered_model FROM tasks WHERE id = ?1").bind(id).fetch_one(&pool).await.unwrap()
        };
        assert_eq!(read(pool.clone(), t.id.clone()).await.as_deref(), Some("m-hard"));
        match note_answered(&pool, &t.id, &line("m-other"), Some("m-hard"), None).await.unwrap() {
            Some(Some(Outcome::Failed(why))) => assert!(why.starts_with(crate::models::MODEL_DIFFERS), "{why}"),
            other => panic!("{other:?}"),
        }
        assert_eq!(read(pool.clone(), t.id.clone()).await.as_deref(), Some("m-hard"), "written once");
        assert!(matches!(note_answered(&pool, &t.id, &line("m-other"), None, None).await.unwrap(), Some(None)), "no recorded choice: no check");
    }

    // ── runners without a window (ADR-049 C3) ──

    /// A fake Codex on a pinned test path: records its pid, its arguments,
    /// its environment and its standard input; starts a child in its group
    /// (`sleep 60 &`, its pid recorded); sleeps `sleep_s`; writes `answer`
    /// to the `-o` file; prints `stderr` and exits `code`.
    fn fake_codex(dir: &Path, answer: &str, stderr: &str, code: i32, sleep_s: u32) -> crate::runner::Program {
        use std::os::unix::fs::PermissionsExt;
        let d = dir.display();
        let path = dir.join("codex");
        std::fs::write(
            &path,
            format!(
                "#!/bin/sh\necho $$ > \"{d}/pid\"\nprintf '%s\\n' \"$@\" > \"{d}/args\"\nenv > \"{d}/env\"\ncat > \"{d}/stdin\"\n\
                 sleep 60 &\necho $! > \"{d}/child\"\nout=''\nprev=''\nfor a in \"$@\"; do [ \"$prev\" = '-o' ] && out=\"$a\"; prev=\"$a\"; done\n\
                 sleep {sleep_s}\nprintf '%s' '{answer}'\nprintf '%s' '{stderr}' >&2\nexit {code}\n"
            ),
        )
        .unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        let sha256 = crate::agents::trust::hash_file(&path).ok();
        crate::runner::Program { path, sha256 }
    }

    fn pid_alive(pid: i32) -> bool {
        // SAFETY: signal 0 only checks that the process exists.
        unsafe { libc::kill(pid, 0) == 0 }
    }

    async fn read_pid(dir: &Path, name: &str) -> i32 {
        for _ in 0..100 {
            if let Some(p) = std::fs::read_to_string(dir.join(name)).ok().and_then(|t| t.trim().parse().ok()) {
                return p;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        panic!("no {name} file");
    }

    /// A claimed code task of the dispatcher with a recorded Codex choice,
    /// and the profile its worker starts (the fake program pinned).
    /// The operator's switch for windowless runners on macOS (review
    /// C3F-01), in workspace `ws`.
    fn allow_macos_runners(ws: &Path) {
        std::fs::write(ws.join("nucleus.toml"), "[agents]\nwindowless_runners_on_macos = true\n").unwrap();
    }

    async fn windowless_task(pool: &SqlitePool, dir: &Path, program: crate::runner::Program) -> (Task, SessionProfile) {
        let mut nt = new_task("build");
        nt.origin = "pipeline".into();
        nt.requested_by = "pipeline".into();
        nt.profile = WorkerProfile::Code;
        let choice = vec![("runner".to_string(), "codex".to_string()), ("model".to_string(), "m-x".to_string())];
        let t = create_dispatched(pool, nt, &choice).await.unwrap();
        assert!(matches!(claim(pool, &t.id, std::process::id(), 5).await.unwrap(), Claim::Claimed));
        let claude = crate::config::ClaudeConfig { binary: "claude".into(), permission_mode: "auto".into(), disallowed_tools: vec![], sandbox: Default::default() };
        let ctx = crate::session_profile::ProfileContext { workspace_root: dir, claude: &claude, tmux_session: "nucleus-test", agent_label: "test" };
        let p = with_recorded_choice(pool, &t.id, SessionProfile::one_shot_utility(&ctx).sandbox_profile(crate::sandbox::WriteProfile::Code))
            .await
            .unwrap()
            .program(program);
        (get(pool, &t.id, &Scope::Operator).await.unwrap(), p)
    }

    #[cfg(target_os="macos")]
    #[tokio::test]
    async fn the_task_program_selector_refuses_the_third_runner_with_either_macos_setting() {
        tokio::time::timeout(Duration::from_secs(60),async {
            const CHILD: &str="NUCLEUS_C7_PLATFORM_TEST";
            if std::env::var_os(CHILD).is_some() {
                let mut settings=Settings::load().unwrap();
                // A real canonical pin is valid, so deleting the platform
                // guard returns a Program and makes this assertion fail.
                assert!(crate::runner::opencode::pinned(&settings.agents).is_ok());
                for allowed in [false,true] {
                    settings.agents.windowless_runners_on_macos=allowed;
                    let error=windowless_program(&settings,&settings.identity.workspace_root,crate::runner::RunnerId::OpenCode).await.unwrap_err();
                    assert!(error.to_string().starts_with("task-runner-platform:"),"{error:#}");
                }
                return;
            }
            let(ws,work,_bin,opts)=crate::runner::opencode::tests::fixture("");
            let pin=opts.program.as_ref().unwrap();
            let mut config: toml::Value=toml::from_str(include_str!("../../nucleus.toml.example")).unwrap();
            let agents=config.as_table_mut().unwrap().entry("agents")
                .or_insert_with(||toml::Value::Table(Default::default())).as_table_mut().unwrap();
            agents.insert("opencode_bin".into(),toml::Value::String(pin.path.to_str().unwrap().into()));
            agents.insert("opencode_sha256".into(),toml::Value::String(pin.sha256.as_ref().unwrap().clone()));
            std::fs::write(ws.path().join("nucleus.toml"),toml::to_string(&config).unwrap()).unwrap();
            let home=ws.path().join("home");std::fs::create_dir(&home).unwrap();
            let mut child=tokio::process::Command::new(std::env::current_exe().unwrap());
            let output=child.args(["--exact","tasks::tests::the_task_program_selector_refuses_the_third_runner_with_either_macos_setting","--nocapture"])
                .env_clear().env(CHILD,"1").env("HOME",home).env("PATH","/usr/bin:/bin")
                .env("TMPDIR",std::env::temp_dir()).env("NUCLEUS_USER_NAME","fixture")
                .env("NUCLEUS_WORKSPACE_ROOT",ws.path()).env("NUCLEUS_TIER2_DIR",work.path())
                .current_dir(ws.path()).kill_on_drop(true).output().await.unwrap();
            assert!(output.status.success(),"{}{}",String::from_utf8_lossy(&output.stdout),String::from_utf8_lossy(&output.stderr));
            assert!(!work.path().join("version-env").exists(),"no runner process was started");
        }).await.unwrap();
    }

    #[cfg(target_os="linux")]
    #[tokio::test]
    async fn linux_third_runner_task_reaches_done_and_cleans_its_private_home() {
        tokio::time::timeout(Duration::from_secs(45),async {
            let (ws,work,_bin,opts)=crate::runner::opencode::tests::fixture(r#"printf '%s\n' '{"type":"text","part":{"text":"built it"}}'"#);
            let db=open(ws.path()).await.unwrap();
            let mut nt=new_task("build");nt.origin="pipeline".into();nt.requested_by="pipeline".into();nt.profile=WorkerProfile::Code;
            let links=vec![("runner".into(),"opencode".into()),("model".into(),"model-x".into()),("provider".into(),"fictional".into()),("level".into(),"simple".into())];
            let t=create_dispatched(&db,nt,&links).await.unwrap();
            assert!(matches!(claim(&db,&t.id,std::process::id(),5).await.unwrap(),Claim::Claimed));
            let t=get(&db,&t.id,&Scope::Operator).await.unwrap();
            let claude=crate::config::ClaudeConfig {binary:"claude".into(),permission_mode:"auto".into(),disallowed_tools:vec![],sandbox:Default::default()};
            let ctx=crate::session_profile::ProfileContext{workspace_root:work.path(),claude:&claude,tmux_session:"nucleus-test",agent_label:"test"};
            let profile=with_recorded_choice(&db,&t.id,SessionProfile::one_shot_utility(&ctx).sandbox_profile(crate::sandbox::WriteProfile::Code).state_root(ws.path())).await.unwrap().program(opts.program.unwrap());
            let mut sup=Supervisor::new(&cfg(),&t.id,std::process::id());
            let outcome=drive_windowless(ws.path(),&db,&t,&mut sup,profile,"brief").await.unwrap();
            let Outcome::Done{text,..}=outcome else{panic!("{outcome:?}")};
            assert_eq!(text,"built it");
            assert!(finish(&db,&t.id,TaskStatus::Done,Some(&text),None).await.unwrap());
            assert_eq!(get(&db,&t.id,&Scope::Operator).await.unwrap().status,TaskStatus::Done.as_str());
            assert_eq!(std::fs::read_dir(ws.path().join(crate::sandbox::RUNNER_PRIVATE_DIR)).unwrap().count(),0);
            db.close().await;
        }).await.unwrap();
    }

    /// ADR-049 C3 and its fix round (review C3-03): a windowless task runs
    /// its brief as the program's one prompt on standard input (not on the
    /// command line), inside Nucleus's command sandbox with the program's
    /// own sandbox off (`danger-full-access`, on both platforms: no nesting),
    /// the recorded model, a Codex home and a temporary folder in the run's
    /// private folder (a configuration written by code, the login read-only),
    /// and only the reduced environment and the run's marker; the
    /// workspace's `.env` cannot be read; its answer is the result.
    #[tokio::test]
    async fn a_windowless_task_runs_to_done_with_the_brief_on_standard_input() {
        tokio::time::timeout(Duration::from_secs(60), async {
            let (d, pool) = temp_pool().await;
            let dir = tempfile::tempdir().unwrap();
            std::fs::write(d.path().join(".env"), "NUCLEUS_SECRET_VALUE=x\n").unwrap();
            let mut prog = fake_codex(dir.path(), "built it", "", 0, 0);
            let script = std::fs::read_to_string(&prog.path).unwrap().replacen(
                "sleep 60 &",
                &format!(
                    "cat \"{env}\" > \"{dd}/secret\" 2>/dev/null || echo denied > \"{dd}/secret\"\n\
                     cat \"$CODEX_HOME/config.toml\" > \"{dd}/config\"\necho \"$TMPDIR\" > \"{dd}/tmpdir\"\nsleep 60 &",
                    env = d.path().join(".env").display(),
                    dd = dir.path().display()
                ),
                1,
            );
            std::fs::write(&prog.path, script).unwrap();
            prog.sha256 = crate::agents::trust::hash_file(&prog.path).ok();
            let (t, p) = windowless_task(&pool, dir.path(), prog).await;
            std::env::set_var("NUCLEUS_C3_NOT_PASSED", "x");
            let mut sup = Supervisor::new(&cfg(), &t.id, std::process::id());
            let brief = "Build item 1.\n<<<DATA-x>>> issue text $(touch pwned) <<<END-x>>>";
            allow_macos_runners(d.path());
            let o = drive_windowless(d.path(), &pool, &t, &mut sup, p, brief).await.unwrap();
            let Outcome::Done { text, .. } = o else { panic!("{o:?}") };
            assert_eq!(text, "built it");
            assert_eq!(std::fs::read_to_string(dir.path().join("stdin")).unwrap(), brief);
            let args = std::fs::read_to_string(dir.path().join("args")).unwrap();
            let sandboxed = crate::sandbox::command::mechanism().is_some();
            let want = if sandboxed { "danger-full-access" } else { "workspace-write" };
            assert!(!args.contains("Build item") && args.contains(want) && args.contains("m-x") && !args.contains("\n-o\n"), "{args}");
            if sandboxed {
                let secret = std::fs::read_to_string(dir.path().join("secret")).unwrap();
                assert_eq!(secret.trim(), "denied", "the workspace's .env is not readable");
                let config = std::fs::read_to_string(dir.path().join("config")).unwrap();
                assert!(config.contains("approval_policy = \"never\"") && config.contains("m-x") && !config.contains("mcp_servers"), "{config}");
                let tmp = std::fs::read_to_string(dir.path().join("tmpdir")).unwrap();
                assert!(tmp.contains("memory/runner-private/") && tmp.trim().ends_with("/tmp"), "{tmp}");
                let left: Vec<_> = std::fs::read_dir(d.path().join(crate::sandbox::RUNNER_PRIVATE_DIR)).unwrap().collect();
                assert!(left.is_empty(), "the private folder goes with the run");
            }
            assert!(!dir.path().join("pwned").exists());
            let env = std::fs::read_to_string(dir.path().join("env")).unwrap();
            assert!(!env.contains("NUCLEUS_C3_NOT_PASSED") && env.contains(crate::work::git::COMMAND_MARKER), "{env}");
            let row: (Option<String>, Option<String>) =
                sqlx::query_as("SELECT runner, model FROM tasks WHERE id = ?1").bind(&t.id).fetch_one(&pool).await.unwrap();
            assert_eq!((row.0.as_deref(), row.1.as_deref()), (Some("codex"), Some("m-x")));
        })
        .await
        .unwrap();
    }

    /// ADR-049 C3: a limit or login message of the program is a named
    /// reason, never a result; a long answer is cut with a note.
    #[tokio::test]
    async fn program_messages_are_named_reasons_and_results_are_bounded() {
        tokio::time::timeout(Duration::from_secs(60), async {
            for (answer, stderr, code, want) in [
                ("", "ERROR: You have hit your usage limit. Try again later.", 1, "task-runner-limit:"),
                ("", "Error: not logged in. Run codex login.", 1, "task-runner-login:"),
            ] {
                let (d, pool) = temp_pool().await;
                let dir = tempfile::tempdir().unwrap();
                let (t, p) = windowless_task(&pool, dir.path(), fake_codex(dir.path(), answer, stderr, code, 0)).await;
                let mut sup = Supervisor::new(&cfg(), &t.id, std::process::id());
                allow_macos_runners(d.path());
                match drive_windowless(d.path(), &pool, &t, &mut sup, p, "b").await.unwrap() {
                    Outcome::Failed(why) => assert!(why.starts_with(want), "{why}"),
                    o => panic!("{o:?}"),
                }
            }
            let long = "x".repeat(WINDOWLESS_RESULT_MAX_CHARS + 10);
            let Outcome::Done { text, .. } = windowless_outcome(Ok(long), None) else { panic!() };
            assert!(text.contains("the result was cut at") && text.chars().count() < WINDOWLESS_RESULT_MAX_CHARS + 200);
            // An answer that reads like a program message is a result (review
            // C3-06): program messages come only from a failed run's stderr.
            let short = "Rate limit reached; please try again later.";
            assert!(matches!(windowless_outcome(Ok(short.into()), Some("m-x")), Outcome::Done { .. }));
            let model_text = "The model is not available for your account.";
            assert!(matches!(windowless_outcome(Ok(model_text.into()), Some("m-x")), Outcome::Done { .. }));
            // A report that mentions a limit is a result.
            let report = format!("Done. {} The API has a rate limit, handled with retries.", "Details. ".repeat(50));
            assert!(matches!(windowless_outcome(Ok(report), None), Outcome::Done { .. }));
        })
        .await
        .unwrap();
    }

    /// ADR-049 C3: cancel and the runtime limit end the run's whole process
    /// group (the program and the child it started); the limit is a named
    /// reason.
    #[tokio::test]
    async fn cancel_and_the_runtime_limit_end_the_whole_process_group() {
        tokio::time::timeout(Duration::from_secs(90), async {
            for cancel in [true, false] {
                let (d, pool) = temp_pool().await;
                let dir = tempfile::tempdir().unwrap();
                let (t, p) = windowless_task(&pool, dir.path(), fake_codex(dir.path(), "late", "", 0, 30)).await;
                let mut sup = Supervisor::new(&cfg(), &t.id, std::process::id());
                if !cancel {
                    sup.limit = Duration::from_secs(2);
                }
                let (pool2, id, dpath) = (pool.clone(), t.id.clone(), dir.path().to_path_buf());
                let canceller = tokio::spawn(async move {
                    read_pid(&dpath, "child").await;
                    if cancel {
                        sqlx::query("UPDATE tasks SET status = 'cancelled' WHERE id = ?1").bind(&id).execute(&pool2).await.unwrap();
                    }
                });
                allow_macos_runners(d.path());
                let o = drive_windowless(d.path(), &pool, &t, &mut sup, p, "b").await.unwrap();
                canceller.await.unwrap();
                match (&o, cancel) {
                    (Outcome::Superseded, true) => {}
                    (Outcome::Failed(why), false) => assert!(why.starts_with("task-runner-time-limit:"), "{why}"),
                    _ => panic!("{o:?}"),
                }
                let (pid, child) = (read_pid(dir.path(), "pid").await, read_pid(dir.path(), "child").await);
                for _ in 0..50 {
                    if !pid_alive(pid) && !pid_alive(child) {
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(100)).await;
                }
                assert!(!pid_alive(pid) && !pid_alive(child), "cancel {cancel}: the program and its child are gone");
            }
        })
        .await
        .unwrap();
    }

    /// Review C2F-01: a recorded model whose first turn's reply is the
    /// program's "model unavailable" or "model not allowed for this
    /// account" message ends the task with `task-model-unavailable`, which
    /// the pipeline reads as not an attempt; without a recorded choice the
    /// old infrastructure text stays.
    #[tokio::test]
    async fn a_first_turn_model_message_ends_a_recorded_choice_as_unavailable() {
        let (_d, pool) = temp_pool().await;
        let t = create(&pool, new_task("t"), &Scope::Operator).await.unwrap();
        for reply in [
            "There's an issue with the selected model (m-x). It may not exist or you may not have access to it.",
            "The model m-x is not allowed for this account.",
        ] {
            let ev = || crate::turn_tracker::TrackEvent::TurnEnd { final_text: Some(reply.to_string()), pending_bg: 0, tool_failures: vec![] };
            let Some(Outcome::Failed(why)) = on_event(&pool, &t, ev(), Some("m-x"), None).await.unwrap() else { panic!() };
            assert_eq!(crate::models::ChoiceRefusal::of(&why), Some(crate::models::ChoiceRefusal::Unavailable), "{why}");
            let Some(Outcome::Failed(why)) = on_event(&pool, &t, ev(), None, None).await.unwrap() else { panic!() };
            assert_eq!(crate::models::ChoiceRefusal::of(&why), None, "{why}");
        }
        // A start failure of a recorded model is stored with its reason first.
        let e = anyhow::Error::new(crate::models::RecordedModelUnavailable::for_model(Some("m-x"))).context("spawning session (task)");
        let found = e.chain().find_map(|c| c.downcast_ref::<crate::models::RecordedModelUnavailable>()).unwrap().to_string();
        assert_eq!(crate::models::ChoiceRefusal::of(&found), Some(crate::models::ChoiceRefusal::Unavailable));
    }

    /// Review C3F-01 (a): on macOS a windowless runner is refused without the
    /// operator's setting; with it the sandbox is built.
    #[test]
    fn a_windowless_runner_on_macos_needs_the_setting() {
        let ws = tempfile::tempdir().unwrap();
        let work = tempfile::tempdir().unwrap();
        let prog_dir = tempfile::tempdir().unwrap();
        let prog = prog_dir.path().join("codex");
        std::fs::write(&prog, "").unwrap();
        let r = runner_sandbox(ws.path(), work.path(), &prog, None, false, true);
        if cfg!(target_os = "macos") {
            let e = r.err().expect("refused on macOS");
            assert!(format!("{e:#}").starts_with("task-runner-platform:"), "{e:#}");
            allow_macos_runners(ws.path());
        } else {
            assert!(r.is_ok());
        }
        assert!(runner_sandbox(ws.path(), work.path(), &prog, None, false, true).is_ok());
    }

    /// Reviews C3F-03, C3F-04: the program folder is refused when it is the
    /// home folder, contains the workspace or a forbidden place; the config
    /// marks the working folder untrusted; a read-only run hides the
    /// instruction files of its checkout.
    #[test]
    fn the_runner_sandbox_refuses_wide_program_folders_and_marks_the_project_untrusted() {
        let ws = tempfile::tempdir().unwrap();
        allow_macos_runners(ws.path());
        let home = PathBuf::from(std::env::var_os("HOME").unwrap());
        assert!(program_dir_refusal(ws.path(), &home).unwrap().contains("home folder"));
        assert!(program_dir_refusal(ws.path(), ws.path().parent().unwrap()).unwrap().contains("contains the workspace"));
        assert!(program_dir_refusal(ws.path(), Path::new("/")).is_some());
        let other = tempfile::tempdir().unwrap();
        assert_eq!(program_dir_refusal(ws.path(), other.path()), None);
        let work = tempfile::tempdir().unwrap();
        std::fs::write(work.path().join("AGENTS.md"), "x").unwrap();
        std::fs::create_dir_all(work.path().join("a/.codex")).unwrap();
        std::fs::write(work.path().join("a/AGENTS.override.md"), "x").unwrap();
        std::fs::create_dir_all(work.path().join(".git/AGENTS.md")).unwrap();
        let prog = other.path().join("codex");
        std::fs::write(&prog, "").unwrap();
        let (rs, private) = runner_sandbox(ws.path(), work.path(), &prog, Some("m-x"), true, true).unwrap();
        let c = work.path().canonicalize().unwrap();
        assert!(rs.checkout_read_only);
        let config = std::fs::read_to_string(private.0.join(crate::runner::codex::CODEX_HOME_DIR).join("config.toml")).unwrap();
        assert!(config.contains(&format!("[projects.\"{}\"]\ntrust_level = \"untrusted\"", c.display())), "{config}");
        let (rs, _p) = runner_sandbox(ws.path(), work.path(), &prog, None, false, true).unwrap();
        assert!(!rs.checkout_read_only, "a builder writes its clone");
        // A program in the home folder itself is refused.
        assert!(runner_sandbox(ws.path(), work.path(), &home.join("codex"), None, false, true).is_err());
    }

    /// Review C3-10 (mutation a): the sweep ends a windowless run's process
    /// group when its worker died, from the record in the task's row.
    #[tokio::test]
    async fn the_sweep_ends_the_group_of_a_run_whose_worker_died() {
        use std::os::unix::process::CommandExt;
        let (d, pool) = temp_pool().await;
        let t = create(&pool, new_task("t"), &Scope::Operator).await.unwrap();
        // The run's group leader, with the marker: on Linux sleep; on macOS a
        // program that is not Apple's (macOS does not report the
        // environment of Apple's programs, and ends a copy of one).
        let (prog, args): (&str, Vec<&str>) = if cfg!(target_os = "macos") {
            ("/opt/homebrew/bin/python3", vec!["-c", "import time; time.sleep(30)"])
        } else {
            ("/bin/sleep", vec!["30"])
        };
        if !Path::new(prog).exists() {
            eprintln!("skipped: {prog} is not on this machine");
            return;
        }
        let _ = d.path();
        let token = crate::sandbox::command::new_token();
        let mut child = std::process::Command::new(prog).args(args).env(crate::work::git::COMMAND_MARKER, &token).process_group(0).spawn().unwrap();
        std::thread::sleep(Duration::from_millis(300));
        let pid = child.id() as i32;
        let rec = crate::sandbox::command::CommandRecord { token, pgid: pid, leader_start: crate::sandbox::command::process_start(pid) };
        if !crate::sandbox::command::process_env_has(pid, crate::work::git::COMMAND_MARKER, &rec.token) {
            let _ = child.kill();
            eprintln!("SKIPPED: the copy's environment is not reported");
            return; // this machine does not report the copy's environment
        }
        sqlx::query("UPDATE tasks SET status = 'running', runner_pid = 999999, heartbeat_at = '2000-01-01T00:00:00Z', run_group = ?2 WHERE id = ?1")
            .bind(&t.id)
            .bind(rec.to_line())
            .execute(&pool)
            .await
            .unwrap();
        assert!(child.try_wait().unwrap().is_none(), "the leader runs before the sweep");
        let marked = sweep(d.path(), &pool, &cfg()).await.unwrap();
        assert_eq!(marked.len(), 1);
        let mut ended = false;
        for _ in 0..20 {
            if child.try_wait().unwrap().is_some() {
                ended = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        let _ = child.kill();
        assert!(ended, "the sweep ended the run's leader");
    }

    /// Review C2-03: the choice links are the dispatcher's. `create` (the
    /// path of `nucleus tasks start` for every caller) refuses each of them
    /// with a named error, and links written into another task's rows are
    /// not read as a choice.
    #[tokio::test]
    async fn only_the_dispatcher_records_a_choice() {
        let (_d, pool) = temp_pool().await;
        let mk = |origin: &str, by: &str, links: Vec<(String, String)>| NewTask {
            kind: "general".into(),
            title: "t".into(),
            brief: "b".into(),
            origin: origin.into(),
            origin_ref: None,
            parent_id: None,
            requested_by: by.into(),
            links,
            workdir: None,
            profile: WorkerProfile::ReadOnly,
            agent: None,
            host_pin: None,
            requirements: Default::default(),
        };
        for rel in CHOICE_LINKS {
            for (origin, by) in [("cli", "operator"), ("whatsapp-dm", "model"), ("pipeline", "pipeline")] {
                let e = create(&pool, mk(origin, by, vec![(rel.to_string(), "x".to_string())]), &Scope::Operator).await.unwrap_err();
                assert!(e.to_string().starts_with("task-link-reserved:"), "{rel}: {e}");
            }
        }
        let choice = vec![("runner".to_string(), "claude-code".to_string()), ("model".to_string(), "some-model".to_string())];
        assert!(create_dispatched(&pool, mk("cli", "operator", vec![]), &choice).await.is_err(), "only a pipeline task");
        // A task whose rows carry choice links without being the
        // dispatcher's: not read.
        let other = create(&pool, mk("cli", "operator", vec![]), &Scope::Operator).await.unwrap();
        sqlx::query("INSERT INTO task_links (task_id, rel, target, created_at) VALUES (?1, 'model', 'some-model', 't'), (?1, 'runner', 'claude-code', 't')")
            .bind(&other.id)
            .execute(&pool)
            .await
            .unwrap();
        assert!(choice_links(&pool, &other.id).await.unwrap().is_empty());
        let mine = create_dispatched(&pool, mk("pipeline", "pipeline", vec![]), &choice).await.unwrap();
        assert_eq!(choice_links(&pool, &mine.id).await.unwrap().len(), 2);
    }

    /// ADR-049 C1: a worker of an earlier build neither claims nor ends a
    /// task once a newer build has migrated tasks.db; the task keeps its
    /// state for the sweep.
    #[tokio::test]
    async fn c1_a_task_transition_is_refused_in_a_newer_tasks_db() {
        tokio::time::timeout(Duration::from_secs(30), async {
            let (_d, pool) = temp_pool().await;
            let queued = create(&pool, new_task("queued"), &Scope::Operator).await.unwrap();
            let running = create(&pool, new_task("running"), &Scope::Operator).await.unwrap();
            assert!(matches!(claim(&pool, &running.id, 1, 5).await.unwrap(), Claim::Claimed));
            let newer = SCHEMA.versions().last().unwrap() + 1;
            sqlx::query("INSERT INTO schema_migrations VALUES (?1, 'a newer build', 'now')").bind(newer).execute(&pool).await.unwrap();
            let e = match claim(&pool, &queued.id, 1, 5).await {
                Err(e) => e,
                Ok(_) => panic!("the claim was not refused"),
            };
            assert_eq!(e.downcast_ref::<crate::migrate::SchemaAhead>().unwrap().unknown, vec![newer]);
            let e = finish(&pool, &running.id, TaskStatus::Done, Some("result"), None).await.unwrap_err();
            assert!(e.downcast_ref::<crate::migrate::SchemaAhead>().is_some(), "{e:#}");
            assert_eq!(get(&pool, &queued.id, &Scope::Operator).await.unwrap().status, "queued");
            let r = get(&pool, &running.id, &Scope::Operator).await.unwrap();
            assert_eq!((r.status.as_str(), r.result), ("running", None), "no result written");
        })
        .await
        .expect("time limit");
    }

    /// ADR-049 C1 fix round M2: a worker refused by the fence (or the
    /// install gate) records it; the sweep then marks its task with
    /// `INTERRUPTED_BY_INSTALL`, which the pipeline starts again, and
    /// removes the record. Another stale task keeps the usual reason.
    #[tokio::test]
    async fn c1_fix_a_task_stopped_by_an_install_is_marked_as_such() {
        tokio::time::timeout(Duration::from_secs(30), async {
            let (d, pool) = temp_pool().await;
            let a = create(&pool, new_task("stopped by an install"), &Scope::Operator).await.unwrap();
            let b = create(&pool, new_task("crashed"), &Scope::Operator).await.unwrap();
            for t in [&a, &b] {
                claim(&pool, &t.id, 1, 6).await.unwrap();
                sqlx::query("UPDATE tasks SET heartbeat_at = '2020-01-01T00:00:00.000Z', runner_pid = NULL WHERE id = ?1")
                    .bind(&t.id)
                    .execute(&pool)
                    .await
                    .unwrap();
            }
            let fence = anyhow::Error::new(crate::migrate::SchemaAhead { db: TASKS_DB_PATH.into(), unknown: vec![99], known_last: 10 })
                .context("finishing the task");
            assert!(stopped_by_install(&fence));
            assert!(!stopped_by_install(&anyhow::anyhow!("another error")));
            note_stopped_by_install(d.path(), &a.id);
            note_stopped_by_install(d.path(), "../not-a-task-id");
            assert!(!d.path().join("memory/not-a-task-id").exists());
            sweep(d.path(), &pool, &cfg()).await.unwrap();
            let a = get(&pool, &a.id, &Scope::Operator).await.unwrap();
            let b = get(&pool, &b.id, &Scope::Operator).await.unwrap();
            assert!(ended_by_install(&a), "{:?}", a.error);
            assert!(!ended_by_install(&b) && b.status == "interrupted");
            assert!(!d.path().join(STOPPED_BY_INSTALL_DIR).join(&a.id).exists(), "the record is removed");
        })
        .await
        .expect("time limit");
    }

    // ── nodes (ADR-047) ──

    fn nodes_cfg(enabled: bool) -> crate::config::NodesConfig {
        let mut c = crate::config::NodesConfig::default();
        c.enabled = enabled;
        c.name = "mac".into();
        c
    }

    #[tokio::test]
    async fn nodes_off_keeps_every_task_here() {
        let (_d, pool) = temp_pool().await;
        let t = create(&pool, new_task("plain"), &Scope::Operator).await.unwrap();
        assert!(matches!(claim(&pool, &t.id, 1, 5).await.unwrap(), Claim::Claimed));
        assert!(place_with(&nodes_cfg(false), &pool, &t, Ok(vec![])).await.unwrap().is_none());
        let t = get(&pool, &t.id, &Scope::Operator).await.unwrap();
        assert_eq!((t.host, t.host_pin, t.requirements), (None, None, None));
        assert!(events(&pool, &t.id).await.unwrap().iter().all(|e| e.kind != "placed"));
        // A pinned task cannot run with nodes off.
        let mut pinned = new_task("pinned");
        pinned.host_pin = Some("homelab".into());
        let p = create(&pool, pinned, &Scope::Operator).await.unwrap();
        assert!(place_with(&nodes_cfg(false), &pool, &p, Ok(vec![])).await.is_err());
        let mut bad = new_task("bad pin");
        bad.host_pin = Some("../x".into());
        assert!(create(&pool, bad, &Scope::Operator).await.is_err());
    }

    #[tokio::test]
    async fn a_task_with_a_workdir_stays_on_this_machine() {
        let (d, pool) = temp_pool().await;
        let mut nt = new_task("pipeline");
        nt.workdir = Some(d.path().to_path_buf());
        let t = create(&pool, nt, &Scope::Operator).await.unwrap();
        assert!(matches!(claim(&pool, &t.id, 1, 5).await.unwrap(), Claim::Claimed));
        assert!(place_with(&nodes_cfg(true), &pool, &t, Ok(vec![])).await.unwrap().is_none());
        assert_eq!(get(&pool, &t.id, &Scope::Operator).await.unwrap().host.as_deref(), Some("mac"));
        // With a pin to another node the folder is on that node (ADR-049
        // §3.2): with that node unreachable the task runs nowhere, never
        // here.
        let mut nt = new_task("pipeline pinned away");
        nt.workdir = Some(d.path().to_path_buf());
        nt.host_pin = Some("homelab".into());
        let t = create(&pool, nt, &Scope::Operator).await.unwrap();
        assert!(matches!(claim(&pool, &t.id, 1, 5).await.unwrap(), Claim::Claimed));
        assert!(place_with(&nodes_cfg(true), &pool, &t, Ok(vec![])).await.is_err());
        assert_ne!(get(&pool, &t.id, &Scope::Operator).await.unwrap().host.as_deref(), Some("mac"));
    }

    /// P8 fix round (L6): a queued task gets a node host and folder only
    /// when it is pinned to that node and still queued.
    #[tokio::test]
    async fn set_queued_remote_needs_the_pin_and_a_queued_task() {
        let (_d, pool) = temp_pool().await;
        let mut nt = new_task("builder");
        nt.host_pin = Some("homelab".into());
        let t = create(&pool, nt, &Scope::Operator).await.unwrap();
        assert!(!set_queued_remote(&pool, &t.id, "laptop", None).await.unwrap(), "another node than the pin");
        assert!(set_queued_remote(&pool, &t.id, "homelab", Some(Path::new("/srv/roots/acme__widget/clone-x"))).await.unwrap());
        let got = get(&pool, &t.id, &Scope::Operator).await.unwrap();
        assert_eq!((got.host.as_deref(), got.workdir.as_deref()), (Some("homelab"), Some("/srv/roots/acme__widget/clone-x")));
        assert!(set_queued_remote(&pool, &t.id, "homelab", Some(Path::new("relative"))).await.is_err());
        let unpinned = create(&pool, new_task("plain"), &Scope::Operator).await.unwrap();
        assert!(!set_queued_remote(&pool, &unpinned.id, "homelab", None).await.unwrap(), "a task without the pin");
        assert!(matches!(claim(&pool, &t.id, 1, 5).await.unwrap(), Claim::Claimed));
        assert!(!set_queued_remote(&pool, &t.id, "homelab", None).await.unwrap(), "a task no longer queued");
    }

    /// Review C2-08 (M6), ADR-049 C3: a node refuses a recorded choice it
    /// cannot start (here a runner it has no pinned binary of) with the
    /// named reason, and starts nothing.
    #[tokio::test]
    async fn a_node_is_never_asked_to_start_a_recorded_model() {
        use crate::node::sign::Signer;
        let (d, pool) = temp_pool().await;
        let node_dir = tempfile::tempdir().unwrap();
        let base = node_dir.path().canonicalize().unwrap();
        let signer = std::sync::Arc::new(Signer::from_pkcs8(&Signer::generate().unwrap()).unwrap());
        let (state, host) = crate::node::server::tests::test_node_roots(&base, &base, &signer, 2, false, vec![]);
        let addr = crate::node::client::tests::start(state).await;
        let c = crate::node::client::tests::client(addr, signer.clone(), "homelab.example-tailnet.ts.net", "mac");
        let mut nt = new_task("build");
        nt.origin = "pipeline".into();
        nt.requested_by = "pipeline".into();
        let choice = vec![("runner".to_string(), "codex".to_string()), ("model".to_string(), "m-hard".to_string())];
        let t = create_dispatched(&pool, nt, &choice).await.unwrap();
        let mut sup = Supervisor::new(&cfg(), &t.id, 1);
        let posture = crate::node::server::tests::FAKE_POSTURE.to_string();
        let o = drive_remote(d.path(), &pool, &t, &mut sup, &c, posture, &RemoteApprovals::default()).await.unwrap();
        let Outcome::Failed(why) = o else { panic!("{o:?}") };
        assert_eq!(crate::models::ChoiceRefusal::of(&why), Some(crate::models::ChoiceRefusal::OnNode), "{why}");
        assert_eq!(host.spawned.load(std::sync::atomic::Ordering::SeqCst), 0);
    }

    /// ADR-049 §3.2 (runs package P4): a task whose working directory is a
    /// folder on a node (an item's clone there) is created without a local
    /// folder, placed on that node only, and started there in that folder;
    /// the node refuses a folder outside its `[nodes] workdir_roots`.
    #[tokio::test]
    async fn a_remote_workdir_runs_on_its_node_in_that_folder() {
        use crate::node::sign::Signer;
        let (d, pool) = temp_pool().await;
        let node_dir = tempfile::tempdir().unwrap();
        let base = node_dir.path().canonicalize().unwrap();
        let roots = base.join("roots");
        let clone = roots.join("acme__widget/clone-x");
        std::fs::create_dir_all(&clone).unwrap();
        let signer = std::sync::Arc::new(Signer::from_pkcs8(&Signer::generate().unwrap()).unwrap());
        let (state, host) = crate::node::server::tests::test_node_roots(&base, &base, &signer, 2, false, vec![roots.to_string_lossy().into_owned()]);
        let addr = crate::node::client::tests::start(state).await;
        let client = || crate::node::client::tests::client(addr, signer.clone(), "homelab.example-tailnet.ts.net", "mac");

        // No local folder needed, but the path must be absolute, without `..`.
        for bad in [PathBuf::from("relative/clone"), base.join("roots/../etc")] {
            let mut nt = new_task("remote clone");
            nt.workdir = Some(bad);
            nt.host_pin = Some("homelab".into());
            assert!(create(&pool, nt, &Scope::Operator).await.is_err());
        }
        // Without a pin a missing folder is refused, as before.
        let mut nt = new_task("local");
        nt.workdir = Some(base.join("no-such-folder"));
        assert!(create(&pool, nt, &Scope::Operator).await.is_err());

        let mut nt = new_task("remote clone");
        nt.workdir = Some(clone.clone());
        nt.host_pin = Some("homelab".into());
        let t = create(&pool, nt, &Scope::Operator).await.unwrap();
        assert!(remote_workdir(&nodes_cfg(true), &t));
        assert!(matches!(claim(&pool, &t.id, 1, 5).await.unwrap(), Claim::Claimed));
        let c = place_with(&nodes_cfg(true), &pool, &t, Ok(vec![client()])).await.unwrap().expect("on the node");
        assert_eq!(c.node(), "homelab");
        let t = get(&pool, &t.id, &Scope::Operator).await.unwrap();
        assert_eq!(t.host.as_deref(), Some("homelab"));
        let mut sup = Supervisor::new(&cfg(), &t.id, 1);
        let posture = crate::node::server::tests::FAKE_POSTURE.to_string();
        let outcome = drive_remote(d.path(), &pool, &t, &mut sup, &c, posture.clone(), &RemoteApprovals::default()).await.unwrap();
        assert!(matches!(outcome, Outcome::Done { .. }));
        assert_eq!(host.spawned.load(std::sync::atomic::Ordering::SeqCst), 1);

        // A folder outside the node's roots: the node refuses the start.
        let outside = base.join("outside");
        std::fs::create_dir_all(&outside).unwrap();
        let mut nt = new_task("remote outside");
        nt.workdir = Some(outside);
        nt.host_pin = Some("homelab".into());
        let t = create(&pool, nt, &Scope::Operator).await.unwrap();
        assert!(matches!(claim(&pool, &t.id, 1, 5).await.unwrap(), Claim::Claimed));
        let c = place_with(&nodes_cfg(true), &pool, &t, Ok(vec![client()])).await.unwrap().expect("on the node");
        let mut sup = Supervisor::new(&cfg(), &t.id, 1);
        let r = drive_remote(d.path(), &pool, &t, &mut sup, &c, posture, &RemoteApprovals::default()).await;
        assert!(r.is_err() || !matches!(r, Ok(Outcome::Done { .. })), "a start outside the roots must not run");
        assert_eq!(host.spawned.load(std::sync::atomic::Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn a_pinned_task_runs_on_its_node_and_its_transcript_comes_back() {
        use crate::node::sign::Signer;
        let (d, pool) = temp_pool().await;
        let node_dir = tempfile::tempdir().unwrap();
        let signer = std::sync::Arc::new(Signer::from_pkcs8(&Signer::generate().unwrap()).unwrap());
        let (state, host) = crate::node::server::tests::test_node(node_dir.path(), &signer, 2);
        let addr = crate::node::client::tests::start(state).await;
        let client = || crate::node::client::tests::client(addr, signer.clone(), "homelab.example-tailnet.ts.net", "mac");

        let mut nt = new_task("remote");
        nt.host_pin = Some("homelab".into());
        nt.requirements = crate::node::placement::Requirements::parse("toolchain:none-such-tool").unwrap();
        let t = create(&pool, nt, &Scope::Operator).await.unwrap();
        assert!(t.requirements.as_deref().unwrap().contains("none-such-tool"));
        assert!(matches!(claim(&pool, &t.id, 1, 5).await.unwrap(), Claim::Claimed));
        // The fake node lacks the required toolchain: the pin fails closed.
        let e = place_with(&nodes_cfg(true), &pool, &t, Ok(vec![client()])).await.unwrap_err();
        assert!(format!("{e:#}").contains("lacks"), "{e:#}");

        let mut nt = new_task("remote");
        nt.host_pin = Some("homelab".into());
        let t = create(&pool, nt, &Scope::Operator).await.unwrap();
        assert!(matches!(claim(&pool, &t.id, 1, 5).await.unwrap(), Claim::Claimed));
        let c = place_with(&nodes_cfg(true), &pool, &t, Ok(vec![client()])).await.unwrap().expect("remote");
        assert_eq!(c.node(), "homelab");
        let t = get(&pool, &t.id, &Scope::Operator).await.unwrap();
        assert_eq!(t.host.as_deref(), Some("homelab"));

        let mut sup = Supervisor::new(&cfg(), &t.id, 1);
        let posture = crate::node::server::tests::FAKE_POSTURE.to_string();
        let outcome = drive_remote(d.path(), &pool, &t, &mut sup, &c, posture, &RemoteApprovals::default()).await.unwrap();
        let Outcome::Done { text, .. } = outcome else { panic!("not done") };
        assert!(text.starts_with("echo: [Nucleus background task"), "{text}");
        assert_eq!(host.spawned.load(std::sync::atomic::Ordering::SeqCst), 1);
        // The node session is closed and the transcript copy is here.
        assert!(!host.alive.load(std::sync::atomic::Ordering::SeqCst));
        let t = get(&pool, &t.id, &Scope::Operator).await.unwrap();
        let copy = PathBuf::from(t.transcript_path.unwrap());
        assert!(copy.starts_with(d.path()));
        // Review L8: the copy is the owner's only.
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(std::fs::metadata(&copy).unwrap().permissions().mode() & 0o777, 0o600);
        }
        assert!(std::fs::read_to_string(copy).unwrap().contains("turn_duration"));
        assert!(t.tmux_window.unwrap().starts_with("homelab:"));
        let kinds: Vec<String> = events(&pool, &t.id).await.unwrap().into_iter().map(|e| e.kind).collect();
        assert!(kinds.contains(&"placed".to_string()));
    }

    #[tokio::test]
    async fn placement_skips_a_node_that_does_not_answer() {
        use crate::node::sign::Signer;
        let (_d, pool) = temp_pool().await;
        let signer = std::sync::Arc::new(Signer::from_pkcs8(&Signer::generate().unwrap()).unwrap());
        // Nothing listens on this port.
        let dead = {
            let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            l.local_addr().unwrap()
        };
        let c = crate::node::client::tests::client(dead, signer, "homelab.example-tailnet.ts.net", "mac");
        // A requirement this machine meets, so placement asks the peers.
        let mut nt = new_task("anywhere");
        nt.requirements = crate::node::placement::Requirements::parse("ram:1").unwrap();
        let t = create(&pool, nt, &Scope::Operator).await.unwrap();
        assert!(matches!(claim(&pool, &t.id, 1, 5).await.unwrap(), Claim::Claimed));
        assert!(place_with(&nodes_cfg(true), &pool, &t, Ok(vec![c])).await.unwrap().is_none());
        assert_eq!(get(&pool, &t.id, &Scope::Operator).await.unwrap().host.as_deref(), Some("mac"));
        // Pinned to the silent node: an error that says so.
        let mut nt = new_task("pinned");
        nt.host_pin = Some("homelab".into());
        let t = create(&pool, nt, &Scope::Operator).await.unwrap();
        let signer = std::sync::Arc::new(Signer::from_pkcs8(&Signer::generate().unwrap()).unwrap());
        let c = crate::node::client::tests::client(dead, signer, "homelab.example-tailnet.ts.net", "mac");
        let e = place_with(&nodes_cfg(true), &pool, &t, Ok(vec![c])).await.unwrap_err();
        assert!(format!("{e:#}").contains("did not answer"), "{e:#}");
    }

    /// Review H1: a task with no requirement (the chat default) stays on the
    /// control plane although an idle node has far more free capacity; the
    /// nodes are not even asked. A chat task's declared needs keep it there
    /// too.
    #[tokio::test]
    async fn a_task_without_requirements_stays_on_the_control_plane() {
        use crate::node::sign::Signer;
        let (_d, pool) = temp_pool().await;
        let node_dir = tempfile::tempdir().unwrap();
        let signer = std::sync::Arc::new(Signer::from_pkcs8(&Signer::generate().unwrap()).unwrap());
        let (state, host) = crate::node::server::tests::test_node(node_dir.path(), &signer, 64);
        let addr = crate::node::client::tests::start(state).await;
        let client = || crate::node::client::tests::client(addr, signer.clone(), "homelab.example-tailnet.ts.net", "mac");
        let mut cfg = nodes_cfg(true);
        cfg.max_sessions = 1;
        let chat = Scope::Origin { origin: "whatsapp-dm".into(), origin_ref: "x".into() };
        for (title, reqs, scope) in [
            ("plain", crate::node::placement::Requirements::default(), Scope::Operator),
            ("from chat", crate::node::placement::Requirements::chat_default(), chat.clone()),
            ("db and vault", crate::node::placement::Requirements::parse("needs:db,needs:vault").unwrap(), Scope::Operator),
        ] {
            let mut nt = new_task(title);
            nt.requirements = reqs;
            let t = create(&pool, nt, &scope).await.unwrap();
            assert!(matches!(claim(&pool, &t.id, 1, 5).await.unwrap(), Claim::Claimed));
            assert!(place_with(&cfg, &pool, &t, Ok(vec![client()])).await.unwrap().is_none(), "{title}");
            let t = get(&pool, &t.id, &Scope::Operator).await.unwrap();
            assert_eq!(t.host.as_deref(), Some("mac"), "{title}");
        }
        assert_eq!(host.spawned.load(std::sync::atomic::Ordering::SeqCst), 0);
        // A database-bound task pinned to the node fails instead of moving.
        let mut nt = new_task("db pinned away");
        nt.requirements = crate::node::placement::Requirements::parse("needs:db").unwrap();
        nt.host_pin = Some("homelab".into());
        let t = create(&pool, nt, &Scope::Operator).await.unwrap();
        assert!(matches!(claim(&pool, &t.id, 1, 5).await.unwrap(), Claim::Claimed));
        let e = place_with(&cfg, &pool, &t, Ok(vec![client()])).await.unwrap_err();
        assert!(format!("{e:#}").contains("databases"), "{e:#}");
        // An operator task that opts in (a Linux-only need) goes to the node.
        let mut nt = new_task("opted in");
        nt.requirements = crate::node::placement::Requirements::parse("toolchain:none-here").unwrap();
        let t = create(&pool, nt, &Scope::Operator).await.unwrap();
        assert!(matches!(claim(&pool, &t.id, 1, 5).await.unwrap(), Claim::Claimed));
        // Neither machine has that toolchain: an error, never a silent run here.
        assert!(place_with(&cfg, &pool, &t, Ok(vec![client()])).await.is_err());
    }

    /// Review L4: a task with a working directory keeps its requirements;
    /// this machine must meet them.
    #[tokio::test]
    async fn a_workdir_task_keeps_its_requirements() {
        let (d, pool) = temp_pool().await;
        let mut nt = new_task("pipeline with needs");
        nt.workdir = Some(d.path().to_path_buf());
        nt.requirements = crate::node::placement::Requirements::parse("toolchain:none-such-tool").unwrap();
        let t = create(&pool, nt, &Scope::Operator).await.unwrap();
        assert!(matches!(claim(&pool, &t.id, 1, 5).await.unwrap(), Claim::Claimed));
        let e = place_with(&nodes_cfg(true), &pool, &t, Ok(vec![])).await.unwrap_err();
        assert!(format!("{e:#}").contains("none-such-tool"), "{e:#}");
        assert_eq!(get(&pool, &t.id, &Scope::Operator).await.unwrap().host, None);
    }

    /// ADR-040 on ADR-047 with ADR-044: a worker on a node whose push git's
    /// pre-push check stops waits for the operator exactly as a local
    /// worker (review M2: it used to end the task "done"): the request is
    /// recorded in the control plane's store (never the node's) for the
    /// task's session, the decision message reaches the session through the
    /// node, the approval covers the push once, and a tool failure of an
    /// earlier turn still reaches the result.
    #[tokio::test]
    async fn a_remote_worker_waits_for_an_approval_through_the_node() {
        use crate::approvals::remote::{HookAsk, NodeAsk};
        use crate::node::sign::Signer;
        use std::sync::atomic::Ordering;
        let (d, pool) = temp_pool().await;
        let node_dir = tempfile::tempdir().unwrap();
        let signer = std::sync::Arc::new(Signer::from_pkcs8(&Signer::generate().unwrap()).unwrap());
        let (state, host) = crate::node::server::tests::test_node(node_dir.path(), &signer, 2);
        host.quiet.store(true, Ordering::SeqCst);
        let addr = crate::node::client::tests::start(state.clone()).await;
        let c = crate::node::client::tests::client(addr, signer.clone(), "homelab.example-tailnet.ts.net", "mac");
        let mut nt = new_task("remote push");
        nt.host_pin = Some("homelab".into());
        let t = create(&pool, nt, &Scope::Operator).await.unwrap();
        assert!(matches!(claim(&pool, &t.id, 1, 5).await.unwrap(), Claim::Claimed));
        let c = place_with(&nodes_cfg(true), &pool, &t, Ok(vec![c])).await.unwrap().expect("remote");
        let t = get(&pool, &t.id, &Scope::Operator).await.unwrap();
        let worker = {
            let (pool, t, c, ws) = (pool.clone(), t.clone(), c.clone(), d.path().to_path_buf());
            tokio::spawn(async move {
                let mut sup = Supervisor::new(&cfg(), &t.id, 1);
                let posture = crate::node::server::tests::FAKE_POSTURE.to_string();
                drive_remote(&ws, &pool, &t, &mut sup, &c, posture, &RemoteApprovals::default()).await
            })
        };
        async fn until<F: Fn() -> bool>(what: &str, f: F) {
            for _ in 0..1500 {
                if f() {
                    return;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            panic!("timed out waiting for {what}");
        }
        until("the brief", || host.typed.lock().unwrap().len() == 1).await;
        let (sid, _, transcript) = state.sessions_for_tests().await.pop().unwrap();
        let append = |lines: Vec<serde_json::Value>| {
            use std::io::Write;
            let mut f = std::fs::OpenOptions::new().append(true).open(&transcript).unwrap();
            for l in lines {
                writeln!(f, "{l}").unwrap();
            }
        };
        let asker = crate::node::server::Asker { task_id: t.id.clone(), session_id: sid.clone() };
        let push = || HookAsk {
            ask: NodeAsk::PrePush {
                remote: "origin".into(),
                url: "https://example.invalid/acme/widget.git".into(),
                repo: "/srv/work/widget".into(),
                updates: vec![format!("refs/heads/main {} refs/heads/main {}", "a".repeat(40), crate::approvals::prepush::ZERO)],
            },
            wait_secs: 20,
        };

        // 1. git's pre-push check of the session's push asks: the control
        //    plane records request #1 for this task's session and answers
        //    "waiting for approval #1".
        let a = state.handle_ask(&asker, push()).await;
        assert_eq!((a.outcome.as_str(), a.request), ("pending", Some(1)), "{a:?}");
        assert!(a.message.contains("waiting for approval #1"));
        let ap = crate::approvals::store::open(d.path()).await.unwrap();
        let r = crate::approvals::store::get(&ap, 1).await.unwrap().unwrap();
        assert_eq!(r.session_id, sid);
        assert_eq!(r.delivery(), crate::approvals::Delivery::Task(t.id.clone()));
        assert!(!node_dir.path().join("memory/approvals.db").exists(), "the node holds no approval state");

        // 2. The session's turn: a failed Read, the refused push, and the
        //    waiting line.
        append(vec![
            serde_json::json!({"type":"assistant","message":{"id":"m1","stop_reason":"tool_use","content":[{"type":"tool_use","id":"t1","name":"Read","input":{"file_path":"/srv/work/missing"}}]}}),
            serde_json::json!({"type":"user","message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"t1","is_error":true,"content":"no such file"}]}}),
            serde_json::json!({"type":"assistant","message":{"id":"m2","stop_reason":"tool_use","content":[{"type":"tool_use","id":"t2","name":"Bash","input":{"command":"git push origin main"}}]}}),
            serde_json::json!({"type":"user","message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"t2","is_error":true,"content":a.message}]}}),
            serde_json::json!({"type":"assistant","message":{"id":"m3","stop_reason":"end_turn","content":[{"type":"text","text":"waiting for approval #1"}]}}),
            serde_json::json!({"type":"system","subtype":"turn_duration"}),
        ]);
        for _ in 0..1500 {
            let ev = events(&pool, &t.id).await.unwrap();
            if ev.iter().any(|e| e.message.contains("waiting for the operator's approval #1")) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(!worker.is_finished(), "the worker keeps the task while the request waits");

        // 3. The operator allows #1: the worker types the decision message
        //    through the node.
        let ep = crate::approvals::epoch::current(d.path()).unwrap();
        let dec = crate::approvals::store::Decision {
            allow: true,
            expected_hash: None,
            via: "terminal",
            cause: "t",
            notify: true,
            chat_session: None,
        };
        crate::approvals::store::decide(&ap, &ep.token, &crate::config::ApprovalsConfig::default(), 1, &dec).await.unwrap().unwrap();
        until("the decision message", || {
            host.typed.lock().unwrap().iter().any(|p| p.starts_with(crate::approvals::route::TYPED_PREFIX) && p.contains("#1"))
        })
        .await;
        for _ in 0..500 {
            if crate::approvals::store::get(&ap, 1).await.unwrap().unwrap().notify == "sent" {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(crate::approvals::store::get(&ap, 1).await.unwrap().unwrap().notify, "sent");

        // 4. The session runs the same push again: granted, once.
        let g = state.handle_ask(&asker, push()).await;
        assert_eq!(g.outcome.as_str(), "granted", "{g:?}");
        assert_eq!(crate::approvals::store::get(&ap, 1).await.unwrap().unwrap().state, "used");

        // 5. The final turn: the result keeps the earlier turn's failure,
        //    not the refusal that waited.
        append(vec![
            serde_json::json!({"type":"assistant","message":{"id":"m4","stop_reason":"tool_use","content":[{"type":"tool_use","id":"t3","name":"Bash","input":{"command":"git push origin main"}}]}}),
            serde_json::json!({"type":"user","message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"t3","content":"ok"}]}}),
            serde_json::json!({"type":"assistant","message":{"id":"m5","stop_reason":"end_turn","content":[{"type":"text","text":"Pushed the branch."}]}}),
            serde_json::json!({"type":"system","subtype":"turn_duration"}),
        ]);
        let o = tokio::time::timeout(Duration::from_secs(20), worker).await.unwrap().unwrap().unwrap();
        let Outcome::Done { text, tool_failures } = o else { panic!("not done: {o:?}") };
        assert_eq!(text, "Pushed the branch.");
        assert_eq!(tool_failures, vec!["Read".to_string()]);
        ap.close().await;
    }

    /// Review L9 + M2 at the worker: a remote window that closes fails the
    /// task at the next poll, and the sweep's close reaches the node.
    #[tokio::test]
    async fn remote_sessions_end_and_are_closed() {
        use crate::node::sign::Signer;
        use std::sync::atomic::Ordering;
        let (d, pool) = temp_pool().await;
        let node_dir = tempfile::tempdir().unwrap();
        let signer = std::sync::Arc::new(Signer::from_pkcs8(&Signer::generate().unwrap()).unwrap());
        let (state, host) = crate::node::server::tests::test_node(node_dir.path(), &signer, 4);
        let addr = crate::node::client::tests::start(state.clone()).await;
        let c = crate::node::client::tests::client(addr, signer.clone(), "homelab.example-tailnet.ts.net", "mac");
        let mut nt = new_task("remote");
        nt.host_pin = Some("homelab".into());
        let t = create(&pool, nt, &Scope::Operator).await.unwrap();
        assert!(matches!(claim(&pool, &t.id, 1, 5).await.unwrap(), Claim::Claimed));
        let s = c
            .spawn_worker(&crate::node::SpawnWorker { runner: None, model: None, provider: None,
                task_id: t.id.clone(),
                profile: "agentic".into(),
                workdir: None,
                posture: crate::node::server::tests::FAKE_POSTURE.into(),
            })
            .await
            .unwrap();
        // The window dies on the node: the worker fails at its next poll.
        host.alive.store(false, Ordering::SeqCst);
        let mut sup = Supervisor::new(&cfg(), &t.id, 1);
        let copy = d.path().join("copy.jsonl");
        let o = tokio::time::timeout(Duration::from_secs(10), follow_remote(d.path(), &RemoteApprovals::default(), &pool, &t, &mut sup, &c, &s.session_id, 0, &copy))
            .await
            .unwrap()
            .unwrap();
        assert!(matches!(o, Outcome::Failed(ref m) if m.contains("closed")), "{o:?}");
        // The sweep closes the remote session of an interrupted task.
        sqlx::query("UPDATE tasks SET host = 'homelab', session_id = ?2, status = 'interrupted' WHERE id = ?1")
            .bind(&t.id)
            .bind(&s.session_id)
            .execute(&pool)
            .await
            .unwrap();
        let t = get(&pool, &t.id, &Scope::Operator).await.unwrap();
        assert_eq!(state_sessions(&state).await, 1);
        assert_eq!(close_remote_with(&[c], &[&t]).await, 1);
        assert_eq!(state_sessions(&state).await, 0);
    }

    async fn state_sessions(state: &crate::node::server::NodeState) -> u32 {
        state.session_count().await
    }

    fn new_task(title: &str) -> NewTask {
        NewTask {
            kind: "general".into(),
            title: title.into(),
            brief: "do the thing".into(),
            origin: "cli".into(),
            origin_ref: None,
            parent_id: None,
            requested_by: "cli".into(),
            links: vec![("issue".into(), "example#1".into())],
            workdir: None,
            profile: WorkerProfile::Agentic,
            agent: None,
            host_pin: None,
            requirements: Default::default(),
        }
    }

    /// Review M4: the label of an engineer with the longest valid name
    /// (`engineer-` + 40 characters = 49) is accepted by task validation.
    #[test]
    fn the_longest_engineer_label_is_a_valid_task_label() {
        let mut t = new_task("t");
        t.agent = Some(TaskAgent { label: format!("engineer-{}", "a".repeat(40)), context: String::new() });
        validate(&mut t).unwrap();
        t.agent = Some(TaskAgent { label: format!("engineer-{}", "a".repeat(crate::agents::profiles::MAX_NAME_CHARS)), context: String::new() });
        validate(&mut t).unwrap();
        t.agent = Some(TaskAgent { label: "Not Kebab".into(), context: String::new() });
        assert!(validate(&mut t).is_err());
    }

    /// Another contact on the DM allowlist (not the operator).
    const TEST_OTHER_DM: &str = "5511777777777";
    /// The operator's LID in WHATSAPP_OPERATOR_LIDS.
    const TEST_OP_LID: &str = "123451234512345";

    fn dm_task(title: &str, chat: &str) -> NewTask {
        // The same values in every test (tests share the process
        // environment).
        std::env::set_var("WHATSAPP_ALLOWED_DM_JIDS", format!("{TEST_DM},{TEST_OTHER_DM}"));
        std::env::set_var("WHATSAPP_OPERATOR_LIDS", TEST_OP_LID);
        let mut t = new_task(title);
        t.origin = "whatsapp-dm".into();
        t.origin_ref = Some(chat.into());
        t.requested_by = "model".into();
        t
    }

    #[tokio::test]
    async fn worker_directory_and_profile_are_validated_and_stored() {
        let (d, pool) = temp_pool().await;
        let t = create(&pool, new_task("default"), &Scope::Operator).await.unwrap();
        assert_eq!((t.profile.as_str(), t.workdir.as_deref()), ("agentic", None));
        let mut ro = new_task("read-only");
        ro.workdir = Some(d.path().to_path_buf());
        ro.profile = WorkerProfile::ReadOnly;
        let t = create(&pool, ro, &Scope::Operator).await.unwrap();
        assert_eq!(t.profile, "read-only");
        assert_eq!(t.workdir.as_deref(), Some(d.path().to_string_lossy().as_ref()));
        for bad in [d.path().join("missing"), PathBuf::from("relative/dir")] {
            let mut t = new_task("bad dir");
            t.workdir = Some(bad);
            assert!(create(&pool, t, &Scope::Operator).await.is_err());
        }
        // The profiles only add refusals.
        assert!(WorkerProfile::Agentic.disallowed_tools().is_empty());
        let ro = WorkerProfile::ReadOnly.disallowed_tools();
        for tool in ["Bash", "Edit", "Write", "WebFetch"] {
            assert!(ro.contains(&tool.to_string()), "{tool}");
        }
        let code = WorkerProfile::Code.disallowed_tools();
        assert!(code.contains(&"Bash(git push:*)".to_string()) && code.contains(&"WebFetch".to_string()));
        assert!(!code.contains(&"Bash".to_string()) && !code.contains(&"Edit".to_string()));
        for p in [WorkerProfile::Agentic, WorkerProfile::ReadOnly, WorkerProfile::Code] {
            assert_eq!(WorkerProfile::parse(p.as_str()), Some(p));
        }
    }

    #[tokio::test]
    async fn create_get_by_prefix_and_links() {
        let (_d, pool) = temp_pool().await;
        let t = create(&pool, new_task("a"), &Scope::Operator).await.unwrap();
        assert_eq!(t.status, "queued");
        let got = get(&pool, &t.id[..6], &Scope::Operator).await.unwrap();
        assert_eq!(got.id, t.id);
        assert!(get(&pool, "ab", &Scope::Operator).await.is_err(), "short prefixes are refused");
        assert!(get(&pool, "%%%%", &Scope::Operator).await.is_err(), "LIKE wildcards are refused");
        let l = links(&pool, &t.id).await.unwrap();
        assert_eq!(l.len(), 1);
        assert_eq!(events(&pool, &t.id).await.unwrap()[0].kind, "created");
    }

    #[tokio::test]
    async fn invalid_input_is_refused() {
        let (_d, pool) = temp_pool().await;
        let mut t = new_task("a");
        t.origin = "sms".into();
        assert!(create(&pool, t, &Scope::Operator).await.is_err());
        let mut t = new_task("a");
        t.brief = "  ".into();
        assert!(create(&pool, t, &Scope::Operator).await.is_err());
        let mut t = new_task("a");
        t.requested_by = "someone else".into();
        assert!(create(&pool, t, &Scope::Operator).await.is_err(), "requested_by is an enum");
        let mut t = new_task("a");
        t.brief = "x".repeat(MAX_BRIEF_CHARS + 1);
        let err = create(&pool, t, &Scope::Operator).await.unwrap_err();
        assert!(format!("{err:#}").contains("limit"), "{err:#}");
        // A DM origin_ref must be an allowlisted DM chat.
        // Synthetic ids built at runtime (the committed-secrets scanner reads
        // a literal `<digits>@<domain>` as a real JID).
        let not_allowed = format!("{}@s.whatsapp.net", "5511888888888");
        let group = format!("{}@g.us", "120363000000000000");
        assert!(create(&pool, dm_task("a", &not_allowed), &Scope::Operator).await.is_err());
        assert!(create(&pool, dm_task("a", &group), &Scope::Operator).await.is_err());
        let ok = create(&pool, dm_task("a", "+55 11 99999-9999"), &Scope::Operator).await.unwrap();
        assert_eq!(ok.origin_ref.as_deref(), Some("5511999999999@s.whatsapp.net"));
    }

    #[tokio::test]
    async fn scope_limits_what_a_chat_sees() {
        let (d, pool) = temp_pool().await;
        let mine = create(&pool, dm_task("mine", "5511999999999@s.whatsapp.net"), &Scope::Operator).await.unwrap();
        let other = create(&pool, new_task("cli task"), &Scope::Operator).await.unwrap();
        let scope = Scope::Origin {
            origin: "whatsapp-dm".into(),
            origin_ref: "5511999999999@s.whatsapp.net".into(),
        };
        let seen = list(&pool, false, 50, &scope).await.unwrap();
        assert_eq!(seen.iter().map(|t| t.id.clone()).collect::<Vec<_>>(), vec![mine.id.clone()]);
        assert!(get(&pool, &other.id, &scope).await.is_err(), "another origin's task does not exist for the chat");
        assert!(request_cancel(d.path(), &pool, &cfg(), &other.id, &scope).await.is_err());
        assert_eq!(get(&pool, &other.id, &Scope::Operator).await.unwrap().status, "queued");
        assert_eq!(list(&pool, false, 50, &Scope::Operator).await.unwrap().len(), 2);
    }

    #[tokio::test]
    async fn claim_respects_the_concurrency_cap() {
        let (_d, pool) = temp_pool().await;
        let a = create(&pool, new_task("a"), &Scope::Operator).await.unwrap();
        let b = create(&pool, new_task("b"), &Scope::Operator).await.unwrap();
        assert!(matches!(claim(&pool, &a.id, 1, 1).await.unwrap(), Claim::Claimed));
        assert!(matches!(claim(&pool, &b.id, 2, 1).await.unwrap(), Claim::NoSlot(1)));
        assert!(matches!(claim(&pool, &a.id, 1, 1).await.unwrap(), Claim::NotQueued(_)));
        assert!(finish(&pool, &a.id, TaskStatus::Done, Some("ok"), None).await.unwrap());
        assert!(matches!(claim(&pool, &b.id, 2, 1).await.unwrap(), Claim::Claimed));
    }

    #[tokio::test]
    async fn cancel_is_an_immediate_terminal_transition() {
        let (d, pool) = temp_pool().await;
        let a = create(&pool, new_task("a"), &Scope::Operator).await.unwrap();
        let c = request_cancel(d.path(), &pool, &cfg(), &a.id, &Scope::Operator).await.unwrap();
        assert_eq!(c.status, "cancelled");
        assert!(request_cancel(d.path(), &pool, &cfg(), &a.id, &Scope::Operator).await.is_err());

        let b = create(&pool, new_task("b"), &Scope::Operator).await.unwrap();
        claim(&pool, &b.id, 1, 6).await.unwrap();
        let c = request_cancel(d.path(), &pool, &cfg(), &b.id, &Scope::Operator).await.unwrap();
        assert_eq!(c.status, "cancelled", "a running task is cancelled at once, not flagged");
        // The worker's supervisor then stops without writing.
        let mut sup = Supervisor::new(&cfg(), &b.id, 1);
        assert!(matches!(sup.check(&pool).await.unwrap(), Some(Outcome::Superseded)));
        // A late finish by the worker changes nothing.
        assert!(!finish(&pool, &b.id, TaskStatus::Done, Some("late"), None).await.unwrap());
        assert_eq!(get(&pool, &b.id, &Scope::Operator).await.unwrap().status, "cancelled");
    }

    #[tokio::test]
    async fn the_owned_supervisor_heartbeats_after_demotion() {
        use crate::swarm::test_support::{self, Gate, PRIMARY};
        let ws = test_support::ws(PRIMARY);
        let pool = open(ws.path()).await.unwrap();
        let task = create(&pool, new_task("owned"), &Scope::Operator).await.unwrap();
        let pid = std::process::id();
        assert!(matches!(claim(&pool, &task.id, pid, 5).await.unwrap(), Claim::Claimed));
        let mut sup = Supervisor::new(&cfg(), &task.id, pid);
        sup.bind_owner(ws.path(), &pool).await.unwrap();
        let before = get(&pool, &task.id, &Scope::Operator).await.unwrap();
        test_support::set_gate(ws.path(), Gate::NotPrimary, "");
        sup.last_beat = Instant::now() - HEARTBEAT_EVERY;
        assert!(sup.check(&pool).await.unwrap().is_none());
        let progress = TrackEvent::Progress { text: "a harmless local progress update".into() };
        assert!(on_event(&pool, &task, progress, None, Some(&sup)).await.unwrap().is_none());
        let end = TrackEvent::TurnEnd { final_text: Some("done".into()), pending_bg: 0, tool_failures: Vec::new() };
        assert!(matches!(on_event(&pool, &task, end, None, Some(&sup)).await.unwrap(), Some(Outcome::Done { .. })));
        let after = get(&pool, &task.id, &Scope::Operator).await.unwrap();
        assert_eq!(after.heartbeat_at, before.heartbeat_at);
        let record: OwnedTask = serde_json::from_reader(
            std::fs::File::open(OwnedTask::path(ws.path(), &task.id).unwrap()).unwrap()
        ).unwrap();
        assert_eq!(record.task.runner_pid, Some(i64::from(pid)));
        assert!(record.task.heartbeat_at.is_some());
    }

    #[tokio::test]
    async fn sweep_marks_tasks_without_a_fresh_heartbeat_or_a_live_worker() {
        let (d, pool) = temp_pool().await;
        let a = create(&pool, new_task("stale"), &Scope::Operator).await.unwrap();
        let b = create(&pool, new_task("fresh"), &Scope::Operator).await.unwrap();
        let c = create(&pool, new_task("stale heartbeat, live worker"), &Scope::Operator).await.unwrap();
        claim(&pool, &a.id, 1, 6).await.unwrap();
        claim(&pool, &b.id, 2, 6).await.unwrap();
        claim(&pool, &c.id, 3, 6).await.unwrap();
        for id in [&a.id, &c.id] {
            sqlx::query("UPDATE tasks SET heartbeat_at = '2020-01-01T00:00:00.000Z', runner_pid = NULL WHERE id = ?1")
                .bind(id)
                .execute(&pool)
                .await
                .unwrap();
        }
        // c's worker is "alive": a real process whose command line names the
        // task, like `nucleus tasks run <id>`.
        let mut child = std::process::Command::new("sh")
            .args(["-c", "sleep 30; true", "tasks run", &c.id])
            .spawn()
            .unwrap();
        sqlx::query("UPDATE tasks SET runner_pid = ?2 WHERE id = ?1")
            .bind(&c.id)
            .bind(child.id() as i64)
            .execute(&pool)
            .await
            .unwrap();
        let marked = sweep(d.path(), &pool, &cfg()).await.unwrap();
        let _ = child.kill();
        assert_eq!(marked.iter().map(|t| t.id.clone()).collect::<Vec<_>>(), vec![a.id.clone()]);
        assert_eq!(get(&pool, &a.id, &Scope::Operator).await.unwrap().status, "interrupted");
        assert_eq!(get(&pool, &b.id, &Scope::Operator).await.unwrap().status, "running");
        assert_eq!(get(&pool, &c.id, &Scope::Operator).await.unwrap().status, "running");
    }

    #[tokio::test]
    async fn the_interrupt_rechecks_the_heartbeat_it_read() {
        let (_d, pool) = temp_pool().await;
        let a = create(&pool, new_task("a"), &Scope::Operator).await.unwrap();
        claim(&pool, &a.id, 1, 6).await.unwrap();
        let read = get(&pool, &a.id, &Scope::Operator).await.unwrap().heartbeat_at.unwrap();
        // The worker writes a heartbeat after the sweep read the row.
        tokio::time::sleep(Duration::from_millis(5)).await;
        heartbeat(&pool, &a.id, 1).await.unwrap();
        let done = finish_if(&pool, &a.id, TaskStatus::Interrupted, None, Some("x"), Some(&read))
            .await
            .unwrap();
        assert!(!done, "a fresh heartbeat wins over the stale read");
    }

    /// Mark the task's queued outbound row with `status`, as the bot's drain
    /// does.
    async fn set_outbound(d: &Path, pool: &SqlitePool, id: &str, status: &str) {
        let outbound: i64 = sqlx::query_scalar("SELECT delivery_ref FROM tasks WHERE id = ?1")
            .bind(id)
            .fetch_one(pool)
            .await
            .unwrap();
        let wa = crate::whatsapp_queue::open(d).await.unwrap();
        sqlx::query("UPDATE outbound_queue SET status = ?2, sent_at = ?3, last_error = ?4 WHERE id = ?1")
            .bind(outbound)
            .bind(status)
            .bind((status == "sent").then(crate::timestamp::now))
            .bind((status == "failed").then_some("unknown target: 5511999999999@s.whatsapp.net"))
            .execute(&wa)
            .await
            .unwrap();
        wa.close().await;
    }

    /// The bot's drain started a send of the task's row (fixed its message id,
    /// as `markInFlight` does), then saw `err`; `status` is where the row
    /// ended.
    async fn attempt_outbound(d: &Path, pool: &SqlitePool, id: &str, status: &str, err: &str) {
        let outbound: i64 = sqlx::query_scalar("SELECT delivery_ref FROM tasks WHERE id = ?1")
            .bind(id)
            .fetch_one(pool)
            .await
            .unwrap();
        let wa = crate::whatsapp_queue::open(d).await.unwrap();
        sqlx::query(
            "UPDATE outbound_queue SET status = ?2, msg_id = COALESCE(msg_id, '3EB0TESTMSGID'), attempts = attempts + 1,
                                       last_error = ?3 WHERE id = ?1",
        )
        .bind(outbound)
        .bind(status)
        .bind(err)
        .execute(&wa)
        .await
        .unwrap();
        wa.close().await;
    }

    async fn outbound_rows(d: &Path) -> Vec<(String, String)> {
        let wa = crate::whatsapp_queue::open(d).await.unwrap();
        let rows = sqlx::query_as("SELECT dedup_key, body FROM outbound_queue ORDER BY id").fetch_all(&wa).await.unwrap();
        wa.close().await;
        rows
    }

    /// What the bot does with a digest request: types it (inbox row
    /// `delivered`), then queues the session's reply under the request's
    /// reply key and records it on the inbox row. Returns the outbound id.
    async fn bot_replies(d: &Path, pool: &SqlitePool, id: &str, reply: &str) -> i64 {
        let inbox: i64 = sqlx::query_scalar("SELECT delivery_inbox_ref FROM tasks WHERE id = ?1")
            .bind(id)
            .fetch_one(pool)
            .await
            .unwrap();
        let wa = crate::whatsapp_queue::open(d).await.unwrap();
        let (chat, sender, key): (String, String, String) =
            sqlx::query_as("SELECT chat, sender, reply_key FROM session_inbox WHERE id = ?1")
                .bind(inbox)
                .fetch_one(&wa)
                .await
                .unwrap();
        let o = crate::whatsapp_queue::enqueue_text_once(&wa, &chat, reply, &sender, &key).await.unwrap();
        sqlx::query(
            "UPDATE session_inbox SET status = 'delivered', delivered_at = ?2, reply_status = 'sent',
                                      reply_outbound_id = ?3 WHERE id = ?1",
        )
        .bind(inbox)
        .bind(crate::timestamp::now())
        .bind(o)
        .execute(&wa)
        .await
        .unwrap();
        wa.close().await;
        o
    }

    /// Set the task's digest request's inbox row columns, as the bot does.
    async fn set_inbox(d: &Path, pool: &SqlitePool, id: &str, set: &str) {
        let inbox: i64 = sqlx::query_scalar("SELECT delivery_inbox_ref FROM tasks WHERE id = ?1")
            .bind(id)
            .fetch_one(pool)
            .await
            .unwrap();
        let wa = crate::whatsapp_queue::open(d).await.unwrap();
        sqlx::query(&format!("UPDATE session_inbox SET {set} WHERE id = ?1")).bind(inbox).execute(&wa).await.unwrap();
        wa.close().await;
    }

    async fn finished_dm_task(d: &tempfile::TempDir, pool: &SqlitePool, result: &str) -> Task {
        let t = create(pool, dm_task("report", "5511999999999@s.whatsapp.net"), &Scope::Operator).await.unwrap();
        claim(pool, &t.id, 1, 6).await.unwrap();
        finish(pool, &t.id, TaskStatus::Done, Some(result), None).await.unwrap();
        let t = get(pool, &t.id, &Scope::Operator).await.unwrap();
        deliver(d.path(), pool, &cfg(), &t).await;
        get(pool, &t.id, &Scope::Operator).await.unwrap()
    }

    /// ADR-044: a result's notes go with the digest request (a section the
    /// session is told not to repeat), as the request's reply notes (the bot
    /// adds them below the digest), and into the notice that replaces a
    /// missing digest.
    #[tokio::test]
    async fn result_notes_travel_with_every_whatsapp_message_of_the_result() {
        let (d, pool) = temp_pool().await;
        let t = create(&pool, dm_task("report", "5511999999999@s.whatsapp.net"), &Scope::Operator).await.unwrap();
        claim(&pool, &t.id, 1, 6).await.unwrap();
        let notes = "⚠️ A step failed: Bash\n⚠️ Not found in the records: a reminder scheduled";
        set_result_notes(&pool, &t.id, notes).await.unwrap();
        finish(&pool, &t.id, TaskStatus::Done, Some("All done."), None).await.unwrap();
        assert_eq!(result_notes(&pool, &t.id).await.unwrap().as_deref(), Some(notes));
        let t = get(&pool, &t.id, &Scope::Operator).await.unwrap();
        deliver(d.path(), &pool, &cfg(), &t).await;
        let wa = crate::whatsapp_queue::open(d.path()).await.unwrap();
        let (payload, reply_notes): (String, Option<String>) =
            sqlx::query_as("SELECT payload, reply_notes FROM session_inbox").fetch_one(&wa).await.unwrap();
        assert!(payload.contains("Checks by Nucleus") && payload.ends_with(notes), "{payload}");
        assert_eq!(reply_notes.as_deref(), Some(notes));
        // The session could not take the request: the notice carries them.
        sqlx::query("UPDATE session_inbox SET status = 'failed'").execute(&wa).await.unwrap();
        wa.close().await;
        sweep(d.path(), &pool, &cfg()).await.unwrap();
        let rows = outbound_rows(d.path()).await;
        assert_eq!(rows.len(), 1, "{rows:?}");
        assert!(format!("{rows:?}").contains("A step failed: Bash"), "{rows:?}");
        // A task without notes has none anywhere.
        let (d2, pool2) = temp_pool().await;
        let t2 = finished_dm_task(&d2, &pool2, "42 lines").await;
        assert_eq!(result_notes(&pool2, &t2.id).await.unwrap(), None);
        let wa = crate::whatsapp_queue::open(d2.path()).await.unwrap();
        let (payload, reply_notes): (String, Option<String>) =
            sqlx::query_as("SELECT payload, reply_notes FROM session_inbox").fetch_one(&wa).await.unwrap();
        assert!(!payload.contains("Checks by Nucleus") && reply_notes.is_none(), "{payload}");
    }

    /// The result goes to the origin chat session only; the operator's
    /// message is the session's digest, sent under the result key.
    #[tokio::test]
    async fn whatsapp_result_goes_to_the_chat_session_and_its_digest_to_the_operator() {
        let (d, pool) = temp_pool().await;
        let t = finished_dm_task(&d, &pool, "42 lines").await;
        assert!(t.delivery_queued_at.is_some(), "{:?}", events(&pool, &t.id).await.unwrap());
        // A second delivery (a retry that raced) adds nothing.
        deliver(d.path(), &pool, &cfg(), &t).await;
        sweep(d.path(), &pool, &cfg()).await.unwrap();
        assert!(outbound_rows(d.path()).await.is_empty(), "no raw result reaches WhatsApp");
        let wa = crate::whatsapp_queue::open(d.path()).await.unwrap();
        let inbox: Vec<(String, String, String, String)> =
            sqlx::query_as("SELECT payload, chat, sender, reply_key FROM session_inbox").fetch_all(&wa).await.unwrap();
        wa.close().await;
        assert_eq!(inbox.len(), 1);
        assert_eq!(inbox[0].1, "5511999999999@s.whatsapp.net", "the request goes to the origin chat");
        assert!(inbox[0].2.starts_with("task:"));
        assert_eq!(inbox[0].3, format!("task:{}:done:message", t.id));
        let body = &inbox[0].0;
        assert!(!body.contains("[agent-msg"), "the bot builds the envelope, not the producer");
        assert!(body.contains("42 lines") && body.contains(&format!("tasks output {}", t.short_id())), "{body}");
        assert!(!body.contains("do not repeat") && !body.contains("not sent"), "{body}");

        let o = bot_replies(d.path(), &pool, &t.id, "Done: 42 lines. Nothing to decide.").await;
        sweep(d.path(), &pool, &cfg()).await.unwrap();
        let after = get(&pool, &t.id, &Scope::Operator).await.unwrap();
        assert!(after.delivered_at.is_none(), "queued, not sent yet");
        set_outbound(d.path(), &pool, &t.id, "sent").await;
        sweep(d.path(), &pool, &cfg()).await.unwrap();
        assert!(get(&pool, &t.id, &Scope::Operator).await.unwrap().delivered_at.is_some());
        let rows = outbound_rows(d.path()).await;
        assert_eq!(rows.len(), 1, "{rows:?}");
        assert_eq!(rows[0].1, "Done: 42 lines. Nothing to decide.");
        let kinds: Vec<String> = events(&pool, &t.id).await.unwrap().into_iter().map(|e| e.kind).collect();
        assert!(kinds.contains(&"digest_requested".into()) && kinds.contains(&"digest_queued".into()), "{kinds:?}");
        let _ = o;
    }

    /// The session cannot answer: the operator gets the code-owned notice,
    /// never the result, at once for a reported failure and after the
    /// timeout otherwise.
    #[tokio::test]
    async fn no_digest_means_a_short_notice() {
        for (case, set) in [
            ("typing failed", "status = 'failed', last_error = 'window gone'"),
            ("no usable reply", "status = 'delivered', delivered_at = '2999-01-01T00:00:00.000Z', reply_status = 'failed', reply_error = 'empty reply'"),
        ] {
            let (d, pool) = temp_pool().await;
            let t = finished_dm_task(&d, &pool, &"a long table row\n".repeat(400)).await;
            set_inbox(d.path(), &pool, &t.id, set).await;
            sweep(d.path(), &pool, &cfg()).await.unwrap();
            let rows = outbound_rows(d.path()).await;
            assert_eq!(rows.len(), 1, "{case}: {rows:?}");
            assert_eq!(rows[0].0, format!("task:{}:done:message", t.id), "{case}");
            assert!(rows[0].1.starts_with(&format!("✅ Task {} done — report\n", t.short_id())), "{case}: {}", rows[0].1);
            assert!(rows[0].1.contains(&format!("nucleus tasks output {}", t.short_id())), "{}", rows[0].1);
            assert!(!rows[0].1.contains("table row"), "{case}: no result text");
            let kinds: Vec<String> = events(&pool, &t.id).await.unwrap().into_iter().map(|e| e.kind).collect();
            assert!(kinds.contains(&"digest_missing".into()), "{case}: {kinds:?}");
            // The digest arrives late: the key is taken, nothing more is queued.
            let late = bot_replies(d.path(), &pool, &t.id, "late digest").await;
            assert_eq!(outbound_rows(d.path()).await.len(), 1, "{case}");
            sweep(d.path(), &pool, &cfg()).await.unwrap();
            set_outbound(d.path(), &pool, &t.id, "sent").await;
            sweep(d.path(), &pool, &cfg()).await.unwrap();
            assert!(get(&pool, &t.id, &Scope::Operator).await.unwrap().delivered_at.is_some(), "{case}");
            let _ = late;
        }
    }

    #[tokio::test]
    async fn a_digest_that_takes_too_long_is_replaced_by_the_notice() {
        let (d, pool) = temp_pool().await;
        let t = finished_dm_task(&d, &pool, "r").await;
        sweep(d.path(), &pool, &cfg()).await.unwrap();
        assert!(outbound_rows(d.path()).await.is_empty(), "within the limit: wait");
        // Queued long ago, but typed just now: the session gets its time.
        sqlx::query("UPDATE tasks SET delivery_queued_at = '2020-01-01T00:00:00.000Z' WHERE id = ?1")
            .bind(&t.id)
            .execute(&pool)
            .await
            .unwrap();
        set_inbox(d.path(), &pool, &t.id, &format!("status = 'delivered', delivered_at = '{}'", crate::timestamp::now())).await;
        sweep(d.path(), &pool, &cfg()).await.unwrap();
        assert!(outbound_rows(d.path()).await.is_empty(), "typed recently: wait");
        set_inbox(d.path(), &pool, &t.id, "delivered_at = '2020-01-01T00:00:00.000Z'").await;
        sweep(d.path(), &pool, &cfg()).await.unwrap();
        let rows = outbound_rows(d.path()).await;
        assert_eq!(rows.len(), 1, "{rows:?}");
        assert!(rows[0].1.contains("could not summarize"), "{}", rows[0].1);
        // Never typed at all (the bot was down): the arrival time counts.
        let (d, pool) = temp_pool().await;
        let t = finished_dm_task(&d, &pool, "r").await;
        sqlx::query("UPDATE tasks SET delivery_queued_at = '2020-01-01T00:00:00.000Z' WHERE id = ?1")
            .bind(&t.id)
            .execute(&pool)
            .await
            .unwrap();
        sweep(d.path(), &pool, &cfg()).await.unwrap();
        assert_eq!(outbound_rows(d.path()).await.len(), 1);
    }

    /// The bot recorded the digest as queued, and its row is gone: the
    /// outcome is unknown, so the delivery is given up and noted once.
    #[tokio::test]
    async fn a_vanished_digest_row_is_given_up() {
        let (d, pool) = temp_pool().await;
        let t = finished_dm_task(&d, &pool, "r").await;
        bot_replies(d.path(), &pool, &t.id, "digest").await;
        let wa = crate::whatsapp_queue::open(d.path()).await.unwrap();
        sqlx::query("DELETE FROM outbound_queue").execute(&wa).await.unwrap();
        wa.close().await;
        sweep(d.path(), &pool, &cfg()).await.unwrap();
        assert!(get(&pool, &t.id, &Scope::Operator).await.unwrap().delivery_failed_at.is_some());
        let rows = outbound_rows(d.path()).await;
        assert!(rows.iter().all(|(k, _)| k.ends_with(":delivery-given-up")) && rows.len() == 1, "{rows:?}");
    }

    /// Deliver `t` as done and return the chat its digest request (and
    /// so its digest or notice) goes to.
    async fn deliver_done(d: &tempfile::TempDir, pool: &SqlitePool, t: &Task) -> String {
        claim(pool, &t.id, 1, 6).await.unwrap();
        finish(pool, &t.id, TaskStatus::Done, Some("ok"), None).await.unwrap();
        let t = get(pool, &t.id, &Scope::Operator).await.unwrap();
        deliver(d.path(), pool, &cfg(), &t).await;
        let wa = crate::whatsapp_queue::open(d.path()).await.unwrap();
        let chat: String = sqlx::query_scalar("SELECT chat FROM session_inbox WHERE dedup_key LIKE ?1")
            .bind(format!("task:{}:%", t.id))
            .fetch_one(&wa)
            .await
            .unwrap();
        wa.close().await;
        chat
    }

    #[tokio::test]
    async fn operator_lid_chats_get_their_task_results() {
        let (d, pool) = temp_pool().await;
        // A chat in WHATSAPP_OPERATOR_LIDS: created, delivered to that chat.
        let lid_chat = format!("{TEST_OP_LID}@lid");
        let t = create(&pool, dm_task("from the operator LID", &lid_chat), &Scope::Operator).await.unwrap();
        assert_eq!(t.origin_ref.as_deref(), Some(lid_chat.as_str()));
        assert_eq!(deliver_done(&d, &pool, &t).await, lid_chat);

        // A LID the bot verified through the live mapping: created while
        // the verification is fresh; after it expires the result goes to the
        // operator's phone JID.
        let mapped = "987659876598765";
        let mapped_chat = format!("{mapped}@lid");
        assert!(create(&pool, dm_task("unverified", &mapped_chat), &Scope::Operator).await.is_err(), "not verified yet");
        let wa = crate::whatsapp_queue::open(d.path()).await.unwrap();
        sqlx::query("INSERT INTO operator_lid_verified (digits, verified_at) VALUES (?1, ?2)")
            .bind(mapped)
            .bind(crate::timestamp::now())
            .execute(&wa)
            .await
            .unwrap();
        let t = create(&pool, dm_task("from the mapped LID", &mapped_chat), &Scope::Operator).await.unwrap();
        sqlx::query("UPDATE operator_lid_verified SET verified_at = '2000-01-01T00:00:00.000Z'").execute(&wa).await.unwrap();
        wa.close().await;
        assert_eq!(deliver_done(&d, &pool, &t).await, format!("{TEST_DM}@s.whatsapp.net"), "falls back, not dropped");

        // Another allowed contact's task still goes to that contact.
        let other_chat = format!("{TEST_OTHER_DM}@s.whatsapp.net");
        let t = create(&pool, dm_task("from another contact", &other_chat), &Scope::Operator).await.unwrap();
        assert_eq!(deliver_done(&d, &pool, &t).await, other_chat);
        // An unknown LID is refused.
        assert!(create(&pool, dm_task("unknown", &format!("{}@lid", "111112222233333")), &Scope::Operator).await.is_err());
    }

    #[tokio::test]
    async fn standalone_whatsapp_delivery_does_not_stage_an_intent() {
        let (d, pool) = temp_pool().await;
        let chat = format!("{TEST_DM}@s.whatsapp.net");
        let task = create(&pool, dm_task("standalone result", &chat), &Scope::Operator).await.unwrap();
        assert_eq!(deliver_done(&d, &pool, &task).await, chat);
        let staged = sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM task_outbox WHERE task_id=?1")
            .bind(&task.id).fetch_one(&pool).await.unwrap();
        assert_eq!(staged, 0);
        assert!(!events(&pool, &task.id).await.unwrap().iter().any(|event| event.kind == "delivery_intent"));
    }

    #[tokio::test]
    async fn the_task_outbox_retries_the_original_whatsapp_result_payload() {
        let (_d, pool) = temp_pool().await;
        let t = create(&pool, new_task("result"), &Scope::Operator).await.unwrap();
        let mut payload = WhatsappResultPlan {
            chat: "fixture-chat".into(), body: "original reply".into(), sender: "fixture-task".into(),
            notes: String::new(), since: t.created_at.clone(),
        };
        stage_whatsapp_result(&pool, &t.id, "fixture-result", &payload).await.unwrap();
        payload.body = "changed after restart".into();
        let again = stage_whatsapp_result(&pool, &t.id, "fixture-result", &payload).await.unwrap();
        assert_eq!(again.body, "original reply");
        let history = events(&pool, &t.id).await.unwrap();
        assert_eq!(history.iter().filter(|event| event.kind == "delivery_intent").count(), 1);
    }

    #[tokio::test]
    async fn sweep_retries_an_unfinished_delivery() {
        let (d, pool) = temp_pool().await;
        let t = create(&pool, dm_task("report", "5511999999999@s.whatsapp.net"), &Scope::Operator).await.unwrap();
        claim(&pool, &t.id, 1, 6).await.unwrap();
        // The worker finished and died before delivering.
        finish(&pool, &t.id, TaskStatus::Done, Some("r"), None).await.unwrap();
        sweep(d.path(), &pool, &cfg()).await.unwrap();
        assert!(get(&pool, &t.id, &Scope::Operator).await.unwrap().delivery_queued_at.is_some());
        // An abandoned claim (the deliverer died mid-delivery) is taken again
        // once it is old enough.
        let u = create(&pool, dm_task("r2", "5511999999999@s.whatsapp.net"), &Scope::Operator).await.unwrap();
        claim(&pool, &u.id, 1, 6).await.unwrap();
        finish(&pool, &u.id, TaskStatus::Done, Some("r"), None).await.unwrap();
        sqlx::query("UPDATE tasks SET delivery_claimed_at = ?2 WHERE id = ?1")
            .bind(&u.id)
            .bind(crate::timestamp::now())
            .execute(&pool)
            .await
            .unwrap();
        sweep(d.path(), &pool, &cfg()).await.unwrap();
        assert!(get(&pool, &u.id, &Scope::Operator).await.unwrap().delivery_queued_at.is_none(), "a fresh claim is respected");
        sqlx::query("UPDATE tasks SET delivery_claimed_at = '2020-01-01T00:00:00.000Z' WHERE id = ?1")
            .bind(&u.id)
            .execute(&pool)
            .await
            .unwrap();
        sweep(d.path(), &pool, &cfg()).await.unwrap();
        assert!(get(&pool, &u.id, &Scope::Operator).await.unwrap().delivery_queued_at.is_some());
    }

    #[tokio::test]
    async fn whatsapp_delivery_is_confirmed_only_when_the_row_is_sent() {
        let (d, pool) = temp_pool().await;
        let t = create(&pool, dm_task("report", "5511999999999@s.whatsapp.net"), &Scope::Operator).await.unwrap();
        claim(&pool, &t.id, 1, 6).await.unwrap();
        finish(&pool, &t.id, TaskStatus::Done, Some("r"), None).await.unwrap();
        let t = get(&pool, &t.id, &Scope::Operator).await.unwrap();
        deliver(d.path(), &pool, &cfg(), &t).await;
        bot_replies(d.path(), &pool, &t.id, "digest").await;
        // Queued, not delivered: the bot has not sent the row.
        sweep(d.path(), &pool, &cfg()).await.unwrap();
        assert!(get(&pool, &t.id, &Scope::Operator).await.unwrap().delivered_at.is_none());
        // The digest row failed before any send (the secret filter withheld
        // it): the code-owned notice is queued under a new key; the session
        // is not asked again.
        set_outbound(d.path(), &pool, &t.id, "failed").await;
        sweep(d.path(), &pool, &cfg()).await.unwrap();
        let after = get(&pool, &t.id, &Scope::Operator).await.unwrap();
        assert!(after.delivered_at.is_none());
        assert!(after.delivery_queued_at.is_some(), "requeued in the same sweep");
        let wa = crate::whatsapp_queue::open(d.path()).await.unwrap();
        let keys: Vec<String> = sqlx::query_scalar("SELECT dedup_key FROM outbound_queue ORDER BY id")
            .fetch_all(&wa)
            .await
            .unwrap();
        assert_eq!(keys.len(), 2, "{keys:?}");
        assert!(keys[1].ends_with(":message:r1"), "{keys:?}");
        let bodies = outbound_rows(d.path()).await;
        assert!(bodies[1].1.contains("could not summarize"), "{bodies:?}");
        let inbox: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM session_inbox").fetch_one(&wa).await.unwrap();
        assert_eq!(inbox, 1);
        wa.close().await;
        // The new row is sent: delivered.
        set_outbound(d.path(), &pool, &t.id, "sent").await;
        sweep(d.path(), &pool, &cfg()).await.unwrap();
        let done = get(&pool, &t.id, &Scope::Operator).await.unwrap();
        assert!(done.delivered_at.is_some(), "{:?}", events(&pool, &t.id).await.unwrap());
        let kinds: Vec<String> = events(&pool, &t.id).await.unwrap().into_iter().map(|e| e.kind).collect();
        assert!(kinds.contains(&"delivery_failed".to_string()), "{kinds:?}");
        assert_eq!(kinds.last().map(String::as_str), Some("delivered"), "{kinds:?}");
    }

    /// The server accepted the message, and the client saw a failure (the
    /// connection closed after the message left): the result is never
    /// queued again, the delivery is given up, and the operator gets exactly
    /// one note. The server's late acknowledgement still marks it delivered.
    #[tokio::test]
    async fn an_ambiguous_whatsapp_failure_is_given_up_not_resent() {
        let (d, pool) = temp_pool().await;
        let t = create(&pool, dm_task("report", "5511999999999@s.whatsapp.net"), &Scope::Operator).await.unwrap();
        claim(&pool, &t.id, 1, 6).await.unwrap();
        finish(&pool, &t.id, TaskStatus::Done, Some("r"), None).await.unwrap();
        let t = get(&pool, &t.id, &Scope::Operator).await.unwrap();
        deliver(d.path(), &pool, &cfg(), &t).await;
        bot_replies(d.path(), &pool, &t.id, "digest").await;
        sweep(d.path(), &pool, &cfg()).await.unwrap();
        attempt_outbound(d.path(), &pool, &t.id, "in_flight", "sendMessage timed out after 20000ms").await;
        sweep(d.path(), &pool, &cfg()).await.unwrap();
        assert!(get(&pool, &t.id, &Scope::Operator).await.unwrap().delivery_failed_at.is_none(), "in flight: wait");
        attempt_outbound(d.path(), &pool, &t.id, "failed", "Connection Closed").await;
        for _ in 0..3 {
            sweep(d.path(), &pool, &cfg()).await.unwrap();
        }
        let after = get(&pool, &t.id, &Scope::Operator).await.unwrap();
        assert!(after.delivered_at.is_none());
        assert!(after.delivery_failed_at.is_some(), "{:?}", events(&pool, &t.id).await.unwrap());
        assert!(after.delivery_error.as_deref().unwrap_or("").contains("Connection Closed"), "{:?}", after.delivery_error);
        let rows = outbound_rows(d.path()).await;
        let messages: Vec<_> = rows.iter().filter(|(k, _)| k.contains(":message")).collect();
        assert_eq!(messages.len(), 1, "no second result message: {rows:?}");
        let notes: Vec<_> = rows.iter().filter(|(k, _)| k.ends_with(":delivery-given-up")).collect();
        assert_eq!(notes.len(), 1, "one note: {rows:?}");
        assert!(notes[0].1.contains(t.short_id()) && notes[0].1.contains("not sent again"), "{}", notes[0].1);
        assert_eq!(rows.len(), 2, "{rows:?}");
        // The server acknowledges the message late; the bot marks the row sent.
        set_outbound(d.path(), &pool, &t.id, "sent").await;
        sweep(d.path(), &pool, &cfg()).await.unwrap();
        assert!(get(&pool, &t.id, &Scope::Operator).await.unwrap().delivered_at.is_some());
    }

    /// A row that disappeared from the queue has an unknown outcome too.
    #[tokio::test]
    async fn a_vanished_whatsapp_row_is_given_up() {
        let (d, pool) = temp_pool().await;
        let t = create(&pool, dm_task("report", "5511999999999@s.whatsapp.net"), &Scope::Operator).await.unwrap();
        claim(&pool, &t.id, 1, 6).await.unwrap();
        finish(&pool, &t.id, TaskStatus::Done, Some("r"), None).await.unwrap();
        let t = get(&pool, &t.id, &Scope::Operator).await.unwrap();
        deliver(d.path(), &pool, &cfg(), &t).await;
        bot_replies(d.path(), &pool, &t.id, "digest").await;
        sweep(d.path(), &pool, &cfg()).await.unwrap();
        let wa = crate::whatsapp_queue::open(d.path()).await.unwrap();
        sqlx::query("DELETE FROM outbound_queue").execute(&wa).await.unwrap();
        wa.close().await;
        sweep(d.path(), &pool, &cfg()).await.unwrap();
        assert!(get(&pool, &t.id, &Scope::Operator).await.unwrap().delivery_failed_at.is_some());
        let rows = outbound_rows(d.path()).await;
        assert!(rows.iter().all(|(k, _)| !k.contains(":message")), "{rows:?}");
    }

    /// Failures that never reach the socket are retried with a new message
    /// until DELIVERY_MAX_FAILURES; then the delivery is given up, noted once.
    #[tokio::test]
    async fn untransmitted_failures_are_retried_then_given_up() {
        let (d, pool) = temp_pool().await;
        let t = create(&pool, dm_task("report", "5511999999999@s.whatsapp.net"), &Scope::Operator).await.unwrap();
        claim(&pool, &t.id, 1, 6).await.unwrap();
        finish(&pool, &t.id, TaskStatus::Done, Some("r"), None).await.unwrap();
        let t = get(&pool, &t.id, &Scope::Operator).await.unwrap();
        deliver(d.path(), &pool, &cfg(), &t).await;
        bot_replies(d.path(), &pool, &t.id, "digest").await;
        sweep(d.path(), &pool, &cfg()).await.unwrap();
        for _ in 0..DELIVERY_MAX_FAILURES {
            set_outbound(d.path(), &pool, &t.id, "failed").await;
            sweep(d.path(), &pool, &cfg()).await.unwrap();
        }
        let after = get(&pool, &t.id, &Scope::Operator).await.unwrap();
        assert!(after.delivery_failed_at.is_some(), "{:?}", events(&pool, &t.id).await.unwrap());
        let rows = outbound_rows(d.path()).await;
        let messages = rows.iter().filter(|(k, _)| k.contains(":message")).count();
        assert_eq!(messages as i64, DELIVERY_MAX_FAILURES, "{rows:?}");
        assert_eq!(rows.iter().filter(|(k, _)| k.ends_with(":delivery-given-up")).count(), 1, "{rows:?}");
    }

    #[tokio::test]
    async fn discord_outbox_does_not_resend_an_ambiguous_failure() {
        let (_d, pool) = temp_pool().await;
        let t = create(&pool, new_task("d"), &Scope::Operator).await.unwrap();
        let sends = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let send = |err: Option<bool>| {
            let sends = sends.clone();
            move |_body: String, _nonce: String| async move {
                sends.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                match err {
                    Some(true) => Err(crate::discord_sdk::NotSent("discord POST failed: 403".into()).into()),
                    Some(false) => anyhow::bail!("posting message to discord: operation timed out"),
                    None => Ok("m1".to_string()),
                }
            }
        };
        let key = format!("task:{}:done:discord", t.id);
        // A 4xx proves nothing was posted: tried again.
        let e = outbox_send(&pool, &key, &t.id, "discord-home", "body", send(Some(true))).await.unwrap_err();
        assert!(!is_ambiguous(&e));
        // A timeout may have posted: the row becomes unknown and is not sent again.
        let e = outbox_send(&pool, &key, &t.id, "discord-home", "body", send(Some(false))).await.unwrap_err();
        assert!(is_ambiguous(&e), "{e:#}");
        let e = outbox_send(&pool, &key, &t.id, "discord-home", "body", send(None)).await.unwrap_err();
        assert!(is_ambiguous(&e), "{e:#}");
        assert_eq!(sends.load(std::sync::atomic::Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn discord_outbox_sends_once() {
        let (_d, pool) = temp_pool().await;
        let t = create(&pool, new_task("d"), &Scope::Operator).await.unwrap();
        let sends = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let send = |fail: bool| {
            let sends = sends.clone();
            let pool = pool.clone();
            move |body: String, nonce: String| async move {
                // The outbox row exists before the message leaves.
                let n: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM task_outbox").fetch_one(&pool).await.unwrap();
                assert_eq!(n, 1);
                assert_eq!(nonce.len(), 25);
                assert_eq!(body, "body");
                sends.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                if fail {
                    return Err(crate::discord_sdk::NotSent("discord POST failed: 429".into()).into());
                }
                Ok("m1".to_string())
            }
        };
        let key = format!("task:{}:done:discord", t.id);
        assert!(outbox_send(&pool, &key, &t.id, "discord-home", "body", send(true)).await.is_err());
        assert_eq!(outbox_send(&pool, &key, &t.id, "discord-home", "body", send(false)).await.unwrap(), "m1");
        // Once the outbox records it sent, a later retry does not post again.
        assert_eq!(outbox_send(&pool, &key, &t.id, "discord-home", "body", send(false)).await.unwrap(), "m1");
        assert_eq!(sends.load(std::sync::atomic::Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn parent_resolves_in_the_callers_scope() {
        let (_d, pool) = temp_pool().await;
        let other = create(&pool, new_task("operator task"), &Scope::Operator).await.unwrap();
        let chat = Scope::Origin { origin: "whatsapp-dm".into(), origin_ref: "5511999999999@s.whatsapp.net".into() };
        let mine = create(&pool, dm_task("mine", "5511999999999@s.whatsapp.net"), &chat).await.unwrap();
        let mut child = dm_task("child", "5511999999999@s.whatsapp.net");
        child.parent_id = Some(other.id.clone());
        let err = create(&pool, child.clone(), &chat).await.unwrap_err();
        assert!(format!("{err:#}").contains("no task with id"), "{err:#}");
        child.parent_id = Some(mine.id[..6].to_string());
        assert_eq!(create(&pool, child, &chat).await.unwrap().parent_id, Some(mine.id));
    }

    #[tokio::test]
    async fn the_run_token_opens_the_task_once() {
        let (_d, pool) = temp_pool().await;
        let t = create(&pool, new_task("t"), &Scope::Operator).await.unwrap();
        // Without a launch, no token matches.
        assert!(consume_run_token(&pool, &t.id, "").await.is_err());
        assert!(consume_run_token(&pool, &t.id, "guess").await.is_err());
        sqlx::query("UPDATE tasks SET run_token_sha256 = ?2 WHERE id = ?1")
            .bind(&t.id)
            .bind(crate::caller::scope_token_hash("tok"))
            .execute(&pool)
            .await
            .unwrap();
        assert!(consume_run_token(&pool, &t.id, "wrong").await.is_err());
        consume_run_token(&pool, &t.id, "tok\n").await.unwrap();
        assert!(consume_run_token(&pool, &t.id, "tok").await.is_err(), "a token works once");
    }

    #[tokio::test]
    async fn transcript_replacement_is_detected() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("t.jsonl");
        std::fs::write(&p, "{\"a\":1}\n{\"b\":2}\n").unwrap();
        let id = file_identity(&p).await;
        let Read::Data(_, end) = read_from(&p, 0, id).await else { panic!("data expected") };
        assert!(matches!(read_from(&p, end, id).await, Read::Nothing));
        std::fs::write(&p, "{\"a\":1}\n").unwrap(); // truncated
        assert!(matches!(read_from(&p, end, id).await, Read::Replaced));
        let q = dir.path().join("u.jsonl");
        std::fs::write(&q, "{\"a\":1}\n{\"b\":2}\n{\"c\":3}\n").unwrap();
        std::fs::rename(&q, &p).unwrap(); // replaced by another file
        assert!(matches!(read_from(&p, end, id).await, Read::Replaced));
    }

    fn sample_task() -> Task {
        Task {
            id: "0123456789abcdef".into(),
            kind: "general".into(),
            title: "T".into(),
            brief: "b".into(),
            origin: "cli".into(),
            origin_ref: None,
            parent_id: None,
            requested_by: "cli".into(),
            status: "failed".into(),
            created_at: "x".into(),
            started_at: None,
            finished_at: None,
            heartbeat_at: None,
            cancel_requested_at: None,
            runner_pid: None,
            session_id: None,
            tmux_window: None,
            transcript_path: None,
            result: None,
            error: Some("boom".into()),
            delivered_at: None,
            delivery_claimed_at: None,
            delivery_queued_at: None,
            delivery_failed_at: None,
            delivery_error: None,
            workdir: None,
            profile: "agentic".into(),
            agent_label: None,
            host: None,
            host_pin: None,
            requirements: None,
        }
    }

    #[test]
    fn outcome_message_shapes() {
        let mut t = sample_task();
        let texts = crate::config::TaskTexts::default();
        assert_eq!(outcome_message(&t, &texts), "⚠️ Task 01234567 failed — T\nboom");
        t.status = "done".into();
        t.result = Some("r".into());
        assert_eq!(outcome_message(&t, &texts), "✅ Task 01234567 done — T\n\nr");

        assert_eq!(
            result_notice(&t, &texts, None),
            "✅ Task 01234567 done — T\nThe chat could not summarize the result. Ask for it here, or run \
             `nucleus tasks output 01234567` in the terminal."
        );
        assert!(result_notice(&t, &texts, Some("https://dash.example.invalid/"))
            .ends_with("in the terminal.\nhttps://dash.example.invalid/tasks?task=0123456789abcdef"));
        let body = digest_request_body(&t, Some("https://dash.example.invalid"), &[]);
        assert_eq!(
            body,
            "Background task 01234567 (\"T\") ended with status done.\nFull result: ./target/release/nucleus tasks \
             output 01234567\nDashboard: https://dash.example.invalid/tasks?task=0123456789abcdef\nResult:\nr"
        );
        t.result = Some("x".repeat(INJECT_MAX_CHARS + 10));
        let body = digest_request_body(&t, None, &[]);
        assert!(body.contains("cut at 6000 characters") && !body.contains("Dashboard:"), "{body}");
        t.status = "failed".into();
        assert!(digest_request_body(&t, None, &[]).ends_with("\nReason: boom"));
    }
}

#[cfg(test)]
mod start_failure_text_tests {
    /// ADR-049 package "runner": the task's error starts with the named
    /// reason of a failed session start.
    #[test]
    fn a_failed_start_is_named_first() {
        let e = anyhow::Error::new(crate::runner::StartError::LoginPicker).context("spawning session (task)");
        let t = super::failure_text(&e);
        assert!(t.starts_with("The session did not start (login-picker): Claude Code shows its login method picker"), "{t}");
        assert!(t.contains("spawning session (task)"));
        assert_eq!(super::failure_text(&anyhow::anyhow!("boom")), "boom");
    }
}

/// ADR-049 S10: apply a returning node's change record to tasks.db in one
/// transaction (`swarm::changes::apply_with`): a finished task stays
/// finished, a new task or event is added. Values are checked as any
/// caller's: a status of the closed list, a task id of the task id form.
pub fn swarm_final_state(table: &str, row: &serde_json::Map<String,serde_json::Value>) -> bool {
    let status=row.get("status").and_then(|v|v.as_str()).unwrap_or_default();
    match table {
        "tasks" => TaskStatus::parse(status).is_some_and(TaskStatus::is_terminal),
        "task_outbox" => matches!(status,"delivered"|"failed"),
        _ => false,
    }
}

pub(crate) fn settle_swarm_change(rec:&mut crate::swarm::changes::ChangeRecord,rule:crate::swarm::rules::Rule) {
    if rec.table=="tasks" && (rule!=crate::swarm::rules::Rule::Exact || rec.origin.is_some()) {
        if let Some(a)=rec.after.as_mut() {
            if a.get("status").and_then(|v|v.as_str())==Some("running") {
                a.insert("status".into(),serde_json::Value::from("interrupted"));
                a.insert("error".into(),serde_json::Value::from("it ran on a node that was cut off; that node returned"));
            }
        }
    }
}

pub async fn apply_change(workspace_root: &Path, rec: &crate::swarm::changes::ChangeRecord, rule: crate::swarm::rules::Rule) -> std::result::Result<crate::swarm::changes::Applied, String> {
    let mut rec=rec.clone();
    settle_swarm_change(&mut rec,rule);
    let rec = &rec;
    let pool = open(workspace_root).await.map_err(|e| format!("{e:#}"))?;
    let table = rec.table.clone();
    let r = crate::swarm::changes::apply_with(&pool, rec, rule, &move |row| {
        if table == "tasks" {
            crate::swarm::changes::check_state(row, "status", &["queued", "running", "done", "failed", "cancelled", "interrupted"])?;
            if let Some(id) = row.get("id").and_then(|v| v.as_str()) {
                if !crate::node::is_task_id(id) {
                    return Err(format!("{id} is not a task id"));
                }
            }
        }
        Ok(())
    })
    .await;
    pool.close().await;
    r
}
