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
use super::scan::{EnvValues, Location, Report, Sources, StoreKind, scan};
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
    /// Values of redacted groups the scan after the writes still finds in
    /// transcripts, the index or databases (and, with `vault_important`,
    /// important values in the vault). Zero when the cleanup is complete.
    pub remaining: usize,
}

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
    let tmp = path.with_file_name(format!(
        ".{}.redact-{}",
        path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default(),
        std::process::id()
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

async fn redact_db(path: &Path, index: bool, r: &Redactor<'_>, out: &mut Applied) -> Result<()> {
    use sqlx::Connection;
    if !path.exists() {
        return Ok(());
    }
    let opts = <sqlx::sqlite::SqliteConnectOptions as std::str::FromStr>::from_str(&format!("sqlite://{}", path.display()))?
        .busy_timeout(std::time::Duration::from_secs(5));
    let mut conn = sqlx::SqliteConnection::connect_with(&opts).await.with_context(|| format!("opening {}", path.display()))?;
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
    sqlx::query("PRAGMA wal_checkpoint(TRUNCATE)").execute(&mut conn).await?;
    sqlx::query("VACUUM").execute(&mut conn).await?;
    sqlx::query("PRAGMA wal_checkpoint(TRUNCATE)").execute(&mut conn).await?;
    conn.close().await?;
    Ok(())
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
    // Check: what is still there.
    let now = scan(sources, env, key).await?;
    out.remaining = now
        .findings
        .iter()
        .filter(|f| match &f.location {
            Location::Vault { .. } => opts.vault_important && important.contains(&f.fingerprint),
            _ => targets.contains(&f.fingerprint),
        })
        .count();
    Ok(out)
}

#[cfg(test)]
mod tests;

/// Refuse the redaction outright unless the operator confirmed the bots and
/// sessions are stopped and no store can be written meanwhile.
pub fn require_stopped(confirmed: bool) -> Result<()> {
    if !confirmed {
        bail!(
            "the redaction rewrites transcripts and databases in place: stop the bots and every Claude Code and Codex session first (ADR-028 Gate −1 step 2), then pass --bots-stopped"
        );
    }
    Ok(())
}
