//! Where a login step that needs the operator is announced (ADR-045 §6),
//! with ADR-040 §4's routing rules for approvals:
//!
//! - a login from a session the operator works in (the **chat** route,
//!   decided from the process tree by `approvals::hook::CallerContext`):
//!   `nucleus broker login` tells that session, which tells the operator in
//!   its chat ([`session_text`]); when the step has not ended after
//!   `[approvals] chat_whatsapp_after_minutes` (10 by default), the operator
//!   also gets a WhatsApp notice;
//! - a login from background work (bots, reminder fires, tasks, pipeline
//!   steps; the **background** route): the WhatsApp notice goes out at once.
//!
//! The step is answered when it ends: the operator finished it in the
//! dashboard's live login view, or it expired, was locked or left the
//! permitted origins (`login_continue` returns). `nucleus broker login`
//! records the end; the reminders minute tick ([`tick`]) sends due notices
//! and closes a step whose client died once the broker's own deadline
//! ([`super::service::STEP_LIFETIME`]) has passed, so a dead step never
//! reaches WhatsApp late.
//!
//! One row per step in `operator_steps` of `memory/broker_waits.db`
//! (schema of [`super::alert`]). Notices are code-owned texts queued to the
//! operator's DM through `outbound_queue` (target policy, secret filter),
//! deduplicated on the step id. The only variable parts are the minutes and
//! the logins-page link (`NUCLEUS_PUBLIC_URL/logins?step=<id>`; the step id
//! is random and grants nothing). The reference (which site) is never sent.
//! Every step is also listed in "what needs you" (ADR-046).

use crate::approvals::Route;
use anyhow::Result;
use chrono::{DateTime, Duration as ChronoDuration, SecondsFormat, Utc};
use sqlx::SqlitePool;
use std::path::Path;

/// The WhatsApp notice of a background login step, code-owned.
pub const NOTICE_BACKGROUND: &str = "🔐 A login is waiting for you at a second step (a code, a CAPTCHA or an approval). \
Finish it in the live login view on the dashboard's logins page within {lifetime} minutes.";

/// The WhatsApp notice of a chat login step that waited `{minutes}`
/// minutes in the session's chat, code-owned.
pub const NOTICE_CHAT_WAITING: &str = "🔐 A login in your working session has waited {minutes} minutes for you at a second \
step (a code, a CAPTCHA or an approval). Finish it in the live login view on the dashboard's logins page.";

/// The bot-queue source of the notices.
pub const SOURCE: &str = "broker";

fn ts(t: DateTime<Utc>) -> String {
    t.to_rfc3339_opts(SecondsFormat::Millis, true)
}

fn route_name(r: Route) -> &'static str {
    match r {
        Route::Chat => "chat",
        Route::Background => "background",
    }
}

/// The logins-page link of `step`; empty without a public URL.
pub fn step_link(public_url: Option<&str>, step: &str) -> String {
    match public_url.map(|u| u.trim().trim_end_matches('/')).filter(|u| !u.is_empty()) {
        Some(u) => format!("{u}/logins?step={step}"),
        None => String::new(),
    }
}

/// The WhatsApp notice for a step on `route`.
pub fn notice_text(route: Route, chat_after_minutes: u32, public_url: Option<&str>, step: &str) -> String {
    let lifetime = (super::service::STEP_LIFETIME.as_secs() / 60).to_string();
    let text = match route {
        Route::Background => NOTICE_BACKGROUND.replace("{lifetime}", &lifetime),
        Route::Chat => NOTICE_CHAT_WAITING.replace("{minutes}", &chat_after_minutes.to_string()),
    };
    let link = step_link(public_url, step);
    if link.is_empty() { text } else { format!("{text}\n{link}") }
}

/// What `nucleus broker login` tells the session while it waits.
pub fn session_text(route: Route, reference: &str, chat_after_minutes: u32, public_url: Option<&str>, step: &str) -> String {
    let link = step_link(public_url, step);
    let link = if link.is_empty() { String::new() } else { format!(" ({link})") };
    let lifetime = super::service::STEP_LIFETIME.as_secs() / 60;
    match route {
        Route::Chat => format!(
            "the login for {reference} waits for the operator at a second step (a code, a CAPTCHA or an approval). \
             Tell the operator in this chat now: they finish it in the dashboard's live login view{link}. If the step is \
             not done within {chat_after_minutes} minutes, the operator also gets a WhatsApp message. Waiting up to \
             {lifetime} minutes"
        ),
        Route::Background => format!(
            "the login for {reference} waits for the operator at a second step (a code, a CAPTCHA or an approval): the \
             operator was told on WhatsApp and finishes it in the dashboard's live login view{link}; waiting up to \
             {lifetime} minutes"
        ),
    }
}

/// Record a new step and queue its notice when it is due now (background).
/// `whatsapp` is the outbound queue, `None` on a machine without the bot
/// (the notice waits for a tick that has one). Returns the outbound row of
/// a notice queued now.
pub async fn open_step(
    pool: &SqlitePool,
    whatsapp: Option<&SqlitePool>,
    step: &str,
    route: Route,
    chat_after_minutes: u32,
    public_url: Option<&str>,
    now: DateTime<Utc>,
) -> Result<Option<i64>> {
    let due = match route {
        Route::Background => now,
        Route::Chat => now + ChronoDuration::minutes(chat_after_minutes.max(1) as i64),
    };
    sqlx::query(
        "INSERT INTO operator_steps (step, route, opened_at, notice_due_at) VALUES (?1, ?2, ?3, ?4)
         ON CONFLICT(step) DO NOTHING",
    )
    .bind(step)
    .bind(route_name(route))
    .bind(ts(now))
    .bind(ts(due))
    .execute(pool)
    .await?;
    let sent = escalate(pool, whatsapp, chat_after_minutes, public_url, now).await?;
    let id: Option<i64> = sqlx::query_scalar("SELECT notice_outbound_id FROM operator_steps WHERE step = ?1")
        .bind(step)
        .fetch_optional(pool)
        .await?
        .flatten();
    Ok(id.filter(|i| sent.contains(i)))
}

/// Record that `step` ended (`reason`: the login's outcome). A step that
/// ended before its notice was due never gets one.
pub async fn end_step(pool: &SqlitePool, step: &str, reason: &str, now: DateTime<Utc>) -> Result<bool> {
    let r = sqlx::query("UPDATE operator_steps SET ended_at = ?1, end_reason = ?2 WHERE step = ?3 AND ended_at IS NULL")
        .bind(ts(now))
        .bind(reason)
        .bind(step)
        .execute(pool)
        .await?;
    Ok(r.rows_affected() > 0)
}

/// Close steps past the broker's deadline (their client never recorded an
/// end), then queue every due notice once. Returns the outbound rows queued.
pub async fn escalate(
    pool: &SqlitePool,
    whatsapp: Option<&SqlitePool>,
    chat_after_minutes: u32,
    public_url: Option<&str>,
    now: DateTime<Utc>,
) -> Result<Vec<i64>> {
    let deadline = now - ChronoDuration::from_std(super::service::STEP_LIFETIME)? - ChronoDuration::minutes(1);
    sqlx::query("UPDATE operator_steps SET ended_at = ?1, end_reason = 'expired' WHERE ended_at IS NULL AND opened_at < ?2")
        .bind(ts(now))
        .bind(ts(deadline))
        .execute(pool)
        .await?;
    let Some(wa) = whatsapp else { return Ok(Vec::new()) };
    let due: Vec<(i64, String, String)> = sqlx::query_as(
        "SELECT id, step, route FROM operator_steps
          WHERE ended_at IS NULL AND notice_outbound_id IS NULL AND notice_due_at <= ?1 ORDER BY id",
    )
    .bind(ts(now))
    .fetch_all(pool)
    .await?;
    let mut out = Vec::new();
    for (id, step, route) in due {
        let route = if route == "chat" { Route::Chat } else { Route::Background };
        let body = notice_text(route, chat_after_minutes, public_url, &step);
        let qid = crate::whatsapp_queue::enqueue_text_once(
            wa,
            crate::whatsapp_queue::INBOX_CHAT_OPERATOR_DM,
            &body,
            SOURCE,
            &format!("broker-step:{step}"),
        )
        .await?;
        sqlx::query("UPDATE operator_steps SET notice_outbound_id = ?1 WHERE id = ?2").bind(qid).bind(id).execute(pool).await?;
        out.push(qid);
    }
    Ok(out)
}

/// Open the step store and the outbound queue of `workspace_root` (the
/// queue only when the bot's database exists).
async fn pools(workspace_root: &Path) -> Result<(SqlitePool, Option<SqlitePool>)> {
    let pool = super::alert::open(workspace_root).await?;
    let wa_path = workspace_root.join(crate::whatsapp_queue::WHATSAPP_DB_PATH);
    let wa = if wa_path.exists() { Some(crate::whatsapp_queue::open(workspace_root).await?) } else { None };
    Ok((pool, wa))
}

async fn close(pool: SqlitePool, wa: Option<SqlitePool>) {
    pool.close().await;
    if let Some(w) = wa {
        w.close().await;
    }
}

/// [`open_step`] on the workspace's stores (`nucleus broker login`).
pub async fn begin(
    workspace_root: &Path,
    step: &str,
    route: Route,
    chat_after_minutes: u32,
    public_url: Option<&str>,
) -> Result<Option<i64>> {
    let (pool, wa) = pools(workspace_root).await?;
    let r = open_step(&pool, wa.as_ref(), step, route, chat_after_minutes, public_url, Utc::now()).await;
    close(pool, wa).await;
    r
}

/// [`end_step`] on the workspace's store (`nucleus broker login`).
pub async fn finish(workspace_root: &Path, step: &str, reason: &str) -> Result<bool> {
    let pool = super::alert::open(workspace_root).await?;
    let r = end_step(&pool, step, reason, Utc::now()).await;
    pool.close().await;
    r
}

/// The minute tick: [`escalate`] on the workspace's stores. A workspace
/// without the store has no steps.
pub async fn tick(workspace_root: &Path, chat_after_minutes: u32, public_url: Option<&str>) -> Result<Vec<i64>> {
    if !workspace_root.join(super::alert::DB_PATH).exists() {
        return Ok(Vec::new());
    }
    let (pool, wa) = pools(workspace_root).await?;
    let r = escalate(&pool, wa.as_ref(), chat_after_minutes, public_url, Utc::now()).await;
    close(pool, wa).await;
    r
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn stores() -> (tempfile::TempDir, SqlitePool, SqlitePool) {
        let tmp = tempfile::tempdir().unwrap();
        let pool = super::super::alert::open(tmp.path()).await.unwrap();
        let wa = crate::whatsapp_queue::open(tmp.path()).await.unwrap();
        (tmp, pool, wa)
    }

    async fn outbound(wa: &SqlitePool) -> Vec<(String, String, String)> {
        sqlx::query_as("SELECT target, body, source FROM outbound_queue ORDER BY id").fetch_all(wa).await.unwrap()
    }

    const URL: Option<&str> = Some("https://dash.example.test/");

    #[tokio::test]
    async fn a_background_step_reaches_whatsapp_at_once_and_only_once() {
        let (_t, pool, wa) = stores().await;
        let t0 = Utc::now();
        let q = open_step(&pool, Some(&wa), "s1", Route::Background, 10, URL, t0).await.unwrap();
        assert!(q.is_some());
        let sent = outbound(&wa).await;
        assert_eq!(sent.len(), 1);
        let (target, body, source) = &sent[0];
        assert_eq!((target.as_str(), source.as_str()), ("dm", SOURCE));
        assert!(body.starts_with("🔐 A login is waiting for you") && body.contains("within 15 minutes"), "{body}");
        assert!(body.ends_with("\nhttps://dash.example.test/logins?step=s1"), "{body}");
        // Later ticks and the same step again send nothing more.
        assert!(escalate(&pool, Some(&wa), 10, URL, t0 + ChronoDuration::minutes(5)).await.unwrap().is_empty());
        assert_eq!(open_step(&pool, Some(&wa), "s1", Route::Background, 10, URL, t0).await.unwrap(), None);
        assert_eq!(outbound(&wa).await.len(), 1);
    }

    #[tokio::test]
    async fn a_chat_step_reaches_whatsapp_after_the_chat_minutes_without_an_answer() {
        let (_t, pool, wa) = stores().await;
        let t0 = Utc::now();
        assert_eq!(open_step(&pool, Some(&wa), "c1", Route::Chat, 10, None, t0).await.unwrap(), None, "the chat first");
        assert!(escalate(&pool, Some(&wa), 10, None, t0 + ChronoDuration::minutes(9)).await.unwrap().is_empty());
        assert!(outbound(&wa).await.is_empty());
        let q = escalate(&pool, Some(&wa), 10, None, t0 + ChronoDuration::minutes(10)).await.unwrap();
        assert_eq!(q.len(), 1);
        let sent = outbound(&wa).await;
        assert_eq!(sent[0].1, NOTICE_CHAT_WAITING.replace("{minutes}", "10"), "no link without a public URL");
        assert!(escalate(&pool, Some(&wa), 10, None, t0 + ChronoDuration::minutes(11)).await.unwrap().is_empty());
        // The setting decides the wait.
        open_step(&pool, Some(&wa), "c2", Route::Chat, 3, None, t0).await.unwrap();
        assert_eq!(escalate(&pool, Some(&wa), 3, None, t0 + ChronoDuration::minutes(3)).await.unwrap().len(), 1);
    }

    #[tokio::test]
    async fn a_step_that_ends_in_time_or_whose_client_died_never_reaches_whatsapp() {
        let (_t, pool, wa) = stores().await;
        let t0 = Utc::now();
        open_step(&pool, Some(&wa), "done", Route::Chat, 10, None, t0).await.unwrap();
        assert!(end_step(&pool, "done", "ok", t0 + ChronoDuration::minutes(4)).await.unwrap());
        assert!(!end_step(&pool, "done", "ok", t0 + ChronoDuration::minutes(5)).await.unwrap(), "ends once");
        assert!(escalate(&pool, Some(&wa), 10, None, t0 + ChronoDuration::minutes(12)).await.unwrap().is_empty());
        // No tick ran while the step lived (the client died): past the
        // broker's deadline it is closed, not announced.
        open_step(&pool, Some(&wa), "dead", Route::Chat, 10, None, t0).await.unwrap();
        assert!(escalate(&pool, Some(&wa), 10, None, t0 + ChronoDuration::minutes(17)).await.unwrap().is_empty());
        let (reason,): (String,) = sqlx::query_as("SELECT end_reason FROM operator_steps WHERE step = 'dead'").fetch_one(&pool).await.unwrap();
        assert_eq!(reason, "expired");
        assert!(outbound(&wa).await.is_empty());
    }

    #[tokio::test]
    async fn without_the_bots_queue_the_notice_waits_for_a_tick_that_has_it() {
        let tmp = tempfile::tempdir().unwrap();
        assert!(tick(tmp.path(), 10, None).await.unwrap().is_empty(), "no store: nothing, none created");
        assert!(!tmp.path().join(super::super::alert::DB_PATH).exists());
        assert_eq!(begin(tmp.path(), "b1", Route::Background, 10, None).await.unwrap(), None);
        assert!(!tmp.path().join(crate::whatsapp_queue::WHATSAPP_DB_PATH).exists());
        crate::whatsapp_queue::open(tmp.path()).await.unwrap().close().await;
        assert_eq!(tick(tmp.path(), 10, None).await.unwrap().len(), 1);
        assert!(finish(tmp.path(), "b1", "ok").await.unwrap());
    }

    #[test]
    fn the_session_is_told_where_the_request_goes() {
        let chat = session_text(Route::Chat, "acme", 10, URL, "s9");
        assert!(chat.contains("Tell the operator in this chat") && chat.contains("within 10 minutes"), "{chat}");
        assert!(chat.contains("(https://dash.example.test/logins?step=s9)"));
        let bg = session_text(Route::Background, "acme", 10, None, "s9");
        assert!(bg.contains("was told on WhatsApp") && !bg.contains("logins?step"), "{bg}");
        // The notices never name the reference.
        for r in [Route::Chat, Route::Background] {
            assert!(!notice_text(r, 10, URL, "s9").contains("acme"));
        }
    }
}
