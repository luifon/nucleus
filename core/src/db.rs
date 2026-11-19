//! sqlx pool helpers. Each binary owns its own SQLite file under `nucleus/memory/`.

use anyhow::Result;
use sqlx::sqlite::{SqliteConnectOptions, SqlitePool, SqlitePoolOptions};
use std::path::{Path, PathBuf};
use std::str::FromStr;

/// The one admission of a database of the workspace, before any
/// connection to it: the restore gate and the install gate (ADR-043 §4,
/// ADR-049 C1 fix round H3: this process is admitted as a writer of the
/// database's root, or refused, `restore_gate::admit_db`), then the schema
/// fence (`migrate::fence_file`: a database a newer build migrated is
/// refused). [`open`] and [`open_read_only`] call it; a module that opens a
/// database with its own connection calls it first (the deploy test
/// `r3_a_retired_node_refuses_every_moved_database` lists every such
/// module with its reason).
pub async fn admit(path: &Path) -> Result<()> {
    crate::restore_gate::admit_db(path)?;
    crate::migrate::fence_file(path).await
}

/// Pool options that admit every connection through the restore gate
/// (ADR-043 §4, `crate::restore_gate`): a new connection and every idle one
/// handed out again check that no restore holds the database's root, so a
/// process admitted before a restore stops writing when the gate closes.
fn gated(path: &Path) -> Result<SqlitePoolOptions> {
    let Some(root) = crate::restore_gate::root_of_db(path) else { return Ok(SqlitePoolOptions::new()) };
    let check = move |root: &PathBuf| crate::restore_gate::admit(root).map_err(|e| sqlx::Error::Protocol(format!("{e:#}")));
    let (r1, r2) = (root.clone(), root);
    Ok(SqlitePoolOptions::new()
        .after_connect(move |_, _| {
            let r = check(&r1);
            Box::pin(async move { r })
        })
        .before_acquire(move |_, _| {
            let r = check(&r2).map(|()| true);
            Box::pin(async move { r })
        }))
}

/// Open (or create) a SQLite DB at `path`. Parent dirs are created if needed.
/// WAL mode + foreign keys on by default. A database under `<root>/memory/`
/// is opened only while no restore holds that root (ADR-043 §4), and a
/// registered database that a newer build migrated is refused before
/// anything is written (`crate::migrate::fence_file`).
///
/// `busy_timeout`: several independent processes share files under
/// `memory/` (reminders-tick writes into whatsapp.db's outbound_queue while
/// the TS bot drains it; the dashboard reads everyone's DBs). SQLite's
/// default is fail-fast on a held write lock — 5s of retry absorbs any
/// realistic cross-process contention at this scale (ADR-020).
pub async fn open(path: &Path) -> Result<SqlitePool> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    admit(path).await?;
    let opts = SqliteConnectOptions::from_str(&format!("sqlite://{}", path.display()))?
        .create_if_missing(true)
        .journal_mode(sqlx::sqlite::SqliteJournalMode::Wal)
        .foreign_keys(true)
        .busy_timeout(std::time::Duration::from_secs(5));
    let pool = gated(path)?.connect_with(opts).await?;
    Ok(pool)
}

/// Open an EXISTING SQLite DB read-only; errors if it's missing. For DBs
/// owned by another process family (ADR-020 ownership — e.g. documents.db
/// is TS-written): `open()`'s create_if_missing would silently create an
/// empty foreign-owned DB and mask "not initialized". WAL reads from the
/// same user work; busy_timeout absorbs the owner's writes.
pub async fn open_read_only(path: &Path) -> Result<SqlitePool> {
    admit(path).await?;
    let opts = SqliteConnectOptions::from_str(&format!("sqlite://{}", path.display()))?
        .read_only(true)
        .busy_timeout(std::time::Duration::from_secs(5));
    let pool = gated(path)?.connect_with(opts).await?;
    Ok(pool)
}

