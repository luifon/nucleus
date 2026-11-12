//! The approval request store, `memory/approvals.db` (ADR-040 §2, "One
//! request record"; ADR-020 single writer).
//!
//! One row per request. **Lifecycle:** `pending` → `granted` → `used`, or
//! `pending` → `denied` | `expired` | `ended` (a new message in the chat the
//! request came from) | `revoked` (the authorization epoch changed). A grant
//! that was not used within its time is read as expired (`grant_expires_at`)
//! and closed as `expired` by the next transition.
//!
//! Every transition is one `BEGIN IMMEDIATE` transaction that re-checks the
//! state it moves from, and first closes what the current epoch and the
//! clock no longer allow ([`housekeep`]). The store computes the action hash
//! and the manifest hash itself from the identity and the manifest it is
//! given ([`super::identity`]): a caller cannot record a hash that differs
//! from what the operator is shown.

use super::identity::{action_hash, manifest_hash, ActionIdentity, ActionKind};
use super::{Delivery, Route};
use crate::config::ApprovalsConfig;
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use sqlx::{Sqlite, SqlitePool, Transaction};
use std::path::Path;

const SCHEMA_V1: &str = "
CREATE TABLE requests (
    id               INTEGER PRIMARY KEY AUTOINCREMENT,
    kind             TEXT NOT NULL,
    state            TEXT NOT NULL,
    route            TEXT NOT NULL,
    session_id       TEXT NOT NULL,
    agent            TEXT NOT NULL,
    cwd              TEXT NOT NULL,
    tool             TEXT NOT NULL,
    what             TEXT NOT NULL,
    identity_json    TEXT NOT NULL,
    action_hash      TEXT NOT NULL,
    manifest_json    TEXT,
    manifest_hash    TEXT,
    site             TEXT,
    delivery         TEXT,
    epoch            TEXT NOT NULL,
    created_at       TEXT NOT NULL,
    expires_at       TEXT,
    whatsapp_at      TEXT,
    chat_answer_at   TEXT,
    decided_at       TEXT,
    decided_via      TEXT,
    decided_ref      TEXT,
    grant_expires_at TEXT,
    used_at          TEXT,
    closed_at        TEXT,
    close_reason     TEXT,
    notify           TEXT NOT NULL DEFAULT 'none',
    notify_attempts  INTEGER NOT NULL DEFAULT 0,
    notified_at      TEXT,
    notify_error     TEXT
);
CREATE INDEX idx_requests_hash ON requests(action_hash, state);
CREATE INDEX idx_requests_state ON requests(state, id);
CREATE INDEX idx_requests_session ON requests(session_id, state);
CREATE TABLE rules (
    id           INTEGER PRIMARY KEY AUTOINCREMENT,
    agent        TEXT NOT NULL,
    site         TEXT NOT NULL,
    kind         TEXT NOT NULL,
    created_at   TEXT NOT NULL,
    created_via  TEXT NOT NULL,
    from_request INTEGER,
    revoked_at   TEXT
);
CREATE INDEX idx_rules_match ON rules(agent, site, kind);
CREATE TABLE events (
    id         INTEGER PRIMARY KEY AUTOINCREMENT,
    request_id INTEGER,
    at         TEXT NOT NULL,
    kind       TEXT NOT NULL,
    detail     TEXT NOT NULL
);
CREATE INDEX idx_events_request ON events(request_id, id)";

/// Row MACs under the approvals key (review H3) and the automation identity
/// saved rules bind to (review M5).
const SCHEMA_V2: &str = "
ALTER TABLE requests ADD COLUMN automation TEXT;
ALTER TABLE requests ADD COLUMN mac TEXT;
ALTER TABLE rules ADD COLUMN automation TEXT;
ALTER TABLE rules ADD COLUMN mac TEXT;
ALTER TABLE requests ADD COLUMN prepush_at TEXT";

pub const MIGRATIONS: &[crate::migrate::Migration] = &[
    crate::migrate::Migration { version: 1, name: "approval requests", step: crate::migrate::Step::Sql(SCHEMA_V1) },
    crate::migrate::Migration { version: 2, name: "row macs and automations", step: crate::migrate::Step::Sql(SCHEMA_V2) },
];

/// This database and its migrations (ADR-043). A restore of its snapshot
/// brings back grants and requests as they were; the new authorization
/// epoch the restore starts makes every one of them unusable
/// ([`crate::authz_epoch`]).
pub const SCHEMA: crate::migrate::Schema = crate::migrate::Schema { db: super::APPROVALS_DB_PATH, migrations: MIGRATIONS };

/// Open (and migrate) approvals.db.
pub async fn open(workspace_root: &Path) -> Result<SqlitePool> {
    let pool = crate::db::open(&workspace_root.join(super::APPROVALS_DB_PATH)).await?;
    crate::migrate::migrate(&pool, &SCHEMA)
    .await
    .context("migrating approvals.db")?;
    Ok(pool)
}

/// Read-only handle for the dashboard's read routes; `None` before the first
/// request created the file.
pub async fn open_read_only(workspace_root: &Path) -> Result<Option<SqlitePool>> {
    let p = workspace_root.join(super::APPROVALS_DB_PATH);
    if !p.exists() {
        return Ok(None);
    }
    Ok(Some(crate::db::open_read_only(&p).await?))
}

/// One request row.
#[derive(Debug, Clone, Serialize, Deserialize, sqlx::FromRow, ts_rs::TS)]
#[ts(export, rename = "ApprovalRequest")]
pub struct Request {
    #[ts(type = "number")]
    pub id: i64,
    /// `email_send`, `mail_bulk`, `calendar_invite`, `form_submit`,
    /// `git_push`, `delete` or `reminder_command`.
    pub kind: String,
    /// `pending`, `granted`, `used`, `denied`, `expired`, `ended` or
    /// `revoked`.
    pub state: String,
    /// `chat` or `background`.
    pub route: String,
    pub session_id: String,
    pub agent: String,
    pub cwd: String,
    pub tool: String,
    /// Code-written phrase for the action (kind and counts only).
    pub what: String,
    /// The resolved action, canonical JSON (what the action hash covers).
    pub identity_json: String,
    pub action_hash: String,
    /// A delete's dry-run list (JSON array of lines).
    pub manifest_json: Option<String>,
    pub manifest_hash: Option<String>,
    pub site: Option<String>,
    pub delivery: Option<String>,
    pub epoch: String,
    pub created_at: String,
    pub expires_at: Option<String>,
    pub whatsapp_at: Option<String>,
    pub chat_answer_at: Option<String>,
    pub decided_at: Option<String>,
    pub decided_via: Option<String>,
    pub decided_ref: Option<String>,
    pub grant_expires_at: Option<String>,
    pub used_at: Option<String>,
    pub closed_at: Option<String>,
    pub close_reason: Option<String>,
    /// The typed decision message: `none`, `pending`, `sent` or `failed`.
    pub notify: String,
    #[ts(type = "number")]
    pub notify_attempts: i64,
    pub notified_at: Option<String>,
    pub notify_error: Option<String>,
    /// The automation that made the request (`reminder:<id>`, `task:<id>`),
    /// from its spawn environment; what a saved rule binds to.
    pub automation: Option<String>,
    /// HMAC of the row under the approvals key ([`super::seal`]).
    pub mac: Option<String>,
}

impl Request {
    pub fn route(&self) -> Route {
        if self.route == "chat" {
            Route::Chat
        } else {
            Route::Background
        }
    }

    pub fn delivery(&self) -> Delivery {
        Delivery::from_column(self.delivery.as_deref())
    }

    pub fn kind(&self) -> Option<ActionKind> {
        ActionKind::parse(&self.kind)
    }
}

/// A saved rule (ADR-040 §3): one automation, one site, one kind.
#[derive(Debug, Clone, Serialize, Deserialize, sqlx::FromRow, ts_rs::TS)]
#[ts(export, rename = "ApprovalRule")]
pub struct Rule {
    #[ts(type = "number")]
    pub id: i64,
    /// The automation the rule allows (`reminder:<id>`, `task:<id>`).
    pub agent: String,
    pub site: String,
    pub kind: String,
    pub created_at: String,
    pub created_via: String,
    #[ts(type = "number | null")]
    pub from_request: Option<i64>,
    pub revoked_at: Option<String>,
    pub automation: Option<String>,
    pub mac: Option<String>,
}

const RULE_COLUMNS: &str = "id, agent, site, kind, created_at, created_via, from_request, revoked_at, automation, mac";

/// What one attempt of an action gets.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    /// Run it: a grant was used (`request`), or a saved rule allows it.
    Granted { request: Option<i64>, rule: Option<i64> },
    /// Waits for the operator; `created` on the attempt that recorded it.
    Pending { request: i64, created: bool },
    /// Not run, and no request waits (the operator denied this exact action
    /// a short while ago).
    Refused { request: Option<i64>, reason: String },
}

/// A new attempt.
pub struct NewAttempt<'a> {
    pub identity: &'a ActionIdentity,
    /// A delete's dry-run list.
    pub manifest: Option<&'a [String]>,
    pub route: Route,
    pub delivery: Delivery,
    /// The request number the attempt carries, if any (logged only: the
    /// grant is found by its hashes, which bind the session too).
    pub carried: Option<i64>,
}

fn now() -> String {
    crate::timestamp::now()
}

fn plus_minutes(at: &str, minutes: u32) -> String {
    let base = chrono::DateTime::parse_from_rfc3339(at).map(|t| t.with_timezone(&chrono::Utc)).unwrap_or_else(|_| chrono::Utc::now());
    (base + chrono::Duration::minutes(minutes as i64)).to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
}

fn minus_minutes(at: &str, minutes: u32) -> String {
    let base = chrono::DateTime::parse_from_rfc3339(at).map(|t| t.with_timezone(&chrono::Utc)).unwrap_or_else(|_| chrono::Utc::now());
    (base - chrono::Duration::minutes(minutes as i64)).to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
}

const COLUMNS: &str = "id, kind, state, route, session_id, agent, cwd, tool, what, identity_json, action_hash, \
     manifest_json, manifest_hash, site, delivery, epoch, created_at, expires_at, whatsapp_at, chat_answer_at, \
     decided_at, decided_via, decided_ref, grant_expires_at, used_at, closed_at, close_reason, notify, \
     notify_attempts, notified_at, notify_error, automation, mac";

const REQUEST_DOMAIN: &str = "nucleus approvals request v1";
const RULE_DOMAIN: &str = "nucleus approvals rule v1";

/// The fields a request's MAC covers: everything that decides what it
/// allows, where its answer goes and its state. Bookkeeping (notices, typing
/// attempts) is not covered.
fn request_mac_data(r: &Request) -> String {
    super::identity::canonical(&serde_json::json!({
        "id": r.id, "kind": r.kind, "state": r.state, "route": r.route, "session_id": r.session_id,
        "agent": r.agent, "cwd": r.cwd, "tool": r.tool, "what": r.what, "identity_json": r.identity_json,
        "action_hash": r.action_hash, "manifest_json": r.manifest_json, "manifest_hash": r.manifest_hash,
        "site": r.site, "delivery": r.delivery, "epoch": r.epoch, "created_at": r.created_at,
        "expires_at": r.expires_at, "decided_at": r.decided_at, "decided_via": r.decided_via,
        "decided_ref": r.decided_ref, "grant_expires_at": r.grant_expires_at, "used_at": r.used_at,
        "automation": r.automation,
    }))
}

/// Whether the row carries a valid MAC: written by a holder of the approvals
/// key, not by a session writing the database file.
pub fn request_valid(r: &Request) -> Result<bool> {
    super::seal::verify(REQUEST_DOMAIN, &request_mac_data(r), r.mac.as_deref())
}

fn rule_mac_data(r: &Rule) -> String {
    super::identity::canonical(&serde_json::json!({
        "id": r.id, "agent": r.agent, "site": r.site, "kind": r.kind, "created_at": r.created_at,
        "created_via": r.created_via, "from_request": r.from_request, "revoked_at": r.revoked_at,
        "automation": r.automation,
    }))
}

pub fn rule_valid(r: &Rule) -> Result<bool> {
    super::seal::verify(RULE_DOMAIN, &rule_mac_data(r), r.mac.as_deref())
}

/// Recompute the MAC of request `n` after a change in this transaction.
async fn reseal(tx: &mut Transaction<'_, Sqlite>, n: i64) -> Result<()> {
    let Some(r) = get_tx(tx, n).await? else { return Ok(()) };
    let mac = super::seal::mac(REQUEST_DOMAIN, &request_mac_data(&r))?;
    sqlx::query("UPDATE requests SET mac = ?2 WHERE id = ?1").bind(n).bind(mac).execute(&mut **tx).await?;
    Ok(())
}

async fn reseal_rule(tx: &mut Transaction<'_, Sqlite>, id: i64) -> Result<()> {
    let Some(r): Option<Rule> = sqlx::query_as(&format!("SELECT {RULE_COLUMNS} FROM rules WHERE id = ?1"))
        .bind(id)
        .fetch_optional(&mut **tx)
        .await?
    else {
        return Ok(());
    };
    let mac = super::seal::mac(RULE_DOMAIN, &rule_mac_data(&r))?;
    sqlx::query("UPDATE rules SET mac = ?2 WHERE id = ?1").bind(id).bind(mac).execute(&mut **tx).await?;
    Ok(())
}

/// Recompute request `n`'s MAC (tests that move a row's times by hand).
#[cfg(test)]
pub(crate) async fn reseal_for_tests(pool: &SqlitePool, n: i64) {
    let mut tx = pool.begin().await.unwrap();
    reseal(&mut tx, n).await.unwrap();
    tx.commit().await.unwrap();
}

/// The first row of `rows` with a valid MAC.
fn first_valid(rows: Vec<Request>) -> Result<Option<Request>> {
    for r in rows {
        if request_valid(&r)? {
            return Ok(Some(r));
        }
    }
    Ok(None)
}

async fn event(tx: &mut Transaction<'_, Sqlite>, request: Option<i64>, kind: &str, detail: &str) -> Result<()> {
    sqlx::query("INSERT INTO events (request_id, at, kind, detail) VALUES (?1, ?2, ?3, ?4)")
        .bind(request)
        .bind(now())
        .bind(kind)
        .bind(detail)
        .execute(&mut **tx)
        .await?;
    Ok(())
}

/// Close what the current epoch and the clock no longer allow: every open
/// row of another epoch (`revoked`), background requests past their expiry
/// and grants past their time (`expired`). Decision messages for expired
/// and revoked requests are typed to their sessions (`notify = pending`).
async fn housekeep(tx: &mut Transaction<'_, Sqlite>, epoch: &str, at: &str) -> Result<()> {
    let mut changed: Vec<i64> = sqlx::query_scalar(
        "UPDATE requests SET state = 'revoked', closed_at = ?2, close_reason = 'the authorization epoch changed (ADR-043)',
                notify = CASE WHEN delivery IS NULL THEN 'none' ELSE 'pending' END
          WHERE state IN ('pending', 'granted') AND epoch != ?1 RETURNING id",
    )
    .bind(epoch)
    .bind(at)
    .fetch_all(&mut **tx)
    .await?;
    let more: Vec<i64> = sqlx::query_scalar(
        "UPDATE requests SET state = 'expired', closed_at = ?1, close_reason = 'no answer in time',
                notify = CASE WHEN delivery IS NULL THEN 'none' ELSE 'pending' END
          WHERE state = 'pending' AND expires_at IS NOT NULL AND expires_at <= ?1 RETURNING id",
    )
    .bind(at)
    .fetch_all(&mut **tx)
    .await?;
    changed.extend(more);
    let more: Vec<i64> = sqlx::query_scalar(
        "UPDATE requests SET state = 'expired', closed_at = ?1, close_reason = 'the grant was not used in time'
          WHERE state = 'granted' AND grant_expires_at IS NOT NULL AND grant_expires_at <= ?1 RETURNING id",
    )
    .bind(at)
    .fetch_all(&mut **tx)
    .await?;
    changed.extend(more);
    // Only closing states are written here; a row whose MAC was forged
    // before stays useless (a closed row grants nothing).
    for n in changed {
        reseal(tx, n).await?;
    }
    Ok(())
}

/// Record one attempt of an action (ADR-040 §2) and decide it.
pub async fn submit(pool: &SqlitePool, epoch: &str, cfg: &ApprovalsConfig, a: &NewAttempt<'_>) -> Result<Outcome> {
    let id = a.identity;
    let hash = action_hash(id);
    let mhash = a.manifest.map(manifest_hash);
    let at = now();
    let mut tx = pool.begin_with("BEGIN IMMEDIATE").await?;
    housekeep(&mut tx, epoch, &at).await?;

    // A saved rule: this automation, this site, this kind (review M5: an
    // automation identity from the spawn environment, never the shared
    // agent label).
    if let (ActionKind::FormSubmit, Some(site), Some(auto)) = (id.kind, &id.site, &id.automation) {
        let rows: Vec<Rule> = sqlx::query_as(&format!(
            "SELECT {RULE_COLUMNS} FROM rules WHERE automation = ?1 AND site = ?2 AND kind = ?3 AND revoked_at IS NULL ORDER BY id"
        ))
        .bind(auto)
        .bind(site)
        .bind(id.kind.as_str())
        .fetch_all(&mut *tx)
        .await?;
        let mut rule = None;
        for r in rows {
            if rule_valid(&r)? {
                rule = Some(r.id);
                break;
            }
        }
        if let Some(rule) = rule {
            event(&mut tx, None, "rule_used", &format!("rule {rule}: {auto} on {site}, action {hash}")).await?;
            tx.commit().await?;
            return Ok(Outcome::Granted { request: None, rule: Some(rule) });
        }
    }

    // A grant for exactly this action (and manifest), used once.
    let granted = first_valid(
        sqlx::query_as(&format!(
            "SELECT {COLUMNS} FROM requests
              WHERE action_hash = ?1 AND manifest_hash IS ?2 AND state = 'granted' AND epoch = ?3 AND grant_expires_at > ?4
              ORDER BY id"
        ))
        .bind(&hash)
        .bind(&mhash)
        .bind(epoch)
        .bind(&at)
        .fetch_all(&mut *tx)
        .await?,
    )?
    .map(|r| r.id);
    if let Some(n) = granted {
        let done = sqlx::query("UPDATE requests SET state = 'used', used_at = ?2, closed_at = ?2 WHERE id = ?1 AND state = 'granted'")
            .bind(n)
            .bind(&at)
            .execute(&mut *tx)
            .await?;
        if done.rows_affected() == 1 {
            reseal(&mut tx, n).await?;
            event(&mut tx, Some(n), "used", "the approved action ran").await?;
            tx.commit().await?;
            return Ok(Outcome::Granted { request: Some(n), rule: None });
        }
    }
    if let Some(c) = a.carried {
        let state: Option<String> = sqlx::query_scalar("SELECT state FROM requests WHERE id = ?1").bind(c).fetch_optional(&mut *tx).await?;
        event(&mut tx, Some(c), "carried", &format!("an attempt carried #{c} (state {state:?}) but did not match its grant")).await?;
    }

    // The operator denied this exact action a short while ago.
    let since = minus_minutes(&at, cfg.grant_minutes.max(1));
    let denied = first_valid(
        sqlx::query_as(&format!(
            "SELECT {COLUMNS} FROM requests
              WHERE action_hash = ?1 AND manifest_hash IS ?2 AND state = 'denied' AND epoch = ?3 AND decided_at > ?4
              ORDER BY id DESC"
        ))
        .bind(&hash)
        .bind(&mhash)
        .bind(epoch)
        .bind(&since)
        .fetch_all(&mut *tx)
        .await?,
    )?
    .map(|r| r.id);
    if let Some(n) = denied {
        tx.commit().await?;
        return Ok(Outcome::Refused {
            request: Some(n),
            reason: format!("The operator denied this exact action (request #{n}). Do not run it; choose another path."),
        });
    }

    // The same action already waits.
    let waiting = first_valid(
        sqlx::query_as(&format!(
            "SELECT {COLUMNS} FROM requests WHERE action_hash = ?1 AND manifest_hash IS ?2 AND state = 'pending' AND epoch = ?3
              ORDER BY id"
        ))
        .bind(&hash)
        .bind(&mhash)
        .bind(epoch)
        .fetch_all(&mut *tx)
        .await?,
    )?
    .map(|r| r.id);
    if let Some(n) = waiting {
        tx.commit().await?;
        return Ok(Outcome::Pending { request: n, created: false });
    }

    let expires = match a.route {
        Route::Background => Some(plus_minutes(&at, cfg.background_expiry_minutes.max(1))),
        Route::Chat => None,
    };
    let manifest_json = a.manifest.map(|m| serde_json::to_string(m).unwrap_or_default());
    let n = sqlx::query(
        "INSERT INTO requests (kind, state, route, session_id, agent, cwd, tool, what, identity_json, action_hash,
                               manifest_json, manifest_hash, site, delivery, epoch, created_at, expires_at, automation)
         VALUES (?1, 'pending', ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17)",
    )
    .bind(id.kind.as_str())
    .bind(a.route.as_str())
    .bind(&id.session_id)
    .bind(&id.agent)
    .bind(&id.cwd)
    .bind(&id.tool)
    .bind(id.what())
    .bind(id.canonical_json())
    .bind(&hash)
    .bind(&manifest_json)
    .bind(&mhash)
    .bind(&id.site)
    .bind(a.delivery.to_column())
    .bind(epoch)
    .bind(&at)
    .bind(&expires)
    .bind(&id.automation)
    .execute(&mut *tx)
    .await?
    .last_insert_rowid();
    reseal(&mut tx, n).await?;
    event(&mut tx, Some(n), "requested", &format!("{} by {} ({})", id.kind.as_str(), id.agent, a.route.as_str())).await?;
    tx.commit().await?;
    Ok(Outcome::Pending { request: n, created: true })
}

/// Why a decision was not applied.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NotDecided {
    /// No such request.
    Unknown,
    /// Not pending any more (answered, expired, ended, revoked).
    NotOpen(String),
    /// The request no longer has the hash the operator was shown.
    Changed,
    /// The row was not written by a holder of the approvals key.
    Tampered,
    /// A chat answer for a request of another session or route.
    NotThisChat,
    /// An "allow" from WhatsApp or a chat for a request only the dashboard
    /// or the terminal may allow (an engineer's publication, review N2).
    DashboardOnly,
}

impl std::fmt::Display for NotDecided {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            NotDecided::Unknown => f.write_str("no such request"),
            NotDecided::NotOpen(s) => write!(f, "the request is {s}, not waiting for an answer"),
            NotDecided::Changed => f.write_str("the request is not the one that was shown"),
            NotDecided::Tampered => f.write_str("the request record does not verify (it was changed outside Nucleus)"),
            NotDecided::NotThisChat => f.write_str("the request was not made by this chat's session"),
            NotDecided::DashboardOnly => {
                f.write_str("the request publishes to a repository and can be allowed only on the dashboard or in the terminal")
            }
        }
    }
}

/// How a decision was made.
pub struct Decision<'a> {
    pub allow: bool,
    /// The action hash the operator was shown; `None` only for the
    /// terminal, where the operator names the request by number after
    /// `show`.
    pub expected_hash: Option<&'a str>,
    /// `chat`, `whatsapp`, `dashboard` or `terminal`.
    pub via: &'a str,
    /// What caused it (a WhatsApp message reference, a transcript record);
    /// the same cause applied twice is one decision.
    pub cause: &'a str,
    /// Type the decision into the waiting session.
    pub notify: bool,
    /// An answer typed in a session's chat (the prompt hook): only a chat
    /// request of that session is decided.
    pub chat_session: Option<&'a str>,
}

/// The operator's answer to request `n`, in one transaction.
pub async fn decide(
    pool: &SqlitePool,
    epoch: &str,
    cfg: &ApprovalsConfig,
    n: i64,
    d: &Decision<'_>,
) -> Result<std::result::Result<Request, NotDecided>> {
    let at = now();
    let mut tx = pool.begin_with("BEGIN IMMEDIATE").await?;
    housekeep(&mut tx, epoch, &at).await?;
    let Some(row) = get_tx(&mut tx, n).await? else {
        tx.commit().await?;
        return Ok(Err(NotDecided::Unknown));
    };
    if row.decided_ref.as_deref() == Some(d.cause) && row.state != "pending" {
        tx.commit().await?;
        return Ok(Ok(row)); // applied before by this same cause
    }
    if row.state != "pending" || row.epoch != epoch {
        tx.commit().await?;
        return Ok(Err(NotDecided::NotOpen(row.state)));
    }
    if !request_valid(&row)? {
        tx.commit().await?;
        return Ok(Err(NotDecided::Tampered));
    }
    if d.chat_session.is_some_and(|s| s != row.session_id || row.route != "chat") {
        tx.commit().await?;
        return Ok(Err(NotDecided::NotThisChat));
    }
    if d.expected_hash.is_some_and(|h| h != row.action_hash) {
        tx.commit().await?;
        return Ok(Err(NotDecided::Changed));
    }
    if d.allow && super::identity::allow_needs_dashboard(&row.tool) && !super::identity::DASHBOARD_ONLY_VIAS.contains(&d.via) {
        tx.commit().await?;
        return Ok(Err(NotDecided::DashboardOnly));
    }
    let notify = if d.notify && row.delivery.is_some() { "pending" } else { "none" };
    if d.allow {
        let until = plus_minutes(&at, cfg.grant_minutes.max(1));
        sqlx::query(
            "UPDATE requests SET state = 'granted', decided_at = ?2, decided_via = ?3, decided_ref = ?4,
                    grant_expires_at = ?5, notify = ?6 WHERE id = ?1 AND state = 'pending'",
        )
        .bind(n)
        .bind(&at)
        .bind(d.via)
        .bind(d.cause)
        .bind(&until)
        .bind(notify)
        .execute(&mut *tx)
        .await?;
    } else {
        sqlx::query(
            "UPDATE requests SET state = 'denied', decided_at = ?2, decided_via = ?3, decided_ref = ?4, closed_at = ?2,
                    close_reason = 'denied by the operator', notify = ?5 WHERE id = ?1 AND state = 'pending'",
        )
        .bind(n)
        .bind(&at)
        .bind(d.via)
        .bind(d.cause)
        .bind(notify)
        .execute(&mut *tx)
        .await?;
    }
    reseal(&mut tx, n).await?;
    event(&mut tx, Some(n), if d.allow { "granted" } else { "denied" }, &format!("via {}", d.via)).await?;
    let row = get_tx(&mut tx, n).await?.context("the request disappeared")?;
    tx.commit().await?;
    Ok(Ok(row))
}

/// A new operator message in a chat ends that chat's pending requests
/// (ADR-040 §5), except `keep` (the request the message answers).
pub async fn end_chat_requests(pool: &SqlitePool, session_id: &str, keep: Option<i64>) -> Result<Vec<i64>> {
    let at = now();
    let mut tx = pool.begin_with("BEGIN IMMEDIATE").await?;
    let ids: Vec<i64> = sqlx::query_scalar(
        "SELECT id FROM requests WHERE session_id = ?1 AND route = 'chat' AND state = 'pending' AND id IS NOT ?2 ORDER BY id",
    )
    .bind(session_id)
    .bind(keep)
    .fetch_all(&mut *tx)
    .await?;
    for n in &ids {
        sqlx::query(
            "UPDATE requests SET state = 'ended', closed_at = ?2, close_reason = 'a new message in the chat' WHERE id = ?1 AND state = 'pending'",
        )
        .bind(n)
        .bind(&at)
        .execute(&mut *tx)
        .await?;
        reseal(&mut tx, *n).await?;
        event(&mut tx, Some(*n), "ended", "a new operator message in the session's chat").await?;
    }
    tx.commit().await?;
    Ok(ids)
}

/// The operator answered request `n` in its chat; the answer is verified
/// against the transcript at the next attempt. Only stops the WhatsApp
/// escalation.
pub async fn mark_chat_answer(pool: &SqlitePool, session_id: &str, n: i64) -> Result<bool> {
    let r = sqlx::query(
        "UPDATE requests SET chat_answer_at = ?3 WHERE id = ?1 AND session_id = ?2 AND route = 'chat' AND state = 'pending'",
    )
    .bind(n)
    .bind(session_id)
    .bind(now())
    .execute(pool)
    .await?;
    Ok(r.rows_affected() == 1)
}

/// The git `pre-push` check ([`super::prepush`]): claim one push approval
/// the hook used in the last `grant_minutes` whose recorded targets `fits`
/// accepts. Each used approval covers one push. A request the pre-push
/// check made itself was already that one push when its grant was used.
pub async fn claim_prepush(
    pool: &SqlitePool,
    epoch: &str,
    cfg: &ApprovalsConfig,
    session_id: &str,
    fits: impl Fn(&str) -> bool,
) -> Result<Option<i64>> {
    let at = now();
    let since = minus_minutes(&at, cfg.grant_minutes.max(1));
    let mut tx = pool.begin_with("BEGIN IMMEDIATE").await?;
    // Only a grant the pushing session's own hook used (review M1, L5).
    let rows: Vec<Request> = sqlx::query_as(&format!(
        "SELECT {COLUMNS} FROM requests
          WHERE kind = 'git_push' AND state = 'used' AND epoch = ?1 AND used_at > ?2 AND prepush_at IS NULL
            AND tool != 'git pre-push' AND session_id = ?3 ORDER BY id"
    ))
    .bind(epoch)
    .bind(&since)
    .bind(session_id)
    .fetch_all(&mut *tx)
    .await?;
    for r in rows {
        if fits(&r.identity_json) && request_valid(&r)? {
            let done = sqlx::query("UPDATE requests SET prepush_at = ?2 WHERE id = ?1 AND prepush_at IS NULL")
                .bind(r.id)
                .bind(&at)
                .execute(&mut *tx)
                .await?;
            if done.rows_affected() == 1 {
                event(&mut tx, Some(r.id), "pre_push", "git's pre-push check matched the approved push").await?;
                tx.commit().await?;
                return Ok(Some(r.id));
            }
        }
    }
    tx.commit().await?;
    Ok(None)
}

/// Grants of `kind` that are usable now (current epoch, grant time not
/// over, MAC valid), oldest first. For actions that Nucleus code carries
/// out itself after the grant instead of a session's retry (a reminder
/// command, ADR-041 M7): the caller does the action and then
/// [`use_grant`]s the row.
pub async fn usable_grants(pool: &SqlitePool, epoch: &str, kind: ActionKind) -> Result<Vec<Request>> {
    let at = now();
    let mut tx = pool.begin_with("BEGIN IMMEDIATE").await?;
    housekeep(&mut tx, epoch, &at).await?;
    let rows: Vec<Request> = sqlx::query_as(&format!(
        "SELECT {COLUMNS} FROM requests WHERE kind = ?1 AND state = 'granted' AND epoch = ?2 AND grant_expires_at > ?3 ORDER BY id"
    ))
    .bind(kind.as_str())
    .bind(epoch)
    .bind(&at)
    .fetch_all(&mut *tx)
    .await?;
    tx.commit().await?;
    let mut out = Vec::new();
    for r in rows {
        if request_valid(&r)? {
            out.push(r);
        }
    }
    Ok(out)
}

/// Mark grant `n` used, once: only while it is still granted, in this
/// epoch, within its time, with a valid MAC and the action hash
/// `expected_hash`. `false` when any of these fails (nothing changes).
pub async fn use_grant(pool: &SqlitePool, epoch: &str, n: i64, expected_hash: &str, detail: &str) -> Result<bool> {
    let at = now();
    let mut tx = pool.begin_with("BEGIN IMMEDIATE").await?;
    housekeep(&mut tx, epoch, &at).await?;
    let Some(row) = get_tx(&mut tx, n).await? else {
        tx.commit().await?;
        return Ok(false);
    };
    let usable = row.state == "granted"
        && row.epoch == epoch
        && row.action_hash == expected_hash
        && row.grant_expires_at.as_deref().is_some_and(|g| g > at.as_str())
        && request_valid(&row)?;
    if !usable {
        tx.commit().await?;
        return Ok(false);
    }
    let done = sqlx::query("UPDATE requests SET state = 'used', used_at = ?2, closed_at = ?2 WHERE id = ?1 AND state = 'granted'")
        .bind(n)
        .bind(&at)
        .execute(&mut *tx)
        .await?;
    if done.rows_affected() != 1 {
        tx.commit().await?;
        return Ok(false);
    }
    reseal(&mut tx, n).await?;
    event(&mut tx, Some(n), "used", detail).await?;
    tx.commit().await?;
    Ok(true)
}

/// Run [`housekeep`] on its own (the tick).
pub async fn close_due(pool: &SqlitePool, epoch: &str) -> Result<()> {
    let mut tx = pool.begin_with("BEGIN IMMEDIATE").await?;
    housekeep(&mut tx, epoch, &now()).await?;
    tx.commit().await?;
    Ok(())
}

/// Pending requests that need a WhatsApp notice now: background requests
/// whose notice was not queued yet, and chat requests unanswered for
/// `chat_whatsapp_after_minutes`.
pub async fn due_for_whatsapp(pool: &SqlitePool, epoch: &str, cfg: &ApprovalsConfig) -> Result<Vec<Request>> {
    let at = now();
    let before = minus_minutes(&at, cfg.chat_whatsapp_after_minutes);
    only_valid(sqlx::query_as(&format!(
        "SELECT {COLUMNS} FROM requests
          WHERE state = 'pending' AND epoch = ?1 AND whatsapp_at IS NULL
            AND (route = 'background' OR (route = 'chat' AND chat_answer_at IS NULL AND created_at <= ?2))
          ORDER BY id"
    ))
    .bind(epoch)
    .bind(&before)
    .fetch_all(pool)
    .await?)
}

/// The rows of `rows` with a valid MAC: a row a session wrote into the file
/// is never shown to the operator as a request.
fn only_valid(rows: Vec<Request>) -> Result<Vec<Request>> {
    let mut out = Vec::new();
    for r in rows {
        if request_valid(&r)? {
            out.push(r);
        }
    }
    Ok(out)
}

/// The WhatsApp notice of request `n` is queued.
pub async fn mark_whatsapp(pool: &SqlitePool, n: i64) -> Result<()> {
    sqlx::query("UPDATE requests SET whatsapp_at = ?2 WHERE id = ?1 AND whatsapp_at IS NULL")
        .bind(n)
        .bind(now())
        .execute(pool)
        .await?;
    Ok(())
}

/// Most attempts at typing one decision message.
pub const MAX_NOTIFY_ATTEMPTS: i64 = 5;

/// Decision messages waiting to be typed.
pub async fn due_notifications(pool: &SqlitePool) -> Result<Vec<Request>> {
    Ok(sqlx::query_as(&format!(
        "SELECT {COLUMNS} FROM requests WHERE notify = 'pending' AND notify_attempts < ?1 ORDER BY id"
    ))
    .bind(MAX_NOTIFY_ATTEMPTS)
    .fetch_all(pool)
    .await?)
}

/// One typing attempt of request `n`'s decision message ended.
pub async fn mark_notified(pool: &SqlitePool, n: i64, error: Option<&str>) -> Result<()> {
    match error {
        None => {
            sqlx::query("UPDATE requests SET notify = 'sent', notified_at = ?2, notify_error = NULL WHERE id = ?1 AND notify = 'pending'")
                .bind(n)
                .bind(now())
                .execute(pool)
                .await?;
        }
        Some(e) => {
            sqlx::query(
                "UPDATE requests SET notify_attempts = notify_attempts + 1, notify_error = ?2,
                        notify = CASE WHEN notify_attempts + 1 >= ?3 THEN 'failed' ELSE notify END
                  WHERE id = ?1 AND notify = 'pending'",
            )
            .bind(n)
            .bind(e)
            .bind(MAX_NOTIFY_ATTEMPTS)
            .execute(pool)
            .await?;
        }
    }
    Ok(())
}

async fn get_tx(tx: &mut Transaction<'_, Sqlite>, n: i64) -> Result<Option<Request>> {
    Ok(sqlx::query_as(&format!("SELECT {COLUMNS} FROM requests WHERE id = ?1")).bind(n).fetch_optional(&mut **tx).await?)
}

pub async fn get(pool: &SqlitePool, n: i64) -> Result<Option<Request>> {
    Ok(sqlx::query_as(&format!("SELECT {COLUMNS} FROM requests WHERE id = ?1")).bind(n).fetch_optional(pool).await?)
}

/// Requests waiting for the operator now (current epoch, not past their
/// expiry), oldest first. Read-only: works on a read-only pool.
pub async fn open_requests(pool: &SqlitePool, epoch: &str) -> Result<Vec<Request>> {
    only_valid(sqlx::query_as(&format!(
        "SELECT {COLUMNS} FROM requests
          WHERE state = 'pending' AND epoch = ?1 AND (expires_at IS NULL OR expires_at > ?2) ORDER BY id"
    ))
    .bind(epoch)
    .bind(now())
    .fetch_all(pool)
    .await?)
}

/// How many requests of `agent` the operator denied since `since` (a
/// canonical timestamp), counting only rows whose MAC verifies (ADR-042 §8's
/// track record). Read-only: works on a read-only pool.
pub async fn denied_count(pool: &SqlitePool, agent: &str, since: &str) -> Result<i64> {
    let rows = only_valid(
        sqlx::query_as(&format!(
            "SELECT {COLUMNS} FROM requests WHERE agent = ?1 AND state = 'denied' AND decided_at >= ?2"
        ))
        .bind(agent)
        .bind(since)
        .fetch_all(pool)
        .await?,
    )?;
    Ok(rows.len() as i64)
}

/// The newest requests (all states), newest first.
pub async fn recent(pool: &SqlitePool, limit: i64) -> Result<Vec<Request>> {
    Ok(sqlx::query_as(&format!("SELECT {COLUMNS} FROM requests ORDER BY id DESC LIMIT ?1")).bind(limit).fetch_all(pool).await?)
}

/// The requests of one session, newest first.
pub async fn for_session(pool: &SqlitePool, session_id: &str) -> Result<Vec<Request>> {
    Ok(sqlx::query_as(&format!("SELECT {COLUMNS} FROM requests WHERE session_id = ?1 ORDER BY id DESC LIMIT 50"))
        .bind(session_id)
        .fetch_all(pool)
        .await?)
}

/// One request's events, oldest first.
#[derive(Debug, Clone, Serialize, Deserialize, sqlx::FromRow, ts_rs::TS)]
#[ts(export, rename = "ApprovalEvent")]
pub struct Event {
    #[ts(type = "number")]
    pub id: i64,
    #[ts(type = "number | null")]
    pub request_id: Option<i64>,
    pub at: String,
    pub kind: String,
    pub detail: String,
}

pub async fn events(pool: &SqlitePool, n: i64) -> Result<Vec<Event>> {
    Ok(sqlx::query_as("SELECT id, request_id, at, kind, detail FROM events WHERE request_id = ?1 ORDER BY id")
        .bind(n)
        .fetch_all(pool)
        .await?)
}

/// Save a rule for one automation and one site (ADR-040 §3). The automation
/// is a stable identity from the spawn environment (`reminder:<id>`,
/// `task:<id>`, review M5), never a shared agent label such as `main` or
/// `reminders-fire`.
pub async fn add_rule(pool: &SqlitePool, automation: &str, site: &str, kind: ActionKind, via: &str, from_request: Option<i64>) -> Result<i64> {
    let agent = automation;
    if !super::is_automation_id(automation) {
        anyhow::bail!("{automation:?} is not an automation identity (`reminder:<id>` or `task:<id>`); rules bind to one automation");
    }
    let site = normalize_origin(site).with_context(|| format!("{site:?} is not an origin like https://host"))?;
    let mut tx = pool.begin_with("BEGIN IMMEDIATE").await?;
    let existing: Option<i64> = sqlx::query_scalar(
        "SELECT id FROM rules WHERE automation = ?1 AND site = ?2 AND kind = ?3 AND revoked_at IS NULL",
    )
    .bind(agent)
    .bind(&site)
    .bind(kind.as_str())
    .fetch_optional(&mut *tx)
    .await?;
    if let Some(id) = existing {
        tx.commit().await?;
        return Ok(id);
    }
    let id = sqlx::query(
        "INSERT INTO rules (agent, site, kind, created_at, created_via, from_request, automation) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?1)",
    )
        .bind(agent)
        .bind(&site)
        .bind(kind.as_str())
        .bind(now())
        .bind(via)
        .bind(from_request)
        .execute(&mut *tx)
        .await?
        .last_insert_rowid();
    reseal_rule(&mut tx, id).await?;
    event(&mut tx, from_request, "rule_saved", &format!("rule {id}: {agent} on {site}")).await?;
    tx.commit().await?;
    Ok(id)
}

pub async fn revoke_rule(pool: &SqlitePool, id: i64) -> Result<bool> {
    let mut tx = pool.begin_with("BEGIN IMMEDIATE").await?;
    let r = sqlx::query("UPDATE rules SET revoked_at = ?2 WHERE id = ?1 AND revoked_at IS NULL").bind(id).bind(now()).execute(&mut *tx).await?;
    let done = r.rows_affected() == 1;
    if done {
        reseal_rule(&mut tx, id).await?;
    }
    tx.commit().await?;
    Ok(done)
}

pub async fn rules(pool: &SqlitePool, include_revoked: bool) -> Result<Vec<Rule>> {
    let sql = if include_revoked {
        format!("SELECT {RULE_COLUMNS} FROM rules ORDER BY id")
    } else {
        format!("SELECT {RULE_COLUMNS} FROM rules WHERE revoked_at IS NULL ORDER BY id")
    };
    let mut out = Vec::new();
    for r in sqlx::query_as::<_, Rule>(&sql).fetch_all(pool).await? {
        if rule_valid(&r)? {
            out.push(r);
        }
    }
    Ok(out)
}

/// `scheme://host[:port]` of `s`, lower-case, without a path; `None` when it
/// is not an http(s) URL.
pub fn normalize_origin(s: &str) -> Option<String> {
    let u = url::Url::parse(s.trim()).ok()?;
    if !matches!(u.scheme(), "http" | "https") {
        return None;
    }
    let origin = u.origin();
    if !origin.is_tuple() {
        return None;
    }
    Some(origin.ascii_serialization())
}

#[cfg(test)]
mod tests;
