//! Adds kept while the homelab is not reachable (ADR-051, "One list on the
//! homelab").
//!
//! The sync folder is a hidden folder of the vault (`<vault>/.needs-me/`)
//! that Syncthing carries between the Mac and the homelab:
//!
//! - `pending/add-<UTC time>-<change id>.json`: one add each, written by
//!   the Mac before its SSH call and deleted by the Mac when the homelab
//!   confirmed that change id or refused the input. A file the Mac could
//!   not deliver stays; the homelab job applies it and deletes it.
//! - `pending/failed/`: files the homelab could not apply, each with
//!   `<name>.reason.txt`. Nothing there is overwritten.
//! - `snapshot/attention.db`: the homelab's published copy
//!   (`super::snapshot`).
//!
//! Only adds are kept. Every other write needs the homelab, so a pending
//! file never conflicts with anything: the homelab applies it once (the
//! change id and the task are written in one transaction) and the
//! repeat window of [`super::add_with`] joins an add repeated by hand.
use super::{add_with, is_refusal, NewItem, UnknownCategory};
use anyhow::{ensure, Context, Result};
use chrono::{DateTime, NaiveDateTime, TimeDelta, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sqlx::SqlitePool;
use std::ffi::OsStr;
use std::io::Write;
use std::path::{Path, PathBuf};

/// The label of the block of adds that are not on the list yet.
pub const PENDING_LABEL: &str = "pending, not yet on the list";

/// A pending file waiting longer than this on the homelab is reported once.
pub const WAITING_REPORT_AFTER: TimeDelta = TimeDelta::minutes(10);

const PREFIX: &str = "add-";
const SUFFIX: &str = ".json";
const REASON_SUFFIX: &str = ".reason.txt";
const NAME_TIME: &str = "%Y%m%dT%H%M%S";

/// The hidden sync folder.
#[derive(Clone, Debug)]
pub struct SyncDir {
    pub root: PathBuf,
}

impl SyncDir {
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self { root: root.into() }
    }
    pub fn pending(&self) -> PathBuf {
        self.root.join("pending")
    }
    pub fn failed(&self) -> PathBuf {
        self.pending().join("failed")
    }
    pub fn snapshot_dir(&self) -> PathBuf {
        self.root.join("snapshot")
    }
    pub fn snapshot(&self) -> PathBuf {
        self.snapshot_dir().join("attention.db")
    }
}

/// One kept add, as written to `pending/`.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct PendingAdd {
    /// Always 1; marks the file format.
    pub needs_me_pending: u32,
    pub change_id: String,
    /// The Mac's time when the add was kept (RFC 3339, UTC, microseconds).
    pub made_at: String,
    pub input: NewItem,
}

impl PendingAdd {
    pub fn new(input: NewItem, now: DateTime<Utc>) -> Self {
        Self {
            needs_me_pending: 1,
            change_id: uuid::Uuid::new_v4().to_string(),
            made_at: now.to_rfc3339_opts(chrono::SecondsFormat::Micros, true),
            input,
        }
    }

    pub fn made_at(&self) -> Result<DateTime<Utc>> {
        Ok(DateTime::parse_from_rfc3339(&self.made_at).context("made_at is not an RFC 3339 time")?.to_utc())
    }

    /// `add-<YYYYMMDDTHHMMSS><microseconds>Z-<change id>.json`.
    pub fn file_name(&self) -> Result<String> {
        let at = self.made_at()?;
        Ok(format!("{PREFIX}{}{:06}Z-{}{SUFFIX}", at.format(NAME_TIME), at.timestamp_subsec_micros(), self.change_id))
    }
}

/// What a name in `pending/` is.
#[derive(Debug, PartialEq, Eq)]
pub enum Kind {
    /// A file this program writes: its time and change id.
    Add { at: DateTime<Utc>, change_id: String },
    /// A Syncthing conflict copy: never applied; moved to `failed/`.
    ConflictCopy,
    /// Anything else (temporary files, other names, names that are not
    /// UTF-8): left alone.
    Other,
}

/// Classify a file name without assuming anything about its bytes.
pub fn classify(name: &OsStr) -> Kind {
    let Some(name) = name.to_str() else { return Kind::Other };
    if name.starts_with('.') || name.starts_with('~') || name.ends_with(".tmp") {
        return Kind::Other;
    }
    if name.contains(".sync-conflict-") {
        return Kind::ConflictCopy;
    }
    if !name.is_ascii() {
        return Kind::Other;
    }
    let Some(middle) = name.strip_prefix(PREFIX).and_then(|rest| rest.strip_suffix(SUFFIX)) else {
        return Kind::Other;
    };
    // 15 characters of time, 6 of microseconds, `Z`, `-`, 36 of uuid.
    if middle.len() != 15 + 6 + 2 + 36 || &middle[21..23] != "Z-" {
        return Kind::Other;
    }
    let (Ok(time), Ok(micros)) = (
        NaiveDateTime::parse_from_str(&middle[..15], NAME_TIME),
        middle[15..21].parse::<u32>(),
    ) else {
        return Kind::Other;
    };
    let Some(at) = time.and_utc().checked_add_signed(TimeDelta::microseconds(micros.into())) else {
        return Kind::Other;
    };
    let id = &middle[23..];
    match uuid::Uuid::parse_str(id) {
        Ok(parsed) if parsed.hyphenated().to_string() == id => Kind::Add { at, change_id: id.to_owned() },
        _ => Kind::Other,
    }
}

/// Create `dir` (and parents) and give it mode 0700, also when it existed.
pub fn private_dir(dir: &Path) -> Result<()> {
    std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
    give_mode(dir, 0o700)
}

fn give_mode(path: &Path, mode: u32) -> Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let current = std::fs::metadata(path)?.permissions().mode() & 0o777;
        if current != mode {
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode))
                .with_context(|| format!("setting the mode of {}", path.display()))?;
        }
    }
    Ok(())
}

/// Make a rename or delete in `dir` durable.
pub fn sync_dir(dir: &Path) -> Result<()> {
    std::fs::File::open(dir)
        .and_then(|d| d.sync_all())
        .with_context(|| format!("syncing the folder {}", dir.display()))
}

/// Write `bytes` as `dir/name` with mode 0600: a hidden temporary file,
/// synced to disk, then renamed and the folder synced. `dir` must exist.
pub fn write_private(dir: &Path, name: &str, bytes: &[u8]) -> Result<PathBuf> {
    let target = dir.join(name);
    let temp = dir.join(format!(".{name}.{}.tmp", std::process::id()));
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(&temp).with_context(|| format!("writing {}", temp.display()))?;
    give_mode(&temp, 0o600)?;
    file.write_all(bytes)?;
    file.sync_all()?;
    drop(file);
    std::fs::rename(&temp, &target).with_context(|| format!("naming {}", target.display()))?;
    sync_dir(dir)?;
    Ok(target)
}

/// Mac: keep `add` in `pending/` before anything else can lose it.
pub fn keep(dir: &SyncDir, add: &PendingAdd) -> Result<PathBuf> {
    private_dir(&dir.pending())?;
    let bytes = serde_json::to_vec_pretty(add)?;
    write_private(&dir.pending(), &add.file_name()?, &bytes)
}

/// Mac: delete the kept add after the homelab confirmed its change id or
/// refused its input. A file already gone (the homelab applied it and
/// Syncthing removed it) is fine.
pub fn forget(dir: &SyncDir, add: &PendingAdd) -> Result<()> {
    let path = dir.pending().join(add.file_name()?);
    match std::fs::remove_file(&path) {
        Ok(()) => sync_dir(&dir.pending()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e).with_context(|| format!("deleting {}", path.display())),
    }
}

/// One entry of the pending block.
#[derive(Serialize, Deserialize, Debug, Clone, Default, PartialEq, ts_rs::TS)]
#[ts(export)]
pub struct PendingEntry {
    pub file: String,
    #[ts(optional)]
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub change_id: Option<String>,
    #[ts(optional)]
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub made_at: Option<String>,
    #[ts(optional)]
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub category: Option<String>,
    #[ts(optional)]
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    /// Why the file is in `failed/`, or why it cannot be read.
    #[ts(optional)]
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

/// The adds that are not on the list yet, shown apart from the list.
#[derive(Serialize, Deserialize, Debug, Clone, Default, PartialEq, ts_rs::TS)]
#[ts(export)]
pub struct PendingBlock {
    pub label: String,
    pub adds: Vec<PendingEntry>,
    /// Files the homelab could not apply.
    pub failed: Vec<PendingEntry>,
}

impl PendingBlock {
    pub fn is_empty(&self) -> bool {
        self.adds.is_empty() && self.failed.is_empty()
    }
}

/// Regular files of `dir` (symbolic links and folders left out), sorted by
/// name. A missing folder has none.
fn files(dir: &Path) -> Result<Vec<(std::ffi::OsString, PathBuf)>> {
    let entries = match std::fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(e).with_context(|| format!("reading {}", dir.display())),
    };
    let mut found = Vec::new();
    for entry in entries {
        let Ok(entry) = entry else { continue };
        if entry.file_type().is_ok_and(|t| t.is_file()) {
            found.push((entry.file_name(), entry.path()));
        }
    }
    found.sort();
    Ok(found)
}

fn read_add(path: &Path, change_id: &str, at: DateTime<Utc>) -> Result<PendingAdd> {
    let bytes = std::fs::read(path)?;
    let add: PendingAdd = serde_json::from_slice(&bytes).context("not a pending add")?;
    ensure!(add.needs_me_pending == 1, "unknown pending format {}", add.needs_me_pending);
    ensure!(add.change_id == change_id, "the change id inside differs from the file name");
    ensure!(add.made_at()? == at, "the time inside differs from the file name");
    Ok(add)
}

/// Mac: the pending block, read from the folder without writing anything.
/// Adds whose change id is in `applied` are on the list already (their
/// file is deleted soon) and are left out.
pub fn block(dir: &SyncDir, applied: &std::collections::HashSet<String>) -> Result<PendingBlock> {
    let mut out = PendingBlock { label: PENDING_LABEL.into(), ..Default::default() };
    for (name, path) in files(&dir.pending())? {
        let file = name.to_string_lossy().into_owned();
        let Kind::Add { at, change_id } = classify(&name) else { continue };
        if applied.contains(&change_id) {
            continue;
        }
        out.adds.push(match read_add(&path, &change_id, at) {
            Ok(add) => PendingEntry {
                file,
                change_id: Some(add.change_id),
                made_at: Some(add.made_at),
                category: Some(add.input.category),
                title: Some(add.input.title),
                reason: None,
            },
            Err(e) => PendingEntry {
                file,
                change_id: Some(change_id),
                reason: Some(format!("cannot be read: {e:#}")),
                ..Default::default()
            },
        });
    }
    for (name, path) in files(&dir.failed())? {
        let file = name.to_string_lossy().into_owned();
        if file.ends_with(REASON_SUFFIX) || file.starts_with('.') {
            continue;
        }
        let reason = std::fs::read_to_string(dir.failed().join(format!("{file}{REASON_SUFFIX}"))).ok();
        let add: Option<PendingAdd> = std::fs::read(&path).ok().and_then(|b| serde_json::from_slice(&b).ok());
        out.failed.push(PendingEntry {
            file,
            change_id: add.as_ref().map(|a| a.change_id.clone()),
            made_at: add.as_ref().map(|a| a.made_at.clone()),
            category: add.as_ref().map(|a| a.input.category.clone()),
            title: add.map(|a| a.input.title),
            reason: Some(reason.map(|r| r.trim().to_owned()).unwrap_or_else(|| "no reason file".into())),
        });
    }
    Ok(out)
}

/// The change ids of the adds in `pending/` (for the homelab to say which
/// of them it applied).
pub fn pending_ids(dir: &SyncDir) -> Result<Vec<String>> {
    Ok(files(&dir.pending())?
        .into_iter()
        .filter_map(|(name, _)| match classify(&name) {
            Kind::Add { change_id, .. } => Some(change_id),
            _ => None,
        })
        .collect())
}

/// The ids among `ids` that the ledger has applied.
pub async fn applied_among(db: &SqlitePool, ids: &[String]) -> Result<Vec<String>> {
    let mut found = Vec::new();
    for id in ids {
        let hit: Option<String> = sqlx::query_scalar("SELECT change_id FROM applied_changes WHERE change_id = ?")
            .bind(id)
            .fetch_optional(db)
            .await?;
        found.extend(hit);
    }
    Ok(found)
}

// ── the homelab pass ────────────────────────────────────────────────────

/// Settings of the homelab pass.
#[derive(Clone, Debug)]
pub struct Settings {
    /// An add whose category the homelab does not have is retried for this
    /// long after the homelab first saw its file, then moved to `failed/`.
    pub category_wait: TimeDelta,
}

impl Default for Settings {
    fn default() -> Self {
        Self { category_wait: TimeDelta::hours(24) }
    }
}

/// What one pass did.
#[derive(Serialize, Debug, Default, PartialEq)]
pub struct PassReport {
    /// Files whose add is on the list now (applied, or applied earlier).
    pub applied: Vec<String>,
    /// Files moved to `failed/`, with the reason.
    pub failed: Vec<(String, String)>,
    /// Files left for a later pass, with the reason.
    pub waiting: Vec<(String, String)>,
    /// Problems recorded in this pass.
    pub problems: usize,
}

impl PassReport {
    pub fn is_empty(&self) -> bool {
        self.applied.is_empty() && self.failed.is_empty() && self.waiting.is_empty() && self.problems == 0
    }
}

fn stamp(time: DateTime<Utc>) -> String {
    time.to_rfc3339_opts(chrono::SecondsFormat::Micros, true)
}

/// The first time the homelab saw the file `name`, recorded on first sight.
async fn first_seen(db: &SqlitePool, name: &str, now: DateTime<Utc>) -> Result<(DateTime<Utc>, bool)> {
    sqlx::query("INSERT OR IGNORE INTO pending_seen(name, first_seen_at) VALUES (?, ?)")
        .bind(name)
        .bind(stamp(now))
        .execute(db)
        .await?;
    let (at, reported): (String, i64) =
        sqlx::query_as("SELECT first_seen_at, reported FROM pending_seen WHERE name = ?")
            .bind(name)
            .fetch_one(db)
            .await?;
    Ok((DateTime::parse_from_rfc3339(&at)?.to_utc(), reported != 0))
}

async fn seen_done(db: &SqlitePool, name: &str) {
    if let Err(e) = sqlx::query("DELETE FROM pending_seen WHERE name = ?").bind(name).execute(db).await {
        tracing::warn!(file = name, err = %e, "clearing the first-seen time of a pending file");
    }
}

/// Record a problem for the agents, once per kind and subject. Returns
/// whether it is new.
pub async fn record_problem(db: &SqlitePool, kind: &str, subject: &str, detail: Value, now: DateTime<Utc>) -> Result<bool> {
    let done = sqlx::query(
        "INSERT OR IGNORE INTO problems(id, kind, subject, detail, recorded_at) VALUES (?,?,?,?,?)",
    )
    .bind(uuid::Uuid::new_v4().to_string())
    .bind(kind)
    .bind(subject)
    .bind(detail.to_string())
    .bind(stamp(now))
    .execute(db)
    .await?;
    Ok(done.rows_affected() == 1)
}

#[derive(Serialize, Debug)]
pub struct Problem {
    pub id: String,
    pub kind: String,
    pub subject: String,
    pub detail: Value,
    pub recorded_at: String,
    pub reported_at: Option<String>,
}

/// Problems not reported yet (all with `all`), oldest first.
pub async fn problems(db: &SqlitePool, all: bool) -> Result<Vec<Problem>> {
    let rows: Vec<(String, String, String, String, String, Option<String>)> = sqlx::query_as(
        "SELECT id, kind, subject, detail, recorded_at, reported_at FROM problems
         WHERE ? OR reported_at IS NULL ORDER BY recorded_at, id",
    )
    .bind(all)
    .fetch_all(db)
    .await?;
    rows.into_iter()
        .map(|(id, kind, subject, detail, recorded_at, reported_at)| {
            Ok(Problem { id, kind, subject, detail: serde_json::from_str(&detail)?, recorded_at, reported_at })
        })
        .collect()
}

/// Mark a problem as reported to the operator.
pub async fn ack(db: &SqlitePool, id: &str, now: DateTime<Utc>) -> Result<bool> {
    let done = sqlx::query("UPDATE problems SET reported_at = ? WHERE id = ? AND reported_at IS NULL")
        .bind(stamp(now))
        .bind(id)
        .execute(db)
        .await?;
    Ok(done.rows_affected() == 1)
}

/// A free name in `failed/` for `name`: the name itself, else
/// `<stem>.<n>.json`. Existing files are never replaced.
fn free_name(failed: &Path, name: &str) -> String {
    let stem = name.strip_suffix(SUFFIX).unwrap_or(name);
    std::iter::once(name.to_owned())
        .chain((1..).map(|n| format!("{stem}.{n}{SUFFIX}")))
        .find(|candidate| {
            !failed.join(candidate).exists() && !failed.join(format!("{candidate}{REASON_SUFFIX}")).exists()
        })
        .expect("an unbounded sequence has a free name")
}

/// Move `pending/<name>` to `failed/` with a reason file. The file is moved
/// by a hard link to a name that does not exist, then the original is
/// deleted; the reason file is created only if absent. Returns the name in
/// `failed/`.
fn move_to_failed(dir: &SyncDir, name: &str, reason: &str) -> Result<String> {
    let failed = dir.failed();
    private_dir(&failed)?;
    let source = dir.pending().join(name);
    let target_name = loop {
        let candidate = free_name(&failed, name);
        match std::fs::hard_link(&source, failed.join(&candidate)) {
            Ok(()) => break candidate,
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e).with_context(|| format!("moving {name} to failed/")),
        }
    };
    give_mode(&failed.join(&target_name), 0o600)?;
    sync_dir(&failed)?;
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    match options.open(failed.join(format!("{target_name}{REASON_SUFFIX}"))) {
        Ok(mut file) => {
            file.write_all(format!("{reason}\n").as_bytes())?;
            file.sync_all()?;
        }
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
        Err(e) => return Err(e.into()),
    }
    sync_dir(&failed)?;
    std::fs::remove_file(&source).with_context(|| format!("deleting {name} after moving it"))?;
    sync_dir(&dir.pending())?;
    Ok(target_name)
}

async fn fail(
    db: &SqlitePool,
    dir: &SyncDir,
    name: &str,
    reason: String,
    report: &mut PassReport,
    now: DateTime<Utc>,
) -> Result<()> {
    let moved = move_to_failed(dir, name, &reason)?;
    seen_done(db, name).await;
    if record_problem(db, "failed-file", &moved, json!({"file": moved, "reason": reason}), now).await? {
        report.problems += 1;
    }
    report.failed.push((name.to_owned(), reason));
    Ok(())
}

/// One pass over `pending/`: apply each add once, in name (time) order.
///
/// - An add applied before (its change id is recorded) is not applied
///   again; its file is deleted.
/// - An add refused by the ledger's rules moves to `failed/` with the
///   reason and a problem record, except an unknown category, which waits
///   up to `settings.category_wait` after the homelab first saw the file.
/// - Any other error (a busy database, an unreadable file) leaves the file
///   for the next pass; it never deletes the only copy.
/// - A conflict copy moves to `failed/`; other names are left alone.
/// - A file still waiting [`WAITING_REPORT_AFTER`] after the homelab first
///   saw it is reported once.
/// - Every file in `failed/` has a problem record (a pass stopped between
///   the move and the record is completed by the next).
pub async fn apply_pass(db: &SqlitePool, dir: &SyncDir, now: DateTime<Utc>, settings: &Settings) -> Result<PassReport> {
    let mut report = PassReport::default();
    for (name, path) in files(&dir.pending())? {
        let kind = classify(&name);
        let name = name.to_string_lossy().into_owned();
        let (at, change_id) = match kind {
            Kind::Other => continue,
            Kind::ConflictCopy => {
                fail(db, dir, &name, "a Syncthing conflict copy; it is never applied. Compare it with the list and add the task again if it is missing.".into(), &mut report, now).await?;
                continue;
            }
            Kind::Add { at, change_id } => (at, change_id),
        };
        let add = match read_add(&path, &change_id, at) {
            Ok(add) => add,
            Err(e) if e.downcast_ref::<std::io::Error>().is_some() => {
                // Gone or unreadable for now: try again on the next pass.
                report.waiting.push((name, format!("{e:#}")));
                continue;
            }
            Err(e) => {
                fail(db, dir, &name, format!("the file is not a valid pending add: {e:#}"), &mut report, now).await?;
                continue;
            }
        };
        let (seen, reported) = first_seen(db, &name, now).await?;
        let made_at = add.made_at()?;
        match add_with(db, add.input.clone(), Some(&add.change_id), made_at).await {
            Ok(_) => {
                std::fs::remove_file(&path).with_context(|| format!("deleting the applied file {name}"))?;
                sync_dir(&dir.pending())?;
                seen_done(db, &name).await;
                report.applied.push(name);
                continue;
            }
            Err(e) if e.chain().any(|c| c.is::<UnknownCategory>()) && now - seen < settings.category_wait => {
                report.waiting.push((name.clone(), format!("{e:#}")));
            }
            Err(e) if e.chain().any(|c| c.is::<UnknownCategory>()) => {
                let hours = settings.category_wait.num_hours();
                fail(db, dir, &name, format!("{e:#}; the homelab did not get that category within {hours} hours"), &mut report, now).await?;
                continue;
            }
            Err(e) if is_refusal(&e) => {
                fail(db, dir, &name, format!("{e:#}"), &mut report, now).await?;
                continue;
            }
            Err(e) => {
                report.waiting.push((name.clone(), format!("{e:#}")));
            }
        }
        if !reported && now - seen >= WAITING_REPORT_AFTER {
            let why = report.waiting.last().map(|w| w.1.clone()).unwrap_or_default();
            let detail = json!({"file": name, "first_seen_at": stamp(seen), "reason": why});
            if record_problem(db, "pending-waiting", &name, detail, now).await? {
                report.problems += 1;
            }
            sqlx::query("UPDATE pending_seen SET reported = 1 WHERE name = ?").bind(&name).execute(db).await?;
        }
    }
    for (name, _) in files(&dir.failed())? {
        let Some(file) = name.to_str() else { continue };
        if file.ends_with(REASON_SUFFIX) || file.starts_with('.') {
            continue;
        }
        let reason = std::fs::read_to_string(dir.failed().join(format!("{file}{REASON_SUFFIX}")))
            .map(|r| r.trim().to_owned())
            .unwrap_or_else(|_| "no reason file".into());
        if record_problem(db, "failed-file", file, json!({"file": file, "reason": reason}), now).await? {
            report.problems += 1;
        }
    }
    Ok(report)
}
