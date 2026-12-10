//! Nucleus attribution: which agent or venue a session belongs to
//! (ADR-034). Every source is read-only; labels are copied into
//! `usage.db` and kept after the source forgets them (runs.jsonl keeps 50
//! rows per agent, venue tables keep only the current session per chat).
//!
//! Sources, lowest priority first (a later source overwrites):
//!
//! 1. venue DBs — `discord.db channel_sessions` (kept from the removed
//!    Discord bot, ADR-052, for the sessions it recorded), `whatsapp.db chat_sessions`,
//!    `jobs.db jobs`;
//! 2. `memory/logs/<agent>/runs.jsonl` (ADR-016);
//! 3. `tasks.db tasks` for runners whose session id Nucleus does not know
//!    (in [`apply`], by working folder).
//!
//! The frozen stores of removed parts (`chat.db` of the dashboard chat,
//! `session_index.db` of the session index, `reminders.db` of the
//! reminders) are no longer read (ADR-052, eleventh round). A label or
//! reminder id they gave before stays in `usage.db`, and so do the rows of
//! `reminders_meta`; a session that only they labelled shows without a
//! label when `usage.db` is built again.

use anyhow::Result;
use sqlx::SqlitePool;
use std::collections::HashMap;
use std::path::Path;

#[derive(Debug, Clone)]
pub struct Label {
    pub agent: String,
    pub source: &'static str,
}

async fn read_pairs(db: &Path, sql: &str) -> Vec<(String, String)> {
    if !db.exists() {
        return vec![];
    }
    let Ok(pool) = crate::db::open_read_only(db).await else {
        return vec![];
    };
    let rows: Vec<(Option<String>, Option<String>)> =
        sqlx::query_as(sql).fetch_all(&pool).await.unwrap_or_default();
    pool.close().await;
    rows.into_iter()
        .filter_map(|(a, b)| Some((a?, b?)))
        .filter(|(a, b)| !a.is_empty() && !b.is_empty())
        .collect()
}

/// Collect session → label from every source, priority applied.
pub async fn collect(workspace_root: &Path) -> HashMap<String, Label> {
    let mem = workspace_root.join("memory");
    let mut out: HashMap<String, Label> = HashMap::new();
    let mut put = |sid: String, agent: String, source: &'static str| {
        out.insert(sid, Label { agent, source });
    };

    for (db, sql, agent) in [
        ("discord.db", "SELECT session_id, 'x' FROM channel_sessions", "discord"),
        ("whatsapp.db", "SELECT session_id, 'x' FROM chat_sessions", "whatsapp"),
        ("jobs.db", "SELECT session_id, 'x' FROM jobs", "jobs"),
    ] {
        for (sid, _) in read_pairs(&mem.join(db), sql).await {
            put(sid, agent.to_string(), "venue-db");
        }
    }
    for (sid, agent) in crate::runlog::load_agent_map(workspace_root) {
        put(sid, agent, "run-log");
    }
    out
}

/// Write the labels onto known sessions. Labels are sticky: a session
/// absent from every source keeps its label and its reminder id.
pub async fn apply(pool: &SqlitePool, workspace_root: &Path, labels: &HashMap<String, Label>) -> Result<usize> {
    let mut tx = pool.begin().await?;
    let mut n = 0;
    for (sid, l) in labels {
        let res = sqlx::query("UPDATE sessions SET agent = ?1, label_source = ?2 WHERE session_id = ?3")
            .bind(&l.agent)
            .bind(l.source)
            .bind(sid)
            .execute(&mut *tx)
            .await?;
        n += res.rows_affected() as usize;
    }
    tx.commit().await?;

    // A run task in a runner whose session id Nucleus does not know (Codex,
    // ADR-049 C3): its Codex sessions are those in the task's working
    // folder (an item's own clone), labelled with the task's agent.
    let tasks_db = workspace_root.join("memory/tasks.db");
    if tasks_db.exists() {
        for (workdir, agent) in read_pairs(
            &tasks_db,
            "SELECT workdir, agent_label FROM tasks WHERE runner IN ('codex','opencode') AND workdir IS NOT NULL AND agent_label IS NOT NULL",
        )
        .await
        {
            let res = sqlx::query(
                "UPDATE sessions SET agent = ?1, label_source = 'task-workdir'
                  WHERE vendor IN ('codex','opencode') AND cwd = ?2 AND (agent IS NULL OR label_source = 'task-workdir')",
            )
            .bind(&agent)
            .bind(&workdir)
            .execute(pool)
            .await?;
            n += res.rows_affected() as usize;
        }
    }
    Ok(n)
}
