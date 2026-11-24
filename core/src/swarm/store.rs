//! `memory/swarm.db` (ADR-049 §2.5, package S5): this node's own record of
//! its clones, sent and received ("Each node keeps the file of its last
//! completed clone, sent or received": the files are under
//! `memory/swarm/sent/<peer>/` and the replicas themselves; this database
//! records when and in which term). Per machine, never cloned. Package S4b
//! adds the primary's record of forwarded commands (`forwarded`).

use std::path::Path;

use anyhow::Result;
use sqlx::SqlitePool;

pub const DB_PATH: &str = "memory/swarm.db";

pub const MIGRATIONS: &[crate::migrate::Migration] = &[
crate::migrate::Migration {
    version: 1,
    name: "adr049-s5-clones",
    step: crate::migrate::Step::Sql(
        "CREATE TABLE clones (
            peer        TEXT NOT NULL,
            db          TEXT NOT NULL,
            direction   TEXT NOT NULL CHECK (direction IN ('sent', 'received')),
            at_wall     INTEGER NOT NULL,
            term        INTEGER NOT NULL,
            fingerprint TEXT,
            PRIMARY KEY (peer, db, direction)
        )",
    ),
},
// Package S4b: the primary's record of the commands workers forwarded,
// each id kept with its outcome for `[swarm] forward_keep`.
crate::migrate::Migration {
    version: 2,
    name: "adr049-s4b-forwarded",
    step: crate::migrate::Step::Sql(
        "CREATE TABLE forwarded (
            id             TEXT PRIMARY KEY,
            node           TEXT NOT NULL,
            request_sha256 TEXT NOT NULL,
            token_sha256   TEXT NOT NULL,
            state          TEXT NOT NULL CHECK (state IN ('running', 'done')),
            outcome        TEXT,
            at_wall        INTEGER NOT NULL
        )",
    ),
},
// Fix round M2: the candidate files the sender job produced, by their
// content hash; the signer signs a clone request only for a recorded one.
crate::migrate::Migration {
    version: 3,
    name: "adr049-s5-candidates",
    step: crate::migrate::Step::Sql(
        "CREATE TABLE candidates (
            peer    TEXT NOT NULL,
            db      TEXT NOT NULL,
            sha256  TEXT NOT NULL,
            at_wall INTEGER NOT NULL,
            PRIMARY KEY (peer, db)
        )",
    ),
},
// Fix round of S4b, F2: the receiver's signed result per transfer (sender,
// database, content hash), which the sender reads before it keeps its
// candidate as what the peer has.
crate::migrate::Migration {
    version: 4,
    name: "adr049-s4b-fix-receipts",
    step: crate::migrate::Step::Sql(
        "CREATE TABLE receipts (
            sender  TEXT NOT NULL,
            db      TEXT NOT NULL,
            sha256  TEXT NOT NULL,
            signed  TEXT NOT NULL,
            at_wall INTEGER NOT NULL,
            PRIMARY KEY (sender, db, sha256)
        )",
    ),
},
// Package S10: the change records of a return, the base each database was
// compared with, and the ids the primary gave rows it inserted anew
// (D-S10.1).
crate::migrate::Migration {
    version: 5,
    name: "adr049-s10-return",
    step: crate::migrate::Step::Sql(
        "CREATE TABLE change_records (
            id           TEXT PRIMARY KEY,
            db           TEXT NOT NULL,
            tbl          TEXT NOT NULL,
            op           TEXT NOT NULL,
            record       TEXT NOT NULL,
            rule         TEXT NOT NULL,
            state        TEXT NOT NULL CHECK (state IN ('open', 'waiting', 'closed')),
            reason       TEXT,
            answer       TEXT,
            attempted_at INTEGER,
            at_wall      INTEGER NOT NULL
        );
        CREATE TABLE return_dbs (
            db          TEXT PRIMARY KEY,
            base        TEXT NOT NULL,
            fingerprint TEXT NOT NULL
        );
        CREATE TABLE id_map (
            db      TEXT NOT NULL,
            tbl     TEXT NOT NULL,
            old_id  TEXT NOT NULL,
            new_id  TEXT NOT NULL,
            at_wall INTEGER NOT NULL,
            PRIMARY KEY (db, tbl, old_id)
        )",
    ),
},
// Package S7: one row per completed promotion or demotion (S13's history
// shows them); the key makes a resumed sequence write it once.
crate::migrate::Migration {
    version: 6,
    name: "adr049-s7-switch-history",
    step: crate::migrate::Step::Sql(
        "CREATE TABLE switch_history (
            term          INTEGER NOT NULL,
            kind          TEXT NOT NULL CHECK (kind IN ('promote', 'demote')),
            at_wall       INTEGER NOT NULL,
            clone_age_ms  INTEGER,
            detail        TEXT NOT NULL,
            PRIMARY KEY (term, kind)
        )",
    ),
},
// Fix round of S6 (L2): a receipt is bound to its transfer's nonce.
crate::migrate::Migration {
    version: 7,
    name: "adr049-s6fix-receipt-nonce",
    step: crate::migrate::Step::Sql("ALTER TABLE receipts ADD COLUMN nonce TEXT"),
},
// Package S11: the order of a return's records (parents first), and on the
// primary the records held for the agent and the operator, one row per
// return of a node, and the agent's runs.
crate::migrate::Migration {
    version: 8,
    name: "adr049-s11-agent",
    step: crate::migrate::Step::Sql(
        "ALTER TABLE change_records ADD COLUMN ord INTEGER NOT NULL DEFAULT 0;
        CREATE TABLE returns (
            id        INTEGER PRIMARY KEY AUTOINCREMENT,
            node      TEXT NOT NULL,
            opened_at INTEGER NOT NULL,
            closed_at INTEGER
        );
        CREATE TABLE held_records (
            id         TEXT PRIMARY KEY,
            return_id  INTEGER NOT NULL REFERENCES returns(id),
            node       TEXT NOT NULL,
            db         TEXT NOT NULL,
            tbl        TEXT NOT NULL,
            op         TEXT NOT NULL,
            record     TEXT NOT NULL,
            state      TEXT NOT NULL CHECK (state IN ('pending', 'in_run', 'operator', 'decided', 'applied')),
            run_id     INTEGER,
            action     TEXT,
            decided_by TEXT CHECK (decided_by IN ('agent', 'operator')),
            evidence   TEXT,
            forward    TEXT,
            inverse    TEXT,
            new_id     TEXT,
            error      TEXT,
            at_wall    INTEGER NOT NULL,
            decided_at INTEGER,
            applied_at INTEGER
        );
        CREATE TABLE agent_runs (
            id         INTEGER PRIMARY KEY AUTOINCREMENT,
            return_id  INTEGER NOT NULL REFERENCES returns(id),
            task_id    TEXT NOT NULL,
            state      TEXT NOT NULL CHECK (state IN ('running', 'done', 'refused', 'failed')),
            records    TEXT NOT NULL,
            started_at INTEGER NOT NULL,
            ended_at   INTEGER,
            why        TEXT
        )",
    ),
},
crate::migrate::Migration {
    version: 9,
    name: "adr049-s10-second-refusals",
    step: crate::migrate::Step::Sql("ALTER TABLE change_records ADD COLUMN refusals INTEGER NOT NULL DEFAULT 0; ALTER TABLE held_records ADD COLUMN cannot_undo TEXT"),
},
// Fix round of S11: a return keyed by its node and the term it began in
// (M3), the time the operator saw its kept versions, the pass of each agent
// run, decisions by code (H1) and the facts of a kept version.
crate::migrate::Migration {
    version: 10,
    name: "adr049-s11fix-objects",
    step: crate::migrate::Step::Sql(
        "ALTER TABLE returns ADD COLUMN term INTEGER;
        ALTER TABLE returns ADD COLUMN seen_at INTEGER;
        ALTER TABLE agent_runs ADD COLUMN pass INTEGER NOT NULL DEFAULT 0;
        CREATE TABLE held_records_new (
            id         TEXT PRIMARY KEY,
            return_id  INTEGER NOT NULL REFERENCES returns(id),
            node       TEXT NOT NULL,
            db         TEXT NOT NULL,
            tbl        TEXT NOT NULL,
            op         TEXT NOT NULL,
            record     TEXT NOT NULL,
            state      TEXT NOT NULL CHECK (state IN ('pending', 'in_run', 'operator', 'decided', 'applied')),
            run_id     INTEGER,
            action     TEXT,
            decided_by TEXT CHECK (decided_by IN ('agent', 'operator', 'code')),
            evidence   TEXT,
            forward    TEXT,
            inverse    TEXT,
            new_id     TEXT,
            error      TEXT,
            at_wall    INTEGER NOT NULL,
            decided_at INTEGER,
            applied_at INTEGER,
            facts      TEXT,
            cannot_undo TEXT
        );
        INSERT INTO held_records_new (id, return_id, node, db, tbl, op, record, state, run_id, action, decided_by, evidence, forward, inverse, new_id, error, at_wall, decided_at, applied_at, cannot_undo)
          SELECT id, return_id, node, db, tbl, op, record, state, run_id, action, decided_by, evidence, forward, inverse, new_id, error, at_wall, decided_at, applied_at, cannot_undo FROM held_records;
        DROP TABLE held_records;
        ALTER TABLE held_records_new RENAME TO held_records",
    ),
},
crate::migrate::Migration {
    version: 11,
    name: "adr049-s11fix-object-waits-and-pass-cutoff",
    step: crate::migrate::Step::Sql(
        "ALTER TABLE held_records ADD COLUMN missing_parent_since INTEGER;
         ALTER TABLE agent_runs ADD COLUMN last_record INTEGER NOT NULL DEFAULT 0",
    ),
},
crate::migrate::Migration {
    version: 12,
    name: "swarm verified return completion journal",
    step: crate::migrate::Step::Sql(
        "CREATE TABLE return_completions (
            node TEXT NOT NULL, term INTEGER NOT NULL, PRIMARY KEY (node, term)
        )",
    ),
},
crate::migrate::Migration {
    version: 13, name: "adr049-s13-notices",
    step: crate::migrate::Step::Sql("CREATE TABLE operator_notices (
        problem_key TEXT PRIMARY KEY, node TEXT NOT NULL, kind TEXT NOT NULL,
        body TEXT NOT NULL, queued_at INTEGER NOT NULL, outbound_id INTEGER NOT NULL
    ); CREATE TABLE operator_events (event_key TEXT PRIMARY KEY, body TEXT NOT NULL, at_wall INTEGER NOT NULL)"),
},
crate::migrate::Migration {
    version: 14,
    name: "adr049-s11-return-projection",
    step: crate::migrate::Step::Sql(
        "ALTER TABLE returns ADD COLUMN active_here INTEGER NOT NULL DEFAULT 1;
         ALTER TABLE returns ADD COLUMN acknowledged INTEGER NOT NULL DEFAULT 0;
         ALTER TABLE returns ADD COLUMN completion_problem TEXT;
         UPDATE returns SET acknowledged = 1 WHERE term IS NOT NULL AND closed_at IS NOT NULL;
         CREATE TABLE return_projection (singleton INTEGER PRIMARY KEY CHECK(singleton = 1), term INTEGER NOT NULL)",
    ),
},
crate::migrate::Migration {
    version: 15,
    name: "adr049-f7b-closed-reason",
    // F-7b after the third upgrade: why the code closed a return (one
    // interrupted by a later serving term); NULL for every other close.
    step: crate::migrate::Step::Sql("ALTER TABLE returns ADD COLUMN closed_reason TEXT"),
},
crate::migrate::Migration {
    version: 16,
    name: "adr049-superseded-notice-outbox",
    // M3, M4 and M6 of the review after the acceptance: the notice a closing
    // of an interrupted return owes, written in the transaction that closes
    // it, sent by whichever node is primary (a worker's travels in its
    // report), and removed only once the queue shows it sent. One row per
    // closed return; `decided_ids`: the operator's decisions not yet
    // applied when it closed (applied afterwards if they still can be).
    step: crate::migrate::Step::Sql(
        "CREATE TABLE superseded_notices (
            key TEXT PRIMARY KEY,
            return_id INTEGER NOT NULL,
            node TEXT NOT NULL,
            returns INTEGER NOT NULL DEFAULT 1,
            kept INTEGER NOT NULL,
            file TEXT,
            decided_ids TEXT NOT NULL DEFAULT '[]',
            decided_file TEXT,
            at_wall INTEGER NOT NULL
        )",
    ),
},
crate::migrate::Migration {
    version: 17,
    name: "rebuild legacy return projection and publish terminal states",
    step: crate::migrate::Step::Sql(
        "ALTER TABLE returns ADD COLUMN end_published INTEGER NOT NULL DEFAULT 0;
         UPDATE returns SET closed_reason = 'completed'
          WHERE term IS NOT NULL AND acknowledged = 1 AND closed_at IS NOT NULL AND closed_reason IS NULL;
         INSERT INTO return_projection (singleton, term)
           SELECT 1, -1 WHERE EXISTS (SELECT 1 FROM returns WHERE term IS NOT NULL)
           ON CONFLICT(singleton) DO UPDATE SET term = -1",
    ),
},
];

/// A same-user reader of the existing local journal. WAL may need SQLite
/// to initialise sidecars, but this connection never issues data writes.
pub(super) fn read_local(path: &Path) -> Result<rusqlite::Connection> {
    let conn = rusqlite::Connection::open_with_flags(path, rusqlite::OpenFlags::SQLITE_OPEN_READ_WRITE)?;
    conn.pragma_update(None, "query_only", true)?;
    Ok(conn)
}

/// Record the receiver's signed result for one transfer (the latest per
/// sender, database and hash); receipts older than a day are removed.
pub async fn record_receipt(ws: &Path, sender: &str, db: &str, sha256: &str, nonce: &str, signed: &str) -> Result<()> {
    let pool = open(ws).await?;
    let now = chrono::Utc::now().timestamp_millis();
    sqlx::query("DELETE FROM receipts WHERE at_wall < ?1").bind(now - 86_400_000).execute(&pool).await?;
    sqlx::query(
        "INSERT INTO receipts (sender, db, sha256, signed, at_wall, nonce) VALUES (?1, ?2, ?3, ?4, ?5, ?6)
         ON CONFLICT(sender, db, sha256) DO UPDATE SET signed = excluded.signed, at_wall = excluded.at_wall, nonce = excluded.nonce",
    )
    .bind(sender)
    .bind(db)
    .bind(sha256)
    .bind(signed)
    .bind(now)
    .bind(nonce)
    .execute(&pool)
    .await?;
    pool.close().await;
    Ok(())
}

/// The signed result recorded for `sender`'s transfer of `db` with `sha256`.
pub async fn receipt(ws: &Path, sender: &str, db: &str, sha256: &str, nonce: &str) -> Result<Option<String>> {
    if !ws.join(DB_PATH).exists() {
        return Ok(None);
    }
    let pool = crate::db::open_read_only(&ws.join(DB_PATH)).await?;
    let r: Option<String> = sqlx::query_scalar("SELECT signed FROM receipts WHERE sender = ?1 AND db = ?2 AND sha256 = ?3 AND nonce = ?4")
        .bind(sender)
        .bind(db)
        .bind(sha256)
        .bind(nonce)
        .fetch_optional(&pool)
        .await?;
    pool.close().await;
    Ok(r)
}

/// Record the candidate of `db` for `peer` (the sender job, before it asks
/// for the clone request's signature).
pub async fn record_candidate(ws: &Path, peer: &str, db: &str, sha256: &str) -> Result<()> {
    let pool = open(ws).await?;
    sqlx::query(
        "INSERT INTO candidates (peer, db, sha256, at_wall) VALUES (?1, ?2, ?3, ?4)
         ON CONFLICT(peer, db) DO UPDATE SET sha256 = excluded.sha256, at_wall = excluded.at_wall",
    )
    .bind(peer)
    .bind(db)
    .bind(sha256)
    .bind(chrono::Utc::now().timestamp_millis())
    .execute(&pool)
    .await?;
    pool.close().await;
    Ok(())
}

/// Whether `sha256` is the recorded candidate of `db` for `peer` and the
/// candidate file under `memory/swarm/sent/<peer>/candidate/<db>` still has
/// it (the signer's check; `memory` is the workspace's `memory/` folder).
pub async fn candidate_recorded(memory: &Path, peer: &str, db: &str, sha256: &str) -> Result<bool> {
    use sqlx::{ConnectOptions, Connection};
    if !super::clone::valid_peer(peer) || super::shared::shared_name(db).is_none() || !super::receive::valid_sha256(sha256) {
        return Ok(false);
    }
    let path = memory.join("swarm.db");
    if !path.exists() {
        return Ok(false);
    }
    let mut conn = sqlx::sqlite::SqliteConnectOptions::new().filename(&path).read_only(true).connect().await?;
    let row: Option<String> = sqlx::query_scalar("SELECT sha256 FROM candidates WHERE peer = ?1 AND db = ?2")
        .bind(peer)
        .bind(db)
        .fetch_optional(&mut conn)
        .await
        .unwrap_or(None);
    conn.close().await.ok();
    if row.as_deref() != Some(sha256) {
        return Ok(false);
    }
    let file = memory.join("swarm/sent").join(peer).join(super::clone::CANDIDATE_DIR).join(db);
    Ok(super::receive::content_sha256(&file).ok().as_deref() == Some(sha256))
}

/// This database and its migrations (ADR-043).
pub const SCHEMA: crate::migrate::Schema = crate::migrate::Schema { db: DB_PATH, migrations: MIGRATIONS };

pub async fn open(ws: &Path) -> Result<SqlitePool> {
    let pool = crate::db::open(&ws.join(DB_PATH)).await?;
    crate::migrate::migrate(&pool, &SCHEMA).await?;
    Ok(pool)
}

/// One completed clone.
#[derive(Debug, Clone, PartialEq, Eq, sqlx::FromRow)]
pub struct Clone {
    pub peer: String,
    pub db: String,
    pub direction: String,
    pub at_wall: i64,
    pub term: i64,
    pub fingerprint: Option<String>,
}

/// Record a completed clone of `db` with `peer` (`sent` or `received`).
pub async fn record(ws: &Path, peer: &str, db: &str, direction: &str, term: u64, fingerprint: Option<&str>) -> Result<()> {
    let pool = open(ws).await?;
    sqlx::query(
        "INSERT INTO clones (peer, db, direction, at_wall, term, fingerprint) VALUES (?1, ?2, ?3, ?4, ?5, ?6)
         ON CONFLICT(peer, db, direction) DO UPDATE SET at_wall = excluded.at_wall, term = excluded.term, fingerprint = excluded.fingerprint",
    )
    .bind(peer)
    .bind(db)
    .bind(direction)
    .bind(chrono::Utc::now().timestamp_millis())
    .bind(term as i64)
    .bind(fingerprint)
    .execute(&pool)
    .await?;
    pool.close().await;
    Ok(())
}

/// Every recorded clone, by peer and database.
pub async fn list(ws: &Path) -> Result<Vec<Clone>> {
    if !ws.join(DB_PATH).exists() {
        return Ok(Vec::new());
    }
    let pool = crate::db::open_read_only(&ws.join(DB_PATH)).await?;
    let rows = sqlx::query_as("SELECT peer, db, direction, at_wall, term, fingerprint FROM clones ORDER BY peer, db, direction").fetch_all(&pool).await;
    pool.close().await;
    Ok(rows?)
}
