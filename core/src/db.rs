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
///
/// ADR-049 S4: then the role. A module that writes through its own
/// connection is refused on a node that may not write a shared database
/// (`swarm::role::NotPrimary`).
pub async fn admit(path: &Path) -> Result<()> {
    match admit_as(path, Mode::Write).await? {
        Admitted::Writable => Ok(()),
        Admitted::ReadOnly(np) => Err(anyhow::Error::new(np)),
    }
}

/// How a database is opened.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    Write,
    Read,
}

/// What the admission allows.
#[derive(Debug)]
pub enum Admitted {
    Writable,
    /// A shared database on a node that may not write it (ADR-049 S4): it
    /// opens read-only.
    ReadOnly(crate::swarm::role::NotPrimary),
}

/// The admission, in its fixed order (ADR-049 S4 "Must not change"): the
/// restore and install gate, the schema fence, then the role. The role
/// check is the one place that decides whether a shared database may be
/// written on this node (`swarm::role::shared_writes`); a per-machine
/// database and every database with `[swarm]` off are writable as before.
pub async fn admit_as(path: &Path, mode: Mode) -> Result<Admitted> {
    crate::restore_gate::admit_db(path)?;
    crate::migrate::fence_file(path).await?;
    // Only a write open asks the role (and records the write mark).
    Ok(match matches!(mode, Mode::Write).then(|| role_refusal(path)).flatten() {
        Some(np) => Admitted::ReadOnly(np),
        None => Admitted::Writable,
    })
}

/// Why the shared database at `path` may not be written here, or `None`
/// (not shared, outside a workspace, or this node may write it). A write
/// open that is allowed records the durable mark "wrote as primary in this
/// term" under the role lock first (fix round H1, `swarm::state`).
fn role_refusal(path: &Path) -> Option<crate::swarm::role::NotPrimary> {
    if !crate::swarm::shared::is_shared(path) {
        return None;
    }
    let root = crate::restore_gate::root_of_db(path)?;
    crate::swarm::state::admit_write(&root).err()
}

/// Pool options that admit every connection through the restore gate
/// (ADR-043 §4, `crate::restore_gate`): a new connection and every idle one
/// handed out again check that no restore holds the database's root, so a
/// process admitted before a restore stops writing when the gate closes.
///
/// ADR-049 S4: a pool that may write a shared database also checks the
/// role at every hand-out, so a process admitted as a writer while primary
/// is refused at its next transaction after the role changed.
fn gated(path: &Path, writes_shared: bool) -> Result<SqlitePoolOptions> {
    let Some(root) = crate::restore_gate::root_of_db(path) else { return Ok(SqlitePoolOptions::new()) };
    let check = move |root: &PathBuf| crate::restore_gate::admit(root).map_err(|e| sqlx::Error::Protocol(format!("{e:#}")));
    // ADR-049 S4: a connection of a pool that writes a shared database is
    // made query-only while this node may not write it, and writable again
    // when it may: the next write after a role change fails at once with
    // SQLite's read-only error (an error from this hook would make the pool
    // retry until its acquire timeout).
    // Fix round of S4b, F5: a hand-out that may write also records the
    // durable mark "wrote as primary in this term" (`swarm::state`), so a
    // pool reused across terms marks each term it writes in.
    let role = move |root: PathBuf| async move {
        match crate::swarm::state::admit_write(&root) {
            Ok(()) => "OFF",
            Err(np) => {
                tracing::warn!(root = %root.display(), why = %np, "db: shared database writes refused on this node");
                "ON"
            }
        }
    };
    let (r1, r2) = (root.clone(), root);
    let (path1, path2) = (path.to_path_buf(), path.to_path_buf());
    Ok(SqlitePoolOptions::new()
        .after_connect(move |conn, _| {
            let r = check(&r1);
            let root = r1.clone();
            let root2 = r1.clone();
            let p1 = path1.clone();
            Box::pin(async move {
                r?;
                if writes_shared {
                    let mode = role(root).await;
                    sqlx::query(&format!("PRAGMA query_only = {mode}")).execute(&mut *conn).await?;
                    if mode == "OFF" {
                        // Fix round of S6, N4: the write-ahead log is set
                        // only by a connection that may write; a node that
                        // may not write never puts a replica back in it.
                        sqlx::query("PRAGMA journal_mode = WAL").execute(&mut *conn).await?;
                        // Fix round of S4b, F1: a forwarded command's
                        // writes carry its request id in the same
                        // transaction.
                        if let Some((id, command)) = crate::swarm::forward::forwarded_id(&root2) {
                            if !crate::swarm::forward::is_migrating(&p1) {
                                crate::swarm::forward::record_writes(conn, &id, &command).await?;
                            }
                        }
                    }
                }
                Ok(())
            })
        })
        .before_acquire(move |conn, _| {
            let r = check(&r2);
            let root = r2.clone();
            let root2 = r2.clone();
            let p2 = path2.clone();
            Box::pin(async move {
                r?;
                if writes_shared {
                    let mode = role(root).await;
                    sqlx::query(&format!("PRAGMA query_only = {mode}")).execute(&mut *conn).await?;
                    // Fix round of S6 (L3): the tables a store created on
                    // this connection after it opened (its first use)
                    // get their request-id triggers too, before the next
                    // write.
                    if mode == "OFF" {
                        if let Some((id, command)) = crate::swarm::forward::forwarded_id(&root2) {
                            if crate::swarm::forward::is_migrating(&p2) {
                                crate::swarm::forward::drop_record_triggers(conn).await?;
                            } else {
                                crate::swarm::forward::record_writes(conn, &id, &command).await?;
                            }
                        }
                    }
                }
                Ok(true)
            })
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
///
/// ADR-049 S4: on a node that may not write a shared database
/// ([`admit_as`]), a shared database opens read-only (and query-only):
/// reads work, every write fails, and `migrate::migrate` skips its steps.
pub async fn open(path: &Path) -> Result<SqlitePool> {
    open_with_permissions(path, false).await
}

pub(crate) async fn open_private(path: &Path) -> Result<SqlitePool> {
    open_with_permissions(path, true).await
}

async fn open_with_permissions(path: &Path, private: bool) -> Result<SqlitePool> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    if let Admitted::ReadOnly(np) = admit_as(path, Mode::Write).await? {
        tracing::debug!(db = %path.display(), why = %np, "db: a shared database opens read-only on this node");
        return connect_read_only(path, true).await;
    }
    if private {
        let mut file = std::fs::OpenOptions::new();
        file.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            file.mode(0o600);
        }
        match file.open(path) {
            Ok(_) => {}
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(err) => return Err(err.into()),
        }
    }
    let shared = crate::swarm::shared::is_shared(path);
    let mut opts = SqliteConnectOptions::from_str(&format!("sqlite://{}", path.display()))?
        .create_if_missing(true)
        .foreign_keys(true)
        .busy_timeout(std::time::Duration::from_secs(5));
    // Fix round of S6, N4: a shared database's journal mode is set in
    // `gated`'s hook, only on a connection that may write it.
    if !shared || crate::restore_gate::root_of_db(path).is_none() {
        opts = opts.journal_mode(sqlx::sqlite::SqliteJournalMode::Wal);
    }
    let pool = gated(path, shared)?.connect_with(opts).await?;
    // Review H1/L5: a database in memory/ gets the policy's mode and group
    // (SQLite created it under the umask; its -wal/-shm follow its mode).
    if let Err(e) = crate::memory_files::apply_db(path) {
        tracing::warn!(db = %path.display(), err = %format!("{e:#}"), "db: the database's mode or group");
    }
    Ok(pool)
}

/// Open an EXISTING SQLite DB read-only; errors if it's missing. For DBs
/// owned by another process family (ADR-020 ownership — e.g. documents.db
/// is TS-written): `open()`'s create_if_missing would silently create an
/// empty foreign-owned DB and mask "not initialized". WAL reads from the
/// same user work; busy_timeout absorbs the owner's writes.
pub async fn open_read_only(path: &Path) -> Result<SqlitePool> {
    admit_as(path, Mode::Read).await?;
    connect_read_only(path, false).await
}

async fn connect_read_only(path: &Path, query_only: bool) -> Result<SqlitePool> {
    // swarm.db is a local WAL journal even on a worker. SQLite may
    // need to recreate its missing WAL sidecars for the first reader.
    // Shared replicas keep the SQLite read-only open flag.
    let local_wal = path.ends_with(crate::swarm::store::DB_PATH)
        && crate::swarm::state::in_wal_mode(path);
    let mut opts = SqliteConnectOptions::from_str(&format!("sqlite://{}", path.display()))?
        .read_only(!local_wal)
        .busy_timeout(std::time::Duration::from_secs(5));
    if query_only || local_wal {
        opts = opts.pragma("query_only", "ON");
    }
    let pool = gated(path, false)?.connect_with(opts).await?;
    Ok(pool)
}


#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn local_swarm_wal_reader_is_query_only_and_never_creates_a_database() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(crate::swarm::store::DB_PATH);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        assert!(open_read_only(&path).await.is_err());
        assert!(!path.exists());
        let writer = open(&path).await.unwrap();
        sqlx::query("CREATE TABLE test_wal_reader (id INTEGER)").execute(&writer).await.unwrap();
        writer.close().await;
        assert!(crate::swarm::state::in_wal_mode(&path));
        let reader = open_read_only(&path).await.unwrap();
        let query_only: i64 = sqlx::query_scalar("PRAGMA query_only").fetch_one(&reader).await.unwrap();
        assert_eq!(query_only, 1);
        assert!(sqlx::query("INSERT INTO test_wal_reader VALUES (1)").execute(&reader).await.is_err());
    }
}
