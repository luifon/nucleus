//! Problems for the agents to report to the operator (ADR-051, "Offline
//! notes and the filing job"): a note the filing job could not read as
//! tasks, and a run of the filing job that failed.
//!
//! A problem is recorded once per kind and subject (`UNIQUE(kind,
//! subject)`); the caller chooses a subject that changes when the problem
//! is a new one (a note's subject carries the digest of its text, a failed
//! run's subject its kind of failure and day).
use anyhow::Result;
use chrono::{DateTime, Utc};
use serde::Serialize;
use serde_json::Value;
use sqlx::SqlitePool;

fn stamp(time: DateTime<Utc>) -> String {
    time.to_rfc3339_opts(chrono::SecondsFormat::Micros, true)
}

async fn write<'q>(db: &SqlitePool, query: sqlx::query::Query<'q, sqlx::Sqlite, sqlx::sqlite::SqliteArguments<'q>>) -> Result<u64> {
    let mut tx = super::begin_write(db).await?;
    let changed = query.execute(&mut *tx).await?.rows_affected();
    tx.commit().await?;
    Ok(changed)
}

/// Record a problem, once per kind and subject. Returns whether it is new.
pub async fn record(db: &SqlitePool, kind: &str, subject: &str, detail: Value, now: DateTime<Utc>) -> Result<bool> {
    super::required(kind, "kind", 80)?;
    super::required(subject, "subject", 500)?;
    let query = sqlx::query("INSERT OR IGNORE INTO problems(id, kind, subject, detail, recorded_at) VALUES (?,?,?,?,?)")
        .bind(uuid::Uuid::new_v4().to_string())
        .bind(kind)
        .bind(subject)
        .bind(detail.to_string())
        .bind(stamp(now));
    Ok(write(db, query).await? == 1)
}

#[derive(Serialize, Debug)]
pub struct Problem {
    pub id: String,
    pub kind: String,
    pub subject: String,
    pub detail: Value,
    pub recorded_at: String,
    pub reported_at: Option<String>,
}

/// Problems not reported yet (all with `all`), oldest first.
pub async fn list(db: &SqlitePool, all: bool) -> Result<Vec<Problem>> {
    let rows: Vec<(String, String, String, String, String, Option<String>)> = sqlx::query_as(
        "SELECT id, kind, subject, detail, recorded_at, reported_at FROM problems
         WHERE ? OR reported_at IS NULL ORDER BY recorded_at, id",
    )
    .bind(all)
    .fetch_all(db)
    .await?;
    rows.into_iter()
        .map(|(id, kind, subject, detail, recorded_at, reported_at)| {
            Ok(Problem { id, kind, subject, detail: serde_json::from_str(&detail)?, recorded_at, reported_at })
        })
        .collect()
}

/// Mark a problem as reported to the operator.
pub async fn ack(db: &SqlitePool, id: &str, now: DateTime<Utc>) -> Result<bool> {
    let query = sqlx::query("UPDATE problems SET reported_at = ? WHERE id = ? AND reported_at IS NULL")
        .bind(stamp(now))
        .bind(id);
    Ok(write(db, query).await? == 1)
}
