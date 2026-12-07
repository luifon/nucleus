//! Rust-side writers for the WhatsApp bot's queue tables (ADR-020 and ADR-033).
//!
//! `memory/whatsapp.db` is owned by the TypeScript bot. The one sanctioned
//! cross-process write is a queue table the bot drains (ADR-020 §5). Two such
//! tables exist:
//!
//! - `outbound_queue` — a message the bot sends to a WhatsApp chat (alerts, task results).
//! - `session_inbox` — a message from another Nucleus process that the bot
//!   types into one of its own chat sessions as context (task results,
//!   `session-send --to whatsapp-dm`). The row carries the sender and the
//!   body; the bot builds the attribution envelope when it types the message.
//!   The bot's turn engine owns typing into its sessions; a second process
//!   typing into the same tmux pane would interleave keystrokes with the
//!   engine, so other processes queue here instead (ADR-033).
//!
//! `dedup_key` makes an insert idempotent: a producer that retries a delivery
//! (the task delivery sweeper) inserts with the same key, and the second
//! insert is ignored. A `session_inbox` row with a `reply_key` asks for an
//! answer: the bot sends the chat session's reply to it under that outbound
//! key (a task result's digest, ADR-033).
//!
//! The `CREATE TABLE IF NOT EXISTS` statements and the column additions below
//! exist only so a fresh install works before the bot has booted once, and so
//! a producer never fails on a DB the bot created before a column existed.
//! They must match `messaging/whatsapp/src/db.ts`, which owns the schema; the
//! additions are additive and idempotent, like the bot's own.

use anyhow::{Context, Result};
use sqlx::SqlitePool;
use std::path::Path;

/// Relative to the workspace root.
pub const WHATSAPP_DB_PATH: &str = "memory/whatsapp.db";

/// `session_inbox.chat` / `outbound_queue.target` value that means "the
/// operator's DM chat". The bot resolves it, for both tables with the same
/// function, to the DM chat it last talked to (or the first
/// `WHATSAPP_ALLOWED_DM_JIDS` entry), so producers never handle a JID and the
/// visible message and the context land in the same chat.
pub const INBOX_CHAT_OPERATOR_DM: &str = "dm";

/// Open whatsapp.db for queue inserts.
pub async fn open(workspace_root: &Path) -> Result<SqlitePool> {
    let pool = crate::db::open(&workspace_root.join(WHATSAPP_DB_PATH)).await?;
    sqlx::query(
        r#"
        CREATE TABLE IF NOT EXISTS outbound_queue (
            id           INTEGER PRIMARY KEY AUTOINCREMENT,
            target       TEXT    NOT NULL,
            body         TEXT    NOT NULL,
            source       TEXT    NOT NULL,
            enqueued_at  TEXT    NOT NULL,
            status       TEXT    NOT NULL DEFAULT 'pending',
            attempts     INTEGER NOT NULL DEFAULT 0,
            last_error   TEXT,
            sent_at      TEXT,
            msg_id       TEXT,
            kind         TEXT    NOT NULL DEFAULT 'text',
            media_path   TEXT,
            mimetype     TEXT,
            filename     TEXT,
            quoted_json  TEXT,
            in_flight_at TEXT,
            dedup_key    TEXT
        )
        "#,
    )
    .execute(&pool)
    .await?;
    sqlx::query(
        r#"
        CREATE TABLE IF NOT EXISTS session_inbox (
            id           INTEGER PRIMARY KEY AUTOINCREMENT,
            chat         TEXT    NOT NULL,
            sender       TEXT    NOT NULL,
            payload      TEXT    NOT NULL,
            source       TEXT    NOT NULL,
            enqueued_at  TEXT    NOT NULL,
            status       TEXT    NOT NULL DEFAULT 'pending',
            attempts     INTEGER NOT NULL DEFAULT 0,
            last_error   TEXT,
            delivered_at TEXT,
            dedup_key    TEXT
        )
        "#,
    )
    .execute(&pool)
    .await?;
    add_columns_if_missing(
        &pool,
        "outbound_queue",
        &[
            ("in_flight_at", "in_flight_at TEXT"),
            ("dedup_key", "dedup_key TEXT"),
            ("quoted_json", "quoted_json TEXT"),
            ("wa_ts", "wa_ts INTEGER"),
        ],
    )
    .await?;
    add_columns_if_missing(
        &pool,
        "session_inbox",
        &[
            ("dedup_key", "dedup_key TEXT"),
            ("reply_key", "reply_key TEXT"),
            ("reply_status", "reply_status TEXT"),
            ("reply_outbound_id", "reply_outbound_id INTEGER"),
            ("reply_error", "reply_error TEXT"),
        ],
    )
    .await?;
    // ADR-036: LIDs the bot verified as the operator through the live LID
    // mapping, with when. The bot writes it; Rust reads it (task chats).
    // Must match messaging/whatsapp/src/operator_dm.ts.
    sqlx::query("CREATE TABLE IF NOT EXISTS operator_lid_verified (digits TEXT PRIMARY KEY, verified_at TEXT NOT NULL)")
        .execute(&pool)
        .await?;
    sqlx::query("CREATE TABLE IF NOT EXISTS whatsapp_pending_inbound (
        chat_id TEXT NOT NULL, wa_msg_id TEXT NOT NULL, envelope BLOB NOT NULL,
        PRIMARY KEY (chat_id, wa_msg_id))").execute(&pool).await?;
    for ddl in [
        "CREATE INDEX IF NOT EXISTS idx_outbound_status_enqueued ON outbound_queue(status, enqueued_at)",
        "CREATE UNIQUE INDEX IF NOT EXISTS idx_outbound_dedup ON outbound_queue(dedup_key) WHERE dedup_key IS NOT NULL",
        "CREATE INDEX IF NOT EXISTS idx_session_inbox_status ON session_inbox(status, id)",
        "CREATE UNIQUE INDEX IF NOT EXISTS idx_session_inbox_dedup ON session_inbox(dedup_key) WHERE dedup_key IS NOT NULL",
    ] {
        sqlx::query(ddl).execute(&pool).await?;
    }
    Ok(pool)
}

async fn add_columns_if_missing(pool: &SqlitePool, table: &str, cols: &[(&str, &str)]) -> Result<()> {
    let have: Vec<String> = sqlx::query_scalar(&format!("SELECT name FROM pragma_table_info('{table}')"))
        .fetch_all(pool)
        .await?;
    for (name, ddl) in cols {
        if !have.iter().any(|h| h == name) {
            sqlx::query(&format!("ALTER TABLE {table} ADD COLUMN {ddl}")).execute(pool).await?;
        }
    }
    Ok(())
}

/// Queue a text message for the bot to send. `target` is a digit string, a
/// JID or [`INBOX_CHAT_OPERATOR_DM`]; the bot's drain re-checks it against
/// its allowlist.
pub async fn enqueue_text(pool: &SqlitePool, target: &str, body: &str, source: &str) -> Result<i64> {
    let row: (i64,) = sqlx::query_as(
        "INSERT INTO outbound_queue (target, body, source, enqueued_at, status, attempts)
         VALUES (?1, ?2, ?3, ?4, 'pending', 0)
         RETURNING id",
    )
    .bind(target)
    .bind(body)
    .bind(source)
    .bind(crate::timestamp::now())
    .fetch_one(pool)
    .await
    .context("enqueue outbound whatsapp")?;
    Ok(row.0)
}

/// Queue a context message for the bot to type into a chat session. `sender`
/// is the attributed agent label, `body` the message without any header (the
/// bot adds the envelope). With a `dedup_key`, a second insert with the same
/// key is ignored and returns the first row's id.
pub async fn enqueue_inbox(
    pool: &SqlitePool,
    chat: &str,
    sender: &str,
    body: &str,
    source: &str,
    dedup_key: Option<&str>,
) -> Result<i64> {
    let mut conn = pool.acquire().await?;
    inbox_insert(&mut conn, chat, sender, body, source, dedup_key, None).await
}

/// Queue a context message whose answer the operator gets (ADR-033, task
/// result digests): the bot types it into the chat session of `chat`, and
/// the session's final reply to it is queued to the same chat as an
/// `outbound_queue` row under `reply_key`. A producer that sends a fallback
/// message instead queues it under the same `reply_key`, so the chat gets
/// one of the two, never both under that key. `dedup_key` makes the request
/// itself idempotent. Returns the inbox row id.
#[allow(clippy::too_many_arguments)]
pub async fn enqueue_reply_request(
    pool: &SqlitePool,
    chat: &str,
    sender: &str,
    body: &str,
    source: &str,
    dedup_key: &str,
    reply_key: &str,
) -> Result<i64> {
    let mut conn = pool.acquire().await?;
    inbox_insert(&mut conn, chat, sender, body, source, Some(dedup_key), Some(reply_key)).await
}

/// What a producer reads of a reply request (ADR-033). The bot writes
/// `status` (`pending`, `claimed`, `delivered` once typed, `failed` when it
/// could not be typed) and `reply_status` (`sent` when the reply was queued
/// as `reply_outbound_id`, `failed` with `reply_error` when the session gave
/// no usable reply).
#[derive(Debug, Clone, sqlx::FromRow)]
pub struct ReplyRequestState {
    pub status: String,
    pub last_error: Option<String>,
    pub delivered_at: Option<String>,
    pub reply_status: Option<String>,
    pub reply_error: Option<String>,
}

/// One inbox row's reply state, or `None` when the row does not exist.
pub async fn reply_request_state(pool: &SqlitePool, id: i64) -> Result<Option<ReplyRequestState>> {
    Ok(sqlx::query_as(
        "SELECT status, last_error, delivered_at, reply_status, reply_error FROM session_inbox WHERE id = ?1",
    )
    .bind(id)
    .fetch_optional(pool)
    .await?)
}

/// The outbound row queued under `dedup_key`, if any.
pub async fn outbound_by_dedup(pool: &SqlitePool, dedup_key: &str) -> Result<Option<i64>> {
    Ok(sqlx::query_scalar("SELECT id FROM outbound_queue WHERE dedup_key = ?1")
        .bind(dedup_key)
        .fetch_optional(pool)
        .await?)
}

#[allow(clippy::too_many_arguments)]
async fn inbox_insert(
    conn: &mut sqlx::SqliteConnection,
    chat: &str,
    sender: &str,
    body: &str,
    source: &str,
    dedup_key: Option<&str>,
    reply_key: Option<&str>,
) -> Result<i64> {
    sqlx::query(
        "INSERT OR IGNORE INTO session_inbox
           (chat, sender, payload, source, enqueued_at, status, attempts, dedup_key, reply_key)
         VALUES (?1, ?2, ?3, ?4, ?5, 'pending', 0, ?6, ?7)",
    )
    .bind(chat)
    .bind(sender)
    .bind(body)
    .bind(source)
    .bind(crate::timestamp::now())
    .bind(dedup_key)
    .bind(reply_key)
    .execute(&mut *conn)
    .await
    .context("enqueue whatsapp session inbox")?;
    let id: i64 = match dedup_key {
        Some(k) => sqlx::query_scalar("SELECT id FROM session_inbox WHERE dedup_key = ?1")
            .bind(k)
            .fetch_one(&mut *conn)
            .await?,
        None => sqlx::query_scalar("SELECT last_insert_rowid()").fetch_one(&mut *conn).await?,
    };
    Ok(id)
}

async fn outbound_insert(
    conn: &mut sqlx::SqliteConnection,
    target: &str,
    body: &str,
    source: &str,
    dedup_key: &str,
) -> Result<i64> {
    sqlx::query(
        "INSERT OR IGNORE INTO outbound_queue
           (target, body, source, enqueued_at, status, attempts, dedup_key)
         VALUES (?1, ?2, ?3, ?4, 'pending', 0, ?5)",
    )
    .bind(target)
    .bind(body)
    .bind(source)
    .bind(crate::timestamp::now())
    .bind(dedup_key)
    .execute(&mut *conn)
    .await
    .context("enqueue outbound whatsapp")?;
    Ok(sqlx::query_scalar("SELECT id FROM outbound_queue WHERE dedup_key = ?1")
        .bind(dedup_key)
        .fetch_one(&mut *conn)
        .await?)
}

/// What the tasks ledger reads of one outbound row.
#[derive(Debug, Clone, sqlx::FromRow)]
pub struct OutboundState {
    /// `pending`, `in_flight`, `sent` or `failed`.
    pub status: String,
    pub sent_at: Option<String>,
    pub last_error: Option<String>,
    /// The WhatsApp message id, fixed by the bot's drain immediately before
    /// its first send attempt (`markInFlight`). `None` proves the row was
    /// never handed to the socket: a row the drain refused (a target off the
    /// allowlist, a missing media file, a message the secret filter
    /// withheld) failed without any transmission.
    pub msg_id: Option<String>,
}

impl OutboundState {
    /// The row failed, and the failure proves the message never left this
    /// machine, so a new message cannot duplicate it.
    pub fn failed_untransmitted(&self) -> bool {
        self.status == "failed" && self.msg_id.is_none()
    }
}

/// One outbound row, or `None` when the row does not exist.
pub async fn outbound_status(pool: &SqlitePool, id: i64) -> Result<Option<OutboundState>> {
    Ok(sqlx::query_as("SELECT status, sent_at, last_error, msg_id FROM outbound_queue WHERE id = ?1")
        .bind(id)
        .fetch_optional(pool)
        .await?)
}

/// Queue one text message under `dedup_key`: a second call with the same key
/// returns the first row's id and queues nothing.
pub async fn enqueue_text_once(pool: &SqlitePool, target: &str, body: &str, source: &str, dedup_key: &str) -> Result<i64> {
    let mut conn = pool.acquire().await?;
    outbound_insert(&mut conn, target, body, source, dedup_key).await
}

/// Queue one text message unless a row with the same `source` exists
/// already (any status). `None` when it was queued before. The source is
/// the once-key: the backup and vault check alerts name the event in it.
pub async fn enqueue_text_once_per_source(pool: &SqlitePool, target: &str, body: &str, source: &str) -> Result<Option<i64>> {
    let now = chrono::Utc::now().to_rfc3339();
    let row: Option<(i64,)> = sqlx::query_as(
        "INSERT INTO outbound_queue (target, body, source, enqueued_at, status, attempts)
         SELECT ?1, ?2, ?3, ?4, 'pending', 0
          WHERE NOT EXISTS (SELECT 1 FROM outbound_queue WHERE source = ?3)
         RETURNING id",
    )
    .bind(target)
    .bind(body)
    .bind(source)
    .bind(&now)
    .fetch_optional(pool)
    .await
    .context("enqueue outbound whatsapp (once per source)")?;
    Ok(row.map(|r| r.0))
}

/// The operator's WhatsApp DM target (ADR-005b): the first entry of
/// `WHATSAPP_ALLOWED_DM_JIDS`, or `None` when it is empty.
pub fn operator_dm_target() -> Option<String> {
    std::env::var("WHATSAPP_ALLOWED_DM_JIDS")
        .ok()?
        .split(',')
        .next()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

/// Queue a set of text messages under `key_prefix` as one unit: in one
/// `BEGIN IMMEDIATE` transaction, either every body is queued (body `i`
/// under `<key_prefix>:<i>`) or, when any row of the prefix exists already,
/// nothing is and the existing rows' ids come back. A retry never mixes the
/// parts of two versions of the set.
pub async fn enqueue_texts_once(
    pool: &SqlitePool,
    target: &str,
    bodies: &[String],
    source: &str,
    key_prefix: &str,
) -> Result<Vec<i64>> {
    let mut tx = pool.begin_with("BEGIN IMMEDIATE").await?;
    let like = format!("{}:%", key_prefix.replace('\\', "\\\\").replace('%', "\\%").replace('_', "\\_"));
    let existing: Vec<i64> =
        sqlx::query_scalar("SELECT id FROM outbound_queue WHERE dedup_key LIKE ?1 ESCAPE '\\' ORDER BY id")
            .bind(&like)
            .fetch_all(&mut *tx)
            .await?;
    if !existing.is_empty() {
        tx.rollback().await?;
        return Ok(existing);
    }
    let mut ids = Vec::with_capacity(bodies.len());
    for (i, body) in bodies.iter().enumerate() {
        ids.push(outbound_insert(&mut tx, target, body, source, &format!("{key_prefix}:{i}")).await?);
    }
    tx.commit().await?;
    Ok(ids)
}

/// Digits of the user part of a WhatsApp id or phone number: a formatted
/// phone number, a `@s.whatsapp.net` JID with or without a `:<device>`
/// suffix, and an `@lid` id all reduce to their digits. Mirrors `normalizeSenderId` in messaging/whatsapp.
pub fn normalize_digits(id: &str) -> String {
    let user = id.split('@').next().unwrap_or("");
    let user = user.split(':').next().unwrap_or("");
    user.chars().filter(|c| c.is_ascii_digit()).collect()
}

/// The digit sets of `WHATSAPP_ALLOWED_DM_JIDS`.
pub fn allowed_dm_digits() -> Vec<String> {
    std::env::var("WHATSAPP_ALLOWED_DM_JIDS")
        .unwrap_or_default()
        .split(',')
        .map(|s| normalize_digits(s.trim().trim_matches('"')))
        .filter(|d| !d.is_empty())
        .collect()
}

/// The digit sets of `WHATSAPP_OPERATOR_LIDS` (ADR-036): the operator's own
/// LIDs.
pub fn operator_lids_env() -> Vec<String> {
    std::env::var("WHATSAPP_OPERATOR_LIDS")
        .unwrap_or_default()
        .split(',')
        .map(|s| normalize_digits(s.trim().trim_matches('"')))
        .filter(|d| !d.is_empty())
        .collect()
}

/// How long a LID the bot verified as the operator through the live LID
/// mapping counts (`operator_lid_verified`, ADR-036). Mirrors
/// `OPERATOR_LID_TTL_MS` in messaging/whatsapp/src/operator_dm.ts.
pub const OPERATOR_LID_TTL_SECS: i64 = 600;

/// LIDs the bot verified as the operator through the live mapping within
/// [`OPERATOR_LID_TTL_SECS`] (`operator_lid_verified`, which the bot writes
/// and Rust only reads). Empty when the table is missing.
pub async fn verified_operator_lids(pool: &SqlitePool) -> Result<Vec<String>> {
    let exists: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE type = 'table' AND name = 'operator_lid_verified')")
        .fetch_one(pool).await?;
    if !exists {
        return Ok(vec![]);
    }
    let since = (chrono::Utc::now() - chrono::Duration::seconds(OPERATOR_LID_TTL_SECS))
        .to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
    Ok(sqlx::query_scalar("SELECT digits FROM operator_lid_verified WHERE verified_at > ?1")
        .bind(since)
        .fetch_all(pool)
        .await?)
}

/// The operator's LIDs a Rust process can accept now: `WHATSAPP_OPERATOR_LIDS`
/// and the fresh entries of `operator_lid_verified` in `whatsapp_db` (read
/// only; a missing or unreadable database adds none).
pub async fn accepted_operator_lids(whatsapp_db: &Path) -> Vec<String> {
    let mut out = operator_lids_env();
    if whatsapp_db.exists() {
        if let Ok(pool) = crate::db::open_read_only(whatsapp_db).await {
            out.extend(verified_operator_lids(&pool).await.unwrap_or_default());
            pool.close().await;
        }
    }
    out
}

/// Validate and canonicalize a DM chat reference for delivery. An `@lid`
/// chat is kept as is (a reply must go to the exact chat); any other form
/// becomes `<digits>@s.whatsapp.net`. The digits must be on the DM
/// allowlist, or the chat is an `@lid` in `WHATSAPP_OPERATOR_LIDS`.
pub fn canonical_dm_chat(chat: &str) -> Result<String> {
    canonical_dm_chat_in(chat, &allowed_dm_digits(), &operator_lids_env())
}

/// [`canonical_dm_chat`] that also accepts an `@lid` chat in `operator_lids`
/// (see [`accepted_operator_lids`]).
pub fn canonical_dm_chat_with(chat: &str, operator_lids: &[String]) -> Result<String> {
    canonical_dm_chat_in(chat, &allowed_dm_digits(), operator_lids)
}

/// The chat a task's result goes to (ADR-036): its origin chat when that is
/// still accepted ([`canonical_dm_chat_with`]); an operator LID that is no
/// longer accepted (its mapping verification expired) falls back to the
/// operator's phone JID (the first `WHATSAPP_ALLOWED_DM_JIDS` entry), so
/// the result is not lost. Any other chat that is not accepted is an error.
pub fn task_result_chat(chat: &str, operator_lids: &[String]) -> Result<String> {
    match canonical_dm_chat_with(chat, operator_lids) {
        Ok(c) => Ok(c),
        Err(e) if chat.trim().ends_with("@lid") => match allowed_dm_digits().first() {
            Some(phone) => Ok(format!("{phone}@s.whatsapp.net")),
            None => Err(e),
        },
        Err(e) => Err(e),
    }
}

/// Whether `chat` is the operator's own WhatsApp identity (ADR-036, the
/// rule of `isOperatorId` in messaging/whatsapp/src/operator_dm.ts): the digits of
/// the first `WHATSAPP_ALLOWED_DM_JIDS` entry, or an `@lid` chat in
/// `operator_lids` ([`accepted_operator_lids`]). The other allowlist
/// entries are contacts, never the operator.
pub fn is_operator_chat(chat: &str, operator_lids: &[String]) -> bool {
    is_operator_chat_in(chat, allowed_dm_digits().first().map(String::as_str), operator_lids)
}

pub fn is_operator_chat_in(chat: &str, operator_phone: Option<&str>, operator_lids: &[String]) -> bool {
    if chat.contains("@g.us") {
        return false;
    }
    let digits = normalize_digits(chat);
    if digits.len() < 8 {
        return false;
    }
    if operator_phone.is_some_and(|p| !p.is_empty() && p == digits) {
        return true;
    }
    chat.trim().ends_with("@lid") && operator_lids.iter().any(|l| *l == digits)
}

fn canonical_dm_chat_in(chat: &str, allowed: &[String], operator_lids: &[String]) -> Result<String> {
    if chat.contains("@g.us") {
        anyhow::bail!("{chat:?} is a group, not a WhatsApp DM chat");
    }
    let digits = normalize_digits(chat);
    if digits.len() < 8 {
        anyhow::bail!("{chat:?} is not a WhatsApp DM chat");
    }
    let lid = chat.trim().ends_with("@lid");
    if !allowed.contains(&digits) && !(lid && operator_lids.contains(&digits)) {
        anyhow::bail!("{chat:?} is not on WHATSAPP_ALLOWED_DM_JIDS and not a verified operator LID");
    }
    Ok(if lid { format!("{digits}@lid") } else { format!("{digits}@s.whatsapp.net") })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn queue_tables_accept_inserts_on_a_fresh_db() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("memory")).unwrap();
        let pool = open(dir.path()).await.unwrap();
        let a = enqueue_text(&pool, "5511999999999", "hello", "test").await.unwrap();
        let b = enqueue_inbox(&pool, INBOX_CHAT_OPERATOR_DM, "task:ab12", "x", "test", None)
            .await
            .unwrap();
        assert!(a > 0 && b > 0);
        let (status,): (String,) =
            sqlx::query_as("SELECT status FROM session_inbox WHERE id = ?1")
                .bind(b)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(status, "pending");
    }

    #[tokio::test]
    async fn a_reply_request_is_idempotent_and_shares_its_reply_key() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("memory")).unwrap();
        let pool = open(dir.path()).await.unwrap();
        let req = || enqueue_reply_request(&pool, "dm", "task:ab12cd34", "result", "task:ab12cd34", "k:context", "k:message");
        let first = req().await.unwrap();
        assert_eq!(req().await.unwrap(), first, "a retried request returns the same row");
        let m: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM session_inbox").fetch_one(&pool).await.unwrap();
        assert_eq!(m, 1);
        let st = reply_request_state(&pool, first).await.unwrap().unwrap();
        assert_eq!((st.status.as_str(), st.reply_status.as_deref()), ("pending", None));
        // The reply and a fallback share one key: the second insert is ignored.
        assert_eq!(outbound_by_dedup(&pool, "k:message").await.unwrap(), None);
        let reply = enqueue_text_once(&pool, "dm", "digest", "task:ab12cd34", "k:message").await.unwrap();
        let fallback = enqueue_text_once(&pool, "dm", "notice", "task:ab12cd34", "k:message").await.unwrap();
        assert_eq!(reply, fallback);
        assert_eq!(outbound_by_dedup(&pool, "k:message").await.unwrap(), Some(reply));
        let body: String = sqlx::query_scalar("SELECT body FROM outbound_queue WHERE id = ?1")
            .bind(reply)
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(body, "digest");
    }

    #[tokio::test]
    async fn open_heals_a_bot_created_table_without_the_new_columns() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("memory")).unwrap();
        let raw = crate::db::open(&dir.path().join(WHATSAPP_DB_PATH)).await.unwrap();
        sqlx::query(
            "CREATE TABLE session_inbox (id INTEGER PRIMARY KEY AUTOINCREMENT, chat TEXT NOT NULL,
             sender TEXT NOT NULL, payload TEXT NOT NULL, source TEXT NOT NULL, enqueued_at TEXT NOT NULL,
             status TEXT NOT NULL DEFAULT 'pending', attempts INTEGER NOT NULL DEFAULT 0,
             last_error TEXT, delivered_at TEXT)",
        )
        .execute(&raw)
        .await
        .unwrap();
        raw.close().await;
        let pool = open(dir.path()).await.unwrap();
        enqueue_inbox(&pool, "dm", "main", "x", "t", Some("k")).await.unwrap();
    }





    #[test]
    fn dm_chat_canonicalization() {
        assert_eq!(normalize_digits("+55 11 99999-9999"), "5511999999999");
        assert_eq!(normalize_digits("5511999999999:12@s.whatsapp.net"), "5511999999999");
        let allowed = vec!["5511999999999".to_string(), "123456789012".to_string()];
        let c = |s: &str| canonical_dm_chat_in(s, &allowed, &[]);
        assert_eq!(c("+55 11 99999-9999").unwrap(), "5511999999999@s.whatsapp.net");
        // Synthetic ids built at runtime (the committed-secrets scanner reads
        // a literal `<digits>@<domain>` as a real JID).
        let lid = format!("{}@lid", "123456789012");
        assert_eq!(c(&lid).unwrap(), lid);
        assert!(c(&format!("{}@s.whatsapp.net", "5511888888888")).is_err());
        assert!(c(&format!("{}@g.us", "120363000000000000")).is_err());
    }
}

pub fn documents_dir(workspace_root: &Path) -> std::path::PathBuf {
    std::env::var_os("WHATSAPP_DOCUMENTS_DIR").map(Into::into)
        .unwrap_or_else(|| workspace_root.join("memory/documents"))
}

pub fn document_filename(id: &str, ext: &str) -> Option<String> {
    if !(id.len() == 36 && uuid::Uuid::parse_str(id).is_ok()) || !(1..=8).contains(&ext.len()) || !ext.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit()) {
        return None;
    }
    Some(format!("{id}.{ext}"))
}
