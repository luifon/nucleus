//! Rust-side writers for the WhatsApp bot's queue tables (ADR-020 / ADR-033 /
//! ADR-036).
//!
//! `memory/whatsapp.db` is owned by the TypeScript bot. The one sanctioned
//! cross-process write is a queue table the bot drains (ADR-020 §5). Two such
//! tables exist:
//!
//! - `outbound_queue` — a message the bot sends to a WhatsApp chat (reminders,
//!   task results, issue-pipeline notices). The bot routes operator messages
//!   for pipeline items to its own `work_inbound` table, which Rust only
//!   reads (ADR-036).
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
            ("reply_notes", "reply_notes TEXT"),
            ("reply_check_since", "reply_check_since TEXT"),
        ],
    )
    .await?;
    // ADR-036: LIDs the bot verified as the operator through the live LID
    // mapping, with when. The bot writes it; Rust reads it (task chats).
    // Must match messaging/whatsapp/src/work.ts.
    sqlx::query("CREATE TABLE IF NOT EXISTS operator_lid_verified (digits TEXT PRIMARY KEY, verified_at TEXT NOT NULL)")
        .execute(&pool)
        .await?;
    rename_legacy_work_tables(&pool).await?;
    // ADR-036: the DM chat session's list of waiting work decisions. One
    // row; Rust writes it, the bot reads it. Must match
    // messaging/whatsapp/src/work.ts.
    sqlx::query(
        "CREATE TABLE IF NOT EXISTS work_chat_block (id INTEGER PRIMARY KEY CHECK (id = 1), block TEXT NOT NULL, updated_at TEXT NOT NULL)",
    )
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
    inbox_insert(&mut conn, chat, sender, body, source, dedup_key, None, None).await
}

/// Queue a context message whose answer the operator gets (ADR-033, task
/// result digests): the bot types it into the chat session of `chat`, and
/// the session's final reply to it is queued to the same chat as an
/// `outbound_queue` row under `reply_key`. A producer that sends a fallback
/// message instead queues it under the same `reply_key`, so the chat gets
/// one of the two, never both under that key. `dedup_key` makes the request
/// itself idempotent. Returns the inbox row id.
///
/// ADR-044: `check.notes` are code-written note lines the bot adds below
/// the session's reply before it queues it (a task result's failure and
/// statement notes); `check.since` is when the checked work started (the
/// task's claim): the reply's own statements are checked from then, so a
/// statement the reply restates from the result finds its record and a new
/// one is checked too. Both are written by the same `INSERT` that makes the
/// request visible, so the bot never claims a request without them.
#[allow(clippy::too_many_arguments)]
pub async fn enqueue_reply_request(
    pool: &SqlitePool,
    chat: &str,
    sender: &str,
    body: &str,
    source: &str,
    dedup_key: &str,
    reply_key: &str,
    check: ReplyCheck<'_>,
) -> Result<i64> {
    let mut conn = pool.acquire().await?;
    inbox_insert(&mut conn, chat, sender, body, source, Some(dedup_key), Some(reply_key), Some(check)).await
}

/// What a reply request carries for the check of its reply (ADR-044).
#[derive(Debug, Clone, Copy, Default)]
pub struct ReplyCheck<'a> {
    /// Note lines, one per line; `None` or blank for none.
    pub notes: Option<&'a str>,
    /// RFC 3339; `None`: the reply's turn start.
    pub since: Option<&'a str>,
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
    check: Option<ReplyCheck<'_>>,
) -> Result<i64> {
    let check = check.unwrap_or_default();
    // One statement: the row is visible (claimable by the bot) only with
    // its notes and check time (ADR-044).
    sqlx::query(
        "INSERT OR IGNORE INTO session_inbox
           (chat, sender, payload, source, enqueued_at, status, attempts, dedup_key, reply_key,
            reply_notes, reply_check_since)
         VALUES (?1, ?2, ?3, ?4, ?5, 'pending', 0, ?6, ?7, ?8, ?9)",
    )
    .bind(chat)
    .bind(sender)
    .bind(body)
    .bind(source)
    .bind(crate::timestamp::now())
    .bind(dedup_key)
    .bind(reply_key)
    .bind(check.notes.filter(|n| !n.trim().is_empty()))
    .bind(check.since)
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

// ── issue pipeline (ADR-036) ─────────────────────────────────────────────
//
// Operator messages the bot routes to a pipeline item land in the bot's
// `work_inbound` table; Rust only reads it.

/// The work tables' names before the ADR-036 rename (the feature was called
/// intake), and their names now. Must match `LEGACY_TABLES` in
/// messaging/whatsapp/src/work.ts.
pub const LEGACY_WORK_TABLES: [(&str, &str); 2] = [("intake_inbound", "work_inbound"), ("intake_chat_block", "work_chat_block")];

/// Rename each legacy work table once, in one `BEGIN IMMEDIATE` transaction
/// that checks again inside it, so the bot and Rust opening the database at
/// the same time rename it once. The old unique index of the inbound table
/// is dropped; the bot creates it again under the new name.
async fn rename_legacy_work_tables(pool: &SqlitePool) -> Result<()> {
    let mut pending = false;
    for (old, new) in LEGACY_WORK_TABLES {
        pending |= table_exists(pool, old).await? && !table_exists(pool, new).await?;
    }
    if !pending {
        return Ok(());
    }
    let mut tx = pool.begin_with("BEGIN IMMEDIATE").await?;
    for (old, new) in LEGACY_WORK_TABLES {
        let count = |name: &'static str| {
            sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM sqlite_master WHERE type = 'table' AND name = ?1").bind(name)
        };
        let has_old = count(old).fetch_one(&mut *tx).await? > 0;
        let has_new = count(new).fetch_one(&mut *tx).await? > 0;
        if has_old && !has_new {
            sqlx::query(&format!("ALTER TABLE {old} RENAME TO {new}")).execute(&mut *tx).await?;
        }
    }
    sqlx::query("DROP INDEX IF EXISTS idx_intake_inbound_msg").execute(&mut *tx).await?;
    tx.commit().await?;
    Ok(())
}

async fn table_exists(pool: &SqlitePool, table: &str) -> Result<bool> {
    Ok(sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM sqlite_master WHERE type = 'table' AND name = ?1")
        .bind(table)
        .fetch_one(pool)
        .await?
        > 0)
}

/// One operator message the bot routed to a pipeline item.
#[derive(Debug, Clone, sqlx::FromRow)]
pub struct WorkInbound {
    pub id: i64,
    pub item_key: String,
    pub chat_id: String,
    pub wa_msg_id: String,
    pub text: String,
    pub received_at: String,
    /// `text` when the operator typed it; `voice` (a transcription) or
    /// `forwarded` otherwise. A decision from anything but typed text is
    /// always confirmed first.
    pub input_kind: String,
    /// `operator` when the bot checked that the sender is the operator's
    /// own identity; any other value (a table from before the column
    /// existed reads as `unknown`) is never interpreted.
    pub sender: String,
    /// WhatsApp's own `messageTimestamp` of the message (seconds), when the
    /// bot knew it. `received_at` is the arrival at the bot, stamped before
    /// the message was handled.
    pub wa_ts: Option<i64>,
}

/// The `wa_ts` select expression for `work_inbound` (with a table
/// `prefix` such as `i.`), or NULL for a table from before the column.
async fn wa_ts_column(pool: &SqlitePool, prefix: &str) -> Result<String> {
    let has: bool = sqlx::query_scalar("SELECT COUNT(*) > 0 FROM pragma_table_info('work_inbound') WHERE name = 'wa_ts'")
        .fetch_one(pool)
        .await?;
    Ok(if has { format!("{prefix}wa_ts") } else { "NULL AS wa_ts".into() })
}

/// `item_key` of a DM message that names no item (ADR-036): it answers a
/// question the pipeline asked in the DM.
pub const WORK_DM_KEY: &str = "dm";

/// `item_key` of an operator DM message that went to the DM chat session
/// (ADR-036): stored so `nucleus work interpret-latest` can read the
/// operator's own text; the tick never interprets it by itself.
pub const WORK_CHAT_KEY: &str = "chat";

/// The newest operator DM message that went to the chat session
/// (`item_key = chat`, `sender = operator`, not a group), in `chat` when
/// given.
pub async fn latest_chat_message(pool: &SqlitePool, chat: Option<&str>) -> Result<Option<WorkInbound>> {
    if !table_exists(pool, "work_inbound").await? {
        return Ok(None);
    }
    let has_sender: bool = sqlx::query_scalar("SELECT COUNT(*) > 0 FROM pragma_table_info('work_inbound') WHERE name = 'sender'")
        .fetch_one(pool)
        .await?;
    if !has_sender {
        return Ok(None);
    }
    let wa_ts = wa_ts_column(pool, "").await?;
    Ok(sqlx::query_as(&format!(
        "SELECT id, item_key, chat_id, wa_msg_id, text, received_at, input_kind, sender, {wa_ts} FROM work_inbound
          WHERE item_key = ?1 AND sender = 'operator' AND chat_id NOT LIKE ?2 AND (?3 IS NULL OR chat_id = ?3)
          ORDER BY id DESC LIMIT 1"
    ))
    .bind(WORK_CHAT_KEY)
    .bind(format!("%@{}", "g.us"))
    .bind(chat)
    .fetch_optional(pool)
    .await?)
}

/// The operator DM messages (`item_key = chat`, `sender = operator`) that
/// the running turn of DM chat `chat` covers, oldest first: the turn
/// engine's `chat_turns` row with `status = 'running'` for the chat, and
/// the `chat_inbound` rows it marked with that turn, joined to the stored
/// rows by WhatsApp message id. Empty when the bot tables are missing or no
/// turn runs.
/// One stored operator DM row by its id (review C12-04: a row intake
/// claimed whose arrival was not stored).
pub async fn chat_message_by_id(pool: &SqlitePool, id: i64) -> Result<Option<WorkInbound>> {
    if !table_exists(pool, "work_inbound").await? {
        return Ok(None);
    }
    let wa_ts = wa_ts_column(pool, "").await?;
    Ok(sqlx::query_as(&format!(
        "SELECT id, item_key, chat_id, wa_msg_id, text, received_at, input_kind, sender, {wa_ts} FROM work_inbound
          WHERE id = ?1 AND item_key = ?2 AND sender = 'operator'"
    ))
    .bind(id)
    .bind(WORK_CHAT_KEY)
    .fetch_optional(pool)
    .await?)
}

pub async fn current_turn_messages(pool: &SqlitePool, chat: &str) -> Result<Vec<WorkInbound>> {
    for t in ["work_inbound", "chat_turns", "chat_inbound"] {
        if !table_exists(pool, t).await? {
            return Ok(vec![]);
        }
    }
    let has_sender: bool = sqlx::query_scalar("SELECT COUNT(*) > 0 FROM pragma_table_info('work_inbound') WHERE name = 'sender'")
        .fetch_one(pool)
        .await?;
    if !has_sender {
        return Ok(vec![]);
    }
    let wa_ts = wa_ts_column(pool, "i.").await?;
    Ok(sqlx::query_as(&format!(
        "SELECT i.id, i.item_key, i.chat_id, i.wa_msg_id, i.text, i.received_at, i.input_kind, i.sender, {wa_ts}
           FROM work_inbound i
           JOIN chat_inbound c ON c.chat_id = i.chat_id AND c.wa_msg_id = i.wa_msg_id
          WHERE i.chat_id = ?1 AND i.item_key = ?2 AND i.sender = 'operator'
            AND c.turn_id = (SELECT id FROM chat_turns WHERE chat_id = ?1 AND status = 'running'
                              ORDER BY started_at DESC LIMIT 1)
          ORDER BY i.id"
    ))
    .bind(chat)
    .bind(WORK_CHAT_KEY)
    .fetch_all(pool)
    .await?)
}

/// Operator DM messages (`item_key = chat`, `sender = operator`) of the
/// last 7 days whose chat turn the bot marked `interrupted` on a restart
/// (the message itself, or the turn that read it), oldest first. The
/// caller filters out the ones already interpreted.
pub async fn interrupted_chat_messages(pool: &SqlitePool) -> Result<Vec<WorkInbound>> {
    for t in ["work_inbound", "chat_turns", "chat_inbound"] {
        if !table_exists(pool, t).await? {
            return Ok(vec![]);
        }
    }
    let has_sender: bool = sqlx::query_scalar("SELECT COUNT(*) > 0 FROM pragma_table_info('work_inbound') WHERE name = 'sender'")
        .fetch_one(pool)
        .await?;
    if !has_sender {
        return Ok(vec![]);
    }
    let wa_ts = wa_ts_column(pool, "i.").await?;
    let since = (chrono::Utc::now() - chrono::Duration::days(7)).to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
    Ok(sqlx::query_as(&format!(
        "SELECT DISTINCT i.id, i.item_key, i.chat_id, i.wa_msg_id, i.text, i.received_at, i.input_kind, i.sender, {wa_ts}
           FROM work_inbound i
           JOIN chat_inbound c ON c.chat_id = i.chat_id AND c.wa_msg_id = i.wa_msg_id
           LEFT JOIN chat_turns t ON t.id = c.turn_id
          WHERE i.item_key = ?1 AND i.sender = 'operator' AND i.received_at >= ?2
            AND (c.status = 'interrupted' OR t.status = 'interrupted')
          ORDER BY i.id"
    ))
    .bind(WORK_CHAT_KEY)
    .bind(since)
    .fetch_all(pool)
    .await?)
}

/// When the outbound row with `dedup_key` was sent, if it was: its
/// `sent_at` (the bot's clock) and WhatsApp's server timestamp of the sent
/// message in seconds (`wa_ts`, from the send result, when known).
pub async fn sent_by_dedup(pool: &SqlitePool, dedup_key: &str) -> Result<Option<(String, Option<i64>)>> {
    Ok(sqlx::query_as(
        "SELECT sent_at, wa_ts FROM outbound_queue WHERE dedup_key = ?1 AND status = 'sent' AND sent_at IS NOT NULL",
    )
    .bind(dedup_key)
    .fetch_optional(pool)
    .await?)
}

/// Add `line` as a new paragraph to the outbound row with `dedup_key` while
/// it is still `pending` (not claimed by the drain). False when there is no
/// such row any more (it was sent or is being sent).
pub async fn append_to_pending(pool: &SqlitePool, dedup_key: &str, line: &str) -> Result<bool> {
    let res = sqlx::query("UPDATE outbound_queue SET body = body || ?2 WHERE dedup_key = ?1 AND status = 'pending'")
        .bind(dedup_key)
        .bind(format!("\n\n{line}"))
        .execute(pool)
        .await?;
    Ok(res.rows_affected() == 1)
}

/// Replace the block the bot adds to every operator message it types into
/// the DM chat session (`work_chat_block`, one row): what waits for an
/// work decision. Empty when nothing waits. Rust writes it; the bot only
/// reads it.
pub async fn set_work_chat_block(pool: &SqlitePool, block: &str) -> Result<()> {
    sqlx::query(
        "INSERT INTO work_chat_block (id, block, updated_at) VALUES (1, ?1, ?2)
         ON CONFLICT(id) DO UPDATE SET block = excluded.block, updated_at = excluded.updated_at
         WHERE work_chat_block.block <> excluded.block",
    )
    .bind(block)
    .bind(crate::timestamp::now())
    .execute(pool)
    .await?;
    Ok(())
}

/// The block [`set_work_chat_block`] wrote.
pub async fn work_chat_block(pool: &SqlitePool) -> Result<String> {
    Ok(sqlx::query_scalar("SELECT block FROM work_chat_block WHERE id = 1").fetch_optional(pool).await?.unwrap_or_default())
}

/// Rows of `work_inbound` with an id above `after`, oldest first.
pub async fn work_inbound_after(pool: &SqlitePool, after: i64, limit: i64) -> Result<Vec<WorkInbound>> {
    if !table_exists(pool, "work_inbound").await? {
        return Ok(vec![]);
    }
    let has_sender: bool = sqlx::query_scalar("SELECT COUNT(*) > 0 FROM pragma_table_info('work_inbound') WHERE name = 'sender'")
        .fetch_one(pool)
        .await?;
    let sender = if has_sender { "sender" } else { "'unknown' AS sender" };
    let wa_ts = wa_ts_column(pool, "").await?;
    Ok(sqlx::query_as(&format!(
        "SELECT id, item_key, chat_id, wa_msg_id, text, received_at, input_kind, {sender}, {wa_ts} FROM work_inbound
          WHERE id > ?1 ORDER BY id LIMIT ?2"
    ))
    .bind(after)
    .bind(limit)
    .fetch_all(pool)
    .await?)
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
/// `OPERATOR_LID_TTL_MS` in messaging/whatsapp/src/work.ts.
pub const OPERATOR_LID_TTL_SECS: i64 = 600;

/// LIDs the bot verified as the operator through the live mapping within
/// [`OPERATOR_LID_TTL_SECS`] (`operator_lid_verified`, which the bot writes
/// and Rust only reads). Empty when the table is missing.
pub async fn verified_operator_lids(pool: &SqlitePool) -> Result<Vec<String>> {
    if !table_exists(pool, "operator_lid_verified").await? {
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
/// rule of `isOperatorId` in messaging/whatsapp/src/work.ts): the digits of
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

    /// M7: a reply request is never visible without its notes and check
    /// time. A trigger aborts any insert that would publish the row without
    /// them (the old code inserted the row, then updated its notes in a
    /// second statement, so the bot could claim it in between); a second
    /// connection, like the bot's, then reads the complete row.
    #[tokio::test]
    async fn a_reply_request_is_published_with_its_notes() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("memory")).unwrap();
        let pool = open(dir.path()).await.unwrap();
        sqlx::query(
            "CREATE TRIGGER published_complete AFTER INSERT ON session_inbox
               WHEN NEW.reply_key IS NOT NULL AND (NEW.reply_notes IS NULL OR NEW.reply_check_since IS NULL)
             BEGIN SELECT RAISE(ABORT, 'reply request published without its notes'); END",
        )
        .execute(&pool)
        .await
        .unwrap();
        let check = ReplyCheck { notes: Some("⚠️ A step failed: Bash"), since: Some("2026-11-11T10:00:00.000Z") };
        let id = enqueue_reply_request(&pool, "dm", "task:ab12cd34", "result", "task:ab12cd34", "k:c", "k:m", check)
            .await
            .unwrap();
        let reader = crate::db::open_read_only(&dir.path().join(WHATSAPP_DB_PATH)).await.unwrap();
        let (status, notes, since): (String, Option<String>, Option<String>) =
            sqlx::query_as("SELECT status, reply_notes, reply_check_since FROM session_inbox WHERE id = ?1")
                .bind(id)
                .fetch_one(&reader)
                .await
                .unwrap();
        assert_eq!(status, "pending");
        assert_eq!(notes.as_deref(), Some("⚠️ A step failed: Bash"));
        assert_eq!(since.as_deref(), Some("2026-11-11T10:00:00.000Z"));
    }

    #[tokio::test]
    async fn a_reply_request_is_idempotent_and_shares_its_reply_key() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("memory")).unwrap();
        let pool = open(dir.path()).await.unwrap();
        let req = || enqueue_reply_request(&pool, "dm", "task:ab12cd34", "result", "task:ab12cd34", "k:context", "k:message", ReplyCheck::default());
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

    #[tokio::test]
    async fn bot_tables_may_be_absent() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("memory")).unwrap();
        let pool = open(dir.path()).await.unwrap();
        // Before the bot created its tables, nothing is there to read.
        assert!(work_inbound_after(&pool, 0, 10).await.unwrap().is_empty());
        let groups: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM sqlite_master WHERE name LIKE 'intake_group%'")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(groups, 0, "no group table is created");
    }

    #[tokio::test]
    async fn the_legacy_work_tables_are_renamed_once_with_their_rows() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("memory")).unwrap();
        let raw = crate::db::open(&dir.path().join(WHATSAPP_DB_PATH)).await.unwrap();
        for ddl in [
            "CREATE TABLE intake_inbound (id INTEGER PRIMARY KEY AUTOINCREMENT, item_key TEXT NOT NULL, chat_id TEXT NOT NULL,
                wa_msg_id TEXT NOT NULL, text TEXT NOT NULL, received_at TEXT NOT NULL, input_kind TEXT NOT NULL DEFAULT 'text',
                sender TEXT NOT NULL DEFAULT 'unknown', wa_ts INTEGER)",
            "CREATE UNIQUE INDEX idx_intake_inbound_msg ON intake_inbound(chat_id, wa_msg_id)",
            "INSERT INTO intake_inbound (item_key, chat_id, wa_msg_id, text, received_at, sender) VALUES ('1', 'c', 'm', 'hi', 't', 'operator')",
            "CREATE TABLE intake_chat_block (id INTEGER PRIMARY KEY CHECK (id = 1), block TEXT NOT NULL, updated_at TEXT NOT NULL)",
            "INSERT INTO intake_chat_block (id, block, updated_at) VALUES (1, 'waiting', 't')",
        ] {
            sqlx::query(ddl).execute(&raw).await.unwrap();
        }
        raw.close().await;
        let pool = open(dir.path()).await.unwrap();
        let rows = work_inbound_after(&pool, 0, 10).await.unwrap();
        assert_eq!((rows.len(), rows[0].text.as_str(), rows[0].sender.as_str()), (1, "hi", "operator"));
        assert_eq!(work_chat_block(&pool).await.unwrap(), "waiting");
        let old: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM sqlite_master WHERE name LIKE '%intake%'").fetch_one(&pool).await.unwrap();
        assert_eq!(old, 0, "no table or index keeps the old name");
        // A second open changes nothing.
        drop(pool);
        let pool = open(dir.path()).await.unwrap();
        assert_eq!(work_inbound_after(&pool, 0, 10).await.unwrap().len(), 1);
    }

    #[tokio::test]
    async fn an_append_succeeds_only_on_a_pending_row() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("memory")).unwrap();
        let pool = open(dir.path()).await.unwrap();
        enqueue_text_once(&pool, "dm", "Question?", "work:ask", "k1").await.unwrap();
        assert!(append_to_pending(&pool, "k1", "Also received: 'x'").await.unwrap());
        let body: String = sqlx::query_scalar("SELECT body FROM outbound_queue WHERE dedup_key = 'k1'").fetch_one(&pool).await.unwrap();
        assert_eq!(body, "Question?\n\nAlso received: 'x'");
        // Claimed by the drain: the append is refused (the caller queues the
        // separate note) and the body is unchanged.
        sqlx::query("UPDATE outbound_queue SET status = 'in_flight' WHERE dedup_key = 'k1'").execute(&pool).await.unwrap();
        assert!(!append_to_pending(&pool, "k1", "Also received: 'y'").await.unwrap());
        let body: String = sqlx::query_scalar("SELECT body FROM outbound_queue WHERE dedup_key = 'k1'").fetch_one(&pool).await.unwrap();
        assert!(!body.contains("'y'"));
        assert!(!append_to_pending(&pool, "missing", "z").await.unwrap());
    }

    #[tokio::test]
    async fn an_inbound_table_without_the_sender_column_reads_as_unknown() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("memory")).unwrap();
        let pool = open(dir.path()).await.unwrap();
        sqlx::query(
            "CREATE TABLE work_inbound (id INTEGER PRIMARY KEY AUTOINCREMENT, item_key TEXT NOT NULL, chat_id TEXT NOT NULL,
             wa_msg_id TEXT NOT NULL, text TEXT NOT NULL, received_at TEXT NOT NULL, input_kind TEXT NOT NULL DEFAULT 'text')",
        )
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query("INSERT INTO work_inbound (item_key, chat_id, wa_msg_id, text, received_at) VALUES ('1', 'c', 'm', 'hi', 't')")
            .execute(&pool)
            .await
            .unwrap();
        assert_eq!(work_inbound_after(&pool, 0, 10).await.unwrap()[0].sender, "unknown");
        sqlx::query("ALTER TABLE work_inbound ADD COLUMN sender TEXT NOT NULL DEFAULT 'unknown'").execute(&pool).await.unwrap();
        sqlx::query("UPDATE work_inbound SET sender = 'operator'").execute(&pool).await.unwrap();
        assert_eq!(work_inbound_after(&pool, 0, 10).await.unwrap()[0].sender, "operator");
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

/// ADR-049 S11: a row of the returning node's bot process that was not
/// final when that process stopped arrives in the final state the bot gives
/// it at a restart (`turn_store.sweepInterrupted`, `jobs.sweepOrphans`, the
/// plan and classification expiry), so the primary's bot does not act on it
/// (no "interrupted" note, no expiry note): applying a record sends nothing.
pub fn swarm_final_state(db: &str, table: &str, row: &serde_json::Map<String,serde_json::Value>) -> bool {
    let status=row.get("status").and_then(|v|v.as_str()).unwrap_or_default();
    match (db,table) {
        ("whatsapp.db","outbound_queue") => matches!(status,"sent"|"failed"),
        ("whatsapp.db","session_inbox") => matches!(status,"delivered"|"failed"),
        _ => match crate::swarm::rules::rule_of(db,table).map(|r|r.rule) {
            Some(crate::swarm::rules::Rule::LaterState(crate::swarm::rules::Order::Settled{column,open})) => row.get(column).and_then(|v|v.as_str()).is_some_and(|s|!open.contains(&s)),
            _ => false,
        },
    }
}

pub(crate) fn settle(rec: &mut crate::swarm::changes::ChangeRecord, rule: crate::swarm::rules::Rule) {
    use serde_json::Value;
    if rule == crate::swarm::rules::Rule::Exact {
        // An unsent inbox parent imported with an operator dependency group
        // is historical evidence; it must never be typed into a new session.
        if rec.table == "session_inbox" && rec.origin.is_some() {
            if let Some(a)=rec.after.as_mut() {
                a.insert("status".into(),Value::from("delivered"));
                a.insert("delivered_at".into(),Value::from(chrono::Utc::now().to_rfc3339()));
            }
        }
        return;
    }
    let now = chrono::Utc::now().to_rfc3339();
    let Some(a) = rec.after.as_mut() else { return };
    let status = a.get("status").and_then(|v| v.as_str()).map(String::from);
    let set = |a: &mut serde_json::Map<String, Value>, k: &str, v: &str| {
        a.insert(k.into(), Value::from(v));
    };
    match (rec.db.as_str(), rec.table.as_str(), status.as_deref()) {
        ("whatsapp.db", "chat_turns", Some("running")) => {
            set(a, "status", "interrupted");
            set(a, "error", "the node that ran the turn returned");
            if a.contains_key("ended_at") {
                set(a, "ended_at", &now);
            }
        }
        ("whatsapp.db", "chat_inbound", Some("received" | "typed" | "consumed")) => {
            set(a, "status", "interrupted");
            set(a, "error", "the node that received the message returned");
        }
        ("whatsapp.db", "pending_plans", Some("pending")) => {
            set(a, "status", "expired");
            set(a, "resolved_at", &now);
            set(a, "resolution", "the node that asked returned");
        }
        ("whatsapp.db", "pending_classifications", Some("pending")) => set(a, "status", "expired"),
        ("jobs.db", "jobs", Some("running")) => {
            set(a, "status", "orphaned");
            set(a, "finished_at", &now);
            set(a, "error", "the node that ran the job returned");
        }
        _ => {}
    }
}

/// Stored payload parts use bounded rows so each record fits the signed
/// reconciliation route. Files remain the local cache of legacy documents.
pub(crate) const DOCUMENT_PART_BYTES: usize = 64 * 1024;
const DOCUMENT_PART_SCHEMA: &str = "CREATE TABLE IF NOT EXISTS document_parts (
    doc_id TEXT NOT NULL, part INTEGER NOT NULL, data BLOB NOT NULL,
    PRIMARY KEY (doc_id, part)
)";
pub fn documents_dir(workspace_root: &Path) -> std::path::PathBuf {
    std::env::var_os("WHATSAPP_DOCUMENTS_DIR").map(Into::into)
        .unwrap_or_else(|| workspace_root.join("memory/documents"))
}

pub fn document_filename(id: &str, ext: &str) -> Option<String> {
    if !crate::node::is_session_id(id) || !(1..=8).contains(&ext.len()) || !ext.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit()) {
        return None;
    }
    Some(format!("{id}.{ext}"))
}

/// ADR-049 S11: apply a returning node's record to the WhatsApp package's
/// other stores: document jobs (`jobs.db`, settled as above) and the
/// document library (`documents.db`, an agent table: decisions only).
pub async fn apply_package_change(workspace_root: &Path, rec: &crate::swarm::changes::ChangeRecord, rule: crate::swarm::rules::Rule) -> std::result::Result<crate::swarm::changes::Applied, String> {
    let mut rec = rec.clone();
    match (rec.db.as_str(), rec.table.as_str()) {
        ("jobs.db", "jobs") => settle(&mut rec, rule),
        ("documents.db", "documents") if rule == crate::swarm::rules::Rule::Exact => {}
        ("documents.db", "doc_audit" | "document_parts") => {}
        (db, t) => return Err(format!("{db}:{t} takes no records here")),
    }
    let path = workspace_root.join("memory").join(&rec.db);
    if !path.exists() {
        return Err(format!("{} does not exist on this node", rec.db));
    }
    let pool = crate::db::open(&path).await.map_err(|e| format!("{e:#}"))?;
    if rec.db == "documents.db" && matches!(rec.table.as_str(), "documents" | "document_parts") {
        sqlx::query(DOCUMENT_PART_SCHEMA).execute(&pool).await.map_err(|e| e.to_string())?;
    }
    let r = crate::swarm::changes::apply_with(&pool, &rec, rule, &|row| {
        if rec.db == "documents.db" && rec.table == "documents" {
            let id = row.get("id").and_then(serde_json::Value::as_str).unwrap_or_default();
            let ext = row.get("ext").and_then(serde_json::Value::as_str).unwrap_or_default();
            if document_filename(id, ext).is_none() {
                return Err("invalid stored document name".into());
            }
            crate::swarm::changes::check_state(row, "status", &["active", "deleted", crate::swarm::changes::TRANSFER_PENDING])?;
        }
        Ok(())
    }).await;
    pool.close().await;
    r
}

/// ADR-049 S10: apply a returning node's change record to whatsapp.db in
/// one transaction. `outbound_queue`: a sent row stays sent; a row of the
/// returning node whose send is unknown (pending, or claimed with no
/// server acknowledgement) is added as pending with its claim cleared, so
/// the primary's drain sends it once more: ADR-049 §2.4 accepts "in rare
/// cases a reminder fires twice or a message is answered twice". The seen
/// and sent message ids and the verified operator mappings are the union.
pub async fn apply_change(workspace_root: &Path, rec: &crate::swarm::changes::ChangeRecord, rule: crate::swarm::rules::Rule) -> std::result::Result<crate::swarm::changes::Applied, String> {
    let mut rec = rec.clone();
    settle(&mut rec, rule);
    if rec.table == "outbound_queue" {
        if let Some(after) = rec.after.as_mut() {
            // Claimed with no recorded send (`in_flight`): the send is
            // unknown, the row is added as pending with its claim cleared.
            // `failed` (the returning node's drain gave up, fix round of
            // S10, L2) and `sent` stay as they are.
            if after.get("status").and_then(|v| v.as_str()) == Some("in_flight") {
                after.insert("status".into(), serde_json::Value::from("pending"));
                after.insert("in_flight_at".into(), serde_json::Value::Null);
            }
        }
    }
    let pool = open(workspace_root).await.map_err(|e| format!("{e:#}"))?;
    let table = rec.table.clone();
    let r = crate::swarm::changes::apply_with(&pool, &rec, rule, &move |row| {
        if table == "outbound_queue" {
            crate::swarm::changes::check_state(row, "status", &["pending", "in_flight", "failed", "sent"])?;
            if row.get("target").and_then(|v| v.as_str()).is_none_or(|t| t.trim().is_empty()) {
                return Err("an outbound row names no target".into());
            }
        }
        Ok(())
    })
    .await;
    pool.close().await;
    r
}
