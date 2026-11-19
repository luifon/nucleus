//! The cleanup's redaction (ADR-045 §5 step 3, ADR-028 Gate −1 step 2).
//!
//! [`apply`] takes the same inputs as the dry-run [`super::cleanup::plan`]
//! and refuses in the same cases: no complete marks file for the report
//! ([`super::cleanup::parse_marks`] runs before it), another fingerprint
//! key, other stores than the scan read. Then it removes every value of a
//! group marked `important` or `unimportant`:
//!
//! - **Transcript stores** (JSONL and the other files of the Claude Code
//!   and Codex folders, the histories, the Tier-2 notes): a JSONL line is
//!   rewritten token by token: each JSON string (keys included) is decoded,
//!   redacted and encoded again; every other byte of the line stays as it
//!   was, and a line without a value is not touched. A line that is not
//!   JSON, and any other file, is redacted as text. A file is written to a
//!   new file next to it (same mode) and renamed over it, only when its
//!   size and modification time are still those it had when it was read; a
//!   file a running session appended to meanwhile is left and reported.
//! - **Session index and databases**: each row and text cell that holds a
//!   value is updated in one transaction per database, with
//!   `secure_delete` on; then every FTS5 table is optimized (its index
//!   segments are rewritten without the old terms), the WAL is checkpointed
//!   and truncated, and the file is vacuumed, so no free page keeps the old
//!   text.
//! - **Vault**: an `unimportant` value stays in its note. An `important`
//!   value is removed from the note only with `vault_important` (the
//!   operator has stored it in the secret store and rotated it).
//!
//! The value is replaced by [`super::detect::REDACTED`]. `not_secret`
//! groups are left everywhere. After the writes the stores are scanned
//! again; [`Applied::remaining`] counts the values of redacted groups still
//! found where they should be gone.
//!
//! Run it with the bots and sessions stopped: a live session appends to its
//! transcript and holds the index open. Nothing here makes a copy of the
//! original text.

use super::cleanup::Mark;
use super::detect::{Detector, REDACTED, TextClass};
use super::fingerprint::Key;
use super::scan::{EnvValues, Location, Report, Sources, StoreKind};
use anyhow::{Context, Result, bail};
use serde::Serialize;
use std::collections::{BTreeMap, HashSet};
use std::ops::Range;
use std::path::Path;
use zeroize::Zeroizing;

#[derive(Debug, Clone, Copy, Default)]
pub struct Options {
    /// Also remove `important` values from vault notes (after rotation).
    pub vault_important: bool,
}

#[derive(Debug, Clone, Default, Serialize, PartialEq, Eq)]
pub struct Applied {
    pub scan_id: String,
    pub transcript_files: usize,
    pub transcript_lines: usize,
    pub index_rows: usize,
    pub database_cells: usize,
    pub vault_files: usize,
    pub redactions: usize,
    /// Files that changed while they were processed (a running session):
    /// not written. Run again with the sessions stopped.
    pub changed_during_run: Vec<String>,
    /// Values of redacted groups the check after the writes still finds in
    /// transcripts, the index or databases (and, with `vault_important`,
    /// important values in the vault). Zero when the cleanup is complete.
    /// The check searches with the detector built before the writes, so a
    /// value whose labeled copies were removed is still searched for
    /// (review M3).
    pub remaining: usize,
    /// Where those values are (no value; at most [`MAX_REMAINING_LISTED`]):
    /// a file the redaction could not rewrite (not UTF-8) is named here.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub remaining_at: Vec<Location>,
}

/// How many remaining locations [`Applied::remaining_at`] lists.
pub const MAX_REMAINING_LISTED: usize = 200;

/// Replaces the values whose fingerprint is a target.
struct Redactor<'a> {
    detector: &'a Detector,
    key: &'a Key,
    targets: &'a HashSet<String>,
}

impl Redactor<'_> {
    /// `text` with every target value replaced, and the count; `None` when
    /// it holds none.
    fn text(&self, text: &str, class: TextClass) -> Option<(Zeroizing<String>, usize)> {
        let mut ranges: Vec<Range<usize>> = self
            .detector
            .find(text, class)
            .into_iter()
            .filter(|h| self.targets.contains(&self.key.fingerprint(&text[h.range.clone()])))
            .map(|h| h.range)
            .collect();
        if ranges.is_empty() {
            return None;
        }
        ranges.sort_by_key(|r| (r.start, r.end));
        let mut merged: Vec<Range<usize>> = Vec::new();
        for r in ranges {
            match merged.last_mut() {
                Some(last) if r.start <= last.end => last.end = last.end.max(r.end),
                _ => merged.push(r),
            }
        }
        let mut out = Zeroizing::new(String::with_capacity(text.len()));
        let mut at = 0;
        for r in &merged {
            out.push_str(&text[at..r.start]);
            out.push_str(REDACTED);
            at = r.end;
        }
        out.push_str(&text[at..]);
        Some((out, merged.len()))
    }

    /// A JSONL line: every JSON string token (keys included) decoded,
    /// redacted and encoded again; the rest of the line unchanged. `None`
    /// when the line is not JSON (the caller redacts it as text) — the
    /// outer `Option` — or holds no value — the inner one.
    fn json_line(&self, line: &str) -> Option<Option<(Zeroizing<String>, usize)>> {
        serde_json::from_str::<serde::de::IgnoredAny>(line).ok()?;
        let b = line.as_bytes();
        let mut out = Zeroizing::new(String::with_capacity(line.len()));
        let (mut at, mut i, mut n) = (0, 0, 0);
        while i < b.len() {
            if b[i] != b'"' {
                i += 1;
                continue;
            }
            let start = i;
            i += 1;
            while i < b.len() && b[i] != b'"' {
                i += if b[i] == b'\\' { 2 } else { 1 };
            }
            let end = (i + 1).min(b.len());
            i = end;
            let token = &line[start..end];
            let Ok(decoded) = serde_json::from_str::<String>(token) else { continue };
            let decoded = Zeroizing::new(decoded);
            if let Some((red, k)) = self.text(&decoded, TextClass::Prose) {
                out.push_str(&line[at..start]);
                out.push_str(&serde_json::to_string(red.as_str()).expect("string"));
                at = end;
                n += k;
            }
        }
        if n == 0 {
            return Some(None);
        }
        out.push_str(&line[at..]);
        Some(Some((out, n)))
    }
}

/// Write `bytes` over `path` through a new file in the same directory with
/// the same mode, only when `path` still has the size and modification time
/// it had (`before`).
fn replace_file(path: &Path, bytes: &[u8], before: &std::fs::Metadata) -> Result<bool> {
    use std::io::Write;
    use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
    // A random name: a file left by a crashed run never blocks this one
    // (review L10).
    let tmp = path.with_file_name(format!(
        ".{}.redact-{}",
        path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default(),
        uuid::Uuid::new_v4().simple()
    ));
    {
        let mut f = std::fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(&tmp)?;
        f.write_all(bytes)?;
        f.sync_all()?;
    }
    std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(before.mode() & 0o7777))?;
    let now = std::fs::symlink_metadata(path)?;
    if now.len() != before.len() || now.mtime() != before.mtime() || now.mtime_nsec() != before.mtime_nsec() || now.ino() != before.ino() {
        std::fs::remove_file(&tmp)?;
        return Ok(false);
    }
    std::fs::rename(&tmp, path)?;
    // The rename itself survives a crash only once the directory is synced.
    if let Some(dir) = path.parent() {
        std::fs::File::open(dir)?.sync_all()?;
    }
    Ok(true)
}

fn is_transcript_kind(k: StoreKind) -> bool {
    matches!(k, StoreKind::ClaudeTranscripts | StoreKind::ClaudeHistory | StoreKind::CodexSessions | StoreKind::CodexHistory | StoreKind::MemoryNotes)
}

fn redact_text_store(root: &Path, r: &Redactor<'_>, out: &mut Applied) -> Result<()> {
    for (rel, path, size) in super::scan::walk_files(root, &|_| false) {
        if size > super::scan::MAX_FILE_BYTES {
            continue;
        }
        let before = std::fs::symlink_metadata(&path)?;
        let bytes = Zeroizing::new(std::fs::read(&path).with_context(|| format!("reading {}", path.display()))?);
        let Ok(text) = std::str::from_utf8(&bytes) else { continue };
        let jsonl = path.extension().is_some_and(|e| e == "jsonl");
        let mut new = Zeroizing::new(String::new());
        let (mut changed_lines, mut n) = (0, 0);
        if jsonl {
            new.reserve(text.len());
            for line in text.split_inclusive('\n') {
                let (body, nl) = match line.strip_suffix('\n') {
                    Some(b) => (b, "\n"),
                    None => (line, ""),
                };
                let red = match r.json_line(body) {
                    Some(x) => x,
                    None => r.text(body, TextClass::Prose),
                };
                match red {
                    Some((t, k)) => {
                        new.push_str(&t);
                        changed_lines += 1;
                        n += k;
                    }
                    None => new.push_str(body),
                }
                new.push_str(nl);
            }
        } else {
            if size > super::scan::MAX_WHOLE_FILE_BYTES || bytes.contains(&0) {
                continue;
            }
            if let Some((t, k)) = r.text(text, TextClass::Prose) {
                new = t;
                changed_lines = 1;
                n = k;
            }
        }
        if n == 0 {
            continue;
        }
        if replace_file(&path, new.as_bytes(), &before)? {
            out.transcript_files += 1;
            out.transcript_lines += changed_lines;
            out.redactions += n;
        } else {
            out.changed_during_run.push(format!("{}: {rel}", root.display()));
        }
    }
    Ok(())
}

/// The connection a redaction writes through. Every write to a database
/// under memory/ is admitted as every other open is (`crate::db::admit`:
/// the restore and install gates, ADR-047's retired-machine rule, then the
/// schema fence; ADR-049 C1 fix round M3), and the fence is checked again
/// on this connection before the first write.
pub async fn open_for_redaction(path: &Path) -> Result<sqlx::SqliteConnection> {
    use sqlx::Connection;
    crate::db::admit(path).await?;
    let opts = <sqlx::sqlite::SqliteConnectOptions as std::str::FromStr>::from_str(&format!("sqlite://{}", path.display()))?
        .busy_timeout(std::time::Duration::from_secs(5));
    let mut conn = sqlx::SqliteConnection::connect_with(&opts).await.with_context(|| format!("opening {}", path.display()))?;
    crate::migrate::fence_conn(&mut conn, path).await?;
    Ok(conn)
}

async fn redact_db(path: &Path, index: bool, r: &Redactor<'_>, out: &mut Applied) -> Result<()> {
    use sqlx::Connection;
    if !path.exists() {
        return Ok(());
    }
    let mut conn = open_for_redaction(path).await?;
    sqlx::query("PRAGMA secure_delete = ON").execute(&mut conn).await?;
    let tables: Vec<(String, String)> =
        sqlx::query_as("SELECT name, COALESCE(sql, '') FROM sqlite_master WHERE type = 'table' AND name NOT LIKE 'sqlite_%' ORDER BY name")
            .fetch_all(&mut conn)
            .await?;
    let virtuals: Vec<String> =
        tables.iter().filter(|(_, sql)| sql.to_ascii_uppercase().starts_with("CREATE VIRTUAL TABLE")).map(|(n, _)| n.clone()).collect();
    let fts5: Vec<String> = tables.iter().filter(|(_, sql)| sql.to_ascii_uppercase().contains("USING FTS5")).map(|(n, _)| n.clone()).collect();
    let shadow = |name: &str| {
        virtuals.iter().any(|v| {
            name.strip_prefix(v.as_str())
                .and_then(|rest| rest.strip_prefix('_'))
                .is_some_and(|s| matches!(s, "content" | "data" | "idx" | "docsize" | "config" | "segments" | "segdir" | "stat"))
        })
    };
    let has_index = index && tables.iter().any(|(n, _)| n == "turns_fts");
    // Nobody may hold the database (review M4): a reader that keeps a
    // snapshot stops the checkpoint, and the old pages stay in the main
    // file. Refuse before writing.
    checkpoint(&mut conn, path).await?;
    let mut tx = conn.begin().await?;
    let mut updates: Vec<(String, String, i64, Zeroizing<String>, usize)> = Vec::new();
    for (table, _) in &tables {
        if shadow(table) {
            continue;
        }
        let cols: Vec<(i64, String, String, i64, Option<String>, i64)> =
            sqlx::query_as(&format!("PRAGMA table_info({})", super::scan::quote_ident(table))).fetch_all(&mut *tx).await?;
        for (_, col, decl, ..) in cols {
            let decl = decl.to_ascii_uppercase();
            if !(decl.is_empty() || ["TEXT", "CHAR", "CLOB", "JSON"].iter().any(|t| decl.contains(t))) {
                continue;
            }
            let sql = format!(
                "SELECT rowid, {c} FROM {t} WHERE typeof({c}) = 'text' ORDER BY rowid",
                c = super::scan::quote_ident(&col),
                t = super::scan::quote_ident(table)
            );
            let rows: Vec<(i64, String)> = sqlx::query_as(&sql).fetch_all(&mut *tx).await.unwrap_or_default();
            for (rowid, text) in rows {
                let text = Zeroizing::new(text);
                if let Some((red, n)) = r.text(&text, TextClass::Prose) {
                    updates.push((table.clone(), col.clone(), rowid, red, n));
                }
            }
        }
    }
    for (table, col, rowid, red, n) in &updates {
        sqlx::query(&format!(
            "UPDATE {t} SET {c} = ?1 WHERE rowid = ?2",
            t = super::scan::quote_ident(table),
            c = super::scan::quote_ident(col)
        ))
        .bind(red.as_str())
        .bind(rowid)
        .execute(&mut *tx)
        .await
        .with_context(|| format!("updating {table}.{col} row {rowid}"))?;
        if has_index && table == "turns_fts" {
            out.index_rows += 1;
        } else {
            out.database_cells += 1;
        }
        out.redactions += n;
    }
    drop(updates);
    for t in &fts5 {
        let q = super::scan::quote_ident(t);
        sqlx::query(&format!("INSERT INTO {q}({q}) VALUES('optimize')")).execute(&mut *tx).await.with_context(|| format!("optimizing {t}"))?;
    }
    tx.commit().await?;
    checkpoint(&mut conn, path).await?;
    sqlx::query("VACUUM").execute(&mut conn).await?;
    checkpoint(&mut conn, path).await?;
    conn.close().await?;
    // The WAL is empty: no frame with an old page is left in it.
    let wal = std::path::PathBuf::from(format!("{}-wal", path.display()));
    if std::fs::metadata(&wal).is_ok_and(|m| m.len() > 0) {
        bail!("{} still has a write-ahead log after the checkpoint; stop every process that uses it and run again", path.display());
    }
    Ok(())
}

/// How long one checkpoint waits for readers (SQLite's busy handler).
const CHECKPOINT_WAIT: std::time::Duration =
    if cfg!(test) { std::time::Duration::from_millis(300) } else { std::time::Duration::from_secs(5) };
const CHECKPOINT_TRIES: u32 = 3;

/// `PRAGMA wal_checkpoint(TRUNCATE)` until every frame is in the main file
/// and the log is empty, or fail (review M4). SQLite reports a reader that
/// blocks the checkpoint in the result row (`busy`), not as an error.
async fn checkpoint(conn: &mut sqlx::SqliteConnection, path: &Path) -> Result<()> {
    sqlx::query(&format!("PRAGMA busy_timeout = {}", CHECKPOINT_WAIT.as_millis())).execute(&mut *conn).await?;
    for _ in 0..CHECKPOINT_TRIES {
        let (busy, log, done): (i64, i64, i64) = sqlx::query_as("PRAGMA wal_checkpoint(TRUNCATE)").fetch_one(&mut *conn).await?;
        // (0, -1, -1): not in WAL mode; (0, 0, 0): checkpointed and truncated.
        if busy == 0 && log == done && log <= 0 {
            return Ok(());
        }
        tokio::time::sleep(CHECKPOINT_WAIT).await;
    }
    bail!(
        "{} is in use by another process (its write-ahead log cannot be checkpointed, so old pages would stay on disk); stop every bot, session, dashboard and sqlite3 shell that opens it, and run again",
        path.display()
    )
}

/// The cleanup as the command runs it: refuses without the operator's
/// marks file (`marks_text` is `None` when the file is missing) and with an
/// incomplete one, before anything is read or written.
pub async fn run(
    report: &Report,
    marks_text: Option<&str>,
    sources: &Sources,
    env: &EnvValues,
    key: &Key,
    opts: Options,
) -> Result<Applied> {
    let Some(text) = marks_text else {
        bail!("no marks file for scan {}: mark every group first (`nucleus secrets scan` wrote the template)", report.scan_id);
    };
    let marks = super::cleanup::parse_marks(text, report)?;
    apply(report, &marks, sources, env, key, opts).await
}

/// Redact every value of the groups marked `important` or `unimportant`.
pub async fn apply(report: &Report, marks: &BTreeMap<String, Mark>, sources: &Sources, env: &EnvValues, key: &Key, opts: Options) -> Result<Applied> {
    super::cleanup::check_same_scan(report, sources, key)?;
    let targets: HashSet<String> =
        marks.iter().filter(|(_, m)| matches!(m, Mark::Important | Mark::Unimportant)).map(|(fp, _)| fp.clone()).collect();
    let important: HashSet<String> = marks.iter().filter(|(_, m)| **m == Mark::Important).map(|(fp, _)| fp.clone()).collect();
    let mut out = Applied { scan_id: report.scan_id.clone(), ..Applied::default() };
    if targets.is_empty() {
        return Ok(out);
    }
    let detector = super::scan::second_pass_detector(sources, env, key).await?;
    let r = Redactor { detector: &detector, key, targets: &targets };
    for s in &sources.stores {
        if is_transcript_kind(s.kind) {
            redact_text_store(&s.path, &r, &mut out)?;
        } else {
            redact_db(&s.path, s.kind == StoreKind::SessionIndex, &r, &mut out).await?;
        }
    }
    if opts.vault_important && !important.is_empty() {
        if let Some(vault) = &sources.vault {
            let rv = Redactor { detector: &detector, key, targets: &important };
            for (_, path, size) in super::scan::walk_files(vault, &|n| n == ".git") {
                if size > super::scan::MAX_WHOLE_FILE_BYTES {
                    continue;
                }
                let before = std::fs::symlink_metadata(&path)?;
                let bytes = Zeroizing::new(std::fs::read(&path)?);
                let Ok(text) = std::str::from_utf8(&bytes) else { continue };
                if let Some((t, n)) = rv.text(text, TextClass::Vault) {
                    if replace_file(&path, t.as_bytes(), &before)? {
                        out.vault_files += 1;
                        out.redactions += n;
                    } else {
                        out.changed_during_run.push(path.display().to_string());
                    }
                }
            }
        }
    }
    // Check: what is still there, searched with the detector built before
    // the writes (review M3). A new scan would rebuild its search list from
    // the redacted stores: a value whose only labeled copy was removed would
    // no longer be searched for, and a bare copy the redaction missed would
    // go unreported.
    let keep = |loc: &Location, fp: &str| match loc {
        Location::Vault { .. } => opts.vault_important && important.contains(fp),
        _ => targets.contains(fp),
    };
    let mut left = super::scan::locate_with(sources, &detector, key, &keep).await?;
    out.remaining = left.len();
    left.sort();
    left.dedup();
    left.truncate(MAX_REMAINING_LISTED);
    out.remaining_at = left;
    Ok(out)
}

#[cfg(test)]
mod tests;

/// Refuse the redaction outright unless the operator confirmed the bots and
/// sessions are stopped and no store can be written meanwhile. The flag is
/// the operator's confirmation; [`require_quiet`] checks it.
pub fn require_stopped(confirmed: bool) -> Result<()> {
    if !confirmed {
        bail!(
            "the redaction rewrites transcripts and databases in place: stop the bots and every Claude Code and Codex session first (ADR-028 Gate −1 step 2), then pass --bots-stopped"
        );
    }
    Ok(())
}

/// Check that nothing can write a store while the redaction runs (review
/// M5): no process of this OS user has a file of a store open (a session's
/// transcript, a bot's database, the dashboard's index), no Claude Code or
/// Codex process of this user runs, and no `nucleus*` tmux session exists.
/// A replaced transcript that a live session still holds open would take
/// that session's later turns into an unlinked file. Fails closed when the
/// open files cannot be listed.
pub fn require_quiet(sources: &Sources, with_vault: bool) -> Result<()> {
    let mut paths: Vec<std::path::PathBuf> = sources.stores.iter().map(|s| s.path.clone()).collect();
    if with_vault {
        paths.extend(sources.vault.clone());
    }
    let me = std::process::id();
    let mut problems = Vec::new();
    for (pid, file) in holders(&quiet::open_files()?, &paths) {
        if pid != me {
            problems.push(format!("process {pid} has {} open", file.display()));
        }
    }
    for (pid, args) in quiet::own_processes()? {
        if pid != me && quiet::is_agent_session(&args) {
            problems.push(format!("process {pid} is an agent session ({})", args.chars().take(80).collect::<String>()));
        }
    }
    for name in quiet::tmux_sessions() {
        if name.starts_with("nucleus") {
            problems.push(format!("tmux session {name} exists"));
        }
    }
    if !problems.is_empty() {
        bail!(
            "--bots-stopped was passed, but the stores are still in use:\n  {}\nstop the bots (launchd jobs and tmux sessions), every Claude Code and Codex session and the dashboard, then run again",
            problems.join("\n  ")
        );
    }
    Ok(())
}

/// The open files that are a store, a file below a store directory, or a
/// database's `-wal`/`-shm`/`-journal` companion.
fn holders(open: &[(u32, std::path::PathBuf)], stores: &[std::path::PathBuf]) -> Vec<(u32, std::path::PathBuf)> {
    let stores: Vec<(String, bool)> = stores
        .iter()
        .map(|p| {
            let c = std::fs::canonicalize(p).unwrap_or_else(|_| p.clone());
            (c.to_string_lossy().into_owned(), c.is_dir())
        })
        .collect();
    open.iter()
        .filter(|(_, f)| {
            let f = f.to_string_lossy();
            stores.iter().any(|(s, dir)| {
                f == s.as_str()
                    || f.strip_prefix(s.as_str()).is_some_and(|rest| if *dir { rest.starts_with('/') } else { rest.starts_with('-') })
            })
        })
        .cloned()
        .collect()
}

/// What runs on this machine, read without trusting the operator's flag.
mod quiet {
    use anyhow::{Context, Result, bail};
    use std::path::PathBuf;

    /// (pid, canonical path) of every file a process of this OS user has
    /// open. Linux: `/proc/<pid>/fd`; elsewhere `lsof`, which must succeed.
    pub fn open_files() -> Result<Vec<(u32, PathBuf)>> {
        if cfg!(target_os = "linux") {
            let mut out = Vec::new();
            for e in std::fs::read_dir("/proc").context("listing /proc")?.flatten() {
                let Some(pid) = e.file_name().to_str().and_then(|n| n.parse::<u32>().ok()) else { continue };
                // Another user's process is not readable; it cannot write
                // this user's stores either (they are mode 0600/0700).
                let Ok(fds) = std::fs::read_dir(e.path().join("fd")) else { continue };
                for fd in fds.flatten() {
                    if let Ok(target) = std::fs::read_link(fd.path()) {
                        if target.is_absolute() {
                            out.push((pid, target));
                        }
                    }
                }
            }
            return Ok(out);
        }
        // SAFETY: getuid has no preconditions.
        let uid = unsafe { libc::getuid() };
        let o = std::process::Command::new("lsof")
            .args(["-n", "-P", "-w", "-F", "pn", "-u", &uid.to_string()])
            .stdin(std::process::Stdio::null())
            .output()
            .context("running lsof to list open files (the redaction cannot check that the stores are unused without it)")?;
        // lsof exits 1 when some file could not be listed; the listing of
        // this user's processes is never empty (lsof itself is one).
        if !o.stdout.starts_with(b"p") {
            bail!("lsof listed nothing: the redaction cannot check that the stores are unused");
        }
        Ok(parse_lsof(&String::from_utf8_lossy(&o.stdout)))
    }

    pub fn parse_lsof(text: &str) -> Vec<(u32, PathBuf)> {
        let mut out = Vec::new();
        let mut pid = None;
        for l in text.lines() {
            if let Some(p) = l.strip_prefix('p') {
                pid = p.parse().ok();
            } else if let (Some(n), Some(p)) = (l.strip_prefix('n'), pid) {
                if n.starts_with('/') {
                    out.push((p, PathBuf::from(n)));
                }
            }
        }
        out
    }

    /// (pid, command line) of this OS user's processes.
    pub fn own_processes() -> Result<Vec<(u32, String)>> {
        // SAFETY: getuid has no preconditions.
        let uid = unsafe { libc::getuid() };
        let o = std::process::Command::new("ps")
            .args(["-U", &uid.to_string(), "-o", "pid=,args="])
            .stdin(std::process::Stdio::null())
            .output()
            .context("running ps")?;
        if !o.status.success() {
            bail!("ps failed: the redaction cannot check that no session runs");
        }
        Ok(String::from_utf8_lossy(&o.stdout)
            .lines()
            .filter_map(|l| {
                let l = l.trim_start();
                let (pid, args) = l.split_once(char::is_whitespace)?;
                Some((pid.parse().ok()?, args.trim().to_string()))
            })
            .collect())
    }

    /// A Claude Code or Codex process: its executable is `claude` or
    /// `codex`, or it runs the npm package of either.
    pub fn is_agent_session(args: &str) -> bool {
        let exe = args.split_whitespace().next().unwrap_or_default();
        let base = exe.rsplit('/').next().unwrap_or_default();
        matches!(base, "claude" | "codex") || args.contains("@anthropic-ai/claude-code") || args.contains("@openai/codex")
    }

    /// The tmux sessions of this user's default server (none when no server
    /// runs or tmux is not installed).
    pub fn tmux_sessions() -> Vec<String> {
        std::process::Command::new("tmux")
            .args(["list-sessions", "-F", "#{session_name}"])
            .stdin(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .output()
            .ok()
            .filter(|o| o.status.success())
            .map(|o| String::from_utf8_lossy(&o.stdout).lines().map(str::to_string).collect())
            .unwrap_or_default()
    }
}
