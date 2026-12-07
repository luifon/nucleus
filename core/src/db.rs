//! sqlx pool helpers. Each binary owns its own SQLite file under `nucleus/memory/`.

use anyhow::{Context, Result};
use sqlx::sqlite::{SqliteConnectOptions, SqlitePool, SqlitePoolOptions};
use std::path::Path;

/// Check the restore gate and the schema fence before opening a workspace database.
pub async fn admit(path: &Path) -> Result<()> {
    crate::restore_gate::admit_db(path)?;
    crate::migrate::fence_file(path).await
}

/// Check the restore gate even when handing out a previously opened connection.
fn gated(path: &Path) -> SqlitePoolOptions {
    let Some(root) = crate::restore_gate::root_of_db(path) else {
        return SqlitePoolOptions::new();
    };
    let check = |root: &Path| {
        crate::restore_gate::admit(root).map_err(|err| sqlx::Error::Protocol(format!("{err:#}")))
    };
    let before_connect = root.clone();
    SqlitePoolOptions::new()
        .after_connect(move |_, _| {
            let result = check(&before_connect);
            Box::pin(async move { result })
        })
        .before_acquire(move |_, _| {
            let result = check(&root);
            Box::pin(async move { result.map(|()| true) })
        })
}

/// Open (or create) a SQLite DB at `path`. Parent dirs are created if needed.
/// WAL mode + foreign keys on by default. A database under `<root>/memory/`
/// is opened only while no restore holds that root (ADR-043 §4), and a
/// registered database that a newer build migrated is refused before
/// anything is written (`crate::migrate::fence_file`).
///
/// `busy_timeout`: several independent processes share files under
/// `memory/` (the needs-you tick writes into whatsapp.db's outbound_queue while
/// the TS bot drains it; the dashboard reads everyone's DBs). SQLite's
/// default is fail-fast on a held write lock — 5s of retry absorbs any
/// realistic cross-process contention at this scale (ADR-020).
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
        if crate::restore_gate::root_of_db(path).is_none() {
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
                if crate::restore_gate::root_of_db(path).is_none() {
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
        .journal_mode(sqlx::sqlite::SqliteJournalMode::Wal)
        .busy_timeout(std::time::Duration::from_secs(5));
    let pool = gated(path).connect_with(opts).await?;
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
    admit(path).await?;
    let opts = SqliteConnectOptions::new()
        .filename(path)
        .create_if_missing(false)
        .read_only(true)
        .busy_timeout(std::time::Duration::from_secs(5));
    Ok(gated(path).connect_with(opts).await?)
}

/// A private in-memory database on one connection (a reference schema to
/// compare with); no file is opened.
pub(crate) async fn open_memory() -> Result<SqlitePool> {
    let opts = SqliteConnectOptions::new().in_memory(true).foreign_keys(true);
    Ok(SqlitePoolOptions::new().max_connections(1).connect_with(opts).await?)
}

/// Open a copy of a database that this process made itself (a snapshot
/// being prepared, a test fixture): outside the restore gate, with a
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
