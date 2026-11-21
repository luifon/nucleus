//! The primary's conflict resolver (ADR-047 §5).
//!
//! When two machines change the same note before they sync, Syncthing keeps
//! one version under the note's name and the other as
//! `<stem>.sync-conflict-<YYYYMMDD>-<HHMMSS>-<device>.<ext>`. On the primary,
//! [`resolve`] looks at every conflict copy in the vault:
//!
//! - **Contained**: one copy already holds every paragraph of the other
//!   (the same text, an extension, or a note this resolver already merged
//!   the copy into): the copy that holds everything is kept. A second pass
//!   over a copy is therefore a no-op.
//! - **Appends** (daily notes, brain-dump `append` ops): both copies are a
//!   common earlier version plus lines added at the end. The newest version
//!   of the note in the primary's git history ([`super::history`]) that
//!   either copy starts with must be a start of both; the merge point is
//!   then the longest run of whole lines both copies share (text both got
//!   after that commit is kept once), it must fall between paragraphs, and
//!   the two additions must not overlap (a line of one that is the start of
//!   a line of the other is an edit). The note becomes the shared text plus
//!   both additions **in time order**: by their `## HH:MM` headings when
//!   every added block has one, else the addition of the copy changed
//!   earlier first (file modification times).
//! - **Anything else** (an edit of the same paragraph, one copy no longer
//!   starting with the last committed version, a note deleted on one side,
//!   a non-note file, a copy over the size limit, no earlier version in the
//!   history): reported. It becomes an open row in
//!   `memory/vault_sync.db` (`conflicts`), the source of the ADR-046
//!   "what needs you" item, and the weekly vault check (ADR-035) lists the
//!   conflict file until the operator merges it by hand.
//!
//! The merge never rewrites or drops a line of either copy. A deliberate
//! deletion on one machine is therefore not kept when the other copy still
//! has the text: the copy that holds more wins, silently (see the notes).
//! A pass holds [`ResolveLock`]; one failing conflict does not stop the
//! others.
//!
//! A conflict copy that the resolver merged or found contained is moved out
//! of the vault into `memory/vault_sync/resolved/<time>/` (never deleted),
//! which Syncthing propagates as a removal. Credential notes are never
//! read, merged or listed (ADR-035 exclusions); they do not sync anyway.
//! This module is the only writer of `vault_sync.db`.

use super::super::exclude::Exclusions;
use super::super::fsx::{self, Ident};
use super::super::scan;
use super::history::History;
use anyhow::{bail, Context, Result};
use regex::Regex;
use serde::Serialize;
use sqlx::{Row, SqlitePool};
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

pub const DB_PATH: &str = "memory/vault_sync.db";
pub const RESOLVED_DIR: &str = "memory/vault_sync/resolved";
/// How far back in the history the resolver looks for a common version.
const HISTORY_DEPTH: usize = 50;

static CONFLICT_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^(?P<stem>.+)\.sync-conflict-(?P<d>\d{8})-(?P<t>\d{6})-(?P<dev>[A-Za-z0-9]{7})(?P<ext>\.[^/.]+)?$")
        .expect("conflict regex")
});

/// A parsed Syncthing conflict file name.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConflictName {
    /// The note's path (same folder, the name without the conflict part).
    pub original: String,
    /// When Syncthing recorded the conflict (`YYYYMMDD-HHMMSS`, local time of
    /// the machine that made the copy).
    pub stamp: String,
    /// The first characters of the device ID whose version lost.
    pub device: String,
}

/// Parse a vault-relative path; `None` for an ordinary file.
pub fn parse_name(rel: &str) -> Option<ConflictName> {
    let (dir, file) = match rel.rsplit_once('/') {
        Some((d, f)) => (Some(d), f),
        None => (None, rel),
    };
    let c = CONFLICT_RE.captures(file)?;
    let name = format!("{}{}", &c["stem"], c.name("ext").map(|m| m.as_str()).unwrap_or(""));
    Some(ConflictName {
        original: match dir {
            Some(d) => format!("{d}/{name}"),
            None => name,
        },
        stamp: format!("{}-{}", &c["d"], &c["t"]),
        device: c["dev"].to_string(),
    })
}

pub fn is_conflict_file(rel: &str) -> bool {
    parse_name(rel).is_some()
}

// ─── the merge decision (pure) ──────────────────────────────────────────────

/// One copy of the note.
#[derive(Debug, Clone, Copy)]
pub struct Copy<'a> {
    pub text: &'a str,
    /// Modification time, nanoseconds.
    pub mtime_ns: i128,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Decision {
    /// The note already holds everything in the conflict copy.
    KeepNote,
    /// Write this text to the note.
    Write { text: String, how: &'static str },
    /// Not mergeable: report it.
    Report(String),
}

/// `text` starts with `base` (trailing whitespace of `base` ignored) at a
/// line boundary; returns the rest.
fn after_prefix<'a>(text: &'a str, base: &str) -> Option<&'a str> {
    let b = base.trim_end();
    let rest = text.strip_prefix(b)?;
    (rest.is_empty() || rest.starts_with('\n') || rest.starts_with("\r\n")).then_some(rest)
}

fn is_blank(s: &str) -> bool {
    s.trim().is_empty()
}

/// Line endings as `\n` only.
fn lf(s: &str) -> std::borrow::Cow<'_, str> {
    if s.contains('\r') {
        std::borrow::Cow::Owned(s.replace("\r\n", "\n"))
    } else {
        std::borrow::Cow::Borrowed(s)
    }
}

/// The byte length of the longest run of whole lines (each ending in `\n`)
/// that `a` and `b` both start with.
fn common_line_prefix(a: &str, b: &str) -> usize {
    let mut n = 0;
    for (la, lb) in a.split_inclusive('\n').zip(b.split_inclusive('\n')) {
        if la != lb || !la.ends_with('\n') {
            break;
        }
        n += la.len();
    }
    n
}

/// The blank-line separated paragraphs of `s`, each with its lines' trailing
/// whitespace removed; blank paragraphs dropped.
fn paragraphs(s: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    for line in s.lines() {
        if line.trim().is_empty() {
            if !cur.is_empty() {
                out.push(std::mem::take(&mut cur));
            }
        } else {
            if !cur.is_empty() {
                cur.push('\n');
            }
            cur.push_str(line.trim_end());
        }
    }
    if !cur.is_empty() {
        out.push(cur);
    }
    out
}

/// Every paragraph of `part` is also in `whole` (as many times).
fn holds_every_paragraph(whole: &str, part: &str) -> bool {
    let mut have: std::collections::HashMap<String, usize> = std::collections::HashMap::new();
    for p in paragraphs(whole) {
        *have.entry(p).or_default() += 1;
    }
    paragraphs(part).into_iter().all(|p| match have.get_mut(&p) {
        Some(n) if *n > 0 => {
            *n -= 1;
            true
        }
        _ => false,
    })
}

fn is_heading(line: &str) -> bool {
    let t = line.trim_start();
    let hashes = t.chars().take_while(|c| *c == '#').count();
    (1..=6).contains(&hashes) && t[hashes..].starts_with([' ', '\t'])
}

/// The lines of an addition that carry words: not blank, not only markup,
/// not an HTML comment (the brain-dump `<!-- appended … -->` separators
/// repeat in every append).
fn content_lines(tail: &str) -> Vec<&str> {
    tail.lines()
        .map(str::trim)
        .filter(|l| !l.starts_with("<!--") && l.chars().any(char::is_alphanumeric))
        .collect()
}

/// `long` starts with `short`, ending at a word boundary.
fn starts_with_words(long: &str, short: &str) -> bool {
    long.strip_prefix(short).is_some_and(|rest| rest.is_empty() || !rest.starts_with(char::is_alphanumeric))
}

/// A line of one addition is the same as, or the start of, a line of the
/// other: the two additions overlap, which is what an edit of text that
/// both copies had looks like (`paragraph A` on one side, `paragraph A
/// edited` on the other). Merging them would keep both versions.
///
/// The first lines of the two additions are compared more closely: when
/// they start with the same two words (`ship on monday` / `ship on
/// thursday`), the divergence is read as two versions of one paragraph.
fn additions_overlap(ta: &str, tb: &str) -> bool {
    let (la, lb) = (content_lines(ta), content_lines(tb));
    if la.iter().any(|a| lb.iter().any(|b| starts_with_words(a, b) || starts_with_words(b, a))) {
        return true;
    }
    let words = |l: &str| -> Vec<String> {
        l.split(|c: char| !c.is_alphanumeric()).filter(|w| !w.is_empty()).map(str::to_lowercase).collect()
    };
    match (la.first(), lb.first()) {
        (Some(a), Some(b)) => words(a).iter().zip(words(b).iter()).take_while(|(x, y)| x == y).count() >= 2,
        _ => false,
    }
}

static TIME_HEADING: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^#{1,6}\s+(\d{1,2}):(\d{2})\b").expect("time heading"));

/// Split an addition into blocks, each starting at a `## HH:MM` heading (a
/// first block before any heading has no time). Returns `None` when a block
/// has no time.
fn timed_blocks(tail: &str) -> Option<Vec<(u32, String)>> {
    let mut blocks: Vec<(Option<u32>, String)> = Vec::new();
    for line in tail.trim_matches('\n').lines() {
        if let Some(c) = TIME_HEADING.captures(line) {
            let h: u32 = c[1].parse().ok()?;
            let m: u32 = c[2].parse().ok()?;
            blocks.push((Some(h * 60 + m), format!("{line}\n")));
        } else if let Some(last) = blocks.last_mut() {
            last.1.push_str(line);
            last.1.push('\n');
        } else if !line.trim().is_empty() {
            blocks.push((None, format!("{line}\n")));
        }
    }
    blocks.into_iter().map(|(t, b)| t.map(|t| (t, b))).collect()
}

/// Both additions after the common version, in time order.
fn merge_tails(a: (&str, i128), b: (&str, i128)) -> String {
    let (first, second) = if b.1 < a.1 { (b, a) } else { (a, b) };
    let clean = |s: &str| s.trim_matches(|c| c == '\n' || c == '\r').trim_end().to_string();
    if let (Some(fa), Some(fb)) = (timed_blocks(first.0), timed_blocks(second.0)) {
        // Stable: on equal times the earlier-changed copy goes first.
        let mut all: Vec<(u32, usize, String)> = fa
            .into_iter()
            .enumerate()
            .map(|(i, (t, s))| (t, i, s))
            .chain(fb.into_iter().enumerate().map(|(i, (t, s))| (t, 10_000 + i, s)))
            .collect();
        all.sort_by_key(|(t, i, _)| (*t, *i));
        return all.into_iter().map(|(_, _, s)| s.trim_end().to_string()).collect::<Vec<_>>().join("\n\n");
    }
    format!("{}\n\n{}", clean(first.0), clean(second.0))
}

const EDITED: &str = "both copies changed the same part of the note (not only appends); merge by hand";

/// Decide what to do with one conflict. `bases` are earlier versions of the
/// note from the history, newest first.
///
/// The merge is only ever "the text both copies share, then each copy's
/// addition": it never rewrites or drops a line. It is used only when that
/// is certainly what happened; anything that could be an edit is reported:
///
/// 1. One copy already holds every paragraph of the other (the same text,
///    an extension, or a note the resolver already merged the copy into):
///    keep the copy that holds everything. This makes a second pass over a
///    copy it already merged a no-op.
/// 2. The base is the **newest** committed version that either copy starts
///    with. If the other copy does not start with it too, one copy changed
///    or removed text the history had: reported.
/// 3. The merge point is the longest run of whole lines both copies start
///    with (at least the base: text both received after the last commit is
///    kept once), and it must fall between paragraphs.
/// 4. The two additions must not overlap: a line of one that is the same
///    as, or the start of, a line of the other is an edit, not an append.
pub fn decide(note: Copy<'_>, conflict: Copy<'_>, bases: &[String]) -> Decision {
    if note.text == conflict.text || note.text.trim_end() == conflict.text.trim_end() {
        return Decision::KeepNote;
    }
    if after_prefix(note.text, conflict.text).is_some() {
        return Decision::KeepNote;
    }
    if after_prefix(conflict.text, note.text).is_some() {
        return Decision::Write { text: conflict.text.to_string(), how: "the conflict copy extends the note" };
    }
    let (a, b) = (lf(note.text), lf(conflict.text));
    let p = common_line_prefix(&a, &b);
    let (ta, tb) = (&a[p..], &b[p..]);
    if holds_every_paragraph(ta, tb) {
        return Decision::KeepNote;
    }
    if holds_every_paragraph(tb, ta) {
        return Decision::Write { text: conflict.text.to_string(), how: "the conflict copy holds the note's additions" };
    }
    let Some(base) = bases.iter().filter(|s| !is_blank(s)).map(|s| lf(s)).find(|s| {
        after_prefix(&a, s).is_some() || after_prefix(&b, s).is_some()
    }) else {
        return Decision::Report(if bases.iter().all(|b| is_blank(b)) {
            "both copies changed the note and the history has no earlier version of it; merge by hand".into()
        } else {
            EDITED.into()
        });
    };
    if after_prefix(&a, &base).is_none() || after_prefix(&b, &base).is_none() {
        return Decision::Report(
            "one copy no longer starts with the note's last committed version (an edit, or an append made \
             before that version); merge by hand"
                .into(),
        );
    }
    if is_blank(ta) || is_blank(tb) {
        let text = if is_blank(ta) { conflict.text } else { note.text };
        return Decision::Write { text: text.to_string(), how: "one copy added nothing" };
    }
    let shared = &a[..p];
    let at_boundary = shared.trim().is_empty()
        || shared.lines().last().is_some_and(|l| l.trim().is_empty())
        || [ta, tb].iter().all(|t| t.lines().next().is_some_and(|l| l.trim().is_empty() || is_heading(l)));
    if !at_boundary || additions_overlap(ta, tb) {
        return Decision::Report(EDITED.into());
    }
    let mut text = shared.trim_end().to_string();
    text.push_str("\n\n");
    text.push_str(&merge_tails((ta, note.mtime_ns), (tb, conflict.mtime_ns)));
    text.push('\n');
    Decision::Write { text, how: "appends merged in time order" }
}

// ─── the store ──────────────────────────────────────────────────────────────

pub const MIGRATIONS: &[crate::migrate::Migration] = &[crate::migrate::Migration {
    version: 1,
    name: "adr047-vault-sync-conflicts",
    step: crate::migrate::Step::Sql(
        "CREATE TABLE IF NOT EXISTS conflicts (
            id            INTEGER PRIMARY KEY AUTOINCREMENT,
            conflict_path TEXT NOT NULL,
            note_path     TEXT NOT NULL,
            device        TEXT NOT NULL,
            stamp         TEXT NOT NULL,
            reason        TEXT NOT NULL,
            state         TEXT NOT NULL,
            detected_at   TEXT NOT NULL,
            closed_at     TEXT
        );
        CREATE UNIQUE INDEX IF NOT EXISTS idx_conflicts_open ON conflicts(conflict_path) WHERE state = 'open';
        CREATE TABLE IF NOT EXISTS resolutions (
            id            INTEGER PRIMARY KEY AUTOINCREMENT,
            conflict_path TEXT NOT NULL,
            note_path     TEXT NOT NULL,
            action        TEXT NOT NULL,
            moved_to      TEXT NOT NULL,
            at            TEXT NOT NULL
        )",
    ),
}];

/// This database and its migrations (ADR-043).
pub const SCHEMA: crate::migrate::Schema = crate::migrate::Schema { db: DB_PATH, migrations: MIGRATIONS };

pub async fn open(workspace_root: &Path) -> Result<SqlitePool> {
    open_at(&workspace_root.join(DB_PATH)).await
}

pub async fn open_at(db: &Path) -> Result<SqlitePool> {
    let pool = crate::db::open(db).await?;
    crate::migrate::migrate(&pool, &SCHEMA).await?;
    Ok(pool)
}

/// An open conflict: the source of an ADR-046 "what needs you" line
/// ("vault conflict #id: merge by hand").
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct OpenConflict {
    pub id: i64,
    pub conflict_path: String,
    pub note_path: String,
    pub device: String,
    pub stamp: String,
    pub reason: String,
    pub detected_at: String,
}

async fn report_open(pool: &SqlitePool, c: &ConflictName, conflict_path: &str, reason: &str) -> Result<()> {
    sqlx::query(
        "INSERT INTO conflicts (conflict_path, note_path, device, stamp, reason, state, detected_at)
         VALUES (?1, ?2, ?3, ?4, ?5, 'open', ?6)
         ON CONFLICT (conflict_path) WHERE state = 'open' DO UPDATE SET reason = excluded.reason",
    )
    .bind(conflict_path)
    .bind(&c.original)
    .bind(&c.device)
    .bind(&c.stamp)
    .bind(reason)
    .bind(crate::timestamp::now())
    .execute(pool)
    .await?;
    Ok(())
}

/// Close open rows whose conflict file is no longer in the vault (the
/// operator merged it, or the resolver did).
async fn close_missing(pool: &SqlitePool, ws: &Path, present: &[String]) -> Result<(u64, bool)> {
    let open: Vec<(i64, String)> = sqlx::query_as("SELECT id, conflict_path FROM conflicts WHERE state = 'open'")
        .fetch_all(pool)
        .await?;
    let mut n = 0;
    for (id, path) in open {
        if !present.iter().any(|p| *p == path) {
            if !crate::swarm::switch::role_now(ws).acts() {
                return Ok((n, true));
            }
            sqlx::query("UPDATE conflicts SET state = 'closed', closed_at = ?2 WHERE id = ?1")
                .bind(id)
                .bind(crate::timestamp::now())
                .execute(pool)
                .await?;
            n += 1;
        }
    }
    Ok((n, false))
}

pub async fn list_open(pool: &SqlitePool) -> Result<Vec<OpenConflict>> {
    let rows = sqlx::query(
        "SELECT id, conflict_path, note_path, device, stamp, reason, detected_at
         FROM conflicts WHERE state = 'open' ORDER BY id",
    )
    .fetch_all(pool)
    .await?;
    Ok(rows
        .into_iter()
        .map(|r| OpenConflict {
            id: r.get("id"),
            conflict_path: r.get("conflict_path"),
            note_path: r.get("note_path"),
            device: r.get("device"),
            stamp: r.get("stamp"),
            reason: r.get("reason"),
            detected_at: r.get("detected_at"),
        })
        .collect())
}

// ─── the pass ───────────────────────────────────────────────────────────────

#[derive(Debug, Default, Clone, Serialize, PartialEq, Eq)]
pub struct ResolveReport {
    /// Notes rewritten with a merge (note paths).
    pub merged: Vec<String>,
    /// Conflict copies the note already contained.
    pub contained: Vec<String>,
    /// Conflicts reported for the operator (conflict paths).
    pub reported: Vec<String>,
    /// Open rows closed because their file is gone.
    pub closed: u64,
    /// Conflict copies skipped because a note involved is excluded
    /// (credential content); never listed by path.
    pub excluded: usize,
    /// Conflicts left for the next pass (the note changed while merging).
    pub retry: usize,
    /// Conflicts whose handling failed (logged); tried again next pass.
    pub failed: usize,
    /// ADR-049 S7 (ruling D-S7.2): the pass did not run because this node is
    /// not the primary (the resolver follows the primary).
    pub not_primary: bool,
}

/// The resolver's lock: an exclusive `flock` on this file for the whole
/// pass, so the monitor's pass and a manual `nucleus vault-sync resolve`
/// never work on the same copy at once. The kernel releases it when the
/// process dies.
pub const LOCK_PATH: &str = "memory/vault_sync/resolve.lock";

/// Held for one pass.
pub struct ResolveLock {
    _file: std::fs::File,
}

impl ResolveLock {
    /// Take the lock, waiting up to `wait` for a pass that holds it.
    pub async fn acquire(workspace_root: &Path, wait: std::time::Duration) -> Result<Self> {
        let path = workspace_root.join(LOCK_PATH);
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
        }
        let file = std::fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(&path)
            .with_context(|| format!("opening {}", path.display()))?;
        let deadline = tokio::time::Instant::now() + wait;
        loop {
            match file.try_lock() {
                Ok(()) => return Ok(Self { _file: file }),
                Err(std::fs::TryLockError::WouldBlock) if tokio::time::Instant::now() < deadline => {
                    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
                }
                Err(std::fs::TryLockError::WouldBlock) => {
                    bail!("another conflict-resolver pass is running; try again when it has finished")
                }
                Err(std::fs::TryLockError::Error(e)) => {
                    return Err(e).with_context(|| format!("locking {}", path.display()))
                }
            }
        }
    }
}

/// One resolver pass over the vault, under [`ResolveLock`]. Only the
/// primary runs it. `ex` should be the floor and the content rules only
/// (`Exclusions::new(&[], content_regex)`): a conflict copy under a
/// `[vault_search] exclude` folder syncs like any file and is resolved too.
pub async fn resolve(
    vault: &Path,
    workspace_root: &Path,
    ex: &Exclusions,
    history: Option<&History>,
    pool: &SqlitePool,
) -> Result<ResolveReport> {
    // ADR-049 S7, D-S7.2: the resolver follows the primary; on a worker the
    // pass changes nothing (the primary's resolver handles the conflicts,
    // whose files the file-sync tool carries).
    if !crate::swarm::switch::role_now(workspace_root).acts() {
        return Ok(ResolveReport { not_primary: true, ..ResolveReport::default() });
    }
    let _lock = ResolveLock::acquire(workspace_root, std::time::Duration::from_secs(10)).await?;
    if !crate::swarm::switch::role_now(workspace_root).acts() {
        return Ok(ResolveReport { not_primary: true, ..ResolveReport::default() });
    }
    let walk = {
        let (vault, ex) = (vault.to_path_buf(), ex.clone());
        tokio::task::spawn_blocking(move || scan::walk(&vault, &ex)).await??
    };
    let mut report = ResolveReport::default();
    let mut present: Vec<String> = Vec::new();
    let stamp = chrono::Utc::now().format("%Y%m%dT%H%M%SZ").to_string();
    for f in walk.files.iter() {
        if !crate::swarm::switch::role_now(workspace_root).acts() {
            report.not_primary = true;
            return Ok(report);
        }
        let Some(name) = parse_name(&f.rel) else { continue };
        let raw_original = match original_raw(&f.raw_rel) {
            Some(p) => p,
            None => continue,
        };
        // Excluded original (by path) is never touched or listed.
        if ex.path_excluded(&name.original) {
            report.excluded += 1;
            continue;
        }
        // One conflict that fails (an IO error, the database) does not stop
        // the others; it is tried again at the next pass.
        let one = async {
            let outcome = resolve_one(&walk.root, vault, workspace_root, f, &raw_original, &name, ex, history).await?;
            if !crate::swarm::switch::role_now(workspace_root).acts() {
                report.not_primary = true;
                return anyhow::Ok(());
            }
            match outcome {
                One::Demoted => report.not_primary = true,
                One::Excluded => report.excluded += 1,
                One::Retry => {
                    report.retry += 1;
                    present.push(f.rel.clone());
                }
                One::Report(reason) => {
                    present.push(f.rel.clone());
                    report_open(pool, &name, &f.rel, &reason).await?;
                    tracing::warn!(conflict = %f.rel, %reason, "vault sync: conflict left for the operator");
                    report.reported.push(f.rel.clone());
                }
                One::Done { merged, action } => {
                    // The note now holds the copy. If the move fails, the
                    // next pass finds the copy contained and only moves it.
                    let moved = move_out(vault, &f.raw_rel, &workspace_root.join(RESOLVED_DIR).join(&stamp))?;
                    if !crate::swarm::switch::role_now(workspace_root).acts() {
                        report.not_primary = true;
                        return anyhow::Ok(());
                    }
                    sqlx::query(
                        "INSERT INTO resolutions (conflict_path, note_path, action, moved_to, at) VALUES (?1, ?2, ?3, ?4, ?5)",
                    )
                    .bind(&f.rel)
                    .bind(&name.original)
                    .bind(action)
                    .bind(moved.to_string_lossy().as_ref())
                    .bind(crate::timestamp::now())
                    .execute(pool)
                    .await?;
                    if merged {
                        report.merged.push(name.original.clone());
                    } else {
                        report.contained.push(f.rel.clone());
                    }
                }
            }
            anyhow::Ok(())
        }
        .await;
        if report.not_primary {
            return Ok(report);
        }
        if let Err(e) = one {
            tracing::error!(conflict = %f.rel, "vault sync: resolving a conflict failed: {e:#}");
            report.failed += 1;
            if !present.contains(&f.rel) && vault.join(&f.raw_rel).exists() {
                present.push(f.rel.clone());
            }
        }
    }
    if !crate::swarm::switch::role_now(workspace_root).acts() {
        report.not_primary = true;
        return Ok(report);
    }
    (report.closed, report.not_primary) = close_missing(pool, workspace_root, &present).await?;
    Ok(report)
}

enum One {
    Demoted,
    Excluded,
    Retry,
    Report(String),
    Done { merged: bool, action: &'static str },
}

/// The on-disk path of the note a conflict copy belongs to.
pub fn original_raw(raw_rel: &Path) -> Option<PathBuf> {
    let file = raw_rel.file_name()?.to_str()?;
    let c = parse_name(file)?;
    Some(match raw_rel.parent() {
        Some(p) => p.join(c.original),
        None => PathBuf::from(c.original),
    })
}

async fn resolve_one(
    root: &fsx::Root,
    vault: &Path,
    workspace_root: &Path,
    f: &scan::VaultFile,
    raw_original: &Path,
    name: &ConflictName,
    ex: &Exclusions,
    history: Option<&History>,
) -> Result<One> {
    if !f.is_markdown() {
        return Ok(One::Report("not a markdown note; the resolver merges notes only".into()));
    }
    if f.size > super::super::MAX_NOTE_BYTES {
        return Ok(One::Report("over the size limit; not read".into()));
    }
    let conflict_text = match root.read_note(&f.raw_rel) {
        Ok(Some(t)) => t,
        Ok(None) => return Ok(One::Report("over the size limit; not read".into())),
        Err(_) => return Ok(One::Retry),
    };
    let (note_file, note_id) = match root.open_file(raw_original) {
        Ok(x) => x,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Ok(One::Report("the note itself is gone (deleted or renamed on a machine)".into()))
        }
        Err(_) => return Ok(One::Report("the note cannot be opened (not a regular file)".into())),
    };
    let note_text = match super::super::read_capped(note_file) {
        Ok(Some(t)) => t,
        Ok(None) => return Ok(One::Report("the note is over the size limit; not read".into())),
        Err(_) => return Ok(One::Report("the note is not readable UTF-8".into())),
    };
    if ex.content_excluded(&note_text) || ex.content_excluded(&conflict_text) {
        return Ok(One::Excluded);
    }
    let mut bases = Vec::new();
    if let Some(h) = history {
        for commit in h.commits_of(&name.original, HISTORY_DEPTH).await.unwrap_or_default() {
            if let Some(t) = h.show(&commit, &name.original).await.unwrap_or(None) {
                bases.push(t);
            }
        }
    }
    let decision = decide(
        Copy { text: &note_text, mtime_ns: note_id.mtime_ns },
        Copy { text: &conflict_text, mtime_ns: f.mtime_ns },
        &bases,
    );
    match decision {
        Decision::KeepNote => Ok(One::Done { merged: false, action: "contained" }),
        Decision::Report(r) => Ok(One::Report(r)),
        Decision::Write { text, how } => {
            if !crate::swarm::switch::role_now(workspace_root).acts() {
                return Ok(One::Demoted);
            }
            if !replace_note(root, vault, raw_original, &note_id, &text)? {
                return Ok(One::Retry);
            }
            Ok(One::Done { merged: true, action: how })
        }
    }
}

/// Replace the note with `text` when it is still the file that was read.
/// The new text goes to a temporary file in the same folder, then is
/// renamed over the note. `false` when the note changed in between.
fn replace_note(root: &fsx::Root, vault: &Path, raw: &Path, read: &Ident, text: &str) -> Result<bool> {
    // Opened again through the root (no symlink at any component).
    let (_f, now) = match root.open_file(raw) {
        Ok(x) => x,
        Err(_) => return Ok(false),
    };
    if !same_ident(&now, read) {
        return Ok(false);
    }
    let path = vault.join(raw);
    let dir = path.parent().context("note has no folder")?;
    let mode = std::fs::symlink_metadata(&path)?.permissions();
    let mut tmp = tempfile::Builder::new().prefix(".nucleus-merge-").tempfile_in(dir)?;
    std::io::Write::write_all(&mut tmp, text.as_bytes())?;
    tmp.as_file().set_permissions(mode)?;
    tmp.as_file().sync_all()?;
    // Checked again right before the rename: a write by Syncthing or
    // Obsidian while the merge was written is not overwritten.
    match root.open_file(raw) {
        Ok((_f, again)) if same_ident(&again, read) => {}
        _ => return Ok(false),
    }
    tmp.persist(&path).map_err(|e| e.error)?;
    Ok(true)
}

fn same_ident(a: &Ident, b: &Ident) -> bool {
    a.dev == b.dev && a.ino == b.ino && a.size == b.size && a.mtime_ns == b.mtime_ns && a.ctime_ns == b.ctime_ns
}

/// Move a conflict copy out of the vault, keeping its relative path.
fn move_out(vault: &Path, raw_rel: &Path, dest_root: &Path) -> Result<PathBuf> {
    let from = vault.join(raw_rel);
    let to = dest_root.join(raw_rel);
    if let Some(p) = to.parent() {
        std::fs::create_dir_all(p)?;
    }
    if std::fs::rename(&from, &to).is_err() {
        // Another file system: copy, make the copy durable, then remove.
        std::fs::copy(&from, &to).with_context(|| format!("copying {}", from.display()))?;
        std::fs::File::open(&to).and_then(|f| f.sync_all()).with_context(|| format!("syncing {}", to.display()))?;
        if let Some(p) = to.parent() {
            std::fs::File::open(p).and_then(|d| d.sync_all()).with_context(|| format!("syncing {}", p.display()))?;
        }
        std::fs::remove_file(&from).with_context(|| format!("removing {}", from.display()))?;
    }
    Ok(to)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_syncthing_conflict_names() {
        let c = parse_name("2-Daily-Notes/2026-11-11.sync-conflict-20261111-101500-ABCDEF7.md").unwrap();
        assert_eq!(c.original, "2-Daily-Notes/2026-11-11.md");
        assert_eq!(c.stamp, "20261111-101500");
        assert_eq!(c.device, "ABCDEF7");
        assert_eq!(parse_name("Home.sync-conflict-20261111-101500-ABCDEF7.md").unwrap().original, "Home.md");
        assert_eq!(parse_name("a/Makefile.sync-conflict-20261111-101500-ABCDEF7").unwrap().original, "a/Makefile");
        assert!(parse_name("2-Daily-Notes/2026-11-11.md").is_none());
        assert!(parse_name("notes about sync-conflict files.md").is_none());
        assert_eq!(
            original_raw(Path::new("a b/x.sync-conflict-20261111-101500-ABCDEF7.md")).unwrap(),
            PathBuf::from("a b/x.md")
        );
    }

    fn c(text: &str, t: i128) -> Copy<'_> {
        Copy { text, mtime_ns: t }
    }

    #[test]
    fn two_daily_appends_merge_in_time_order() {
        let base = "---\ncreated: 2026-11-11\n---\n# 2026-11-11\n\n## 08:00\nwoke up\n".to_string();
        let mac = format!("{base}\n## 10:15\nfrom the mac\n");
        let lab = format!("{base}\n## 09:40\nfrom the homelab\n");
        // The homelab copy was written later but its block is earlier.
        let d = decide(c(&mac, 1), c(&lab, 2), &[base.clone()]);
        let Decision::Write { text, how } = d else { panic!("{d:?}") };
        assert_eq!(how, "appends merged in time order");
        let i_lab = text.find("from the homelab").unwrap();
        let i_mac = text.find("from the mac").unwrap();
        assert!(text.starts_with(&base.trim_end()));
        assert!(i_lab < i_mac, "{text}");
        assert_eq!(text.matches("woke up").count(), 1);
    }

    #[test]
    fn untimed_appends_go_in_modification_order() {
        let base = "# Inbox thoughts\n\nfirst\n".to_string();
        let a = format!("{base}\n<!-- appended 2026-11-11 via whatsapp-braindump -->\n\nalpha\n");
        let b = format!("{base}\n<!-- appended 2026-11-11 via whatsapp-braindump -->\n\nbeta\n");
        let Decision::Write { text, .. } = decide(c(&a, 20), c(&b, 10), &[base.clone()]) else { panic!() };
        assert!(text.find("beta").unwrap() < text.find("alpha").unwrap(), "b changed first: {text}");
        // The newest base that both start with is used, not an older one.
        let older = "# Inbox thoughts\n".to_string();
        let Decision::Write { text: t2, .. } = decide(c(&a, 20), c(&b, 10), &[base.clone(), older]) else { panic!() };
        assert_eq!(t2.matches("first").count(), 1);
    }

    #[test]
    fn contained_and_extending_copies() {
        assert_eq!(decide(c("a\nb\n", 1), c("a\nb\n", 2), &[]), Decision::KeepNote);
        assert_eq!(decide(c("a\nb\nc\n", 1), c("a\nb", 2), &[]), Decision::KeepNote);
        let d = decide(c("a\nb", 1), c("a\nb\nc\n", 2), &[]);
        assert!(matches!(d, Decision::Write { ref text, .. } if text == "a\nb\nc\n"), "{d:?}");
        // A prefix that ends inside a line is not an append.
        assert!(matches!(decide(c("a\nbc", 1), c("a\nb", 2), &[]), Decision::Report(_)));
    }

    #[test]
    fn same_paragraph_edits_are_reported() {
        let base = "# Plan\n\nship on friday\n\nrisks: none\n".to_string();
        let a = "# Plan\n\nship on monday\n\nrisks: none\n";
        let b = "# Plan\n\nship on thursday\n\nrisks: none\n";
        let d = decide(c(a, 1), c(b, 2), &[base]);
        assert!(matches!(d, Decision::Report(ref r) if r.contains("same part")), "{d:?}");
        // No history: two diverging copies are reported, not concatenated.
        let d = decide(c("x\none\n", 1), c("x\ntwo\n", 2), &[]);
        assert!(matches!(d, Decision::Report(ref r) if r.contains("no earlier version")), "{d:?}");
    }

    /// Review H1: text that reached both machines after the last history
    /// commit is in both copies; it is kept once.
    #[test]
    fn text_shared_after_the_last_commit_is_not_duplicated() {
        let b = "# 2026-11-11\n\n## 08:00\nwoke up\n".to_string();
        let shared = format!("{b}\n## 09:00\nsynced to both before the split\n");
        let mac = format!("{shared}\n## 10:15\nfrom the mac\n");
        let lab = format!("{shared}\n## 09:40\nfrom the homelab\n");
        let d = decide(c(&mac, 1), c(&lab, 2), &[b.clone()]);
        let Decision::Write { text, .. } = d else { panic!("{d:?}") };
        assert_eq!(text.matches("synced to both").count(), 1, "{text}");
        assert_eq!(text.matches("woke up").count(), 1, "{text}");
        assert!(text.find("09:00").unwrap() < text.find("09:40").unwrap());
        assert!(text.find("from the homelab").unwrap() < text.find("from the mac").unwrap(), "{text}");
        // A truncated newer commit (Obsidian rewrote the note while it was
        // committed) is no different.
        let truncated = "# 2026-11-11\n".to_string();
        let Decision::Write { text: t2, .. } = decide(c(&mac, 1), c(&lab, 2), &[truncated, b]) else { panic!() };
        assert_eq!(t2, text);
    }

    /// Review H2: an older title-only commit is a start of both copies, but
    /// the newest commit is a start of one only: one copy edited the
    /// paragraph. Reported, never concatenated.
    #[test]
    fn an_edit_is_not_merged_as_an_append_with_a_realistic_history() {
        let v1 = "# Title\n".to_string();
        let v2 = "# Title\n\nparagraph A\n".to_string();
        let edited = "# Title\n\nparagraph A edited\n";
        let appended = "# Title\n\nparagraph A\n\nnew line\n";
        for (x, y) in [(edited, appended), (appended, edited)] {
            for (tx, ty) in [(1, 2), (2, 1)] {
                let d = decide(c(x, tx), c(y, ty), &[v2.clone(), v1.clone()]);
                assert!(matches!(d, Decision::Report(_)), "{d:?}");
            }
        }
        // The same when the paragraph never reached the history: the
        // additions overlap.
        let d = decide(c(edited, 1), c(appended, 2), &[v1.clone()]);
        assert!(matches!(d, Decision::Report(ref r) if r.contains("same part")), "{d:?}");
        // A timed daily note: the 08:00 block edited on one side, 09:40
        // appended on the other.
        let day = "# 2026-11-11\n\n## 08:00\nwoke up\n";
        let a = "# 2026-11-11\n\n## 08:00\nwoke up late\n";
        let b = format!("{day}\n## 09:40\nfrom the homelab\n");
        for bases in [vec![day.to_string(), "# 2026-11-11\n".into()], vec!["# 2026-11-11\n".to_string()]] {
            let d = decide(c(a, 1), c(&b, 2), &bases);
            assert!(matches!(d, Decision::Report(_)), "{bases:?}: {d:?}");
        }
        // Two machines edited the same paragraph with a title-only commit.
        let plan = "# Plan\n".to_string();
        let d = decide(c("# Plan\n\nship on monday\n", 1), c("# Plan\n\nship on thursday\n", 2), &[plan]);
        assert!(matches!(d, Decision::Report(_)), "{d:?}");
    }

    /// Review M1: a second decision over a copy already merged keeps the
    /// note, whichever way the blocks sorted.
    #[test]
    fn deciding_again_over_a_merged_copy_keeps_the_note() {
        let base = "# 2026-11-11\n\n## 08:00\nwoke up\n".to_string();
        let note = format!("{base}\n## 09:40\nfrom the mac\n");
        let copy = format!("{base}\n## 10:15\nfrom the homelab\n");
        let Decision::Write { text: merged, .. } = decide(c(&note, 1), c(&copy, 2), &[base.clone()]) else { panic!() };
        assert!(merged.find("from the mac").unwrap() < merged.find("from the homelab").unwrap());
        assert_eq!(decide(c(&merged, 3), c(&copy, 2), &[base.clone()]), Decision::KeepNote);
        // Also after the history committed the merged note.
        assert_eq!(decide(c(&merged, 3), c(&copy, 2), &[merged.clone(), base.clone()]), Decision::KeepNote);
        // The untimed order too.
        let a = format!("{base}\nalpha\n");
        let b = format!("{base}\nbeta\n");
        let Decision::Write { text: m2, .. } = decide(c(&a, 2), c(&b, 1), &[base.clone()]) else { panic!() };
        assert_eq!(decide(c(&m2, 3), c(&a, 2), &[base.clone()]), Decision::KeepNote);
        assert_eq!(decide(c(&m2, 3), c(&b, 1), &[base]), Decision::KeepNote);
    }

    /// The operator's appends via the brain dump repeat the same separator
    /// comment; that is not an overlap.
    #[test]
    fn repeated_separator_comments_are_not_an_edit() {
        let base = "# Inbox thoughts\n\nfirst\n".to_string();
        let sep = "<!-- appended 2026-11-11 via whatsapp-braindump -->";
        let a = format!("{base}\nalpha one\n\n{sep}\n\nalpha two\n");
        let b = format!("{base}\nbeta one\n\n{sep}\n\nbeta two\n");
        let d = decide(c(&a, 1), c(&b, 2), &[base]);
        let Decision::Write { text, .. } = d else { panic!("{d:?}") };
        for w in ["alpha one", "alpha two", "beta one", "beta two"] {
            assert_eq!(text.matches(w).count(), 1, "{text}");
        }
    }

    fn write(root: &Path, rel: &str, text: &str) {
        let p = root.join(rel);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, text).unwrap();
    }

    #[tokio::test]
    async fn resolver_pass_merges_reports_and_closes() {
        let ws = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(ws.path().join("memory")).unwrap();
        let v = tempfile::tempdir().unwrap();
        let vault = v.path();
        let base = "# 2026-11-11\n\n## 08:00\nwoke up\n";
        write(vault, "2-Daily-Notes/2026-11-11.md", base);
        write(vault, "3-Projects/Alpha/plan.md", "# Plan\n\nship on friday\n");
        write(vault, "4-Areas/Router/setup.md", "# Router\n\nshared\n");
        let ex = Exclusions::new(&[], "").unwrap();
        let h = History::new("git", ws.path(), "memory/vault_history.git", vault).unwrap();
        let sx = super::super::stignore::collect(vault, "").unwrap();
        h.commit(&sx, "vault history").await.unwrap();

        // Two machines append to the daily note; two edit the plan; a
        // credential lands in a router-note conflict.
        write(vault, "2-Daily-Notes/2026-11-11.md", &format!("{base}\n## 10:15\nfrom the mac\n"));
        write(
            vault,
            "2-Daily-Notes/2026-11-11.sync-conflict-20261111-101600-HOMELAB.md",
            &format!("{base}\n## 09:40\nfrom the homelab\n"),
        );
        write(vault, "3-Projects/Alpha/plan.md", "# Plan\n\nship on monday\n");
        write(vault, "3-Projects/Alpha/plan.sync-conflict-20261111-101700-HOMELAB.md", "# Plan\n\nship on thursday\n");
        write(
            vault,
            "4-Areas/Router/setup.sync-conflict-20261111-101800-HOMELAB.md",
            "# Router\n\nshared\nPassword: hunter2hunter2\n",
        );

        let pool = open(ws.path()).await.unwrap();
        let r = resolve(vault, ws.path(), &ex, Some(&h), &pool).await.unwrap();
        assert_eq!(r.merged, vec!["2-Daily-Notes/2026-11-11.md"]);
        assert_eq!(r.reported, vec!["3-Projects/Alpha/plan.sync-conflict-20261111-101700-HOMELAB.md"]);
        assert_eq!(r.excluded, 1, "the credential copy is not read into a merge or listed");
        let daily = std::fs::read_to_string(vault.join("2-Daily-Notes/2026-11-11.md")).unwrap();
        assert!(daily.find("from the homelab").unwrap() < daily.find("from the mac").unwrap(), "{daily}");
        assert!(!vault.join("2-Daily-Notes/2026-11-11.sync-conflict-20261111-101600-HOMELAB.md").exists());
        let moved: Vec<_> = walkdir(ws.path().join(RESOLVED_DIR));
        assert_eq!(moved.len(), 1, "the merged copy is kept outside the vault: {moved:?}");

        let open_rows = list_open(&pool).await.unwrap();
        assert_eq!(open_rows.len(), 1);
        assert_eq!(open_rows[0].note_path, "3-Projects/Alpha/plan.md");
        // A second pass does not duplicate the row.
        resolve(vault, ws.path(), &ex, Some(&h), &pool).await.unwrap();
        assert_eq!(list_open(&pool).await.unwrap().len(), 1);
        // The operator merges by hand and removes the copy: the row closes.
        std::fs::remove_file(vault.join("3-Projects/Alpha/plan.sync-conflict-20261111-101700-HOMELAB.md")).unwrap();
        let r = resolve(vault, ws.path(), &ex, Some(&h), &pool).await.unwrap();
        assert_eq!(r.closed, 1);
        assert!(list_open(&pool).await.unwrap().is_empty());
    }

    /// ADR-049 S7 (D-S7.2): on a worker the resolver changes nothing; on the
    /// primary it runs.
    #[tokio::test]
    async fn the_resolver_runs_only_on_the_primary() {
        use crate::swarm::test_support::{self, Gate, PRIMARY};
        let ws = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(ws.path().join("memory")).unwrap();
        let v = tempfile::tempdir().unwrap();
        let vault = v.path();
        write(vault, "3-Projects/Alpha/plan.md", "# Plan\n\nship on monday\n");
        write(vault, "3-Projects/Alpha/plan.sync-conflict-20261111-101700-HOMELAB.md", "# Plan\n\nship on thursday\n");
        let ex = Exclusions::new(&[], "").unwrap();
        let pool = open(ws.path()).await.unwrap();
        test_support::set_gate(ws.path(), Gate::NotPrimary, "");
        let r = resolve(vault, ws.path(), &ex, None, &pool).await.unwrap();
        assert!(r.not_primary && r.reported.is_empty());
        assert!(list_open(&pool).await.unwrap().is_empty(), "nothing recorded on a worker");
        test_support::set_gate(ws.path(), PRIMARY, "");
        let r = resolve(vault, ws.path(), &ex, None, &pool).await.unwrap();
        assert!(!r.not_primary);
        assert_eq!(r.reported.len(), 1);
    }

    #[tokio::test]
    async fn demotion_while_waiting_for_the_resolver_lock_stops_the_pass() {
        use crate::swarm::test_support::{self, Gate, PRIMARY};
        let ws = test_support::ws(PRIMARY);
        let vault = tempfile::tempdir().unwrap();
        let copy = "plan.sync-conflict-20261111-101700-HOMELAB.md";
        write(vault.path(), "plan.md", "# Plan\n\nMonday\n");
        write(vault.path(), copy, "# Plan\n\nThursday\n");
        let ex = Exclusions::new(&[], "").unwrap();
        let pool = open(ws.path()).await.unwrap();
        let held = ResolveLock::acquire(ws.path(), std::time::Duration::ZERO).await.unwrap();
        let running = resolve(vault.path(), ws.path(), &ex, None, &pool);
        let demote = async {
            test_support::set_gate(ws.path(), Gate::NotPrimary, "");
            drop(held);
        };
        let (report, ()) = tokio::join!(biased; running, demote);
        assert!(report.unwrap().not_primary);
        assert!(vault.path().join(copy).exists());
        assert!(list_open(&pool).await.unwrap().is_empty());
    }

    /// Review M1 and L4: a pass whose move fails after the note was
    /// written leaves the copy; the next pass finds it contained and does
    /// not append it again. The failure does not stop the other conflicts.
    /// Two passes at once are serialized by the lock.
    #[tokio::test]
    async fn repeated_and_concurrent_passes_do_not_duplicate() {
        let ws = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(ws.path().join("memory/vault_sync")).unwrap();
        let v = tempfile::tempdir().unwrap();
        let vault = v.path();
        let base = "# 2026-11-11\n\n## 08:00\nwoke up\n";
        let daily = "2-Daily-Notes/2026-11-11.md";
        let copy = "2-Daily-Notes/2026-11-11.sync-conflict-20261111-101600-HOMELAB.md";
        write(vault, daily, base);
        write(vault, "3-Projects/Alpha/plan.md", "# Plan\n\nship on friday\n");
        let ex = Exclusions::new(&[], "").unwrap();
        let h = History::new("git", ws.path(), "memory/vault_history.git", vault).unwrap();
        h.commit(&super::super::stignore::collect(vault, "").unwrap(), "vault history").await.unwrap();
        // The note's block sorts before the copy's.
        write(vault, daily, &format!("{base}\n## 09:40\nfrom the mac\n"));
        write(vault, copy, &format!("{base}\n## 10:15\nfrom the homelab\n"));
        write(vault, "3-Projects/Alpha/plan.md", "# Plan\n\nship on monday\n");
        write(vault, "3-Projects/Alpha/plan.sync-conflict-20261111-101700-HOMELAB.md", "# Plan\n\nship on thursday\n");
        let pool = open(ws.path()).await.unwrap();

        // The move out of the vault fails: the resolved folder is a file.
        std::fs::write(ws.path().join(RESOLVED_DIR), "in the way").unwrap();
        let r = resolve(vault, ws.path(), &ex, Some(&h), &pool).await.unwrap();
        assert_eq!(r.failed, 1, "{r:?}");
        assert_eq!(r.reported.len(), 1, "the other conflict is still handled: {r:?}");
        assert!(vault.join(copy).exists());
        let once = std::fs::read_to_string(vault.join(daily)).unwrap();
        assert_eq!(once.matches("from the homelab").count(), 1, "{once}");
        assert_eq!(list_open(&pool).await.unwrap().len(), 1, "the failed copy is not closed or listed");

        // Next pass: the copy is contained, only moved.
        std::fs::remove_file(ws.path().join(RESOLVED_DIR)).unwrap();
        let r = resolve(vault, ws.path(), &ex, Some(&h), &pool).await.unwrap();
        assert_eq!(r.contained, vec![copy.to_string()], "{r:?}");
        assert!(r.merged.is_empty());
        assert_eq!(std::fs::read_to_string(vault.join(daily)).unwrap(), once);
        assert!(!vault.join(copy).exists());

        // Two passes at once over a fresh copy: one merges, one finds nothing.
        write(vault, "2-Daily-Notes/2026-11-11.sync-conflict-20261111-111600-DESKTOP.md", &format!("{once}\n## 11:30\nfrom the desk\n"));
        write(vault, daily, &format!("{once}\n## 11:05\nfrom the mac again\n"));
        let (r1, r2) = tokio::join!(
            resolve(vault, ws.path(), &ex, Some(&h), &pool),
            resolve(vault, ws.path(), &ex, Some(&h), &pool)
        );
        let (r1, r2) = (r1.unwrap(), r2.unwrap());
        assert_eq!(r1.merged.len() + r2.merged.len(), 1, "{r1:?} {r2:?}");
        let text = std::fs::read_to_string(vault.join(daily)).unwrap();
        for w in ["from the mac\n", "from the homelab", "from the desk", "from the mac again"] {
            assert_eq!(text.matches(w).count(), 1, "{w}: {text}");
        }
        // The lock is a real flock: held, a pass waits and then gives up.
        // Take it with a wait, never a single try: a child that another
        // test thread is forking (git) holds a copy of every descriptor,
        // this lock's included, until it execs, so the flock can stay
        // taken for a moment after the passes above dropped it.
        let _held = ResolveLock::acquire(ws.path(), std::time::Duration::from_secs(10)).await.unwrap();
        assert!(ResolveLock::acquire(ws.path(), std::time::Duration::from_millis(100)).await.is_err());
    }

    fn walkdir(p: PathBuf) -> Vec<PathBuf> {
        let mut out = Vec::new();
        let mut stack = vec![p];
        while let Some(d) = stack.pop() {
            for e in std::fs::read_dir(&d).into_iter().flatten().flatten() {
                if e.file_type().unwrap().is_dir() {
                    stack.push(e.path());
                } else {
                    out.push(e.path());
                }
            }
        }
        out
    }
}
