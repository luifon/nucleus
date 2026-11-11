//! Store-backed tests of ADR-044: each action kind's check (recorded and
//! done, recorded and not done, unrecorded → not checkable), the action
//! list, and a whole reply check. Every store is a fixture in a temporary
//! workspace.

use super::actions::{self, ActionKind, CheckWindow, Finding, ListLimits, ListScope, Verdict};
use super::*;
use chrono::{DateTime, Duration, SecondsFormat, Utc};
use sqlx::SqlitePool;

struct Fixture {
    _dir: tempfile::TempDir,
    root: std::path::PathBuf,
    stores: ActionStores,
    wa: SqlitePool,
    rm: SqlitePool,
    tk: SqlitePool,
    wk: SqlitePool,
}

fn ts(t: DateTime<Utc>) -> String {
    t.to_rfc3339_opts(SecondsFormat::Millis, true)
}

/// A synthetic group chat id (built at run time, like the other tests).
fn group_chat() -> String {
    format!("{}@g.us", "120363000000000000")
}

async fn fixture() -> Fixture {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().to_path_buf();
    std::fs::create_dir_all(root.join("memory")).unwrap();
    let wa = crate::whatsapp_queue::open(&root).await.unwrap();
    let tk = crate::tasks::open(&root).await.unwrap();
    let wk = crate::work::store::open(&root).await.unwrap();
    // The reminders crate owns reminders.db; these are the columns the
    // check reads, as its migrations leave them.
    let rm = crate::db::open(&root.join("memory/reminders.db")).await.unwrap();
    sqlx::query(
        "CREATE TABLE reminders (id INTEGER PRIMARY KEY AUTOINCREMENT, body TEXT NOT NULL, cron TEXT,
            one_shot INTEGER NOT NULL DEFAULT 0, status TEXT NOT NULL DEFAULT 'active', next_fire_at TEXT,
            created_at TEXT NOT NULL, created_by TEXT NOT NULL DEFAULT 'user', system_prompt TEXT, title TEXT,
            cancel_recorded_at TEXT)",
    )
    .execute(&rm)
    .await
    .unwrap();
    sqlx::query(
        "CREATE TABLE reminder_fires (id INTEGER PRIMARY KEY AUTOINCREMENT, reminder_id INTEGER NOT NULL,
            fired_at TEXT NOT NULL, channel TEXT NOT NULL, success INTEGER NOT NULL, msg_id TEXT, error TEXT)",
    )
    .execute(&rm)
    .await
    .unwrap();
    let stores = ActionStores::in_workspace(&root);
    Fixture { _dir: dir, root, stores, wa, rm, tk, wk }
}

impl Fixture {
    async fn outbound(&self, target: &str, source: &str, status: &str, at: DateTime<Utc>) {
        sqlx::query(
            "INSERT INTO outbound_queue (target, body, source, enqueued_at, status, attempts) VALUES (?1, 'BODY-TEXT', ?2, ?3, ?4, 0)",
        )
        .bind(target)
        .bind(source)
        .bind(ts(at))
        .bind(status)
        .execute(&self.wa)
        .await
        .unwrap();
    }

    async fn reminder(&self, status: &str, created: DateTime<Utc>, cancelled: Option<DateTime<Utc>>) -> i64 {
        sqlx::query_scalar(
            "INSERT INTO reminders (body, title, cron, status, next_fire_at, created_at, cancel_recorded_at)
             VALUES ('BODY-TEXT', 'dentist', NULL, ?1, ?2, ?3, ?4) RETURNING id",
        )
        .bind(status)
        .bind((created + Duration::hours(3)).to_rfc3339())
        .bind(created.to_rfc3339())
        .bind(cancelled.map(|c| c.to_rfc3339()))
        .fetch_one(&self.rm)
        .await
        .unwrap()
    }

    async fn task(&self, id: &str, created: DateTime<Utc>, finished: Option<DateTime<Utc>>) {
        sqlx::query(
            "INSERT INTO tasks (id, kind, title, brief, origin, requested_by, status, created_at, finished_at)
             VALUES (?1, 'general', 'weekly report', 'BRIEF-TEXT', 'whatsapp-dm', 'model', ?2, ?3, ?4)",
        )
        .bind(id)
        .bind(if finished.is_some() { "done" } else { "running" })
        .bind(ts(created))
        .bind(finished.map(ts))
        .execute(&self.tk)
        .await
        .unwrap();
    }

    /// A work item with each `(column, time)` of `set` recorded
    /// (`pushed_at`, `pr_opened_at`, `comment_posted_at`).
    async fn item(&self, set: &[(&str, DateTime<Utc>)]) -> i64 {
        let now = ts(Utc::now());
        let ev: i64 = sqlx::query_scalar(
            "INSERT INTO events (source, external_id, kind, title, body, labels_json, state, raw_json, accepted, first_seen_at, last_seen_at)
             VALUES ('github', ?1, 'issue', 't', 'b', '[]', 'open', '{}', 1, ?2, ?2) RETURNING id",
        )
        .bind(format!("acme/widget#{}", uuid::Uuid::new_v4().simple()))
        .bind(&now)
        .fetch_one(&self.wk)
        .await
        .unwrap();
        let id: i64 = sqlx::query_scalar(
            "INSERT INTO items (event_id, repo, title, stage, created_at, updated_at) VALUES (?1, 'acme/widget', 't', 'pr', ?2, ?2) RETURNING id",
        )
        .bind(ev)
        .bind(&now)
        .fetch_one(&self.wk)
        .await
        .unwrap();
        for (col, at) in set {
            sqlx::query(&format!(
                "UPDATE items SET {col} = ?2, pushed_sha = 'abcdef1234567890', pr_url = 'https://example.invalid/pr/1' WHERE id = ?1"
            ))
            .bind(id)
            .bind(ts(*at))
            .execute(&self.wk)
            .await
            .unwrap();
        }
        id
    }
}

fn window(started: DateTime<Utc>) -> CheckWindow {
    CheckWindow::new(started, &crate::config::CheckedOutputConfig::default())
}

async fn verdicts(f: &Fixture, scope: &ListScope, reply: &str, started: DateTime<Utc>) -> Vec<Finding> {
    actions::check(&f.stores, scope, reply, window(started)).await.unwrap()
}

fn one(kind: ActionKind, verdict: Verdict) -> Vec<Finding> {
    vec![Finding { kind, reference: None, verdict }]
}

#[tokio::test]
async fn whatsapp_sends_are_checked_against_the_outbound_queue() {
    let f = fixture().await;
    let started = Utc::now();
    let op = ListScope::Operator;
    // Recorded and not done: only the engine's own reply and progress rows.
    f.outbound("dm", "chat-reply", "sent", started - Duration::minutes(2)).await;
    f.outbound("dm", "chat-progress", "sent", started + Duration::seconds(5)).await;
    assert_eq!(verdicts(&f, &op, "I sent the PDF to your DM.", started).await, one(ActionKind::WhatsappMessage, Verdict::NotFound));
    // Recorded and done: the session queued a document in this turn.
    f.outbound("dm", "enqueue-media", "pending", started + Duration::seconds(30)).await;
    assert_eq!(verdicts(&f, &op, "I sent the PDF to your DM.", started).await, one(ActionKind::WhatsappMessage, Verdict::Confirmed));
    // A group session sees only its own chat's rows.
    let group = ListScope::WhatsappChat(group_chat());
    assert_eq!(verdicts(&f, &group, "Mensagem enviada.", started).await, one(ActionKind::WhatsappMessage, Verdict::NotFound));
    f.outbound(&group_chat(), "reminder", "sent", started + Duration::seconds(31)).await;
    assert_eq!(verdicts(&f, &group, "Mensagem enviada.", started).await, one(ActionKind::WhatsappMessage, Verdict::Confirmed));
}

#[tokio::test]
async fn an_earlier_time_widens_the_window() {
    let f = fixture().await;
    let started = Utc::now();
    f.outbound("dm", "reminder", "sent", started - Duration::hours(20)).await;
    let op = ListScope::Operator;
    assert_eq!(verdicts(&f, &op, "I sent it.", started).await, one(ActionKind::WhatsappMessage, Verdict::NotFound));
    assert_eq!(
        verdicts(&f, &op, "Yesterday I sent it.", started).await,
        one(ActionKind::WhatsappMessage, Verdict::Confirmed)
    );
}

#[tokio::test]
async fn reminder_statements_are_checked_against_reminders_db() {
    let f = fixture().await;
    let started = Utc::now();
    let op = ListScope::Operator;
    // Recorded and not done.
    assert_eq!(
        verdicts(&f, &op, "I've scheduled a reminder for 16:45.", started).await,
        one(ActionKind::ReminderScheduled, Verdict::NotFound)
    );
    // Recorded and done.
    let id = f.reminder("active", started + Duration::seconds(10), None).await;
    assert_eq!(
        verdicts(&f, &op, "I've scheduled a reminder for 16:45.", started).await,
        one(ActionKind::ReminderScheduled, Verdict::Confirmed)
    );
    // A named reminder decides by its own row.
    assert_eq!(
        verdicts(&f, &op, &format!("I cancelled reminder #{id}."), started).await,
        vec![Finding { kind: ActionKind::ReminderCancelled, reference: Some(id.to_string()), verdict: Verdict::NotFound }]
    );
    let old = f.reminder("cancelled", started - Duration::days(30), Some(started + Duration::seconds(20))).await;
    assert_eq!(
        verdicts(&f, &op, &format!("Lembrete #{old} cancelado."), started).await,
        vec![Finding { kind: ActionKind::ReminderCancelled, reference: Some(old.to_string()), verdict: Verdict::Confirmed }]
    );
    assert_eq!(verdicts(&f, &op, "Cancelei o lembrete.", started).await, one(ActionKind::ReminderCancelled, Verdict::Confirmed));
}

#[tokio::test]
async fn task_statements_are_checked_against_tasks_db() {
    let f = fixture().await;
    let started = Utc::now();
    let op = ListScope::Operator;
    assert_eq!(
        verdicts(&f, &op, "I started a background task for the report.", started).await,
        one(ActionKind::TaskStarted, Verdict::NotFound)
    );
    f.task("ab12cd34ef567890", started + Duration::seconds(3), None).await;
    assert_eq!(
        verdicts(&f, &op, "I started a background task for the report.", started).await,
        one(ActionKind::TaskStarted, Verdict::Confirmed)
    );
}

#[tokio::test]
async fn pipeline_kinds_are_confirmed_by_work_db_or_not_checkable() {
    let f = fixture().await;
    let started = Utc::now();
    let op = ListScope::Operator;
    let replies = [
        ("I pushed the branch.", ActionKind::Push),
        ("I opened a draft PR.", ActionKind::DraftPr),
        ("I commented on the issue.", ActionKind::IssueComment),
    ];
    // No row and no item named: the action may have been made outside the
    // pipeline, which records nothing.
    for (reply, kind) in replies {
        assert_eq!(verdicts(&f, &op, reply, started).await, one(kind, Verdict::NotCheckable), "{reply}");
    }
    // A named item without the action: not found.
    let bare = f.item(&[]).await;
    assert_eq!(
        verdicts(&f, &op, &format!("Pushed the fix for item #{bare}."), started).await,
        vec![Finding { kind: ActionKind::Push, reference: Some(bare.to_string()), verdict: Verdict::NotFound }]
    );
    // Recorded and done.
    let at = started + Duration::seconds(40);
    f.item(&[("pushed_at", at), ("pr_opened_at", at), ("comment_posted_at", at)]).await;
    for (reply, kind) in replies {
        assert_eq!(verdicts(&f, &op, reply, started).await, one(kind, Verdict::Confirmed), "{reply}");
    }
}

#[tokio::test]
async fn discord_sends_are_only_ever_not_checkable() {
    let f = fixture().await;
    let started = Utc::now();
    f.outbound("dm", "enqueue-media", "sent", started + Duration::seconds(1)).await;
    let got = verdicts(&f, &ListScope::Operator, "I posted the summary on Discord.", started).await;
    assert_eq!(got, one(ActionKind::DiscordMessage, Verdict::NotCheckable));
}

#[tokio::test]
async fn missing_stores_record_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let stores = ActionStores::in_workspace(dir.path());
    let got = actions::check(&stores, &ListScope::Operator, "Message sent. I pushed it.", window(Utc::now())).await.unwrap();
    assert_eq!(
        got,
        vec![
            Finding { kind: ActionKind::WhatsappMessage, reference: None, verdict: Verdict::NotFound },
            Finding { kind: ActionKind::Push, reference: None, verdict: Verdict::NotCheckable },
        ]
    );
}

#[tokio::test]
async fn the_action_list_holds_exactly_the_recorded_actions() {
    let f = fixture().await;
    let now = Utc::now();
    let since = now - Duration::hours(24);
    f.outbound("dm", "enqueue-media", "sent", now - Duration::hours(2)).await;
    // Not actions to list: an acknowledgement, and a row older than the
    // window.
    f.outbound("dm", "chat-ack", "sent", now - Duration::hours(1)).await;
    f.outbound("dm", "reminder", "sent", now - Duration::hours(30)).await;
    f.reminder("active", now - Duration::hours(3), None).await;
    f.task("ab12cd34ef567890", now - Duration::hours(4), Some(now - Duration::hours(3) + Duration::minutes(1))).await;
    f.item(&[("pushed_at", now - Duration::minutes(30))]).await;

    let list = actions::list(&f.stores, &ListScope::Operator, since).await.unwrap();
    let kinds: Vec<ActionKind> = list.iter().map(|a| a.kind).collect();
    assert_eq!(
        kinds,
        vec![
            ActionKind::TaskStarted,
            ActionKind::ReminderScheduled,
            ActionKind::TaskFinished,
            ActionKind::WhatsappMessage,
            ActionKind::Push,
        ]
    );
    let text = actions::render_list(&list, since, ListLimits::default());
    assert!(text.starts_with("[nucleus: actions recorded]"), "{text}");
    assert!(text.contains("reminder #1 \"dentist\""), "{text}");
    assert!(text.contains("task ab12cd34 \"weekly report\""), "{text}");
    assert!(text.contains("source enqueue-media"), "{text}");
    assert!(text.contains("item #1"), "{text}");
    // Facts, never bodies; no acknowledgement.
    assert!(!text.contains("BODY-TEXT") && !text.contains("BRIEF-TEXT"), "{text}");
    assert!(!text.contains("chat-ack"), "{text}");
    // Exactly the five recorded actions: a message that only a summary
    // mentions has no row and so no line.
    assert_eq!(text.lines().filter(|l| l.starts_with("- ")).count(), 5, "{text}");

    // A group chat's list has only that chat's messages.
    let group = actions::list(&f.stores, &ListScope::WhatsappChat(group_chat()), since).await.unwrap();
    assert!(group.is_empty());

    // The list keeps the newest entries within its limits.
    let cut = actions::render_list(&list, since, ListLimits { max_entries: 2, max_bytes: 64 * 1024 });
    assert!(cut.contains("(3 older entries omitted)"), "{cut}");
    assert!(cut.contains("push (issue pipeline)") && !cut.contains("task started"), "{cut}");
}

#[tokio::test]
async fn the_summary_prompt_carries_the_action_list() {
    let f = fixture().await;
    f.outbound("dm", "enqueue-media", "sent", Utc::now() - Duration::minutes(5)).await;
    let cfg = crate::config::CheckedOutputConfig::default();
    let list = action_list(&f.root, &cfg, &ListScope::Operator, Utc::now()).await.unwrap();
    let prompt = crate::claude_session::summary_prompt(Some(&list));
    assert!(prompt.starts_with("This session is compacted now."), "{prompt}");
    assert!(prompt.ends_with(list.trim()), "{prompt}");
    assert!(prompt.contains("WhatsApp message · outbound #1"), "{prompt}");
    assert_eq!(crate::claude_session::summary_prompt(None), crate::claude_session::summary_prompt(Some("  ")));
}

#[tokio::test]
async fn a_reply_gets_failure_and_statement_notes() {
    let f = fixture().await;
    let cfg = crate::config::CheckedOutputConfig::default();
    let started = Utc::now();
    let reply = "Done. I sent the PDF and posted the summary on Discord.";
    let out = check_reply(&f.root, &cfg, &ListScope::Operator, reply, &["Bash".into()], started).await;
    assert_eq!(
        out,
        format!("{reply}\n\n⚠️ A step failed: Bash\nℹ️ Not checkable: a Discord message sent")
    );
    let reply = "Done. I sent you the PDF.";
    let out = check_reply(&f.root, &cfg, &ListScope::Operator, reply, &[], started).await;
    assert_eq!(out, format!("{reply}\n\n⚠️ Not found in the records: a WhatsApp message sent"));
    // A reply that mentions the failure and states no action is unchanged.
    let plain = "The fetch failed, so here is what I have.";
    assert_eq!(check_reply(&f.root, &cfg, &ListScope::Operator, plain, &["WebFetch".into()], started).await, plain);
}
