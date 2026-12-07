//! Moving the list between machines (ADR-051, "Cutover and the way back").
//!
//! `needs-me export --from <ledger> --to <new file>` is the only step that
//! copies a live ledger for a move:
//!
//! 1. it takes the ledger's write lock (`BEGIN EXCLUSIVE`; in WAL mode
//!    this blocks every other writer and lets readers continue). When a
//!    writer holds the lock, the export fails: a writer is still running;
//! 2. while it holds the lock, a second connection writes a consistent copy
//!    (`VACUUM INTO` a temporary name, synced, linked to the final name,
//!    which must not exist);
//! 3. it computes the digest of every table of the copy and of the ledger
//!    inside the locked transaction, and fails when they differ;
//! 4. with `--retire-source <folder>` (review 5, finding 5), still holding
//!    the lock, it moves the ledger's files (the database, `-wal`, `-shm`)
//!    into that folder and makes a folder at the ledger's path. A writer
//!    that waits for the lock then writes only into the moved file, and a
//!    program started later cannot open the old path or create a new list
//!    there: SQLite cannot open a folder. A write after the export is then
//!    found by [`compare`] of the moved file with the export.
//!
//! Without `--retire-source` the export does not change the ledger.
use super::snapshot::{self, Digest};
use anyhow::{bail, ensure, Context, Result};
use serde::Serialize;
use sqlx::sqlite::{SqliteConnectOptions, SqlitePoolOptions};
use std::path::{Path, PathBuf};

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
    /// With `--retire-source`: where the ledger's files are now, and the
    /// folder made at the ledger's path.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub retired: Option<Retired>,
}

/// The ledger's files after `--retire-source`.
#[derive(Serialize, Debug)]
pub struct Retired {
    /// The moved database file.
    pub database: String,
    /// Every file moved (the database, and `-wal` and `-shm` when they
    /// existed).
    pub moved: Vec<String>,
    /// The folder made at the ledger's path.
    pub blocked_path: String,
}

/// The ledger's file and its `-wal` and `-shm` files.
fn ledger_files(source: &Path) -> Vec<PathBuf> {
    let name = source.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    vec![source.to_owned(), source.with_file_name(format!("{name}-wal")), source.with_file_name(format!("{name}-shm"))]
}

/// Check the folder that receives the ledger's files: it exists, is on the
/// ledger's file system (a rename cannot cross it), and holds none of their
/// names.
fn check_retire_folder(source: &Path, folder: &Path) -> Result<()> {
    use std::os::unix::fs::MetadataExt;
    let meta = std::fs::symlink_metadata(folder).with_context(|| format!("reading {}", folder.display()))?;
    ensure!(meta.file_type().is_dir(), "{} is not a folder", folder.display());
    let parent = source.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or(Path::new("."));
    ensure!(
        std::fs::metadata(parent)?.dev() == meta.dev(),
        "{} is on another file system than {}; the files cannot be moved there in one step",
        folder.display(),
        source.display()
    );
    for file in ledger_files(source) {
        let moved = folder.join(file.file_name().unwrap_or_default());
        ensure!(std::fs::symlink_metadata(&moved).is_err(), "{} exists already", moved.display());
    }
    Ok(())
}

/// Move the ledger's files into `folder` and make a folder at the ledger's
/// path. On a failure the files moved so far are moved back.
fn retire_files(source: &Path, folder: &Path) -> Result<Retired> {
    let mut moved: Vec<(PathBuf, PathBuf)> = Vec::new();
    let result = (|| {
        for file in ledger_files(source) {
            if std::fs::symlink_metadata(&file).is_err() {
                continue;
            }
            let target = folder.join(file.file_name().unwrap_or_default());
            std::fs::rename(&file, &target).with_context(|| format!("moving {} to {}", file.display(), target.display()))?;
            moved.push((file, target));
        }
        std::fs::create_dir(source).with_context(|| format!("making the folder {} that blocks the old path", source.display()))?;
        super::files::give_mode(source, 0o500)?;
        Ok::<_, anyhow::Error>(())
    })();
    if let Err(e) = result {
        for (from, to) in moved.iter().rev() {
            let _ = std::fs::rename(to, from);
        }
        return Err(e);
    }
    super::files::sync_dir(folder)?;
    if let Some(parent) = source.parent().filter(|p| !p.as_os_str().is_empty()) {
        super::files::sync_dir(parent)?;
    }
    Ok(Retired {
        database: folder.join(source.file_name().unwrap_or_default()).display().to_string(),
        moved: moved.iter().map(|(_, to)| to.display().to_string()).collect(),
        blocked_path: source.display().to_string(),
    })
}

/// See the module text. `target` must not exist; its folder must.
pub async fn export(source: &Path, target: &Path) -> Result<Exported> {
    export_with_retire(source, target, None).await
}

/// See the module text. With `retire_to`, the ledger's files move into
/// that folder inside the locked step.
pub async fn export_with_retire(source: &Path, target: &Path, retire_to: Option<&Path>) -> Result<Exported> {
    ensure!(source.is_file(), "no ledger at {}", source.display());
    ensure!(!target.exists(), "{} exists already; name a new file", target.display());
    let folder = target.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or(Path::new("."));
    ensure!(folder.is_dir(), "the folder {} does not exist", folder.display());
    if let Some(retire) = retire_to {
        check_retire_folder(source, retire)?;
    }
    // The restore gate and the schema fence, as for every store.
    crate::db::admit(source).await?;
    let opts = SqliteConnectOptions::new()
        .filename(source)
        .create_if_missing(false)
        .busy_timeout(std::time::Duration::from_secs(3));
    let pool = SqlitePoolOptions::new().max_connections(2).connect_with(opts).await
        .with_context(|| format!("opening {}", source.display()))?;
    let result = export_with(&pool, source, target, folder, retire_to).await;
    pool.close().await;
    result
}

async fn export_with(
    pool: &sqlx::SqlitePool,
    source: &Path,
    target: &Path,
    folder: &Path,
    retire_to: Option<&Path>,
) -> Result<Exported> {
    let mut lock = pool.acquire().await?;
    let journal_mode: String = sqlx::query_scalar("PRAGMA journal_mode").fetch_one(&mut *lock).await?;
    if retire_to.is_some() && journal_mode.eq_ignore_ascii_case("wal") {
        // The log's committed pages go into the database file first, so the
        // moved database file holds them without its log (best effort: a
        // reader can keep part of the log; the moved `-wal` then has it).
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
        // Still under the lock: no other writer can commit between the
        // verified copy and the move.
        let retired = match retire_to {
            Some(retire) => Some(retire_files(source, retire)?),
            None => None,
        };
        Ok::<_, anyhow::Error>((copied, retired))
    }
    .await;
    // The transaction wrote nothing; it only held the lock.
    let _ = sqlx::query("ROLLBACK").execute(&mut *lock).await;
    let (digest, retired) = result?;
    Ok(Exported {
        from: source.display().to_string(),
        copy: target.display().to_string(),
        journal_mode,
        lock: begin.trim_start_matches("BEGIN ").to_owned(),
        digest,
        retired,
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
