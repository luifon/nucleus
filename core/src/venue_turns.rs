//! The turn records of the venues other than WhatsApp (ADR-042 §8): one row
//! per conversational turn of the Discord bot (`memory/discord.db`) and of
//! the dashboard chat (`memory/chat.db`), written by the venue's own code
//! when the turn ends. The agents' track record counts turns, failed turns
//! and ⚠️ notes from them, never from what a session says about itself.
//!
//! - `status`: `ok`, or `failed` when the turn ended in an error (the ask
//!   failed, the reply could not be stored or sent).
//! - `notes`: 1 when code added ADR-044 notes to the reply (the checked
//!   reply differs from the session's own text), else 0.
//!
//! Each venue database adds the table with its own migration
//! ([`TABLE_SQL`]); this module is the one writer and reader.

use anyhow::Result;
use sqlx::SqlitePool;

/// The table, as each venue's migration creates it.
pub const TABLE_SQL: &str = "CREATE TABLE IF NOT EXISTS venue_turns (
    id          INTEGER PRIMARY KEY AUTOINCREMENT,
    started_at  TEXT NOT NULL,
    finished_at TEXT NOT NULL,
    status      TEXT NOT NULL CHECK (status IN ('ok','failed')),
    notes       INTEGER NOT NULL DEFAULT 0
);
CREATE INDEX IF NOT EXISTS venue_turns_started ON venue_turns(started_at)";

/// Record one finished turn. `started_at` is RFC 3339.
pub async fn record(pool: &SqlitePool, started_at: &str, ok: bool, notes: bool) -> Result<()> {
    sqlx::query("INSERT INTO venue_turns (started_at, finished_at, status, notes) VALUES (?1, ?2, ?3, ?4)")
        .bind(started_at)
        .bind(crate::timestamp::now())
        .bind(if ok { "ok" } else { "failed" })
        .bind(i64::from(notes))
        .execute(pool)
        .await?;
    Ok(())
}

/// Turns, failed turns and turns with ⚠️ notes since `since` (RFC 3339).
pub async fn counts(pool: &SqlitePool, since: &str) -> Result<(i64, i64, i64)> {
    Ok(sqlx::query_as(
        "SELECT COUNT(*), COALESCE(SUM(status = 'failed'), 0), COALESCE(SUM(notes > 0), 0)
           FROM venue_turns WHERE started_at >= ?1",
    )
    .bind(since)
    .fetch_one(pool)
    .await?)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn turns_are_counted_by_status_and_notes() {
        let pool = sqlx::sqlite::SqlitePoolOptions::new().connect("sqlite::memory:").await.unwrap();
        sqlx::raw_sql(TABLE_SQL).execute(&pool).await.unwrap();
        record(&pool, "2026-11-01T10:00:00Z", true, false).await.unwrap();
        record(&pool, "2026-11-02T10:00:00Z", false, false).await.unwrap();
        record(&pool, "2026-11-03T10:00:00Z", true, true).await.unwrap();
        record(&pool, "2026-09-01T10:00:00Z", false, true).await.unwrap();
        assert_eq!(counts(&pool, "2026-10-12T00:00:00Z").await.unwrap(), (3, 1, 1));
    }
}
