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
//! Every store is opened read-only, once per check; a store file that does
//! not exist has recorded nothing. Every query reads at most a fixed number
//! of the newest rows.
//!
//! A statement is bound to a record before a record confirms it
//! (ADR-044 footnote 3): a named record (reminder `#n`, task id, work item,
//! a pipeline URL) decides by its own row; otherwise the candidate rows of
//! the window are filtered by the statement's details (a send's source,
//! medium and recipient; a reminder's or task's words). No candidate → "not
//! found"; candidates none of which can be bound → "not checkable", never a
//! confirmation by an unrelated row. A push, a pull request or an issue
//! comment that names no pipeline item can have been made outside the issue
//! pipeline, which records nothing: "not checkable".

use crate::claude_session::nucleus_tz;
use anyhow::{Context, Result};
use chrono::{DateTime, Duration, Utc};
use serde::{Deserialize, Serialize};
use sqlx::sqlite::SqliteRow;
use sqlx::{Row, SqlitePool};
use std::path::{Path, PathBuf};

use super::statements::{self, Medium, Recipient, Statement};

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
    /// Everything: the operator's own sessions (his WhatsApp DM, Discord
    /// home, the dashboard chat, skill-fires, task workers).
    Operator,
    /// One WhatsApp chat that is not the operator's (a group, another
    /// allowed contact's DM): only the messages queued to that chat and the
    /// tasks that chat started. Reminders and the issue pipeline are the
    /// operator's and are not in this scope.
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

/// Outbound sources a session's own send produces: media and documents a
/// session queues (`enqueue-media.ts`, also the `send-document` skill) and
/// the brain-dump acknowledgement (`ack.ts`). Only these confirm a "sent"
/// statement. Rows of other producers (reminders, task results, the
/// pipeline, the engine's own replies and notes) are not the send a session
/// reports, so a reminder that went to another chat cannot confirm "I sent
/// you the PDF".
const SESSION_SEND_SOURCES: &[&str] = &["enqueue-media", "braindump-ack"];

/// The most candidate rows one statement reads from a store.
const MAX_CANDIDATES: usize = 200;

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

/// The SQL lower bound for a time column: `since` to the second, in UTC.
/// Every store writes its action times in UTC RFC 3339 (`Z` or `+00:00`),
/// so a text comparison with this prefix selects the rows at or after the
/// second of `since` (an index on the column serves it); the exact
/// comparison is done after parsing.
fn bound(since: DateTime<Utc>) -> String {
    since.format("%Y-%m-%dT%H:%M:%S").to_string()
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

/// The `target` values of `outbound_queue` that address `chat`: the chat id
/// itself and, for a phone-number DM, its bare digits.
fn chat_targets(chat: &str) -> (String, String) {
    let digits = chat.strip_suffix("@s.whatsapp.net").filter(|d| d.chars().all(|c| c.is_ascii_digit())).unwrap_or(chat);
    (chat.to_string(), digits.to_string())
}

/// Rows of `table` whose `time_col` is at or after `since`, newest first,
/// at most `cap`, and how many rows match in total (counted only when the
/// cap was reached). `extra` is more SQL conditions with parameters `?2…`,
/// bound from `args`.
#[allow(clippy::too_many_arguments)]
async fn newest(
    pool: &SqlitePool,
    table: &str,
    cols: &str,
    time_col: &str,
    extra: &str,
    args: &[&str],
    since: DateTime<Utc>,
    cap: usize,
) -> Result<(Vec<SqliteRow>, usize)> {
    let cond = format!("{time_col} IS NOT NULL AND {time_col} >= ?1{extra}");
    let sql = format!("SELECT {cols} FROM {table} WHERE {cond} ORDER BY {time_col} DESC LIMIT {cap}");
    let mut q = sqlx::query(&sql).bind(bound(since));
    for a in args {
        q = q.bind(*a);
    }
    let rows = q.fetch_all(pool).await?;
    let total = if rows.len() >= cap {
        let sql = format!("SELECT COUNT(*) FROM {table} WHERE {cond}");
        let mut q = sqlx::query_scalar::<_, i64>(&sql).bind(bound(since));
        for a in args {
            q = q.bind(*a);
        }
        q.fetch_one(pool).await?.max(0) as usize
    } else {
        rows.len()
    };
    Ok((rows, total))
}

/// The actions of a list and how many the stores recorded in its range.
#[derive(Debug, Clone, Default)]
pub struct ActionList {
    /// At most the cap per store query, oldest first.
    pub actions: Vec<Action>,
    /// Every action the stores recorded in the range, also the ones not
    /// read.
    pub total: usize,
}

/// The actions the stores recorded at or after `since`, oldest first. Each
/// store query reads at most `cap` rows (the newest); [`ActionList::total`]
/// counts all of them.
pub async fn list(stores: &ActionStores, scope: &ListScope, since: DateTime<Utc>, cap: usize) -> Result<ActionList> {
    let cap = cap.max(1);
    let mut out = ActionList::default();
    let add = |out: &mut ActionList, read: usize, total: usize, kept: Vec<Action>| {
        // Rows within the second before `since` are read but not kept.
        out.total += total.saturating_sub(read - kept.len());
        out.actions.extend(kept);
    };
    let keep = |at: Option<DateTime<Utc>>| at.filter(|t| *t >= since);

    if let Some(wa) = open_ro(&stores.whatsapp).await? {
        if has_table(&wa, "outbound_queue").await? {
            let skip = LIST_SKIP_SOURCES.iter().map(|s| format!("'{s}'")).collect::<Vec<_>>().join(", ");
            let (extra, args) = match scope {
                ListScope::Operator => (format!(" AND source NOT IN ({skip})"), Vec::new()),
                ListScope::WhatsappChat(chat) => {
                    let (a, b) = chat_targets(chat);
                    (format!(" AND source NOT IN ({skip}) AND target IN (?2, ?3)"), vec![a, b])
                }
            };
            let args: Vec<&str> = args.iter().map(String::as_str).collect();
            let (rows, total) = newest(
                &wa,
                "outbound_queue",
                "id, target, source, status, kind, enqueued_at, sent_at",
                "enqueued_at",
                &extra,
                &args,
                since,
                cap,
            )
            .await?;
            let read = rows.len();
            let mut kept = Vec::new();
            for r in rows {
                let Some(at) = keep(parse_time(&r.get::<String, _>("enqueued_at"))) else { continue };
                let target: String = r.get("target");
                let source: String = r.get("source");
                let status: String = r.get("status");
                let kind: String = r.get("kind");
                let sent_at: Option<String> = r.get("sent_at");
                let when_sent =
                    sent_at.as_deref().and_then(parse_time).map(|t| format!(" at {}", local(t))).unwrap_or_default();
                kept.push(Action {
                    kind: ActionKind::WhatsappMessage,
                    at,
                    id: format!("outbound #{}", r.get::<i64, _>("id")),
                    detail: format!("{kind} to {} · source {source} · {status}{when_sent}", target_class(&target)),
                });
            }
            add(&mut out, read, total, kept);
        }
        wa.close().await;
    }

    if let Some(tk) = open_ro(&stores.tasks).await? {
        if has_table(&tk, "tasks").await? {
            let (extra, args): (&str, Vec<&str>) = match scope {
                ListScope::Operator => ("", Vec::new()),
                ListScope::WhatsappChat(chat) => (" AND origin = 'whatsapp-dm' AND origin_ref = ?2", vec![chat.as_str()]),
            };
            for (col, kind) in [
                ("created_at", ActionKind::TaskStarted),
                ("finished_at", ActionKind::TaskFinished),
                ("delivered_at", ActionKind::TaskDelivered),
            ] {
                let (rows, total) =
                    newest(&tk, "tasks", &format!("id, title, origin, status, {col} AS at"), col, extra, &args, since, cap)
                        .await?;
                let read = rows.len();
                let mut kept = Vec::new();
                for r in rows {
                    let Some(at) = keep(r.get::<Option<String>, _>("at").as_deref().and_then(parse_time)) else { continue };
                    let id: String = r.get("id");
                    let short_id: String = id.chars().take(8).collect();
                    let title = short(&r.get::<String, _>("title"), 60);
                    let origin: String = r.get("origin");
                    let detail = match kind {
                        ActionKind::TaskStarted => format!("origin {origin}"),
                        ActionKind::TaskFinished => r.get::<String, _>("status"),
                        _ => format!("to {origin}"),
                    };
                    kept.push(Action { kind, at, id: format!("task {short_id} \"{title}\""), detail });
                }
                add(&mut out, read, total, kept);
            }
        }
        tk.close().await;
    }

    if !scope.operator() {
        out.actions.sort_by_key(|a| a.at);
        return Ok(out);
    }

    if let Some(rm) = open_ro(&stores.reminders).await? {
        if has_table(&rm, "reminders").await? {
            let title = if has_column(&rm, "reminders", "title").await? { "title" } else { "NULL AS title" };
            let mut cols: Vec<(&str, ActionKind)> = vec![("created_at", ActionKind::ReminderScheduled)];
            if has_column(&rm, "reminders", "cancel_recorded_at").await? {
                cols.push(("cancel_recorded_at", ActionKind::ReminderCancelled));
            }
            for (col, kind) in cols {
                let (rows, total) = newest(
                    &rm,
                    "reminders",
                    &format!("id, {title}, cron, next_fire_at, status, {col} AS at"),
                    col,
                    "",
                    &[],
                    since,
                    cap,
                )
                .await?;
                let read = rows.len();
                let mut kept = Vec::new();
                for r in rows {
                    let Some(at) = keep(r.get::<Option<String>, _>("at").as_deref().and_then(parse_time)) else { continue };
                    let id: i64 = r.get("id");
                    let title: Option<String> = r.get("title");
                    let name =
                        title.filter(|t| !t.trim().is_empty()).map(|t| format!(" \"{}\"", short(&t, 60))).unwrap_or_default();
                    let detail = if kind == ActionKind::ReminderScheduled {
                        let cron: Option<String> = r.get("cron");
                        let next: Option<String> = r.get("next_fire_at");
                        let status: String = r.get("status");
                        let when = match (cron.as_deref(), next.as_deref().and_then(parse_time)) {
                            (Some(c), _) if !c.trim().is_empty() && !c.starts_with("0 0 1 1") => format!("cron \"{c}\""),
                            (_, Some(n)) => format!("due {}", local(n)),
                            _ => String::new(),
                        };
                        [when, format!("now {status}")].into_iter().filter(|s| !s.is_empty()).collect::<Vec<_>>().join(" · ")
                    } else {
                        String::new()
                    };
                    kept.push(Action { kind, at, id: format!("reminder #{id}{name}"), detail });
                }
                add(&mut out, read, total, kept);
            }
        }
        if has_table(&rm, "reminder_fires").await? {
            let (rows, total) =
                newest(&rm, "reminder_fires", "reminder_id, fired_at, channel, success", "fired_at", "", &[], since, cap)
                    .await?;
            let read = rows.len();
            let mut kept = Vec::new();
            for r in rows {
                let Some(at) = keep(parse_time(&r.get::<String, _>("fired_at"))) else { continue };
                let ok: i64 = r.get("success");
                kept.push(Action {
                    kind: ActionKind::ReminderFired,
                    at,
                    id: format!("reminder #{}", r.get::<i64, _>("reminder_id")),
                    detail: format!(
                        "channel {} · {}",
                        r.get::<String, _>("channel"),
                        if ok != 0 { "delivered" } else { "failed" }
                    ),
                });
            }
            add(&mut out, read, total, kept);
        }
        rm.close().await;
    }

    if let Some(wk) = open_ro(&stores.work).await? {
        if has_table(&wk, "items").await? && has_column(&wk, "items", "pushed_at").await? {
            for (col, kind) in [
                ("pushed_at", ActionKind::Push),
                ("pr_opened_at", ActionKind::DraftPr),
                ("comment_posted_at", ActionKind::IssueComment),
            ] {
                let (rows, total) = newest(
                    &wk,
                    "items",
                    &format!("id, repo, pushed_sha, pr_url, comment_url, {col} AS at"),
                    col,
                    "",
                    &[],
                    since,
                    cap,
                )
                .await?;
                let read = rows.len();
                let mut kept = Vec::new();
                for r in rows {
                    let Some(at) = keep(r.get::<Option<String>, _>("at").as_deref().and_then(parse_time)) else { continue };
                    let item = format!("item #{}", r.get::<i64, _>("id"));
                    let detail = match kind {
                        ActionKind::Push => {
                            let repo: String = r.get("repo");
                            let sha: String =
                                r.get::<Option<String>, _>("pushed_sha").unwrap_or_default().chars().take(12).collect();
                            format!("{repo} · commit {sha}")
                        }
                        ActionKind::DraftPr => r.get::<Option<String>, _>("pr_url").unwrap_or_default(),
                        _ => r.get::<Option<String>, _>("comment_url").unwrap_or_default(),
                    };
                    kept.push(Action { kind, at, id: item, detail });
                }
                add(&mut out, read, total, kept);
            }
        }
        wk.close().await;
    }
    out.actions.sort_by_key(|a| a.at);
    Ok(out)
}

fn local(t: DateTime<Utc>) -> String {
    t.with_timezone(&nucleus_tz()).format("%Y-%m-%d %H:%M").to_string()
}

/// Limits of a rendered action list. The list goes into a typed prompt (the
/// ADR-025 summary turn, 64 KiB) or a system prompt; the newest entries
/// are kept. `max_bytes` bounds the whole text, header included.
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

fn list_header(since: DateTime<Utc>, omitted: usize) -> String {
    let lead = format!(
        "[nucleus: actions recorded]\nActions Nucleus recorded in its stores since {} ({}), built by code from \
         the stores, not from a summary. Use it to answer whether something was sent, scheduled, started or \
         pushed.",
        local(since),
        nucleus_tz().name(),
    );
    let completeness = if omitted == 0 {
        " Every action of these kinds recorded since then is listed, so one that is not listed was not recorded."
            .to_string()
    } else {
        format!(
            " The list holds only the newest entries: {omitted} older recorded actions are not shown, so an action \
             missing from this list may still have been recorded. Do not say it was not done; say this list \
             cannot tell."
        )
    };
    format!(
        "{lead}{completeness} Discord messages and pushes, pull requests or issue comments made outside the issue \
         pipeline are never recorded, so their absence here says nothing."
    )
}

/// The code-built text block of an action list. Every line comes from a
/// store row; the header says so, names the kinds that have no record and,
/// when entries were left out, how many and that absence then proves
/// nothing.
pub fn render_list(list: &ActionList, since: DateTime<Utc>, limits: ListLimits) -> String {
    let total = list.total.max(list.actions.len());
    if total == 0 {
        return format!("{}\n(none)", list_header(since, 0));
    }
    let lines: Vec<String> = list
        .actions
        .iter()
        .map(|a| {
            let detail = if a.detail.is_empty() { String::new() } else { format!(" · {}", a.detail) };
            format!("- {} · {} · {}{detail}", local(a.at), a.kind.list_label(), a.id)
        })
        .collect();
    // Newest first while sizing, so the most recent entries survive a cut.
    let fit = |header_len: usize| -> Vec<&String> {
        let mut kept: Vec<&String> = Vec::new();
        let mut bytes = header_len;
        for l in lines.iter().rev() {
            if kept.len() >= limits.max_entries || bytes + l.len() + 1 > limits.max_bytes {
                break;
            }
            bytes += l.len() + 1;
            kept.push(l);
        }
        kept.reverse();
        kept
    };
    let mut kept = fit(list_header(since, 0).len());
    if kept.len() < total {
        // The header with the omission is longer; the count it holds is at
        // most `total`, so size with that.
        kept = fit(list_header(since, total).len());
    }
    let omitted = total - kept.len();
    let mut out = list_header(since, omitted);
    for l in kept {
        out.push('\n');
        out.push_str(l);
    }
    out
}

/// The window a check looks at.
#[derive(Debug, Clone, Copy)]
pub struct CheckWindow {
    /// When the turn that wrote the reply started (for a task result or its
    /// digest: when the task was claimed).
    pub turn_started: DateTime<Utc>,
    /// How far before the turn's start a statement may refer to.
    pub lookback: Duration,
    /// The same for a statement that names an earlier time ("yesterday")
    /// and for a reminder fire, which the turn does not carry out itself.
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
        let wide = st.earlier || st.kind == ActionKind::ReminderFired;
        self.turn_started - if wide { self.earlier_lookback } else { self.lookback }
    }
}

/// The four stores of one check, each opened read-only at most once.
struct Snapshot<'a> {
    stores: &'a ActionStores,
    open: [Option<Option<SqlitePool>>; 4],
}

#[derive(Clone, Copy)]
enum Store {
    Whatsapp = 0,
    Reminders = 1,
    Tasks = 2,
    Work = 3,
}

impl<'a> Snapshot<'a> {
    fn new(stores: &'a ActionStores) -> Self {
        Self { stores, open: [None, None, None, None] }
    }

    async fn get(&mut self, which: Store) -> Result<Option<SqlitePool>> {
        let i = which as usize;
        if self.open[i].is_none() {
            let path = match which {
                Store::Whatsapp => &self.stores.whatsapp,
                Store::Reminders => &self.stores.reminders,
                Store::Tasks => &self.stores.tasks,
                Store::Work => &self.stores.work,
            };
            self.open[i] = Some(open_ro(path).await?);
        }
        Ok(self.open[i].clone().flatten())
    }

    async fn close(self) {
        for p in self.open.into_iter().flatten().flatten() {
            p.close().await;
        }
    }
}

/// Check every statement about Nucleus's own actions in `reply` against
/// the stores. A statement without a durable record, or one that names
/// details no recorded row can be bound to, is `NotCheckable`, never
/// `NotFound`. The first [`statements::MAX_CHECKED_STATEMENTS`] statements
/// are checked; the rest are `NotCheckable` per kind, without store reads.
pub async fn check(stores: &ActionStores, scope: &ListScope, reply: &str, window: CheckWindow) -> Result<Vec<Finding>> {
    let found = statements::find(reply);
    if found.is_empty() {
        return Ok(Vec::new());
    }
    let mut snap = Snapshot::new(stores);
    let mut out: Vec<Finding> = Vec::new();
    let mut result = Ok(());
    for (i, st) in found.into_iter().enumerate() {
        let f = if i < statements::MAX_CHECKED_STATEMENTS {
            match verdict(&mut snap, scope, &st, window.since(&st)).await {
                Ok(v) => Finding { kind: st.kind, reference: st.reference.clone(), verdict: v },
                Err(e) => {
                    result = Err(e);
                    break;
                }
            }
        } else {
            Finding { kind: st.kind, reference: None, verdict: Verdict::NotCheckable }
        };
        if !out.contains(&f) {
            out.push(f);
        }
    }
    snap.close().await;
    result.map(|_| out)
}

/// How the candidate rows of a statement decide it: none → not found; one
/// bound to the statement's details → confirmed; rows that cannot be bound
/// → not checkable.
fn decide(candidates: usize, bound: bool) -> Verdict {
    if candidates == 0 {
        Verdict::NotFound
    } else if bound {
        Verdict::Confirmed
    } else {
        Verdict::NotCheckable
    }
}

/// True when `words` is empty (the statement names nothing to compare) or
/// one of them is in `text` (lowercased).
fn words_match(words: &[String], text: &str) -> bool {
    if words.is_empty() {
        return true;
    }
    let t = text.to_lowercase();
    words.iter().any(|w| t.contains(w.as_str()))
}

async fn verdict(snap: &mut Snapshot<'_>, scope: &ListScope, st: &Statement, since: DateTime<Utc>) -> Result<Verdict> {
    let yes = |b: bool| if b { Verdict::Confirmed } else { Verdict::NotFound };
    match st.kind {
        ActionKind::DiscordMessage => Ok(Verdict::NotCheckable),
        ActionKind::WhatsappMessage => whatsapp_sent(snap, scope, st, since).await,
        // Reminders and the issue pipeline are the operator's: a chat's
        // scope cannot read them, so its statements about them stay
        // unchecked.
        ActionKind::ReminderScheduled | ActionKind::ReminderFired | ActionKind::ReminderCancelled
            if !scope.operator() =>
        {
            Ok(Verdict::NotCheckable)
        }
        ActionKind::Push | ActionKind::DraftPr | ActionKind::IssueComment if !scope.operator() => {
            Ok(Verdict::NotCheckable)
        }
        ActionKind::ReminderScheduled | ActionKind::ReminderFired | ActionKind::ReminderCancelled => {
            reminder(snap, st, since).await
        }
        ActionKind::TaskStarted | ActionKind::TaskFinished | ActionKind::TaskDelivered => {
            task(snap, scope, st, since).await
        }
        ActionKind::Push | ActionKind::DraftPr | ActionKind::IssueComment => {
            let col = match st.kind {
                ActionKind::Push => "pushed_at",
                ActionKind::DraftPr => "pr_opened_at",
                _ => "comment_posted_at",
            };
            let Some(wk) = snap.get(Store::Work).await? else {
                return Ok(if st.reference.is_some() { Verdict::NotFound } else { Verdict::NotCheckable });
            };
            if !has_table(&wk, "items").await? || !has_column(&wk, "items", col).await? {
                return Ok(if st.reference.is_some() { Verdict::NotFound } else { Verdict::NotCheckable });
            }
            // A named item decides: its row has the action or not.
            if let Some(id) = st.reference.as_deref().and_then(|r| r.parse::<i64>().ok()) {
                let v: Option<Option<String>> = sqlx::query_scalar(&format!("SELECT {col} FROM items WHERE id = ?1"))
                    .bind(id)
                    .fetch_optional(&wk)
                    .await?;
                return Ok(yes(v.flatten().is_some()));
            }
            // A URL of a pipeline pull request or comment names its item.
            let url_col = match st.kind {
                ActionKind::DraftPr => Some("pr_url"),
                ActionKind::IssueComment => Some("comment_url"),
                _ => None,
            };
            if let (Some(url), Some(url_col)) = (st.detail.url.as_deref(), url_col) {
                let url = url.trim_end_matches('/').to_lowercase();
                let v: Option<Option<String>> = sqlx::query_scalar(&format!(
                    "SELECT {col} FROM items WHERE lower(rtrim({url_col}, '/')) = ?1 LIMIT 1"
                ))
                .bind(&url)
                .fetch_optional(&wk)
                .await?;
                return Ok(match v {
                    Some(at) => yes(at.is_some()),
                    // Not a pipeline URL: made outside the pipeline.
                    None => Verdict::NotCheckable,
                });
            }
            // Nothing binds the statement to a pipeline item: the action may
            // have been made outside the pipeline, which records nothing,
            // and a pipeline row of another item must not confirm it.
            Ok(Verdict::NotCheckable)
        }
    }
}

async fn whatsapp_sent(snap: &mut Snapshot<'_>, scope: &ListScope, st: &Statement, since: DateTime<Utc>) -> Result<Verdict> {
    let Some(wa) = snap.get(Store::Whatsapp).await? else { return Ok(Verdict::NotFound) };
    if !has_table(&wa, "outbound_queue").await? {
        return Ok(Verdict::NotFound);
    }
    let sources = SESSION_SEND_SOURCES.iter().map(|s| format!("'{s}'")).collect::<Vec<_>>().join(", ");
    let (extra, args) = match scope {
        ListScope::Operator => (format!(" AND status != 'failed' AND source IN ({sources})"), Vec::new()),
        ListScope::WhatsappChat(chat) => {
            let (a, b) = chat_targets(chat);
            (format!(" AND status != 'failed' AND source IN ({sources}) AND target IN (?2, ?3)"), vec![a, b])
        }
    };
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    let (rows, _) =
        newest(&wa, "outbound_queue", "target, kind, enqueued_at", "enqueued_at", &extra, &args, since, MAX_CANDIDATES)
            .await?;
    let rows: Vec<(String, String)> = rows
        .iter()
        .filter(|r| parse_time(&r.get::<String, _>("enqueued_at")).is_some_and(|t| t >= since))
        .map(|r| (r.get::<String, _>("target"), r.get::<String, _>("kind")))
        .collect();
    let d = &st.detail;
    if d.recipient == Some(Recipient::Other) {
        // A third party by name: no store maps it to a chat.
        return Ok(decide(rows.len(), false));
    }
    let bound = rows.iter().any(|(target, kind)| {
        let medium_ok = match d.medium {
            Some(Medium::Document) => kind == "document",
            Some(Medium::Image) => kind == "image",
            None => true,
        };
        let to_ok = match d.recipient {
            Some(Recipient::Group) => target.ends_with("@g.us"),
            Some(Recipient::Operator) => !target.ends_with("@g.us"),
            _ => true,
        };
        medium_ok && to_ok
    });
    Ok(decide(rows.len(), bound))
}

async fn reminder(snap: &mut Snapshot<'_>, st: &Statement, since: DateTime<Utc>) -> Result<Verdict> {
    let yes = |b: bool| if b { Verdict::Confirmed } else { Verdict::NotFound };
    let Some(rm) = snap.get(Store::Reminders).await? else { return Ok(Verdict::NotFound) };
    if !has_table(&rm, "reminders").await? {
        return Ok(Verdict::NotFound);
    }
    let id: Option<i64> = st.reference.as_deref().and_then(|r| r.parse().ok());
    let title = if has_column(&rm, "reminders", "title").await? { "coalesce(title, '')" } else { "''" };
    let text_cols = format!("{title} || ' ' || coalesce(body, '')");
    match st.kind {
        ActionKind::ReminderCancelled => {
            if let Some(id) = id {
                let status: Option<String> =
                    sqlx::query_scalar("SELECT status FROM reminders WHERE id = ?1").bind(id).fetch_optional(&rm).await?;
                return Ok(yes(status.as_deref() == Some("cancelled")));
            }
            if !has_column(&rm, "reminders", "cancel_recorded_at").await? {
                return Ok(Verdict::NotFound);
            }
            let (rows, _) = newest(
                &rm,
                "reminders",
                &format!("cancel_recorded_at AS at, {text_cols} AS text"),
                "cancel_recorded_at",
                "",
                &[],
                since,
                MAX_CANDIDATES,
            )
            .await?;
            Ok(decide_rows(&rows, since, &st.detail.words))
        }
        ActionKind::ReminderFired => {
            if !has_table(&rm, "reminder_fires").await? {
                return Ok(Verdict::NotFound);
            }
            let id_s = id.map(|i| i.to_string());
            let (extra, args): (&str, Vec<&str>) = match &id_s {
                Some(i) => (" AND f.success = 1 AND f.reminder_id = ?2", vec![i.as_str()]),
                None => (" AND f.success = 1", Vec::new()),
            };
            let (rows, _) = newest(
                &rm,
                "reminder_fires f LEFT JOIN reminders r ON r.id = f.reminder_id",
                &format!("f.fired_at AS at, {} AS text", text_cols.replace("title", "r.title").replace("body", "r.body")),
                "f.fired_at",
                extra,
                &args,
                since,
                MAX_CANDIDATES,
            )
            .await?;
            if id.is_some() {
                return Ok(yes(rows.iter().any(|r| row_at(r).is_some_and(|t| t >= since))));
            }
            Ok(decide_rows(&rows, since, &st.detail.words))
        }
        _ => {
            if let Some(id) = id {
                let n: i64 =
                    sqlx::query_scalar("SELECT COUNT(*) FROM reminders WHERE id = ?1").bind(id).fetch_one(&rm).await?;
                return Ok(yes(n > 0));
            }
            // Reminders the system seeds (the heartbeat) are not a
            // session's.
            let extra = if has_column(&rm, "reminders", "created_by").await? { " AND created_by != 'system'" } else { "" };
            let (rows, _) = newest(
                &rm,
                "reminders",
                &format!("created_at AS at, {text_cols} AS text"),
                "created_at",
                extra,
                &[],
                since,
                MAX_CANDIDATES,
            )
            .await?;
            Ok(decide_rows(&rows, since, &st.detail.words))
        }
    }
}

fn row_at(r: &SqliteRow) -> Option<DateTime<Utc>> {
    r.get::<Option<String>, _>("at").as_deref().and_then(parse_time)
}

/// [`decide`] over rows with an `at` and a `text` column: the rows at or
/// after `since` are the candidates; one whose text holds a content word of
/// the statement binds it.
fn decide_rows(rows: &[SqliteRow], since: DateTime<Utc>, words: &[String]) -> Verdict {
    let candidates: Vec<&SqliteRow> = rows.iter().filter(|r| row_at(r).is_some_and(|t| t >= since)).collect();
    let bound = candidates.iter().any(|r| words_match(words, &r.get::<Option<String>, _>("text").unwrap_or_default()));
    decide(candidates.len(), bound)
}

async fn task(snap: &mut Snapshot<'_>, scope: &ListScope, st: &Statement, since: DateTime<Utc>) -> Result<Verdict> {
    let Some(tk) = snap.get(Store::Tasks).await? else { return Ok(Verdict::NotFound) };
    if !has_table(&tk, "tasks").await? {
        return Ok(Verdict::NotFound);
    }
    let col = match st.kind {
        ActionKind::TaskFinished => "finished_at",
        ActionKind::TaskDelivered => "delivered_at",
        _ => "created_at",
    };
    let (scope_sql, chat) = match scope {
        ListScope::Operator => ("", None),
        ListScope::WhatsappChat(c) => (" AND origin = 'whatsapp-dm' AND origin_ref = ?2", Some(c.as_str())),
    };
    if let Some(prefix) = st.reference.as_deref() {
        // A named task decides by its own row: started when it exists,
        // finished or delivered when that time is recorded.
        let sql = format!(
            "SELECT COUNT(*) FROM tasks WHERE id LIKE ?1 || '%' AND {col} IS NOT NULL{}",
            scope_sql
        );
        let mut q = sqlx::query_scalar::<_, i64>(&sql).bind(prefix);
        if let Some(c) = chat {
            q = q.bind(c);
        }
        let n = q.fetch_one(&tk).await?;
        return Ok(if n > 0 { Verdict::Confirmed } else { Verdict::NotFound });
    }
    let args: Vec<&str> = chat.into_iter().collect();
    let (rows, _) =
        newest(&tk, "tasks", &format!("{col} AS at, title AS text"), col, scope_sql, &args, since, MAX_CANDIDATES).await?;
    Ok(decide_rows(&rows, since, &st.detail.words))
}
