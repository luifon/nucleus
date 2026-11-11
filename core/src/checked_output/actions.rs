//! Nucleus's own actions, read from the stores that record them (ADR-044
//! §2 and §3).
//!
//! | Kind | Store | Coverage |
//! |---|---|---|
//! | WhatsApp message sent or queued | `outbound_queue` (`memory/whatsapp.db`) | recorded |
//! | reminder scheduled, fired, cancelled | `memory/reminders.db` | recorded |
//! | task started, finished, delivered | `memory/tasks.db` | recorded |
//! | push, draft pull request, issue comment | `memory/work.db` | the issue pipeline's only |
//! | Discord message | none | not checkable |
//!
//! Every store is opened read-only; a store file that does not exist has
//! recorded nothing. A push, a pull request or an issue comment can also be
//! made outside the issue pipeline, which records nothing, so a statement
//! about one that no work.db row confirms is "not checkable", unless it
//! names a work item: then the item's own row decides.

use crate::claude_session::nucleus_tz;
use anyhow::{Context, Result};
use chrono::{DateTime, Duration, Utc};
use serde::{Deserialize, Serialize};
use sqlx::{Row, SqlitePool};
use std::path::{Path, PathBuf};

use super::statements::{self, Statement};

/// An action kind (ADR-044 §2 table).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ActionKind {
    WhatsappMessage,
    ReminderScheduled,
    ReminderFired,
    ReminderCancelled,
    TaskStarted,
    TaskFinished,
    TaskDelivered,
    Push,
    DraftPr,
    IssueComment,
    DiscordMessage,
}

/// Which actions of a kind a store records.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Coverage {
    /// Every action of the kind has a row.
    Recorded,
    /// Only the issue pipeline's actions have a row (work.db).
    PipelineOnly,
    /// No store records the kind.
    None,
}

impl ActionKind {
    pub fn coverage(self) -> Coverage {
        match self {
            ActionKind::Push | ActionKind::DraftPr | ActionKind::IssueComment => Coverage::PipelineOnly,
            ActionKind::DiscordMessage => Coverage::None,
            _ => Coverage::Recorded,
        }
    }

    /// The snake_case key (the serde name; the label key in the note texts).
    pub fn key(self) -> &'static str {
        match self {
            ActionKind::WhatsappMessage => "whatsapp_message",
            ActionKind::ReminderScheduled => "reminder_scheduled",
            ActionKind::ReminderFired => "reminder_fired",
            ActionKind::ReminderCancelled => "reminder_cancelled",
            ActionKind::TaskStarted => "task_started",
            ActionKind::TaskFinished => "task_finished",
            ActionKind::TaskDelivered => "task_delivered",
            ActionKind::Push => "push",
            ActionKind::DraftPr => "draft_pr",
            ActionKind::IssueComment => "issue_comment",
            ActionKind::DiscordMessage => "discord_message",
        }
    }

    /// How the action list names the kind.
    fn list_label(self) -> &'static str {
        match self {
            ActionKind::WhatsappMessage => "WhatsApp message",
            ActionKind::ReminderScheduled => "reminder scheduled",
            ActionKind::ReminderFired => "reminder fired",
            ActionKind::ReminderCancelled => "reminder cancelled",
            ActionKind::TaskStarted => "task started",
            ActionKind::TaskFinished => "task finished",
            ActionKind::TaskDelivered => "task result delivered",
            ActionKind::Push => "push (issue pipeline)",
            ActionKind::DraftPr => "draft pull request (issue pipeline)",
            ActionKind::IssueComment => "issue comment (issue pipeline)",
            ActionKind::DiscordMessage => "Discord message",
        }
    }
}

/// What the check decided for one statement.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Verdict {
    /// A store row confirms the statement; no note.
    Confirmed,
    /// The kind is recorded and no row confirms the statement.
    NotFound,
    /// No store records actions of this kind (or not all of them).
    NotCheckable,
}

/// One checked statement.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Finding {
    pub kind: ActionKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reference: Option<String>,
    pub verdict: Verdict,
}

/// One action from a store.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Action {
    pub kind: ActionKind,
    pub at: DateTime<Utc>,
    /// The identifier in the store (`outbound #12`, `reminder #3`,
    /// `task ab12cd34`, `item #4`).
    pub id: String,
    /// Facts from the row (source, status, title, URL); never a message
    /// body.
    pub detail: String,
}

/// Where the four stores are.
#[derive(Debug, Clone)]
pub struct ActionStores {
    pub whatsapp: PathBuf,
    pub reminders: PathBuf,
    pub tasks: PathBuf,
    pub work: PathBuf,
}

impl ActionStores {
    /// The stores of a workspace (`memory/*.db`).
    pub fn in_workspace(root: &Path) -> Self {
        Self {
            whatsapp: root.join(crate::whatsapp_queue::WHATSAPP_DB_PATH),
            reminders: root.join("memory/reminders.db"),
            tasks: root.join(crate::tasks::TASKS_DB_PATH),
            work: root.join(crate::work::WORK_DB_PATH),
        }
    }
}

/// Whose actions a list or a check covers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ListScope {
    /// Everything (the operator's DM session, Discord home, the dashboard
    /// chat, skill-fires, task workers).
    Operator,
    /// A WhatsApp chat that is not the operator's DM (a group): only the
    /// messages queued to that chat.
    WhatsappChat(String),
}

impl ListScope {
    fn operator(&self) -> bool {
        matches!(self, ListScope::Operator)
    }
}

/// Outbound sources that are not actions to list: the engine's
/// acknowledgements and progress messages.
const LIST_SKIP_SOURCES: &[&str] = &["chat-ack", "chat-progress"];

/// Outbound sources that cannot confirm a "sent" statement: the chat
/// engine's own conversational messages (a reply, a note), which are not
/// the send a session reports.
const CONFIRM_SKIP_SOURCES: &[&str] = &["chat-ack", "chat-progress", "chat-note", "chat-reply", "chat-interrupted"];

async fn open_ro(path: &Path) -> Result<Option<SqlitePool>> {
    if !path.exists() {
        return Ok(None);
    }
    let pool = crate::db::open_read_only(path).await.with_context(|| format!("opening {}", path.display()))?;
    Ok(Some(pool))
}

async fn has_table(pool: &SqlitePool, table: &str) -> Result<bool> {
    let n: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM sqlite_master WHERE type = 'table' AND name = ?1")
        .bind(table)
        .fetch_one(pool)
        .await?;
    Ok(n > 0)
}

async fn has_column(pool: &SqlitePool, table: &str, column: &str) -> Result<bool> {
    let n: i64 = sqlx::query_scalar(&format!("SELECT COUNT(*) FROM pragma_table_info('{table}') WHERE name = ?1"))
        .bind(column)
        .fetch_one(pool)
        .await?;
    Ok(n > 0)
}

fn parse_time(s: &str) -> Option<DateTime<Utc>> {
    DateTime::parse_from_rfc3339(s.trim()).ok().map(|d| d.with_timezone(&Utc))
}

/// A date bound for a coarse SQL filter on ISO text columns: the day before
/// `since` (stores mix offsets and precisions; the exact comparison is done
/// after parsing).
fn coarse(since: DateTime<Utc>) -> String {
    (since - Duration::days(1)).format("%Y-%m-%d").to_string()
}

fn short(s: &str, n: usize) -> String {
    let one_line = s.split_whitespace().collect::<Vec<_>>().join(" ");
    if one_line.chars().count() <= n {
        return one_line;
    }
    let cut: String = one_line.chars().take(n).collect();
    format!("{cut}…")
}

fn target_class(target: &str) -> &'static str {
    if target.ends_with("@g.us") {
        "a group"
    } else {
        "a DM"
    }
}

/// Every action the stores recorded at or after `since`, oldest first.
pub async fn list(stores: &ActionStores, scope: &ListScope, since: DateTime<Utc>) -> Result<Vec<Action>> {
    let mut out = Vec::new();
    let keep = |at: Option<DateTime<Utc>>| at.filter(|t| *t >= since);

    if let Some(wa) = open_ro(&stores.whatsapp).await? {
        if has_table(&wa, "outbound_queue").await? {
            let rows = sqlx::query(
                "SELECT id, target, source, status, kind, enqueued_at, sent_at FROM outbound_queue
                  WHERE substr(enqueued_at, 1, 10) >= ?1 ORDER BY id",
            )
            .bind(coarse(since))
            .fetch_all(&wa)
            .await?;
            for r in rows {
                let target: String = r.get("target");
                let source: String = r.get("source");
                if LIST_SKIP_SOURCES.contains(&source.as_str()) {
                    continue;
                }
                if let ListScope::WhatsappChat(chat) = scope {
                    if &target != chat {
                        continue;
                    }
                }
                let Some(at) = keep(parse_time(&r.get::<String, _>("enqueued_at"))) else { continue };
                let status: String = r.get("status");
                let kind: String = r.get("kind");
                let sent_at: Option<String> = r.get("sent_at");
                let when_sent = sent_at
                    .as_deref()
                    .and_then(parse_time)
                    .map(|t| format!(" at {}", local(t)))
                    .unwrap_or_default();
                out.push(Action {
                    kind: ActionKind::WhatsappMessage,
                    at,
                    id: format!("outbound #{}", r.get::<i64, _>("id")),
                    detail: format!("{kind} to {} · source {source} · {status}{when_sent}", target_class(&target)),
                });
            }
        }
        wa.close().await;
    }
    if !scope.operator() {
        out.sort_by_key(|a| a.at);
        return Ok(out);
    }

    if let Some(rm) = open_ro(&stores.reminders).await? {
        if has_table(&rm, "reminders").await? {
            let has_title = has_column(&rm, "reminders", "title").await?;
            let has_cancel = has_column(&rm, "reminders", "cancel_recorded_at").await?;
            let sql = format!(
                "SELECT id, {title}, cron, next_fire_at, status, created_at, {cancel} FROM reminders
                  WHERE substr(created_at, 1, 10) >= ?1 OR substr({cancel_col}, 1, 10) >= ?1 ORDER BY id",
                title = if has_title { "title" } else { "NULL AS title" },
                cancel = if has_cancel { "cancel_recorded_at" } else { "NULL AS cancel_recorded_at" },
                cancel_col = if has_cancel { "cancel_recorded_at" } else { "NULL" },
            );
            for r in sqlx::query(&sql).bind(coarse(since)).fetch_all(&rm).await? {
                let id: i64 = r.get("id");
                let title: Option<String> = r.get("title");
                let name = title.filter(|t| !t.trim().is_empty()).map(|t| format!(" \"{}\"", short(&t, 60))).unwrap_or_default();
                let cron: Option<String> = r.get("cron");
                let next: Option<String> = r.get("next_fire_at");
                let status: String = r.get("status");
                if let Some(at) = keep(parse_time(&r.get::<String, _>("created_at"))) {
                    let when = match (cron.as_deref(), next.as_deref().and_then(parse_time)) {
                        (Some(c), _) if !c.trim().is_empty() && !c.starts_with("0 0 1 1") => format!("cron \"{c}\""),
                        (_, Some(n)) => format!("due {}", local(n)),
                        _ => String::new(),
                    };
                    out.push(Action {
                        kind: ActionKind::ReminderScheduled,
                        at,
                        id: format!("reminder #{id}{name}"),
                        detail: [when, format!("now {status}")].into_iter().filter(|s| !s.is_empty()).collect::<Vec<_>>().join(" · "),
                    });
                }
                if let Some(at) = keep(r.get::<Option<String>, _>("cancel_recorded_at").as_deref().and_then(parse_time)) {
                    out.push(Action { kind: ActionKind::ReminderCancelled, at, id: format!("reminder #{id}{name}"), detail: String::new() });
                }
            }
        }
        if has_table(&rm, "reminder_fires").await? {
            let rows = sqlx::query(
                "SELECT reminder_id, fired_at, channel, success FROM reminder_fires
                  WHERE substr(fired_at, 1, 10) >= ?1 ORDER BY id",
            )
            .bind(coarse(since))
            .fetch_all(&rm)
            .await?;
            for r in rows {
                let Some(at) = keep(parse_time(&r.get::<String, _>("fired_at"))) else { continue };
                let ok: i64 = r.get("success");
                out.push(Action {
                    kind: ActionKind::ReminderFired,
                    at,
                    id: format!("reminder #{}", r.get::<i64, _>("reminder_id")),
                    detail: format!("channel {} · {}", r.get::<String, _>("channel"), if ok != 0 { "delivered" } else { "failed" }),
                });
            }
        }
        rm.close().await;
    }

    if let Some(tk) = open_ro(&stores.tasks).await? {
        if has_table(&tk, "tasks").await? {
            let rows = sqlx::query(
                "SELECT id, title, origin, status, created_at, finished_at, delivered_at FROM tasks
                  WHERE substr(created_at, 1, 10) >= ?1 OR substr(finished_at, 1, 10) >= ?1
                     OR substr(delivered_at, 1, 10) >= ?1
                  ORDER BY created_at",
            )
            .bind(coarse(since))
            .fetch_all(&tk)
            .await?;
            for r in rows {
                let id: String = r.get("id");
                let short_id: String = id.chars().take(8).collect();
                let title = short(&r.get::<String, _>("title"), 60);
                let status: String = r.get("status");
                let origin: String = r.get("origin");
                let ident = format!("task {short_id} \"{title}\"");
                if let Some(at) = keep(parse_time(&r.get::<String, _>("created_at"))) {
                    out.push(Action { kind: ActionKind::TaskStarted, at, id: ident.clone(), detail: format!("origin {origin}") });
                }
                if let Some(at) = keep(r.get::<Option<String>, _>("finished_at").as_deref().and_then(parse_time)) {
                    out.push(Action { kind: ActionKind::TaskFinished, at, id: ident.clone(), detail: status.clone() });
                }
                if let Some(at) = keep(r.get::<Option<String>, _>("delivered_at").as_deref().and_then(parse_time)) {
                    out.push(Action { kind: ActionKind::TaskDelivered, at, id: ident, detail: format!("to {origin}") });
                }
            }
        }
        tk.close().await;
    }

    if let Some(wk) = open_ro(&stores.work).await? {
        if has_table(&wk, "items").await? && has_column(&wk, "items", "pushed_at").await? {
            let rows = sqlx::query(
                "SELECT id, repo, pushed_sha, pushed_at, pr_url, pr_opened_at, comment_url, comment_posted_at FROM items
                  WHERE substr(pushed_at, 1, 10) >= ?1 OR substr(pr_opened_at, 1, 10) >= ?1
                     OR substr(comment_posted_at, 1, 10) >= ?1
                  ORDER BY id",
            )
            .bind(coarse(since))
            .fetch_all(&wk)
            .await?;
            for r in rows {
                let item = format!("item #{}", r.get::<i64, _>("id"));
                let repo: String = r.get("repo");
                let t = |c: &str| keep(r.get::<Option<String>, _>(c).as_deref().and_then(parse_time));
                if let Some(at) = t("pushed_at") {
                    let sha: Option<String> = r.get("pushed_sha");
                    let sha: String = sha.unwrap_or_default().chars().take(12).collect();
                    out.push(Action { kind: ActionKind::Push, at, id: item.clone(), detail: format!("{repo} · commit {sha}") });
                }
                if let Some(at) = t("pr_opened_at") {
                    let url: Option<String> = r.get("pr_url");
                    out.push(Action { kind: ActionKind::DraftPr, at, id: item.clone(), detail: url.unwrap_or_default() });
                }
                if let Some(at) = t("comment_posted_at") {
                    let url: Option<String> = r.get("comment_url");
                    out.push(Action { kind: ActionKind::IssueComment, at, id: item.clone(), detail: url.unwrap_or_default() });
                }
            }
        }
        wk.close().await;
    }
    out.sort_by_key(|a| a.at);
    Ok(out)
}

fn local(t: DateTime<Utc>) -> String {
    t.with_timezone(&nucleus_tz()).format("%Y-%m-%d %H:%M").to_string()
}

/// Limits of a rendered action list. The list goes into a typed prompt (the
/// ADR-025 summary turn, 64 KiB) or a system prompt; the newest entries
/// are kept.
#[derive(Debug, Clone, Copy)]
pub struct ListLimits {
    pub max_entries: usize,
    pub max_bytes: usize,
}

impl Default for ListLimits {
    fn default() -> Self {
        Self { max_entries: 150, max_bytes: 12 * 1024 }
    }
}

/// The code-built text block of an action list. Every line comes from a
/// store row; the header says so and names the kinds that have no record.
pub fn render_list(actions: &[Action], since: DateTime<Utc>, limits: ListLimits) -> String {
    let header = format!(
        "[nucleus: actions recorded]\nActions Nucleus recorded in its stores since {} ({}), built by code from \
         the stores, not from a summary. Use it to answer whether something was sent, scheduled, started or \
         pushed. An action of these kinds that is not listed was not recorded. Discord messages and pushes, \
         pull requests or issue comments made outside the issue pipeline are never recorded, so their \
         absence here says nothing.",
        local(since),
        nucleus_tz().name(),
    );
    if actions.is_empty() {
        return format!("{header}\n(none)");
    }
    let lines: Vec<String> = actions
        .iter()
        .map(|a| {
            let detail = if a.detail.is_empty() { String::new() } else { format!(" · {}", a.detail) };
            format!("- {} · {} · {}{detail}", local(a.at), a.kind.list_label(), a.id)
        })
        .collect();
    // Newest first while sizing, so the most recent entries survive a cut.
    let mut kept: Vec<&String> = Vec::new();
    let mut bytes = header.len();
    for l in lines.iter().rev() {
        if kept.len() >= limits.max_entries || bytes + l.len() + 1 > limits.max_bytes {
            break;
        }
        bytes += l.len() + 1;
        kept.push(l);
    }
    kept.reverse();
    let omitted = lines.len() - kept.len();
    let mut out = header;
    if omitted > 0 {
        out.push_str(&format!("\n({omitted} older entries omitted)"));
    }
    for l in kept {
        out.push('\n');
        out.push_str(l);
    }
    out
}

/// The window a check looks at.
#[derive(Debug, Clone, Copy)]
pub struct CheckWindow {
    /// When the turn that wrote the reply started.
    pub turn_started: DateTime<Utc>,
    /// How far before the turn's start a statement may refer to.
    pub lookback: Duration,
    /// The same for a statement that names an earlier time ("yesterday").
    pub earlier_lookback: Duration,
}

impl CheckWindow {
    pub fn new(turn_started: DateTime<Utc>, cfg: &crate::config::CheckedOutputConfig) -> Self {
        Self {
            turn_started,
            lookback: Duration::minutes(cfg.lookback_mins as i64),
            earlier_lookback: Duration::hours(cfg.earlier_lookback_hours as i64),
        }
    }

    fn since(&self, st: &Statement) -> DateTime<Utc> {
        self.turn_started - if st.earlier { self.earlier_lookback } else { self.lookback }
    }
}

/// Check every statement about Nucleus's own actions in `reply` against
/// the stores. A statement without a durable record is `NotCheckable`,
/// never `NotFound`.
pub async fn check(stores: &ActionStores, scope: &ListScope, reply: &str, window: CheckWindow) -> Result<Vec<Finding>> {
    let found = statements::find(reply);
    if found.is_empty() {
        return Ok(Vec::new());
    }
    let mut out = Vec::new();
    for st in found {
        let verdict = verdict(stores, scope, &st, window.since(&st)).await?;
        let f = Finding { kind: st.kind, reference: st.reference.clone(), verdict };
        if !out.contains(&f) {
            out.push(f);
        }
    }
    Ok(out)
}

async fn verdict(stores: &ActionStores, scope: &ListScope, st: &Statement, since: DateTime<Utc>) -> Result<Verdict> {
    let yes = |b: bool| if b { Verdict::Confirmed } else { Verdict::NotFound };
    match st.kind {
        ActionKind::DiscordMessage => Ok(Verdict::NotCheckable),
        ActionKind::WhatsappMessage => Ok(yes(whatsapp_sent(stores, scope, since).await?)),
        ActionKind::ReminderScheduled | ActionKind::ReminderFired | ActionKind::ReminderCancelled => {
            Ok(yes(reminder(stores, st, since).await?))
        }
        ActionKind::TaskStarted | ActionKind::TaskFinished | ActionKind::TaskDelivered => {
            Ok(yes(task(stores, st, since).await?))
        }
        ActionKind::Push | ActionKind::DraftPr | ActionKind::IssueComment => {
            let col = match st.kind {
                ActionKind::Push => "pushed_at",
                ActionKind::DraftPr => "pr_opened_at",
                _ => "comment_posted_at",
            };
            match work(stores, col, st.reference.as_deref(), since).await? {
                // A named item decides: its row has the action or not.
                (true, found) => Ok(yes(found)),
                // No item named: a pipeline row confirms; without one the
                // action may have been made outside the pipeline.
                (false, true) => Ok(Verdict::Confirmed),
                (false, false) => Ok(Verdict::NotCheckable),
            }
        }
    }
}

async fn whatsapp_sent(stores: &ActionStores, scope: &ListScope, since: DateTime<Utc>) -> Result<bool> {
    let Some(wa) = open_ro(&stores.whatsapp).await? else { return Ok(false) };
    if !has_table(&wa, "outbound_queue").await? {
        wa.close().await;
        return Ok(false);
    }
    let rows = sqlx::query(
        "SELECT target, source, status, enqueued_at FROM outbound_queue WHERE substr(enqueued_at, 1, 10) >= ?1",
    )
    .bind(coarse(since))
    .fetch_all(&wa)
    .await?;
    wa.close().await;
    Ok(rows.iter().any(|r| {
        let source: String = r.get("source");
        let target: String = r.get("target");
        let status: String = r.get("status");
        !CONFIRM_SKIP_SOURCES.contains(&source.as_str())
            && status != "failed"
            && match scope {
                ListScope::Operator => true,
                ListScope::WhatsappChat(c) => &target == c,
            }
            && parse_time(&r.get::<String, _>("enqueued_at")).is_some_and(|t| t >= since)
    }))
}

async fn reminder(stores: &ActionStores, st: &Statement, since: DateTime<Utc>) -> Result<bool> {
    let Some(rm) = open_ro(&stores.reminders).await? else { return Ok(false) };
    let r = reminder_inner(&rm, st, since).await;
    rm.close().await;
    r
}

async fn reminder_inner(rm: &SqlitePool, st: &Statement, since: DateTime<Utc>) -> Result<bool> {
    if !has_table(rm, "reminders").await? {
        return Ok(false);
    }
    let id: Option<i64> = st.reference.as_deref().and_then(|r| r.parse().ok());
    match st.kind {
        ActionKind::ReminderCancelled => {
            if let Some(id) = id {
                let status: Option<String> =
                    sqlx::query_scalar("SELECT status FROM reminders WHERE id = ?1").bind(id).fetch_optional(rm).await?;
                return Ok(status.as_deref() == Some("cancelled"));
            }
            if !has_column(rm, "reminders", "cancel_recorded_at").await? {
                return Ok(false);
            }
            let times: Vec<String> = sqlx::query_scalar(
                "SELECT cancel_recorded_at FROM reminders WHERE cancel_recorded_at IS NOT NULL AND substr(cancel_recorded_at, 1, 10) >= ?1",
            )
            .bind(coarse(since))
            .fetch_all(rm)
            .await?;
            Ok(times.iter().filter_map(|t| parse_time(t)).any(|t| t >= since))
        }
        ActionKind::ReminderFired => {
            if !has_table(rm, "reminder_fires").await? {
                return Ok(false);
            }
            let times: Vec<String> = sqlx::query_scalar(
                "SELECT fired_at FROM reminder_fires WHERE success = 1 AND (?2 IS NULL OR reminder_id = ?2) AND substr(fired_at, 1, 10) >= ?1",
            )
            .bind(coarse(since))
            .bind(id)
            .fetch_all(rm)
            .await?;
            Ok(times.iter().filter_map(|t| parse_time(t)).any(|t| t >= since))
        }
        _ => {
            if let Some(id) = id {
                let n: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM reminders WHERE id = ?1").bind(id).fetch_one(rm).await?;
                return Ok(n > 0);
            }
            let times: Vec<String> =
                sqlx::query_scalar("SELECT created_at FROM reminders WHERE substr(created_at, 1, 10) >= ?1")
                    .bind(coarse(since))
                    .fetch_all(rm)
                    .await?;
            Ok(times.iter().filter_map(|t| parse_time(t)).any(|t| t >= since))
        }
    }
}

async fn task(stores: &ActionStores, st: &Statement, since: DateTime<Utc>) -> Result<bool> {
    let Some(tk) = open_ro(&stores.tasks).await? else { return Ok(false) };
    let r = async {
        if !has_table(&tk, "tasks").await? {
            return Ok(false);
        }
        if let Some(prefix) = st.reference.as_deref() {
            let n: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM tasks WHERE id LIKE ?1 || '%'")
                .bind(prefix)
                .fetch_one(&tk)
                .await?;
            return Ok(n > 0);
        }
        let col = match st.kind {
            ActionKind::TaskFinished => "finished_at",
            ActionKind::TaskDelivered => "delivered_at",
            _ => "created_at",
        };
        let times: Vec<String> = sqlx::query_scalar(&format!(
            "SELECT {col} FROM tasks WHERE {col} IS NOT NULL AND substr({col}, 1, 10) >= ?1"
        ))
        .bind(coarse(since))
        .fetch_all(&tk)
        .await?;
        Ok::<bool, anyhow::Error>(times.iter().filter_map(|t| parse_time(t)).any(|t| t >= since))
    }
    .await;
    tk.close().await;
    r
}

/// `(item named, found)`: with an item number, whether that item's row has
/// the action; without, whether any item recorded it since `since`.
async fn work(stores: &ActionStores, col: &str, item: Option<&str>, since: DateTime<Utc>) -> Result<(bool, bool)> {
    let item: Option<i64> = item.and_then(|i| i.parse().ok());
    let Some(wk) = open_ro(&stores.work).await? else { return Ok((item.is_some(), false)) };
    let r = async {
        if !has_table(&wk, "items").await? || !has_column(&wk, "items", col).await? {
            return Ok((item.is_some(), false));
        }
        if let Some(id) = item {
            let v: Option<Option<String>> = sqlx::query_scalar(&format!("SELECT {col} FROM items WHERE id = ?1"))
                .bind(id)
                .fetch_optional(&wk)
                .await?;
            return Ok((true, v.flatten().is_some()));
        }
        let times: Vec<String> = sqlx::query_scalar(&format!(
            "SELECT {col} FROM items WHERE {col} IS NOT NULL AND substr({col}, 1, 10) >= ?1"
        ))
        .bind(coarse(since))
        .fetch_all(&wk)
        .await?;
        Ok::<(bool, bool), anyhow::Error>((false, times.iter().filter_map(|t| parse_time(t)).any(|t| t >= since)))
    }
    .await;
    wk.close().await;
    r
}
