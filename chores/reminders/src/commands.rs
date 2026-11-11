//! Which shell commands a reminder may run (ADR-041 fix round M7).
//!
//! A reminder's condition watcher and fallback command run with `sh -c`
//! from the minute tick, outside every session sandbox, as the workspace
//! user. `memory/reminders.db` is written by sessions (they add, pause and
//! cancel reminders through the CLI), so a command stored there alone
//! proves nothing about who wrote it. The tick therefore runs a command
//! only when this store, `memory/reminder-commands.db`, records the
//! command's SHA-256 for that reminder and that kind.
//!
//! - Every session profile has this store (and its `-wal`, `-shm` and
//!   `-journal` files) in its `denyWrite` list
//!   ([`nucleus_core::sandbox::REMINDER_COMMANDS_DB_PATH`]), so no
//!   sandboxed command can add a record.
//! - The CLI records a command only for a caller at a terminal with no
//!   Claude session in its process tree
//!   ([`nucleus_core::caller::Caller::is_human_terminal`]): `reminders add
//!   --condition / --fallback-cmd` and `reminders authorize <id>`. A
//!   session, the operator's own Claude sessions included, is refused and
//!   told the command to run in a terminal.
//! - A command that is not recorded never runs: a condition counts as a
//!   broken watcher (the failure ladder alerts, a one-shot pauses), a
//!   fallback falls through to the plain failure alert. Reminders that had
//!   commands before this store existed are not recorded automatically;
//!   the operator records each with `reminders authorize <id>`.
//!
//! The store holds hashes only, never the command text.

use anyhow::{Context, Result};
use sha2::{Digest, Sha256};
use sqlx::SqlitePool;
use std::path::Path;

pub use nucleus_core::sandbox::REMINDER_COMMANDS_DB_PATH as DB_PATH;

/// The two kinds of command a reminder can run.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Condition,
    Fallback,
}

impl Kind {
    fn as_str(self) -> &'static str {
        match self {
            Kind::Condition => "condition",
            Kind::Fallback => "fallback",
        }
    }
}

pub const MIGRATIONS: &[nucleus_core::migrate::Migration] = &[nucleus_core::migrate::Migration {
    version: 1,
    name: "adr041-m7-reminder-commands",
    step: nucleus_core::migrate::Step::Sql(
        "CREATE TABLE IF NOT EXISTS authorized (
            reminder_id INTEGER NOT NULL,
            kind        TEXT NOT NULL CHECK (kind IN ('condition', 'fallback')),
            sha256      TEXT NOT NULL,
            created_at  TEXT NOT NULL,
            PRIMARY KEY (reminder_id, kind)
        )",
    ),
}];

pub const SCHEMA: nucleus_core::migrate::Schema = nucleus_core::migrate::Schema { db: DB_PATH, migrations: MIGRATIONS };

/// Open (create) the store under `workspace_root`.
pub async fn open(workspace_root: &Path) -> Result<SqlitePool> {
    let path = workspace_root.join(DB_PATH);
    let pool = nucleus_core::db::open(&path).await.with_context(|| format!("opening {}", path.display()))?;
    nucleus_core::migrate::migrate(&pool, &SCHEMA).await?;
    Ok(pool)
}

fn digest(cmd: &str) -> String {
    hex(&Sha256::digest(cmd.as_bytes()))
}

fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

/// Record `cmd` as the command of `kind` that reminder `id` may run,
/// replacing an earlier one. Callers check the caller first
/// ([`require_terminal`]).
pub async fn record(pool: &SqlitePool, id: i64, kind: Kind, cmd: &str) -> Result<()> {
    sqlx::query(
        "INSERT INTO authorized (reminder_id, kind, sha256, created_at) VALUES (?1, ?2, ?3, ?4)
         ON CONFLICT(reminder_id, kind) DO UPDATE SET sha256 = excluded.sha256, created_at = excluded.created_at",
    )
    .bind(id)
    .bind(kind.as_str())
    .bind(digest(cmd))
    .bind(chrono::Utc::now().to_rfc3339())
    .execute(pool)
    .await?;
    Ok(())
}

/// Reminder `id` may run exactly `cmd` as its command of `kind`.
pub async fn is_recorded(pool: &SqlitePool, id: i64, kind: Kind, cmd: &str) -> Result<bool> {
    let stored: Option<String> = sqlx::query_scalar("SELECT sha256 FROM authorized WHERE reminder_id = ?1 AND kind = ?2")
        .bind(id)
        .bind(kind.as_str())
        .fetch_optional(pool)
        .await?;
    Ok(stored.as_deref() == Some(digest(cmd).as_str()))
}

/// For the tick: `Ok(())` when reminder `id` may run `cmd`, else an error
/// that names the terminal command that records it. A store that cannot
/// be opened refuses too.
pub async fn check_for_run(workspace_root: &Path, id: i64, kind: Kind, cmd: &str) -> Result<()> {
    let pool = open(workspace_root).await?;
    let ok = is_recorded(&pool, id, kind, cmd).await;
    pool.close().await;
    if ok? {
        Ok(())
    } else {
        anyhow::bail!(
            "the {} command of reminder #{id} is not recorded as the operator's; run `nucleus reminders authorize {id}` in a terminal (ADR-041 M7)",
            kind.as_str()
        )
    }
}

/// Only a caller at a terminal with no Claude session in its process tree
/// may record a command that the tick runs outside the sandbox.
pub fn require_terminal(caller: &nucleus_core::caller::Caller, what: &str) -> Result<()> {
    if caller.is_human_terminal() {
        return Ok(());
    }
    anyhow::bail!(
        "{what}: a reminder command runs later outside the sandbox, so only the operator's terminal (no Claude session in the process tree) may set one (ADR-041 M7); run the same command in a terminal"
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use nucleus_core::caller::{Caller, Role};

    #[tokio::test]
    async fn only_the_recorded_command_of_that_reminder_and_kind_may_run() {
        let d = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(d.path().join("memory")).unwrap();
        let pool = open(d.path()).await.unwrap();
        record(&pool, 7, Kind::Condition, "test -f /tmp/x").await.unwrap();
        assert!(is_recorded(&pool, 7, Kind::Condition, "test -f /tmp/x").await.unwrap());
        assert!(!is_recorded(&pool, 7, Kind::Condition, "test -f /tmp/y").await.unwrap());
        assert!(!is_recorded(&pool, 7, Kind::Fallback, "test -f /tmp/x").await.unwrap());
        assert!(!is_recorded(&pool, 8, Kind::Condition, "test -f /tmp/x").await.unwrap());
        record(&pool, 7, Kind::Condition, "true").await.unwrap();
        assert!(!is_recorded(&pool, 7, Kind::Condition, "test -f /tmp/x").await.unwrap());
        pool.close().await;
        assert!(check_for_run(d.path(), 7, Kind::Condition, "true").await.is_ok());
        let e = check_for_run(d.path(), 7, Kind::Fallback, "true").await.unwrap_err().to_string();
        assert!(e.contains("reminders authorize 7"), "{e}");
        // The store holds hashes only.
        let raw = std::fs::read(d.path().join(DB_PATH)).unwrap();
        assert!(!raw.windows(5).any(|w| w == b"/tmp/"));
    }

    #[test]
    fn only_the_terminal_may_record_a_command() {
        assert!(require_terminal(&Caller::operator(), "x").is_ok());
        let in_session = Caller { in_session: true, ..Caller::operator() };
        assert!(require_terminal(&in_session, "x").is_err());
        let chat = Caller { role: Role::Chat { origin: "whatsapp".into(), chat: "dm".into() }, ..Caller::operator() };
        assert!(require_terminal(&chat, "x").is_err());
        let worker = Caller { role: Role::Worker { task_id: None }, ..Caller::operator() };
        assert!(require_terminal(&worker, "x").is_err());
        let detached = Caller { role: Role::Detached, ..Caller::operator() };
        assert!(require_terminal(&detached, "x").is_err());
    }
}
