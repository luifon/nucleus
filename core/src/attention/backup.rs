//! Dated copies of the homelab ledger and their restore (ADR-051, "One
//! list on the homelab").
//!
//! The homelab job writes a consistent copy (`VACUUM INTO`) into
//! `backups/` next to the database every hour, and keeps the newest hourly
//! copies and the newest copy of each of the newest days.
//! `needs-me restore --from <copy>` replaces the ledger's rows with the
//! copy's rows; `--dry-run` only checks and compares.
use super::files::{private_dir, sync_dir};
use anyhow::{bail, ensure, Context, Result};
use chrono::{DateTime, NaiveDateTime, TimeDelta, Utc};
use serde::Serialize;
use sqlx::SqlitePool;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

const PREFIX: &str = "attention-";
const PRE_RESTORE: &str = "attention-pre-restore-";
const TIME_FORMAT: &str = "%Y%m%dT%H%M%SZ";

/// `backups/` next to the database file.
pub fn backup_dir(db_path: &Path) -> PathBuf {
    db_path.parent().map(|p| p.join("backups")).unwrap_or_else(|| PathBuf::from("backups"))
}

/// The lock file the homelab job holds while it runs, next to the database.
pub fn job_lock_path(db_path: &Path) -> PathBuf {
    let name = db_path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    db_path.with_file_name(format!(".{name}.job.lock"))
}

/// An exclusive lock on the job lock file, held until dropped.
pub struct JobLock(#[allow(dead_code)] std::fs::File);

/// Take the job lock without waiting; `Ok(None)` when another process (the
/// running job, or a restore) holds it.
pub fn try_job_lock(db_path: &Path) -> Result<Option<JobLock>> {
    let path = job_lock_path(db_path);
    let mut options = std::fs::OpenOptions::new();
    options.read(true).write(true).create(true).truncate(false);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let file = options.open(&path).with_context(|| format!("opening {}", path.display()))?;
    match rustix::fs::flock(&file, rustix::fs::FlockOperation::NonBlockingLockExclusive) {
        Ok(()) => Ok(Some(JobLock(file))),
        Err(e) if e == rustix::io::Errno::WOULDBLOCK => Ok(None),
        Err(e) => Err(std::io::Error::from(e)).with_context(|| format!("locking {}", path.display())),
    }
}

/// The time of a scheduled copy from its name, or `None` for other files
/// (temporary files, copies made before a restore).
fn copy_time(name: &str) -> Option<DateTime<Utc>> {
    if name.starts_with(PRE_RESTORE) {
        return None;
    }
    let stamp = name.strip_prefix(PREFIX)?.strip_suffix(".db")?;
    NaiveDateTime::parse_from_str(stamp, TIME_FORMAT).ok().map(|t| t.and_utc())
}

/// Whether `path` looks like a whole copy this program wrote: a regular file
/// (not a link or a folder) with SQLite's header, whose size is exactly the
/// page size times the page count that the header states (the count is
/// valid: `VACUUM INTO` writes it, and its version number at offset 92
/// equals the change counter at offset 24). An empty, truncated or extended
/// file, or a folder with a copy's name, does not count as a backup, so it
/// can neither stop new copies nor take a kept place.
fn is_copy(path: &Path) -> bool {
    let Ok(meta) = std::fs::symlink_metadata(path) else { return false };
    if !meta.file_type().is_file() || meta.len() < 512 {
        return false;
    }
    let mut header = [0u8; 100];
    let read = std::fs::File::open(path).and_then(|mut f| std::io::Read::read_exact(&mut f, &mut header));
    if read.is_err() || &header[..16] != b"SQLite format 3\0" {
        return false;
    }
    let word = |at: usize| u32::from_be_bytes([header[at], header[at + 1], header[at + 2], header[at + 3]]);
    // Page size: two bytes at offset 16; the value 1 means 65536.
    let page_size = match u16::from_be_bytes([header[16], header[17]]) {
        1 => 65_536u64,
        n => u64::from(n),
    };
    let pages = u64::from(word(28));
    page_size >= 512 && pages >= 1 && word(24) == word(92) && meta.len() == page_size * pages
}

/// Whether the copy at `path` passes [`is_copy`] and SQLite's integrity
/// check (opened read-only; a copy written by `VACUUM INTO` has no
/// write-ahead log, so the read creates no file). A copy whose pages were
/// damaged after it was written fails here even when its size is right.
pub fn is_good_copy(path: &Path) -> bool {
    if !is_copy(path) {
        return false;
    }
    let flags = rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX;
    let Ok(conn) = rusqlite::Connection::open_with_flags(path, flags) else { return false };
    let checked: rusqlite::Result<Vec<String>> = conn
        .prepare("PRAGMA integrity_check")
        .and_then(|mut statement| statement.query_map([], |row| row.get(0))?.collect());
    matches!(checked.as_deref(), Ok([only]) if only == "ok")
}

/// Rename a scheduled copy that fails [`is_good_copy`] to `<name>.corrupt`,
/// so it neither counts as a backup nor takes a kept place, and stays for
/// inspection.
fn set_aside(path: &Path) -> Result<PathBuf> {
    let aside = path.with_file_name(format!(
        "{}.corrupt",
        path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default()
    ));
    std::fs::rename(path, &aside).with_context(|| format!("setting aside the damaged copy {}", path.display()))?;
    if let Some(dir) = path.parent() {
        sync_dir(dir)?;
    }
    Ok(aside)
}

/// Scheduled copies in `dir`, newest first. Only names of scheduled copies
/// whose file passes [`is_copy`] (the integrity check is done where a copy
/// is counted: [`due`] and [`prune`]).
pub fn copies(dir: &Path) -> Result<Vec<(DateTime<Utc>, PathBuf)>> {
    let entries = match std::fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(e).with_context(|| format!("reading {}", dir.display())),
    };
    let mut found = Vec::new();
    for entry in entries {
        let entry = entry?;
        if let Some(time) = entry.file_name().to_str().and_then(copy_time) {
            if is_copy(&entry.path()) {
                found.push((time, entry.path()));
            }
        }
    }
    found.sort_by(|a, b| b.0.cmp(&a.0));
    Ok(found)
}

/// Write a consistent copy of the ledger as `<dir>/<prefix><time>.db`
/// (mode 0600, synced to disk before it gets its name).
async fn write_copy(db: &SqlitePool, dir: &Path, prefix: &str, now: DateTime<Utc>) -> Result<PathBuf> {
    private_dir(dir)?;
    // A copy before a restore carries microseconds, so two restores in one
    // second keep both copies.
    let stamp = if prefix == PRE_RESTORE { now.format("%Y%m%dT%H%M%S%6fZ") } else { now.format(TIME_FORMAT) };
    let target = dir.join(format!("{prefix}{stamp}.db"));
    ensure!(!target.exists(), "{} exists already", target.display());
    let temp = dir.join(format!(".{prefix}{}.tmp", std::process::id()));
    match std::fs::remove_file(&temp) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(e.into()),
    }
    let temp_text = temp.to_str().context("the backup folder's path must be UTF-8")?;
    sqlx::query("VACUUM INTO ?").bind(temp_text).execute(db).await.context("copying the ledger")?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&temp, std::fs::Permissions::from_mode(0o600))?;
    }
    std::fs::File::open(&temp)?.sync_all()?;
    // A copy gets its name only after the integrity check passes.
    if !is_good_copy(&temp) {
        let _ = std::fs::remove_file(&temp);
        bail!("the new copy fails SQLite's integrity check; no copy was written");
    }
    std::fs::rename(&temp, &target)?;
    sync_dir(dir)?;
    Ok(target)
}

/// Write the scheduled copy for `now`.
pub async fn write_backup(db: &SqlitePool, dir: &Path, now: DateTime<Utc>) -> Result<PathBuf> {
    write_copy(db, dir, PREFIX, now).await
}

/// Whether a scheduled copy is due: no good copy ([`is_good_copy`]) was
/// made in the last `every`. A copy dated in the future (the clock was set
/// back) does not count, so it cannot stop new copies; neither does a copy
/// that fails the integrity check.
pub fn due(dir: &Path, now: DateTime<Utc>, every: TimeDelta) -> Result<bool> {
    Ok(!copies(dir)?.iter().any(|(time, path)| *time <= now && now - *time < every && is_good_copy(path)))
}

/// Delete scheduled copies beyond the newest `hourly_keep` good copies and
/// the newest good copy of each of the newest `daily_keep` days (UTC). The
/// newest good copy is always kept, whatever the settings. A copy that
/// fails the integrity check is renamed `<name>.corrupt` first and takes no
/// kept place. Copies made before a restore, and files that are not copies
/// ([`is_copy`]), are never deleted. Returns the deleted paths.
pub fn prune(dir: &Path, hourly_keep: usize, daily_keep: usize) -> Result<Vec<PathBuf>> {
    let mut all = Vec::new();
    for (time, path) in copies(dir)? {
        if is_good_copy(&path) {
            all.push((time, path));
        } else {
            set_aside(&path)?;
        }
    }
    let mut keep: std::collections::HashSet<PathBuf> =
        all.iter().take(hourly_keep.max(1)).map(|(_, p)| p.clone()).collect();
    let mut days: BTreeMap<chrono::NaiveDate, &PathBuf> = BTreeMap::new();
    for (time, path) in &all {
        // Newest first, so the first copy seen for a day is its newest.
        days.entry(time.date_naive()).or_insert(path);
    }
    for (_, path) in days.iter().rev().take(daily_keep) {
        keep.insert((*path).clone());
    }
    let mut deleted = Vec::new();
    for (_, path) in all {
        if !keep.contains(&path) {
            std::fs::remove_file(&path).with_context(|| format!("deleting the old copy {}", path.display()))?;
            deleted.push(path);
        }
    }
    if !deleted.is_empty() {
        sync_dir(dir)?;
    }
    Ok(deleted)
}

/// Every table and its columns (`name type notnull default pk`), and the
/// foreign keys, for the schema comparison.
async fn schema(db: &SqlitePool) -> Result<BTreeMap<String, Vec<String>>> {
    let tables: Vec<String> = sqlx::query_scalar(
        "SELECT name FROM sqlite_master WHERE type='table' AND name NOT LIKE 'sqlite_%' ORDER BY name",
    )
    .fetch_all(db)
    .await?;
    let mut out = BTreeMap::new();
    for table in tables {
        let mut lines: Vec<String> = sqlx::query_as::<_, (String, String, i64, Option<String>, i64)>(
            "SELECT name, type, \"notnull\", dflt_value, pk FROM pragma_table_xinfo(?) ORDER BY cid",
        )
        .bind(&table)
        .fetch_all(db)
        .await?
        .into_iter()
        .map(|(name, ty, notnull, default, pk)| format!("column {name} {ty} {notnull} {} {pk}", default.unwrap_or_default()))
        .collect();
        let keys: Vec<(String, String, String)> =
            sqlx::query_as(r#"SELECT "table", "from", "to" FROM pragma_foreign_key_list(?) ORDER BY id, seq"#)
                .bind(&table)
                .fetch_all(db)
                .await?;
        lines.extend(keys.into_iter().map(|(to, from, col)| format!("foreign key {from} -> {to}({col})")));
        out.insert(table, lines);
    }
    Ok(out)
}

/// Tables whose current rows a restore keeps, adding the copy's rows that
/// are not there (`INSERT OR IGNORE`).
const KEPT_ON_RESTORE: &[&str] = &["operations", "problems"];

/// Tables whose rows a restore replaces (or, for [`KEPT_ON_RESTORE`],
/// adds to): every table except the migration record.
async fn data_tables(db: &SqlitePool) -> Result<Vec<String>> {
    Ok(sqlx::query_scalar(
        "SELECT name FROM sqlite_master WHERE type='table' AND name NOT LIKE 'sqlite_%'
           AND name <> 'schema_migrations' ORDER BY name",
    )
    .fetch_all(db)
    .await?)
}

async fn counts(db: &SqlitePool) -> Result<BTreeMap<String, i64>> {
    let mut found = BTreeMap::new();
    for table in data_tables(db).await? {
        let count: i64 = sqlx::query_scalar(&format!("SELECT count(*) FROM \"{}\"", table.replace('"', "\"\"")))
            .fetch_one(db)
            .await?;
        found.insert(table, count);
    }
    Ok(found)
}

async fn open_items(db: &SqlitePool) -> Result<i64> {
    Ok(sqlx::query_scalar(
        "SELECT count(*) FROM attention_items WHERE owner='operator' AND status NOT IN ('completed','cancelled')",
    )
    .fetch_one(db)
    .await?)
}

#[derive(Serialize, Debug)]
pub struct RestoreReport {
    pub from: String,
    /// The SHA-256 of the copy's bytes that were checked (and, in a real
    /// run, restored). A real run is confirmed with this value.
    pub sha256: String,
    pub dry_run: bool,
    /// Row counts per table: the ledger now, and the copy.
    pub current: BTreeMap<String, i64>,
    pub copy: BTreeMap<String, i64>,
    /// Open tasks in each (what the list shows).
    pub current_open_items: i64,
    pub copy_open_items: i64,
    /// Tasks of the ledger that the copy does not have: the restore removes
    /// them (they stay in the copy saved before the restore).
    pub removed_items: Vec<RemovedItem>,
    /// Tasks of the copy that the ledger does not have: the restore brings
    /// them back.
    pub returned_items: i64,
    /// The copy of the state before the restore (not written in a dry run).
    pub saved_before_restore: Option<String>,
    pub restored: bool,
}

#[derive(Serialize, Debug, sqlx::FromRow)]
pub struct RemovedItem {
    pub id: String,
    pub title: String,
    pub status: String,
}

/// Check the copy at `path` against the ledger: SQLite's integrity and
/// foreign-key checks, and the same tables with the same columns and
/// foreign keys (which also means the same schema version's shape).
async fn check_copy(db: &SqlitePool, path: &Path) -> Result<(BTreeMap<String, i64>, i64)> {
    let copy = crate::db::open_immutable(path)
        .await
        .with_context(|| format!("opening the copy {}", path.display()))?;
    let checked = async {
        let integrity: String = sqlx::query_scalar("PRAGMA integrity_check").fetch_one(&copy).await?;
        ensure!(integrity == "ok", "the copy fails SQLite's integrity check: {integrity}");
        let broken: Vec<(String,)> = sqlx::query_as("SELECT \"table\" FROM pragma_foreign_key_check")
            .fetch_all(&copy)
            .await?;
        ensure!(broken.is_empty(), "the copy has rows whose foreign key has no parent in {:?}", broken);
        let (ours, theirs) = (schema(db).await?, schema(&copy).await?);
        if ours != theirs {
            let mut differences = Vec::new();
            for table in ours.keys().chain(theirs.keys()).collect::<std::collections::BTreeSet<_>>() {
                match (ours.get(table), theirs.get(table)) {
                    (Some(_), None) => differences.push(format!("{table}: missing in the copy")),
                    (None, Some(_)) => differences.push(format!("{table}: only in the copy")),
                    (Some(a), Some(b)) if a != b => differences.push(format!("{table}: the ledger has {a:?}, the copy {b:?}")),
                    _ => {}
                }
            }
            bail!("the copy's schema differs from the ledger's: {}", differences.join("; "));
        }
        let versions = |db: &SqlitePool| {
            let db = db.clone();
            async move {
                sqlx::query_scalar::<_, i64>("SELECT version FROM schema_migrations ORDER BY version")
                    .fetch_all(&db)
                    .await
            }
        };
        let (ours, theirs) = (versions(db).await?, versions(&copy).await?);
        let program = super::SCHEMA.versions();
        ensure!(
            ours == program,
            "the list has the migration versions {ours:?}, this program {program:?}; run any other needs-me command once to migrate it, then check the restore again"
        );
        ensure!(ours == theirs, "the copy has the migration versions {theirs:?}, the ledger {ours:?}");
        Ok::<_, anyhow::Error>((counts(&copy).await?, open_items(&copy).await?))
    }
    .await;
    copy.close().await;
    checked
}

/// Replace the ledger's rows with those of the copy `from`.
///
/// The copy is first copied to a private file in `backups`, and only that
/// file is checked and read, so the named file cannot change between the
/// check and the restore. Refused while the homelab job holds its lock
/// (unless `while_job_runs`); the lock is held during the restore, so the
/// job cannot start in the middle. The ledger must already have this
/// program's migration versions (a restore never migrates). The restore
/// takes the ledger's write lock first, then saves the current state as
/// `<backups>/attention-pre-restore-<time>.db` from another connection
/// (readers are not blocked by the write lock), then replaces every table's
/// rows, checks the foreign keys and commits: a write by another program
/// waits for the lock and lands after the restore, never between the saved
/// copy and the restore.
///
/// A dry run does all of this except saving the state, and rolls back
/// instead of committing: every constraint of the ledger (unique indexes,
/// CHECKs, triggers, foreign keys) is checked exactly as in the real run.
/// The `needs-me restore` command asks for a confirmation that names the
/// copy before a real run.
pub async fn restore(
    db: &SqlitePool,
    db_path: &Path,
    from: &Path,
    backups: &Path,
    dry_run: bool,
    while_job_runs: bool,
) -> Result<RestoreReport> {
    restore_checked(db, db_path, from, backups, dry_run, None, while_job_runs).await
}

/// The restore of `needs-me restore` (review 5, finding 11): a real run
/// must name, with `confirm_sha256`, the SHA-256 that the dry run reported
/// for the copy. The digest is computed over the bytes staged for this run,
/// which are the bytes checked and restored, so a file replaced after the
/// dry run is refused before anything changes.
pub async fn restore_confirmed(
    db: &SqlitePool,
    db_path: &Path,
    from: &Path,
    backups: &Path,
    confirm_sha256: &str,
    while_job_runs: bool,
) -> Result<RestoreReport> {
    restore_checked(db, db_path, from, backups, false, Some(confirm_sha256), while_job_runs).await
}

#[allow(clippy::too_many_arguments)]
async fn restore_checked(
    db: &SqlitePool,
    db_path: &Path,
    from: &Path,
    backups: &Path,
    dry_run: bool,
    expected: Option<&str>,
    while_job_runs: bool,
) -> Result<RestoreReport> {
    ensure!(from.is_file(), "no copy at {}", from.display());
    let lock = try_job_lock(db_path)?;
    if lock.is_none() && !while_job_runs {
        bail!(
            "the homelab job is running (it holds {}); stop it first, or pass --while-job-runs",
            job_lock_path(db_path).display()
        );
    }
    private_dir(backups)?;
    let staged = backups.join(format!(".restore-source-{}.db", std::process::id()));
    std::fs::copy(from, &staged).with_context(|| format!("copying {}", from.display()))?;
    let result = async {
        let sha256 = file_sha256(&staged)?;
        if let Some(expected) = expected {
            ensure!(
                expected.eq_ignore_ascii_case(&sha256),
                "the copy {} has the SHA-256 {sha256}, not {expected} that was confirmed; it changed after the dry run. Run the dry run again and confirm what it reports",
                from.display()
            );
        }
        let mut report = restore_staged(db, from, &staged, backups, dry_run).await?;
        report.sha256 = sha256;
        Ok(report)
    }
    .await;
    let _ = std::fs::remove_file(&staged);
    drop(lock);
    result
}

/// The SHA-256 of a file's bytes, as hex.
fn file_sha256(path: &Path) -> Result<String> {
    use sha2::{Digest as _, Sha256};
    let mut file = std::fs::File::open(path).with_context(|| format!("reading {}", path.display()))?;
    let mut hasher = Sha256::new();
    std::io::copy(&mut file, &mut hasher)?;
    Ok(hasher.finalize().iter().map(|b| format!("{b:02x}")).collect())
}

async fn restore_staged(db: &SqlitePool, from: &Path, staged: &Path, backups: &Path, dry_run: bool) -> Result<RestoreReport> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(staged, std::fs::Permissions::from_mode(0o600))?;
    }
    let (copy_counts, copy_open_items) = check_copy(db, staged).await?;
    let mut report = RestoreReport {
        from: from.display().to_string(),
        sha256: String::new(),
        dry_run,
        current: counts(db).await?,
        copy: copy_counts,
        current_open_items: open_items(db).await?,
        copy_open_items,
        removed_items: Vec::new(),
        returned_items: 0,
        saved_before_restore: None,
        restored: false,
    };
    let path = staged.to_str().context("the backup folder's path must be UTF-8")?;
    let mut conn = db.acquire().await?;
    sqlx::query("ATTACH DATABASE ? AS restore_source").bind(path).execute(&mut *conn).await?;
    let result = async {
        sqlx::query("BEGIN IMMEDIATE").execute(&mut *conn).await?;
        let copied = async {
            report.removed_items = sqlx::query_as(
                "SELECT id, title, status FROM main.attention_items
                 WHERE id NOT IN (SELECT id FROM restore_source.attention_items) ORDER BY created_at, id",
            )
            .fetch_all(&mut *conn)
            .await?;
            report.returned_items = sqlx::query_scalar(
                "SELECT count(*) FROM restore_source.attention_items
                 WHERE id NOT IN (SELECT id FROM main.attention_items)",
            )
            .fetch_one(&mut *conn)
            .await?;
            let saved = if dry_run { None } else { Some(write_copy(db, backups, PRE_RESTORE, Utc::now()).await?) };
            sqlx::query("PRAGMA defer_foreign_keys = ON").execute(&mut *conn).await?;
            for table in data_tables(db).await? {
                let quoted = table.replace('"', "\"\"");
                let columns: Vec<String> = sqlx::query_scalar("SELECT name FROM pragma_table_info(?) ORDER BY cid")
                    .bind(&table)
                    .fetch_all(&mut *conn)
                    .await?;
                let list = columns.iter().map(|c| format!("\"{}\"", c.replace('"', "\"\""))).collect::<Vec<_>>().join(",");
                if KEPT_ON_RESTORE.contains(&table.as_str()) {
                    // The list's own records stay: an operation applied
                    // after the copy keeps its record, so the same id sent
                    // again returns its stored result instead of applying
                    // again; problems stay until reported.
                    sqlx::query(&format!(
                        "INSERT OR IGNORE INTO main.\"{quoted}\" ({list}) SELECT {list} FROM restore_source.\"{quoted}\""
                    ))
                    .execute(&mut *conn)
                    .await?;
                    continue;
                }
                sqlx::query(&format!("DELETE FROM main.\"{quoted}\"")).execute(&mut *conn).await?;
                sqlx::query(&format!(
                    "INSERT INTO main.\"{quoted}\" ({list}) SELECT {list} FROM restore_source.\"{quoted}\""
                ))
                .execute(&mut *conn)
                .await?;
            }
            // The deferred foreign keys are checked at COMMIT; a dry run
            // checks them here, as it rolls back.
            let broken = sqlx::query("PRAGMA main.foreign_key_check").fetch_all(&mut *conn).await?;
            ensure!(broken.is_empty(), "the restored rows break {} foreign key reference(s)", broken.len());
            Ok::<_, anyhow::Error>(saved)
        }
        .await;
        match copied {
            Ok(saved) if dry_run => {
                sqlx::query("ROLLBACK").execute(&mut *conn).await?;
                Ok(saved)
            }
            Ok(saved) => {
                sqlx::query("COMMIT").execute(&mut *conn).await?;
                Ok(saved)
            }
            Err(e) => {
                let _ = sqlx::query("ROLLBACK").execute(&mut *conn).await;
                Err(e)
            }
        }
    }
    .await;
    let detached = sqlx::query("DETACH DATABASE restore_source").execute(&mut *conn).await;
    drop(conn);
    let saved = result?;
    if dry_run {
        return Ok(report);
    }
    report.saved_before_restore = saved.map(|s| s.display().to_string());
    if let Err(e) = detached {
        bail!("the restore is committed, but detaching the copy failed: {e}");
    }
    report.current = counts(db).await?;
    report.current_open_items = open_items(db).await?;
    report.restored = true;
    Ok(report)
}
