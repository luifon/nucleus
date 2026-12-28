//! sqlx pool helpers. Each binary owns its own SQLite file under `nucleus/memory/`.

use anyhow::{Context, Result};
use sqlx::sqlite::{SqliteConnectOptions, SqlitePool, SqlitePoolOptions};
use sqlx::{ConnectOptions, Connection};
use std::path::Path;
use std::time::{Duration, Instant};

/// How long a connection of [`open`] waits for a lock: SQLite's busy timeout,
/// and the wait of [`switch_to_wal`].
const BUSY_LIMIT: Duration = Duration::from_secs(5);
/// The pause between two tries of [`switch_to_wal`].
const WAL_RETRY_PAUSE: Duration = Duration::from_millis(5);

/// The checks before a workspace database is opened: the old deployment
/// state ([`crate::legacy_state`]) and the schema fence
/// (`crate::migrate::fence_file`).
pub async fn admit(path: &Path) -> Result<()> {
    crate::legacy_state::refuse_for_db(path)?;
    crate::migrate::fence_file(path).await
}

/// Open (or create) a SQLite DB at `path`. Parent dirs are created if needed.
/// WAL mode + foreign keys on by default. A database under `<root>/memory/`
/// is refused while old deployment state is present
/// ([`crate::legacy_state`]), and a registered database that a newer build
/// migrated is refused before anything is written
/// (`crate::migrate::fence_file`).
///
/// `busy_timeout` ([`BUSY_LIMIT`]): several independent processes share files
/// under `memory/` (the task, backup and vault-check jobs write into
/// whatsapp.db's outbound_queue while the TS bot drains it; the dashboard
/// reads everyone's DBs). SQLite's
/// default is fail-fast on a held write lock — 5s of retry absorbs any
/// realistic cross-process contention at this scale (ADR-020).
///
/// The timeout does not cover every case of the switch of a database to WAL
/// mode. `PRAGMA journal_mode = WAL` starts a read transaction and then
/// changes it to a write transaction. Whether SQLite waits depends on the
/// lock that the other connection holds: it waits for an exclusive lock and
/// for a reader, but when the other connection has started to write and
/// still admits readers, it refuses the change at once. Two processes that
/// create the same file at the same moment can therefore get "database is
/// locked" without a wait. The switch has its own wait ([`switch_to_wal`])
/// and runs before the pool is opened. The pool's connections set the mode
/// too; on a file that is already in WAL mode that needs no write lock.
pub async fn open(path: &Path) -> Result<SqlitePool> {
    open_with_permissions(path, false, true).await
}

pub(crate) async fn open_private(path: &Path) -> Result<SqlitePool> {
    open_with_permissions(path, true, true).await
}

/// [`open_private`] of a database that must exist: neither the file nor its
/// folder is created, so a file removed after a check is an error, not a
/// new empty database.
pub(crate) async fn open_private_existing(path: &Path) -> Result<SqlitePool> {
    open_with_permissions(path, true, false).await
}

async fn open_with_permissions(path: &Path, private: bool, create: bool) -> Result<SqlitePool> {
    if create {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
    }
    admit(path).await?;
    if private && !create {
        #[cfg(unix)]
        if crate::legacy_state::root_of_db(path).is_none() {
            use std::os::unix::fs::{MetadataExt, PermissionsExt};
            let meta = std::fs::metadata(path).with_context(|| format!("opening {}", path.display()))?;
            // SAFETY: geteuid has no preconditions.
            if meta.uid() == unsafe { libc::geteuid() } && meta.mode() & 0o077 != 0 {
                std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))?;
            }
        }
    }
    if private && create {
        let mut file = std::fs::OpenOptions::new();
        file.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            file.mode(0o600);
        }
        match file.open(path) {
            Ok(_) => {}
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {
                // An existing private database outside memory/ gets the
                // same mode as a new one, whatever created it.
                #[cfg(unix)]
                if crate::legacy_state::root_of_db(path).is_none() {
                    use std::os::unix::fs::{MetadataExt, PermissionsExt};
                    let meta = std::fs::metadata(path)?;
                    // SAFETY: geteuid has no preconditions.
                    if meta.uid() == unsafe { libc::geteuid() } && meta.mode() & 0o077 != 0 {
                        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))?;
                    }
                }
            }
            Err(err) => return Err(err.into()),
        }
    }
    // The path is passed as a file name, not through SQLite's URL parser,
    // so `%20` or `?` in a name selects that literal file.
    let opts = SqliteConnectOptions::new()
        .filename(path)
        .create_if_missing(create)
        .foreign_keys(true)
        .busy_timeout(BUSY_LIMIT);
    switch_to_wal(path, &opts, BUSY_LIMIT).await?;
    let opts = opts.journal_mode(sqlx::sqlite::SqliteJournalMode::Wal);
    let pool = SqlitePoolOptions::new().connect_with(opts).await?;
    // Review H1/L5: a database in memory/ gets the policy's mode and group
    // (SQLite created it under the umask; its -wal/-shm follow its mode).
    if let Err(e) = crate::memory_files::apply_db(path) {
        tracing::warn!(db = %path.display(), err = %format!("{e:#}"), "db: the database's mode or group");
    }
    Ok(pool)
}

/// Put the database at `path` in WAL mode, on one connection with the pool's
/// options `opts` that is closed again. While another connection holds a
/// lock (`SQLITE_BUSY`, which SQLite returns at once or after its own wait,
/// depending on that lock, see [`open`]), the statement runs again, until `limit` has passed since
/// the start; then its error is returned. A database already in WAL mode is
/// not written.
async fn switch_to_wal(path: &Path, opts: &SqliteConnectOptions, limit: Duration) -> Result<()> {
    let start = Instant::now();
    let mut conn = opts.clone().busy_timeout(limit).connect().await?;
    let mode = loop {
        let result = sqlx::query_scalar::<_, String>("PRAGMA journal_mode = WAL").fetch_one(&mut conn).await;
        match result {
            Err(e) if is_busy(&e) && start.elapsed() < limit => {
                tokio::time::sleep(WAL_RETRY_PAUSE).await;
                // SQLite may itself wait in the next try: only for the time left.
                let left = limit.saturating_sub(start.elapsed()).as_millis();
                sqlx::query(&format!("PRAGMA busy_timeout = {left}")).execute(&mut conn).await?;
            }
            other => break other,
        }
    };
    let closed = conn.close().await;
    let mode = mode.with_context(|| format!("switching {} to WAL mode", path.display()))?;
    closed?;
    anyhow::ensure!(mode.eq_ignore_ascii_case("wal"), "{} is in journal mode `{mode}`, not in WAL mode", path.display());
    Ok(())
}

/// `SQLITE_BUSY` or one of its extended codes (the low byte is the primary
/// code).
fn is_busy(e: &sqlx::Error) -> bool {
    const SQLITE_BUSY: i32 = 5;
    e.as_database_error().and_then(|d| d.code()).and_then(|c| c.parse::<i32>().ok()).is_some_and(|c| c & 0xff == SQLITE_BUSY)
}

/// Open an EXISTING SQLite DB read-only; errors if it's missing. For DBs
/// owned by another process family (ADR-020 ownership — e.g. documents.db
/// is TS-written): `open()`'s create_if_missing would silently create an
/// empty foreign-owned DB and mask "not initialized". WAL reads from the
/// same user work; busy_timeout absorbs the owner's writes.
pub async fn open_read_only(path: &Path) -> Result<SqlitePool> {
    admit(path).await?;
    let opts = SqliteConnectOptions::new()
        .filename(path)
        .create_if_missing(false)
        .read_only(true)
        .busy_timeout(std::time::Duration::from_secs(5));
    Ok(SqlitePoolOptions::new().connect_with(opts).await?)
}

/// A private in-memory database on one connection (a reference schema to
/// compare with); no file is opened.
pub(crate) async fn open_memory() -> Result<SqlitePool> {
    let opts = SqliteConnectOptions::new().in_memory(true).foreign_keys(true);
    Ok(SqlitePoolOptions::new().max_connections(1).connect_with(opts).await?)
}

/// Open a copy of a database that this process made itself (a snapshot
/// being prepared, a test fixture): without the workspace checks, with a
/// rollback journal, never created. Not for a store.
pub async fn open_own_copy(path: &Path) -> Result<SqlitePool> {
    let opts = SqliteConnectOptions::new()
        .filename(path)
        .create_if_missing(false)
        .journal_mode(sqlx::sqlite::SqliteJournalMode::Delete);
    Ok(SqlitePoolOptions::new().max_connections(1).connect_with(opts).await?)
}

/// Open any database file read-only for a comparison (`needs-me digest`):
/// immutable when it has no write-ahead log, else an ordinary read-only
/// connection that sees the log's committed pages. Never created.
pub async fn open_for_reading(path: &Path) -> Result<SqlitePool> {
    let mut wal = path.as_os_str().to_owned();
    wal.push("-wal");
    let opts = SqliteConnectOptions::new()
        .filename(path)
        .create_if_missing(false)
        .read_only(true)
        .immutable(!Path::new(&wal).exists());
    Ok(SqlitePoolOptions::new().max_connections(1).connect_with(opts).await?)
}

/// Open a published copy of a database that another program replaces by
/// rename: read-only and immutable, so SQLite creates no `-wal`, `-shm` or
/// journal file next to it and writes nothing into its folder. Errors if
/// the file is missing.
pub async fn open_immutable(path: &Path) -> Result<SqlitePool> {
    let opts = SqliteConnectOptions::new()
        .filename(path)
        .create_if_missing(false)
        .read_only(true)
        .immutable(true);
    Ok(SqlitePoolOptions::new().max_connections(1).connect_with(opts).await?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    async fn mode(pool: &SqlitePool) -> String {
        sqlx::query_scalar("PRAGMA journal_mode").fetch_one(pool).await.unwrap()
    }

    /// Several openers of one new file at the same moment, each with its
    /// own pool, like several processes that start together: all of them
    /// open it.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn concurrent_opens_of_a_new_database_all_succeed() {
        const OPENERS: usize = 6;
        let started = Instant::now();
        let t = tempfile::tempdir().unwrap();
        for round in 0..300 {
            let path = Arc::new(t.path().join(format!("{round}.db")));
            let barrier = Arc::new(tokio::sync::Barrier::new(OPENERS));
            let tasks: Vec<_> = (0..OPENERS)
                .map(|_| {
                    let (path, barrier) = (path.clone(), barrier.clone());
                    tokio::spawn(async move {
                        barrier.wait().await;
                        let pool = open(&path).await?;
                        let mode = mode(&pool).await;
                        pool.close().await;
                        anyhow::Ok(mode)
                    })
                })
                .collect();
            for task in tasks {
                match task.await.unwrap() {
                    Ok(mode) => assert_eq!(mode, "wal"),
                    Err(e) => panic!("round {round}, {} ms after the start: {e:#}", started.elapsed().as_millis()),
                }
            }
        }
    }

    #[tokio::test]
    async fn an_existing_database_in_another_mode_is_put_in_wal_mode() {
        let t = tempfile::tempdir().unwrap();
        let path = t.path().join("a.db");
        let conn = rusqlite::Connection::open(&path).unwrap();
        conn.execute_batch("PRAGMA journal_mode = DELETE; CREATE TABLE t (x); INSERT INTO t VALUES (7)").unwrap();
        drop(conn);
        let pool = open(&path).await.unwrap();
        assert_eq!(mode(&pool).await, "wal");
        let x: i64 = sqlx::query_scalar("SELECT x FROM t").fetch_one(&pool).await.unwrap();
        assert_eq!(x, 7);
        pool.close().await;
    }

    /// Another connection holds a lock for longer than the limit: the error
    /// names the file and comes after the limit. After the lock is released
    /// the switch succeeds.
    #[tokio::test(flavor = "multi_thread")]
    async fn the_switch_to_wal_ends_with_an_error_after_its_limit() {
        let t = tempfile::tempdir().unwrap();
        let path = t.path().join("held.db");
        let holder = rusqlite::Connection::open(&path).unwrap();
        holder.execute_batch("CREATE TABLE t (x)").unwrap();
        let opts = SqliteConnectOptions::new().filename(&path);
        let limit = Duration::from_millis(300);
        // IMMEDIATE: a reader is admitted, so SQLite returns BUSY at once.
        // EXCLUSIVE: SQLite itself waits first.
        for begin in ["BEGIN IMMEDIATE", "BEGIN EXCLUSIVE"] {
            holder.execute_batch(begin).unwrap();
            let start = Instant::now();
            let e = tokio::time::timeout(Duration::from_secs(30), switch_to_wal(&path, &opts, limit))
                .await
                .expect("the wait ends")
                .unwrap_err();
            let took = start.elapsed();
            assert!(took >= Duration::from_millis(250), "{begin}: {took:?}");
            assert!(is_busy(e.downcast_ref::<sqlx::Error>().unwrap()), "{begin}: {e:#}");
            assert!(e.to_string().contains("held.db"), "{begin}: {e:#}");
            holder.execute_batch("ROLLBACK").unwrap();
        }
        switch_to_wal(&path, &opts, limit).await.unwrap();
    }

    #[tokio::test]
    async fn a_database_that_must_exist_is_not_created() {
        let t = tempfile::tempdir().unwrap();
        let path = t.path().join("missing.db");
        assert!(open_private_existing(&path).await.is_err());
        assert!(!path.exists());
    }

    /// A database in memory cannot be in WAL mode, and that is no lock: the
    /// error comes at once and names the mode.
    #[tokio::test]
    async fn another_mode_is_an_error_that_names_it() {
        let opts = SqliteConnectOptions::new().in_memory(true);
        let start = Instant::now();
        let e = switch_to_wal(Path::new("m.db"), &opts, Duration::from_secs(60)).await.unwrap_err();
        assert!(e.to_string().contains("`memory`"), "{e:#}");
        assert!(start.elapsed() < Duration::from_secs(30), "it does not wait for the limit");
    }
}
