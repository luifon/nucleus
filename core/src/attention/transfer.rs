//! Moving the list between machines (ADR-051, "Cutover and the way back").
//!
//! `needs-me export --from <ledger> --to <new file>` copies a ledger for a
//! move. The procedures run it only after every writer is stopped and no
//! process has the ledger's files open (`lsof`):
//!
//! 1. in WAL mode it moves the log's committed pages into the database file
//!    (`wal_checkpoint(TRUNCATE)`, best effort);
//! 2. it takes the ledger's write lock (`BEGIN EXCLUSIVE` in WAL mode,
//!    `BEGIN IMMEDIATE` with a rollback journal). When a writer holds the
//!    lock, the export fails: a writer is still running;
//! 3. while it holds the lock, a second connection writes a consistent copy
//!    (`VACUUM INTO` a temporary name, synced, linked to the final name,
//!    which must not exist);
//! 4. it computes the digest of every table of the copy and of the ledger
//!    inside the locked transaction, and fails when they differ.
//!
//! The export does not change the ledger. The procedures compare the old
//! ledger with the new list by [`compare`] or by the digests of both files
//! (row count and SHA-256 of every table) before any writer starts again.
use super::snapshot::{self, Digest};
use anyhow::{bail, ensure, Context, Result};
use serde::Serialize;
use sqlx::sqlite::{SqliteConnectOptions, SqlitePoolOptions};
use std::path::Path;

/// What an export did.
#[derive(Serialize, Debug)]
pub struct Exported {
    pub from: String,
    pub copy: String,
    /// The ledger's journal mode and the lock that was held.
    pub journal_mode: String,
    pub lock: String,
    /// The digest of every table of the copy; equal to the ledger's under
    /// the lock.
    pub digest: Digest,
}

/// See the module text. `target` must not exist; its folder must.
pub async fn export(source: &Path, target: &Path) -> Result<Exported> {
    ensure!(source.is_file(), "no ledger at {}", source.display());
    ensure!(!target.exists(), "{} exists already; name a new file", target.display());
    let folder = target.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or(Path::new("."));
    ensure!(folder.is_dir(), "the folder {} does not exist", folder.display());
    // The restore gate and the schema fence, as for every store.
    crate::db::admit(source).await?;
    let opts = SqliteConnectOptions::new()
        .filename(source)
        .create_if_missing(false)
        .busy_timeout(std::time::Duration::from_secs(3));
    let pool = SqlitePoolOptions::new().max_connections(2).connect_with(opts).await
        .with_context(|| format!("opening {}", source.display()))?;
    let result = export_with(&pool, source, target, folder).await;
    pool.close().await;
    result
}

async fn export_with(pool: &sqlx::SqlitePool, source: &Path, target: &Path, folder: &Path) -> Result<Exported> {
    let mut lock = pool.acquire().await?;
    let journal_mode: String = sqlx::query_scalar("PRAGMA journal_mode").fetch_one(&mut *lock).await?;
    if journal_mode.eq_ignore_ascii_case("wal") {
        // Best effort: a reader can keep part of the log; the copy below
        // reads the committed state either way.
        let _ = sqlx::query("PRAGMA wal_checkpoint(TRUNCATE)").execute(&mut *lock).await;
    }
    // In WAL mode EXCLUSIVE blocks the other writers and not the readers;
    // in a rollback journal it would block the copy's reads too, so
    // IMMEDIATE (which blocks the other writers) is used there.
    let begin = if journal_mode.eq_ignore_ascii_case("wal") { "BEGIN EXCLUSIVE" } else { "BEGIN IMMEDIATE" };
    if let Err(e) = sqlx::query(begin).execute(&mut *lock).await {
        bail!("cannot take the write lock of {} ({e}); a writer is still running. Stop it and export again", source.display());
    }
    // A read in the locked transaction, so the digest below and the copy
    // see the same committed state.
    let result = async {
        let temp = folder.join(format!(".{}.{}.tmp", target.file_name().and_then(|n| n.to_str()).unwrap_or("copy"), std::process::id()));
        let _ = std::fs::remove_file(&temp);
        let temp_text = temp.to_str().context("the target folder's path must be UTF-8")?;
        sqlx::query("VACUUM INTO ?").bind(temp_text).execute(pool).await.context("copying the ledger")?;
        let made = async {
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                std::fs::set_permissions(&temp, std::fs::Permissions::from_mode(0o600))?;
            }
            std::fs::File::open(&temp)?.sync_all()?;
            std::fs::hard_link(&temp, target).with_context(|| format!("naming {}", target.display()))?;
            Ok::<_, anyhow::Error>(())
        }
        .await;
        let _ = std::fs::remove_file(&temp);
        made?;
        super::files::sync_dir(folder)?;
        let copy = crate::db::open_for_reading(target).await?;
        let copied = snapshot::digest(&copy, None).await;
        copy.close().await;
        let copied = copied?;
        let live = snapshot::digest_in(&mut lock, None, None).await?;
        ensure!(
            live == copied,
            "the copy differs from the ledger under the lock; the copy {} is not usable",
            target.display()
        );
        Ok::<_, anyhow::Error>(copied)
    }
    .await;
    // The transaction wrote nothing; it only held the lock.
    let _ = sqlx::query("ROLLBACK").execute(&mut *lock).await;
    let digest = result?;
    Ok(Exported {
        from: source.display().to_string(),
        copy: target.display().to_string(),
        journal_mode,
        lock: begin.trim_start_matches("BEGIN ").to_owned(),
        digest,
    })
}

/// The result of [`compare`].
#[derive(Serialize, Debug)]
pub struct Comparison {
    pub same: bool,
    /// The tables whose rows differ, with both digests.
    pub different: Vec<String>,
    pub reference: Digest,
    pub ledger: Digest,
}

/// Compare `ledger` with the reference copy `reference`, table by table,
/// over the reference's tables and columns (so a ledger migrated after the
/// copy compares equal when its rows are the same).
pub async fn compare(ledger: &Path, reference: &Path) -> Result<Comparison> {
    ensure!(ledger.is_file(), "no file at {}", ledger.display());
    ensure!(reference.is_file(), "no file at {}", reference.display());
    let reference_db = crate::db::open_for_reading(reference).await?;
    let wanted = snapshot::digest(&reference_db, None).await;
    reference_db.close().await;
    let wanted = wanted?;
    let columns: std::collections::BTreeMap<String, Vec<String>> =
        wanted.tables.iter().map(|(name, table)| (name.clone(), table.columns.clone())).collect();
    let ledger_db = crate::db::open_for_reading(ledger).await?;
    let found = async {
        let mut conn = ledger_db.acquire().await?;
        sqlx::query("BEGIN").execute(&mut *conn).await?;
        let found = snapshot::digest_in(&mut conn, None, Some(&columns)).await;
        let _ = sqlx::query("ROLLBACK").execute(&mut *conn).await;
        found
    }
    .await;
    ledger_db.close().await;
    let found = found?;
    let different: Vec<String> = wanted
        .tables
        .iter()
        .filter(|(name, table)| found.tables.get(*name) != Some(table))
        .map(|(name, _)| name.clone())
        .collect();
    Ok(Comparison { same: different.is_empty(), different, reference: wanted, ledger: found })
}
