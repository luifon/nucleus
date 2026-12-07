//! The locked-broker alert (ADR-045 §4, ADR-046): a locked broker with a
//! waiting consumer raises one "what needs you" item and one WhatsApp
//! alert per locked period.
//!
//! The broker runs as its own OS user and writes no file, so it cannot
//! write the workspace's stores. It reports, in `status`, the id of the
//! current locked period and how many secret requests it refused in it
//! ([`super::protocol::BrokerState`]). The workspace side reads that
//! ([`check`], run by the needs-you minute tick (`nucleus needs-you tick`) and by `nucleus broker
//! login` after a `locked` refusal) and keeps one row per locked period
//! that had a waiting consumer in `memory/broker_waits.db`:
//!
//! - a new period with waiting consumers opens a row (its id is the item's
//!   number) and queues one WhatsApp alert to the operator's DM through the
//!   outbound queue (target policy, secret filter), deduplicated on the
//!   period's id;
//! - the waiting count is updated on later checks;
//! - an unlock, or a new period (the broker restarted or was locked again),
//!   closes the open rows of earlier periods.
//!
//! Failed unlocks (review M3) are part of the same row: a locked period in
//! which an unlock failed opens the row too (or updates it), keeps the
//! count in `failed`, and queues one WhatsApp alert of its own
//! ([`FAILED_ALERT_TEXT`], deduplicated on the period's id). An unlock from
//! the dashboard that fails runs the check at once.
//!
//! [`open_waits`] lists the open rows; ADR-046's "login steps" source
//! ([`crate::needs_you::sources::BrokerLogins`]) reports each as a numbered
//! broker-locked line. Every word of the alert and of the line is code; only
//! the row number, the waiting count and the time come from the store.

use super::protocol::BrokerState;
use anyhow::{Context, Result};
use sqlx::SqlitePool;
use std::path::Path;

pub const DB_PATH: &str = "memory/broker_waits.db";

/// The WhatsApp alert, code-owned. `{link}` is the dashboard's "what needs
/// you" page when `NUCLEUS_PUBLIC_URL` is set, else empty.
pub const ALERT_TEXT: &str = "🔒 The login broker is locked and a task is waiting for it. Unlock it from the operator's own account: nucleus broker unlock.";

/// The WhatsApp alert for failed unlocks in a locked period, code-owned.
pub const FAILED_ALERT_TEXT: &str = "⚠️ An unlock of the login broker failed: a wrong master password was entered. If it was not you, someone is trying the password; the broker stays locked.";

/// One open locked period with waiting consumers or failed unlocks.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OpenWait {
    /// The row id: the item's number.
    pub id: i64,
    /// Secret requests the broker refused in this period (last check).
    pub waiting: u64,
    /// Unlocks that failed in this period (last check).
    pub failed: u64,
    /// When the wait was first seen (RFC 3339).
    pub since: String,
}

pub const MIGRATIONS: &[crate::migrate::Migration] = &[
    crate::migrate::Migration {
        version: 1,
        name: "adr045-broker-waits",
        step: crate::migrate::Step::Sql(
            "CREATE TABLE IF NOT EXISTS broker_waits (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            episode TEXT NOT NULL UNIQUE,
            opened_at TEXT NOT NULL,
            waiting INTEGER NOT NULL,
            alert_outbound_id INTEGER,
            closed_at TEXT
        )",
        ),
    },
    crate::migrate::Migration {
        version: 2,
        name: "adr045-broker-failed-unlocks",
        step: crate::migrate::Step::Sql(
            "ALTER TABLE broker_waits ADD COLUMN failed INTEGER NOT NULL DEFAULT 0;
             ALTER TABLE broker_waits ADD COLUMN failed_alert_outbound_id INTEGER",
        ),
    },
    // Login steps that need the operator and where they were announced
    // (`super::steps`, ADR-045 §6).
    crate::migrate::Migration {
        version: 3,
        name: "adr045-operator-steps",
        step: crate::migrate::Step::Sql(
            "CREATE TABLE IF NOT EXISTS operator_steps (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            step TEXT NOT NULL UNIQUE,
            route TEXT NOT NULL,
            opened_at TEXT NOT NULL,
            notice_due_at TEXT NOT NULL,
            notice_outbound_id INTEGER,
            ended_at TEXT,
            end_reason TEXT
        )",
        ),
    },
];

/// This database and its migrations (ADR-043).
pub const SCHEMA: crate::migrate::Schema = crate::migrate::Schema { db: DB_PATH, migrations: MIGRATIONS };

pub async fn open(workspace_root: &Path) -> Result<SqlitePool> {
    let path = workspace_root.join(DB_PATH);
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let pool = crate::db::open(&path).await.with_context(|| format!("opening {}", path.display()))?;
    crate::migrate::migrate(&pool, &SCHEMA).await?;
    Ok(pool)
}

/// What one check did.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Checked {
    /// The row opened for a new locked period, if any.
    pub opened: Option<i64>,
    /// The outbound row of the alert queued now, if any.
    pub alerted: Option<i64>,
    /// The outbound row of the failed-unlock alert queued now, if any.
    pub failed_alerted: Option<i64>,
    pub closed: u64,
}

fn alert_body(text: &str, public_url: Option<&str>) -> String {
    match public_url.map(str::trim).filter(|u| !u.is_empty()) {
        Some(u) => format!("{text}\n{}/needs-you", u.trim_end_matches('/')),
        None => text.to_string(),
    }
}

/// Apply one broker status to the store. `whatsapp` is the outbound queue
/// (`memory/whatsapp.db`); `None` records the item without an alert (no
/// WhatsApp bot on this machine).
pub async fn observe(pool: &SqlitePool, whatsapp: Option<&SqlitePool>, state: &BrokerState, public_url: Option<&str>) -> Result<Checked> {
    let now = crate::timestamp::now();
    let mut out = Checked::default();
    let current = if state.unlocked { None } else { state.locked_episode.clone() };
    // Close the rows of every other period: an unlock or a new period ended
    // them.
    let r = sqlx::query("UPDATE broker_waits SET closed_at = ?1 WHERE closed_at IS NULL AND episode IS NOT ?2")
        .bind(&now)
        .bind(current.as_deref())
        .execute(pool)
        .await?;
    out.closed = r.rows_affected();
    let Some(episode) = current else { return Ok(out) };
    if state.waiting == 0 && state.failed_in_episode == 0 {
        return Ok(out);
    }
    let existing: Option<(i64, Option<i64>, Option<i64>)> =
        sqlx::query_as("SELECT id, alert_outbound_id, failed_alert_outbound_id FROM broker_waits WHERE episode = ?1")
            .bind(&episode)
            .fetch_optional(pool)
            .await?;
    let (id, alerted, failed_alerted) = match existing {
        Some((id, alerted, failed_alerted)) => {
            sqlx::query("UPDATE broker_waits SET waiting = ?1, failed = ?2 WHERE id = ?3")
                .bind(state.waiting as i64)
                .bind(state.failed_in_episode as i64)
                .bind(id)
                .execute(pool)
                .await?;
            (id, alerted, failed_alerted)
        }
        None => {
            let (id,): (i64,) = sqlx::query_as(
                "INSERT INTO broker_waits (episode, opened_at, waiting, failed) VALUES (?1, ?2, ?3, ?4) RETURNING id",
            )
            .bind(&episode)
            .bind(&now)
            .bind(state.waiting as i64)
            .bind(state.failed_in_episode as i64)
            .fetch_one(pool)
            .await?;
            out.opened = Some(id);
            (id, None, None)
        }
    };
    let Some(wa) = whatsapp else { return Ok(out) };
    if alerted.is_none() && state.waiting > 0 {
        let qid = crate::whatsapp_queue::enqueue_text_once(
            wa,
            crate::whatsapp_queue::INBOX_CHAT_OPERATOR_DM,
            &alert_body(ALERT_TEXT, public_url),
            "broker",
            &format!("broker-locked:{episode}"),
        )
        .await?;
        sqlx::query("UPDATE broker_waits SET alert_outbound_id = ?1 WHERE id = ?2").bind(qid).bind(id).execute(pool).await?;
        out.alerted = Some(qid);
    }
    if failed_alerted.is_none() && state.failed_in_episode > 0 {
        let qid = crate::whatsapp_queue::enqueue_text_once(
            wa,
            crate::whatsapp_queue::INBOX_CHAT_OPERATOR_DM,
            &alert_body(FAILED_ALERT_TEXT, public_url),
            "broker",
            &format!("broker-failed-unlock:{episode}"),
        )
        .await?;
        sqlx::query("UPDATE broker_waits SET failed_alert_outbound_id = ?1 WHERE id = ?2").bind(qid).bind(id).execute(pool).await?;
        out.failed_alerted = Some(qid);
    }
    Ok(out)
}

/// Ask the broker at `socket` for its status and apply it. A machine
/// without a broker socket has nothing to check. The socket must be the
/// broker's own ([`super::client::broker_uid`]): a socket another user put
/// there is not asked, so it cannot open items or queue alerts.
pub async fn check(workspace_root: &Path, socket: &Path) -> Result<Option<Checked>> {
    if !socket.exists() {
        return Ok(None);
    }
    let uid = super::client::broker_uid(socket)?;
    let r = super::client::request_to_broker(socket, uid, &super::protocol::OutRequest::Status).await?;
    let Some(state) = r.state else {
        anyhow::bail!("the broker refused the status request: {}", r.error.unwrap_or_default());
    };
    let pool = open(workspace_root).await?;
    let wa_path = workspace_root.join(crate::whatsapp_queue::WHATSAPP_DB_PATH);
    let wa = if wa_path.exists() { Some(crate::whatsapp_queue::open(workspace_root).await?) } else { None };
    // The workspace's own `.env`, never this process's environment (review H2).
    let public_url = crate::config::public_url_of(workspace_root);
    let out = observe(&pool, wa.as_ref(), &state, public_url.as_deref()).await;
    pool.close().await;
    if let Some(w) = wa {
        w.close().await;
    }
    out.map(Some)
}

/// Every open locked-broker row, oldest first. A store that does not exist
/// yet is an empty list. Opened read-only: the reader never creates the
/// store.
pub async fn open_waits(workspace_root: &Path) -> Result<Vec<OpenWait>> {
    let path = workspace_root.join(DB_PATH);
    if !path.exists() {
        return Ok(Vec::new());
    }
    let pool = crate::db::open_read_only(&path).await?;
    let rows: Result<Vec<(i64, i64, i64, String)>, _> =
        sqlx::query_as("SELECT id, waiting, failed, opened_at FROM broker_waits WHERE closed_at IS NULL ORDER BY id").fetch_all(&pool).await;
    pool.close().await;
    Ok(rows?
        .into_iter()
        .map(|(id, waiting, failed, since)| OpenWait { id, waiting: waiting.max(0) as u64, failed: failed.max(0) as u64, since })
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn locked(episode: &str, waiting: u64) -> BrokerState {
        BrokerState {
            unlocked: false,
            store_reachable: true,
            refused_while_locked: waiting,
            failed_unlocks: 0,
            unlock_blocked_secs: 0,
            locked_episode: Some(episode.into()),
            waiting,
            ..Default::default()
        }
    }

    fn unlocked() -> BrokerState {
        BrokerState { unlocked: true, locked_episode: None, waiting: 0, ..locked("x", 0) }
    }

    async fn outbound(wa: &SqlitePool) -> Vec<(String, String, String)> {
        sqlx::query_as("SELECT target, body, source FROM outbound_queue ORDER BY id").fetch_all(wa).await.unwrap()
    }

    /// Review M3: a failed unlock in a locked period opens the period's
    /// item (even with nobody waiting) and sends one alert of its own; a
    /// waiting consumer later adds the locked alert; the unlock closes it.
    #[tokio::test]
    async fn failed_unlocks_open_the_item_and_alert_once() {
        let tmp = tempfile::tempdir().unwrap();
        let pool = open(tmp.path()).await.unwrap();
        let wa = crate::whatsapp_queue::open(tmp.path()).await.unwrap();
        let failed = |n: u64, waiting: u64| BrokerState { failed_in_episode: n, ..locked("e1", waiting) };
        let c = observe(&pool, Some(&wa), &failed(1, 0), None).await.unwrap();
        assert!(c.opened.is_some() && c.failed_alerted.is_some() && c.alerted.is_none(), "{c:?}");
        for n in 2..4 {
            let c = observe(&pool, Some(&wa), &failed(n, 0), None).await.unwrap();
            assert_eq!((c.opened, c.failed_alerted, c.alerted), (None, None, None));
        }
        let c = observe(&pool, Some(&wa), &failed(3, 2), None).await.unwrap();
        assert!(c.alerted.is_some() && c.failed_alerted.is_none());
        let items = open_waits(tmp.path()).await.unwrap();
        assert_eq!(items.len(), 1);
        assert_eq!((items[0].failed, items[0].waiting), (3, 2));
        let sent: Vec<String> = outbound(&wa).await.into_iter().map(|r| r.1).collect();
        assert_eq!(sent, vec![FAILED_ALERT_TEXT.to_string(), ALERT_TEXT.to_string()]);
        assert_eq!(observe(&pool, Some(&wa), &unlocked(), None).await.unwrap().closed, 1);
        assert!(open_waits(tmp.path()).await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn one_item_and_one_alert_per_locked_period() {
        let tmp = tempfile::tempdir().unwrap();
        let pool = open(tmp.path()).await.unwrap();
        let wa = crate::whatsapp_queue::open(tmp.path()).await.unwrap();
        let steps = || open_waits(tmp.path());

        // Locked, nobody waiting: nothing.
        assert_eq!(observe(&pool, Some(&wa), &locked("e1", 0), None).await.unwrap(), Checked::default());
        assert!(steps().await.unwrap().is_empty());

        // A consumer waits: one item, one alert to the operator's DM.
        let c = observe(&pool, Some(&wa), &locked("e1", 1), Some("https://dash.example.com/")).await.unwrap();
        assert!(c.opened.is_some() && c.alerted.is_some());
        // More waiting consumers and repeated checks: still one of each.
        for n in 2..5 {
            let c = observe(&pool, Some(&wa), &locked("e1", n), None).await.unwrap();
            assert_eq!((c.opened, c.alerted), (None, None));
        }
        let items = steps().await.unwrap();
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].waiting, 4);
        let sent = outbound(&wa).await;
        assert_eq!(sent.len(), 1);
        assert_eq!(sent[0].0, "dm");
        assert_eq!(sent[0].1, format!("{ALERT_TEXT}\nhttps://dash.example.com/needs-you"));

        // The unlock clears the item and sends nothing.
        assert_eq!(observe(&pool, Some(&wa), &unlocked(), None).await.unwrap().closed, 1);
        assert!(steps().await.unwrap().is_empty());

        // A restart (new period) with a waiting consumer: a new item and a
        // new alert.
        let c = observe(&pool, Some(&wa), &locked("e2", 1), None).await.unwrap();
        assert!(c.opened.is_some() && c.alerted.is_some() && c.opened != items.first().map(|i| i.id));
        assert_eq!(outbound(&wa).await.len(), 2);
        // A later lock without waiting consumers closes the earlier period.
        observe(&pool, Some(&wa), &locked("e3", 0), None).await.unwrap();
        assert!(steps().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn without_whatsapp_the_item_is_still_listed_and_alerted_later() {
        let tmp = tempfile::tempdir().unwrap();
        let pool = open(tmp.path()).await.unwrap();
        let c = observe(&pool, None, &locked("e1", 3), None).await.unwrap();
        assert!(c.opened.is_some() && c.alerted.is_none());
        let wa = crate::whatsapp_queue::open(tmp.path()).await.unwrap();
        let c = observe(&pool, Some(&wa), &locked("e1", 3), None).await.unwrap();
        assert!(c.opened.is_none() && c.alerted.is_some());
        assert_eq!(outbound(&wa).await.len(), 1);
    }

    /// The broker's status carries the period and the waiting count: a
    /// refused login counts, an unlock hides them, a lock starts a new
    /// period.
    #[tokio::test]
    async fn the_broker_reports_its_locked_period() {
        use crate::broker::allowlist::Allowlist;
        use crate::broker::peer::{Chain, Proc};
        use crate::broker::service::{Broker, Caller};
        let list = Allowlist::parse(
            "client_uids = [501]\noperator_uid = 502\n[[login]]\nreference = \"site\"\nitem = \"i\"\norigins = [\"https://login.example.com\"]\nlogin_url = \"https://login.example.com/in\"\n",
        )
        .unwrap();
        struct Store;
        struct Open;
        #[async_trait::async_trait]
        impl crate::broker::store::SecretStore for Store {
            async fn ping(&self) -> Result<(), crate::broker::store::StoreError> {
                Ok(())
            }
            async fn unlock(&self, _: &crate::broker::secret::Secret) -> Result<Box<dyn crate::broker::store::UnlockedStore>, crate::broker::store::StoreError> {
                Ok(Box::new(Open))
            }
        }
        #[async_trait::async_trait]
        impl crate::broker::store::UnlockedStore for Open {
            async fn login(&self, _: &str) -> Result<crate::broker::store::LoginItem, crate::broker::store::StoreError> {
                Err(crate::broker::store::StoreError::NotFound)
            }
            async fn field(&self, _: &str, _: &str) -> Result<crate::broker::secret::Secret, crate::broker::store::StoreError> {
                Err(crate::broker::store::StoreError::NotFound)
            }
        }
        let b = Broker::new(std::sync::Arc::new(Store), std::sync::Arc::new(crate::broker::browser::NotBuiltBrowser), list, vec![0]);
        let p = |pid, exe: &str| Proc { pid, exe: Some(std::path::PathBuf::from(exe)) };
        let op = Caller { uid: 502, chain: Chain { caller: p(3, "/usr/local/libexec/nucleus/nucleus"), ancestors: vec![p(2, "/bin/zsh")], complete: true } };
        let client = Caller { uid: 501, ..op.clone() };
        async fn st(b: &Broker, c: &Caller) -> BrokerState {
            b.handle(c, crate::broker::protocol::Request::Status).await.state.unwrap()
        }
        let s0 = st(&b, &op).await;
        assert_eq!(s0.waiting, 0);
        let e1 = s0.locked_episode.clone().unwrap();
        b.handle(&client, serde_json::from_str(r#"{"verb":"login","reference":"site"}"#).unwrap()).await;
        assert_eq!(st(&b, &client).await.waiting, 1);
        assert!(b.handle(&op, serde_json::from_str(r#"{"verb":"unlock","master":"x"}"#).unwrap()).await.ok);
        let s = st(&b, &op).await;
        assert_eq!((s.locked_episode, s.waiting), (None, 0));
        assert!(b.handle(&op, crate::broker::protocol::Request::Lock).await.ok);
        let s = st(&b, &op).await;
        assert!(s.locked_episode.is_some() && s.locked_episode.as_deref() != Some(e1.as_str()) && s.waiting == 0);
    }
}
