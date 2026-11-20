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
];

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
