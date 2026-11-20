//! `memory/services.db` (ADR-049 C13): each watched service's state and its
//! outages. This module is its one writer; every transition is one
//! `BEGIN IMMEDIATE` transaction with the old state in its `WHERE`.
//!
//! An outage opens when a service fails `failures` checks in a row and ends
//! when it passes `recover` checks in a row. Each outage has at most one
//! alert event and at most one notice (a unique index on
//! `notices.outage_id`): one message per problem, however often the
//! service goes up and down inside it.

use anyhow::{Context, Result};
use sqlx::SqlitePool;
use std::path::Path;

pub const SERVICES_DB_PATH: &str = "memory/services.db";

const SCHEMA_V1: &str = "CREATE TABLE service_state (
    name        TEXT PRIMARY KEY,
    failures    INTEGER NOT NULL DEFAULT 0,
    passes      INTEGER NOT NULL DEFAULT 0,
    last_check  TEXT,
    last_detail TEXT,
    outage_id   INTEGER
);
CREATE TABLE outages (
    id           INTEGER PRIMARY KEY AUTOINCREMENT,
    name         TEXT NOT NULL,
    started_at   TEXT NOT NULL,
    ended_at     TEXT,
    event_ref    TEXT NOT NULL UNIQUE,
    detail       TEXT,
    task_checked TEXT,
    after_task   TEXT CHECK (after_task IN ('up', 'down'))
);
CREATE TABLE notices (
    outage_id INTEGER NOT NULL UNIQUE REFERENCES outages(id),
    queued_at TEXT NOT NULL
);";

pub const MIGRATIONS: &[crate::migrate::Migration] =
    &[crate::migrate::Migration { version: 1, name: "service state, outages, notices", step: crate::migrate::Step::Sql(SCHEMA_V1) }];

pub const SCHEMA: crate::migrate::Schema = crate::migrate::Schema { db: SERVICES_DB_PATH, migrations: MIGRATIONS };

pub async fn open(workspace_root: &Path) -> Result<SqlitePool> {
    let pool = crate::db::open(&workspace_root.join(SERVICES_DB_PATH)).await?;
    crate::migrate::migrate(&pool, &SCHEMA).await.context("migrating services.db")?;
    Ok(pool)
}

#[derive(Debug, Clone, PartialEq, Eq, sqlx::FromRow)]
pub struct State {
    pub name: String,
    pub failures: i64,
    pub passes: i64,
    pub last_check: Option<String>,
    pub last_detail: Option<String>,
    pub outage_id: Option<i64>,
}

pub async fn state(pool: &SqlitePool, name: &str) -> Result<Option<State>> {
    Ok(sqlx::query_as("SELECT name, failures, passes, last_check, last_detail, outage_id FROM service_state WHERE name = ?1")
        .bind(name)
        .fetch_optional(pool)
        .await?)
}

/// What a recorded check changed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Change {
    None,
    /// An outage opened: its id and its event reference.
    Opened { outage: i64, event_ref: String },
    /// The open outage ended (`recover` passes in a row).
    Ended { outage: i64 },
}

/// Record one check of `name`: count it; open an outage at `failures`
/// failures in a row, end the open one at `recover` passes in a row.
pub async fn record(pool: &SqlitePool, name: &str, up: bool, detail: &str, failures: u32, recover: u32) -> Result<Change> {
    let now = crate::timestamp::now();
    let mut tx = pool.begin_with("BEGIN IMMEDIATE").await?;
    sqlx::query("INSERT OR IGNORE INTO service_state (name) VALUES (?1)").bind(name).execute(&mut *tx).await?;
    let (f, p, open): (i64, i64, Option<i64>) =
        sqlx::query_as("SELECT failures, passes, outage_id FROM service_state WHERE name = ?1").bind(name).fetch_one(&mut *tx).await?;
    let (f, p) = if up { (0, p + 1) } else { (f + 1, 0) };
    let mut change = Change::None;
    let mut outage = open;
    if !up && open.is_none() && f >= i64::from(failures) {
        let n: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM outages WHERE name = ?1").bind(name).fetch_one(&mut *tx).await?;
        // Review C13-03: a random part, so no other process can record
        // the reference before the outage opens.
        let event_ref = format!("watch:{name}:{}:{}", n + 1, uuid::Uuid::new_v4().simple());
        let id = sqlx::query("INSERT INTO outages (name, started_at, event_ref, detail) VALUES (?1, ?2, ?3, ?4)")
            .bind(name)
            .bind(&now)
            .bind(&event_ref)
            .bind(detail)
            .execute(&mut *tx)
            .await?
            .last_insert_rowid();
        outage = Some(id);
        change = Change::Opened { outage: id, event_ref };
    } else if up {
        if let Some(id) = open.filter(|_| p >= i64::from(recover)) {
            sqlx::query("UPDATE outages SET ended_at = ?2 WHERE id = ?1 AND ended_at IS NULL").bind(id).bind(&now).execute(&mut *tx).await?;
            outage = None;
            change = Change::Ended { outage: id };
        }
    }
    sqlx::query("UPDATE service_state SET failures = ?2, passes = ?3, last_check = ?4, last_detail = ?5, outage_id = ?6 WHERE name = ?1")
        .bind(name)
        .bind(f)
        .bind(p)
        .bind(&now)
        .bind(detail)
        .bind(outage)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(change)
}

#[derive(Debug, Clone, PartialEq, Eq, sqlx::FromRow)]
pub struct Outage {
    pub id: i64,
    pub name: String,
    pub started_at: String,
    pub ended_at: Option<String>,
    pub event_ref: String,
    pub detail: Option<String>,
    pub task_checked: Option<String>,
    pub after_task: Option<String>,
}

const OUTAGE_COLUMNS: &str = "id, name, started_at, ended_at, event_ref, detail, task_checked, after_task";

/// Outages whose diagnosing task's end has not been checked yet.
pub async fn unchecked(pool: &SqlitePool) -> Result<Vec<Outage>> {
    Ok(sqlx::query_as(&format!("SELECT {OUTAGE_COLUMNS} FROM outages WHERE task_checked IS NULL ORDER BY id")).fetch_all(pool).await?)
}

pub async fn outages(pool: &SqlitePool, limit: i64) -> Result<Vec<Outage>> {
    Ok(sqlx::query_as(&format!("SELECT {OUTAGE_COLUMNS} FROM outages ORDER BY id DESC LIMIT ?1")).bind(limit).fetch_all(pool).await?)
}

/// Record the check after the diagnosing task ended (`up` or `down`), once.
pub async fn task_checked(pool: &SqlitePool, outage: i64, up: bool) -> Result<bool> {
    Ok(sqlx::query("UPDATE outages SET task_checked = ?2, after_task = ?3 WHERE id = ?1 AND task_checked IS NULL")
        .bind(outage)
        .bind(crate::timestamp::now())
        .bind(if up { "up" } else { "down" })
        .execute(pool)
        .await?
        .rows_affected()
        == 1)
}

/// Claim outage `outage`'s one notice; false when it was claimed before
/// (the unique index refuses a second).
pub async fn claim_notice(pool: &SqlitePool, outage: i64) -> Result<bool> {
    Ok(sqlx::query("INSERT OR IGNORE INTO notices (outage_id, queued_at) VALUES (?1, ?2)")
        .bind(outage)
        .bind(crate::timestamp::now())
        .execute(pool)
        .await?
        .rows_affected()
        == 1)
}

pub async fn notices(pool: &SqlitePool) -> Result<i64> {
    Ok(sqlx::query_scalar("SELECT COUNT(*) FROM notices").fetch_one(pool).await?)
}
