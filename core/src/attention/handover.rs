//! Moving the list between machines (ADR-051, "Cutover and the way back").
//!
//! `needs-me export --from <ledger> --to <new file> [--hand-over <note>]`
//! is the only step that copies a live ledger for a move:
//!
//! 1. it takes the ledger's write lock (`BEGIN EXCLUSIVE`; in WAL mode
//!    this blocks every other writer and lets readers continue). When a
//!    writer holds the lock, the export fails: a writer is still running;
//! 2. while it holds the lock, a second connection writes a consistent copy
//!    (`VACUUM INTO` a temporary name, synced, linked to the final name,
//!    which must not exist);
//! 3. it computes the digest of every table of the copy and of the ledger
//!    inside the locked transaction, and fails when they differ;
//! 4. with `--hand-over`, it writes the table `needs_me_handed_over` into
//!    the ledger in the same transaction and commits. From then on every
//!    change to that ledger is refused inside its own transaction
//!    ([`refuse_if_handed_over`]), the homelab job stops, and the Mac's
//!    local mode refuses to open it ([`check_file`]). A process that opened
//!    the file before the export therefore cannot add a write after the
//!    copy, whatever descriptors it holds.
//!
//! The copy has no such table: it is the list's next home.
use super::snapshot::{self, Digest};
use anyhow::{bail, ensure, Context, Result};
use chrono::Utc;
use serde::Serialize;
use sqlx::sqlite::{SqliteConnectOptions, SqlitePoolOptions};
use sqlx::{ConnectOptions, SqliteConnection};
use std::path::Path;

/// The table that marks a ledger as handed over.
pub const HANDED_OVER_TABLE: &str = "needs_me_handed_over";

/// The ledger was moved to another machine; it is kept only as a record.
#[derive(Debug, thiserror::Error)]
#[error("this copy of the list was handed over at {at} ({note}); it is no longer used and nothing was written to it. Use the list where it went (check [needs_me] in nucleus.toml on the Mac)")]
pub struct HandedOver {
    pub at: String,
    pub note: String,
}

/// Refuse inside a write transaction when the ledger was handed over.
pub async fn refuse_if_handed_over(conn: &mut SqliteConnection) -> Result<()> {
    let exists: Option<String> = sqlx::query_scalar("SELECT name FROM sqlite_master WHERE type = 'table' AND name = ?")
        .bind(HANDED_OVER_TABLE)
        .fetch_optional(&mut *conn)
        .await?;
    if exists.is_none() {
        return Ok(());
    }
    let row: Option<(String, String)> = sqlx::query_as(&format!("SELECT at, note FROM {HANDED_OVER_TABLE} LIMIT 1"))
        .fetch_optional(&mut *conn)
        .await?;
    let (at, note) = row.unwrap_or_else(|| ("an unknown time".into(), "no note".into()));
    Err(HandedOver { at, note }.into())
}

/// Refuse a ledger file that was handed over, before it is opened for
/// writing: read without writing anything (as the schema fence reads).
pub async fn check_file(path: &Path) -> Result<()> {
    if !path.is_file() {
        return Ok(());
    }
    let mut wal = path.as_os_str().to_owned();
    wal.push("-wal");
    let opts = SqliteConnectOptions::new()
        .filename(path)
        .read_only(true)
        .immutable(!Path::new(&wal).exists())
        .create_if_missing(false)
        .busy_timeout(std::time::Duration::from_secs(5));
    let mut conn = opts.connect().await.with_context(|| format!("reading {}", path.display()))?;
    let result = refuse_if_handed_over(&mut conn).await;
    let _ = sqlx::Connection::close(conn).await;
    result
}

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
    /// Set with `--hand-over`.
    pub handed_over_at: Option<String>,
}

/// See the module text. `target` must not exist; its folder must.
pub async fn export(source: &Path, target: &Path, hand_over: Option<&str>) -> Result<Exported> {
    ensure!(source.is_file(), "no ledger at {}", source.display());
    ensure!(!target.exists(), "{} exists already; name a new file", target.display());
    let folder = target.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or(Path::new("."));
    ensure!(folder.is_dir(), "the folder {} does not exist", folder.display());
    check_file(source).await?;
    // The restore gate and the schema fence, as for every store.
    crate::db::admit(source).await?;
    let opts = SqliteConnectOptions::new()
        .filename(source)
        .create_if_missing(false)
        .busy_timeout(std::time::Duration::from_secs(3));
    let pool = SqlitePoolOptions::new().max_connections(2).connect_with(opts).await
        .with_context(|| format!("opening {}", source.display()))?;
    let result = export_with(&pool, source, target, folder, hand_over).await;
    pool.close().await;
    result
}

async fn export_with(
    pool: &sqlx::SqlitePool,
    source: &Path,
    target: &Path,
    folder: &Path,
    hand_over: Option<&str>,
) -> Result<Exported> {
    let mut lock = pool.acquire().await?;
    let journal_mode: String = sqlx::query_scalar("PRAGMA journal_mode").fetch_one(&mut *lock).await?;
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
        super::pending::sync_dir(folder)?;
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
        let handed_over_at = match hand_over {
            Some(note) => {
                let at = Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Micros, true);
                sqlx::query(&format!("CREATE TABLE {HANDED_OVER_TABLE} (at TEXT NOT NULL, note TEXT NOT NULL)"))
                    .execute(&mut *lock)
                    .await?;
                sqlx::query(&format!("INSERT INTO {HANDED_OVER_TABLE} VALUES (?, ?)"))
                    .bind(&at)
                    .bind(note)
                    .execute(&mut *lock)
                    .await?;
                Some(at)
            }
            None => None,
        };
        Ok::<_, anyhow::Error>((copied, handed_over_at))
    }
    .await;
    let (digest, handed_over_at) = match result {
        Ok(done) => {
            sqlx::query("COMMIT").execute(&mut *lock).await.context("committing the hand-over")?;
            done
        }
        Err(e) => {
            let _ = sqlx::query("ROLLBACK").execute(&mut *lock).await;
            return Err(e);
        }
    };
    Ok(Exported {
        from: source.display().to_string(),
        copy: target.display().to_string(),
        journal_mode,
        lock: begin.trim_start_matches("BEGIN ").to_owned(),
        digest,
        handed_over_at,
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
