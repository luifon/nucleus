//! The turn records of the venues other than WhatsApp (ADR-042 §8): one row
//! per conversational turn of the dashboard chat (`memory/chat.db`; the
//! removed Discord bot wrote the same table in `memory/discord.db`), written
//! by the venue's own code
//! when the turn ends. The agents' track record counts turns and failures.
//!
//! - `status`: `ok`, or `failed` when the turn ended in an error (the ask
//!   failed, the reply could not be stored or sent).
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
pub async fn record(pool: &SqlitePool, started_at: &str, ok: bool) -> Result<()> {
    sqlx::query("INSERT INTO venue_turns (started_at, finished_at, status) VALUES (?1, ?2, ?3)")
        .bind(started_at)
        .bind(crate::timestamp::now())
        .bind(if ok { "ok" } else { "failed" })
        .execute(pool)
        .await?;
    Ok(())
}

/// Turns and failed turns since `since` (RFC 3339).
pub async fn counts(pool: &SqlitePool, since: &str) -> Result<(i64, i64)> {
    Ok(sqlx::query_as(
        "SELECT COUNT(*), COALESCE(SUM(status = 'failed'), 0)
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
    async fn turns_are_counted_by_status() {
        let pool = sqlx::sqlite::SqlitePoolOptions::new().connect("sqlite::memory:").await.unwrap();
        sqlx::raw_sql(TABLE_SQL).execute(&pool).await.unwrap();
        record(&pool, "2026-11-01T10:00:00Z", true).await.unwrap();
        record(&pool, "2026-11-02T10:00:00Z", false).await.unwrap();
        record(&pool, "2026-11-03T10:00:00Z", true).await.unwrap();
        record(&pool, "2026-09-01T10:00:00Z", false).await.unwrap();
        assert_eq!(counts(&pool, "2026-10-12T00:00:00Z").await.unwrap(), (3, 1));
    }
}
