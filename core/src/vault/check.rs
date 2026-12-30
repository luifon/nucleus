//! Vault check (ADR-035): a deterministic structural report over the vault,
//! with one safe fix.
//!
//! No Claude session is involved. The report covers:
//!
//! - **duplicates** — the same file name in several folders; near-identical
//!   titles; a series of three or more dated notes on one theme in one
//!   folder (notes that should have been appends, CLAUDE.md Rule 9.4); and
//!   notes whose bodies are near-identical (MinHash over 5-word shingles).
//! - **broken links** — `[[targets]]` that resolve to no file. Links in
//!   code are ignored; `|alias`, table-escaped `\|alias`, `#heading` and
//!   `#^block` suffixes are handled. Resolution follows Obsidian: case-
//!   insensitive, by file name anywhere in the vault or by path suffix.
//! - **orphans** — notes no other note links to (exempt globs apply).
//! - **frontmatter** — missing block, invalid YAML, or a missing required
//!   key (Rule 9.7).
//! - **unknown source** — `source:` values outside the configured
//!   vocabulary, grouped by value.
//! - **empty files** — 0-byte files, empty notes, canvases with no nodes.
//! - **oversized** — notes over [`super::MAX_NOTE_BYTES`], skipped unread.
//! - **sync conflicts** — Syncthing `.sync-conflict` copies the ADR-047
//!   resolver left (it merges appends on the primary and reports the rest).
//!   A conflict copy is listed only here: it is not analysed as a note.
//!
//! The fix (only with `apply`, recorded on its finding; see the "fixes"
//! section for the checks it makes before it touches a file): move an
//! empty file whose name starts with `Untitled` (Obsidian's default name
//! for a new note, canvas or base) and that nothing links to into the
//! quarantine.
//!
//! The check never writes into a note. A missing or empty `created:` key
//! is a `frontmatter` finding for the operator. Notes are otherwise never
//! moved or renamed. Excluded paths and credential notes are never read
//! for findings, never listed, and never modified.

use super::exclude::{Exclusions, GlobSet};
use super::fsx::{self, Root};
use super::note::{self, Frontmatter, ParsedNote};
use super::scan::{self, VaultFile};
use crate::config::VaultCheckConfig;
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use sqlx::{Row, SqlitePool};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::Path;
use unicode_normalization::UnicodeNormalization;

pub const DB_PATH: &str = "memory/vault_check.db";

/// How many runs keep their full finding list. Older runs keep only their
/// counts, which is all the trend needs.
const KEEP_FINDINGS_FOR_RUNS: i64 = 26;

pub const KIND_DUPLICATE_NAME: &str = "duplicate_name";
pub const KIND_SIMILAR_TITLE: &str = "similar_title";
pub const KIND_DATED_SERIES: &str = "dated_series";
pub const KIND_DUPLICATE_CONTENT: &str = "duplicate_content";
pub const KIND_BROKEN_LINK: &str = "broken_link";
pub const KIND_ORPHAN: &str = "orphan";
pub const KIND_FRONTMATTER: &str = "frontmatter";
pub const KIND_UNKNOWN_SOURCE: &str = "unknown_source";
pub const KIND_EMPTY_FILE: &str = "empty_file";
pub const KIND_OVERSIZED: &str = "oversized";
pub const KIND_SYNC_CONFLICT: &str = "sync_conflict";

// ─── wire types ─────────────────────────────────────────────────────────────

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Finding {
    /// One of the `KIND_*` values.
    pub kind: String,
    /// The note the finding is about; `None` for group findings.
    pub path: Option<String>,
    pub detail: String,
    /// Other paths involved: the members of a group finding, the notes of
    /// an unknown `source:` value, or, for a broken link, a folder whose
    /// name equals the link target.
    pub related: Vec<String>,
    pub fixed: bool,
    /// What `--apply` did, when it did something.
    pub fix_action: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct CheckCounts {
    /// Duplicate groups (same name, similar title, dated series, same content).
    pub duplicates: i64,
    pub broken_links: i64,
    pub orphans: i64,
    pub missing_frontmatter: i64,
    /// Notes whose `source:` is outside the vocabulary.
    pub unknown_source: i64,
    pub empty_files: i64,
    /// Notes over the size limit, not checked.
    pub oversized: i64,
    /// Syncthing conflict copies left in the vault (ADR-047).
    pub sync_conflicts: i64,
    /// Fixes applied in this run.
    pub fixed: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CheckReport {
    pub run_id: Option<i64>,
    pub started_at: String,
    pub finished_at: String,
    /// `manual` or `scheduled`.
    pub trigger: String,
    pub applied: bool,
    pub notes_scanned: i64,
    /// Files skipped by the exclusion rules (paths and credential notes).
    pub files_excluded: i64,
    pub duration_ms: i64,
    pub counts: CheckCounts,
    pub findings: Vec<Finding>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CheckRunSummary {
    pub id: i64,
    pub started_at: String,
    pub trigger: String,
    pub applied: bool,
    pub notes_scanned: i64,
    pub duration_ms: i64,
    pub counts: CheckCounts,
}

// ─── options ────────────────────────────────────────────────────────────────

pub struct CheckOptions {
    pub apply: bool,
    pub trigger: String,
    pub required_frontmatter: Vec<String>,
    pub source_vocabulary: Vec<String>,
    pub orphan_exempt: GlobSet,
    pub frontmatter_exempt: GlobSet,
    /// Duplicate findings whose every member matches are intentional repeats.
    pub duplicate_exempt: GlobSet,
    /// Where the fix puts moved files (`<workspace>/`[`QUARANTINE_DIR`]
    /// for `vault-check`). Required when `apply` is set and there is
    /// something to fix.
    pub quarantine_dir: Option<std::path::PathBuf>,
}

impl CheckOptions {
    pub fn from_config(cfg: &VaultCheckConfig, apply: bool, trigger: &str) -> Result<Self> {
        Ok(Self {
            apply,
            trigger: trigger.to_string(),
            required_frontmatter: cfg.required_frontmatter.clone(),
            source_vocabulary: cfg.source_vocabulary.clone(),
            orphan_exempt: GlobSet::new(&cfg.orphan_exempt).context("[vault_check] orphan_exempt")?,
            frontmatter_exempt: GlobSet::new(&cfg.frontmatter_exempt)
                .context("[vault_check] frontmatter_exempt")?,
            duplicate_exempt: GlobSet::new(&cfg.duplicate_exempt)
                .context("[vault_check] duplicate_exempt")?,
            quarantine_dir: None,
        })
    }
}

// ─── analysis ───────────────────────────────────────────────────────────────

struct Note {
    file: VaultFile,
    parsed: ParsedNote,
    text: String,
}

/// An empty file that `apply` may move to the quarantine.
struct DeleteCandidate {
    file: VaultFile,
    finding: usize,
}

/// The result of reading the vault, before any fix.
pub struct Analysis {
    notes: Vec<Note>,
    findings: Vec<Finding>,
    counts: CheckCounts,
    files_excluded: i64,
    deletes: Vec<DeleteCandidate>,
    started: std::time::Instant,
    started_at: String,
}

/// Run the check over `vault`. Fixes are applied only when `opts.apply`.
pub fn run(vault: &Path, ex: &Exclusions, opts: &CheckOptions) -> Result<CheckReport> {
    let mut a = analyze(vault, ex, opts)?;
    if opts.apply {
        apply(&mut a, vault, ex, opts)?;
    }
    Ok(a.into_report(opts))
}

impl Analysis {
    fn into_report(self, opts: &CheckOptions) -> CheckReport {
        CheckReport {
            run_id: None,
            started_at: self.started_at,
            finished_at: crate::timestamp::now(),
            trigger: opts.trigger.clone(),
            applied: opts.apply,
            notes_scanned: self.notes.len() as i64,
            files_excluded: self.files_excluded,
            duration_ms: self.started.elapsed().as_millis() as i64,
            counts: self.counts,
            findings: self.findings,
        }
    }
}

/// Markdown notes the check may read, and what it left out.
struct Loaded {
    notes: Vec<Note>,
    /// The non-markdown files that are empty (0 bytes, or a canvas with
    /// no nodes), decided when the file was read.
    empty_others: Vec<VaultFile>,
    /// Every path a link may resolve to, excluded files included.
    targets: Vec<String>,
    /// Paths that may appear in a finding (not excluded).
    reportable: Vec<String>,
    oversized: Vec<VaultFile>,
    /// Syncthing conflict copies (ADR-047), not analysed as notes.
    conflicts: Vec<VaultFile>,
    files_excluded: i64,
}

/// A Syncthing conflict copy may be listed: neither it nor its note is a
/// credential note (by the note's path, or by either's content), so the
/// finding names no credential note. A copy that cannot be read is still
/// listed (its note is checked); one that is not a note is listed by name.
fn conflict_listable(root: &super::fsx::Root, ex: &Exclusions, f: &VaultFile) -> bool {
    let Some(name) = super::conflict_name::parse_name(&f.rel) else { return false };
    if ex.path_excluded(&name.original) {
        return false;
    }
    let flagged = |raw: &Path| matches!(root.read_note(raw), Ok(Some(t)) if ex.content_excluded(&t));
    if f.is_markdown() && f.size <= super::MAX_NOTE_BYTES && flagged(&f.raw_rel) {
        return false;
    }
    match super::conflict_name::original_raw(&f.raw_rel) {
        Some(raw) => !flagged(&raw),
        None => true,
    }
}

fn load(vault: &Path, ex: &Exclusions) -> Result<Loaded> {
    let walk = scan::walk(vault, ex)?;
    let root = &walk.root;
    let mut l = Loaded {
        notes: Vec::new(),
        empty_others: Vec::new(),
        // A link to an excluded note is not broken. Paths only; excluded
        // files are not read, and their paths are used for nothing else.
        targets: walk.excluded.clone(),
        reportable: Vec::new(),
        oversized: Vec::new(),
        conflicts: Vec::new(),
        files_excluded: walk.excluded.len() as i64,
    };
    for f in walk.files.iter().cloned() {
        l.targets.push(f.rel.clone());
        if super::conflict_name::is_conflict_file(&f.rel) {
            if conflict_listable(root, ex, &f) {
                l.reportable.push(f.rel.clone());
                l.conflicts.push(f);
            } else {
                l.files_excluded += 1;
            }
            continue;
        }
        if !f.is_markdown() {
            l.reportable.push(f.rel.clone());
            if f.size == 0 || other_is_empty(root, &f) {
                l.empty_others.push(f);
            }
            continue;
        }
        if f.size > super::MAX_NOTE_BYTES {
            l.reportable.push(f.rel.clone());
            l.oversized.push(f);
            continue;
        }
        let text = match root.read_note(&f.raw_rel) {
            Ok(Some(t)) => t,
            Ok(None) => {
                l.reportable.push(f.rel.clone());
                l.oversized.push(f);
                continue;
            }
            Err(_) => continue,
        };
        if ex.content_excluded(&text) {
            l.files_excluded += 1;
            continue;
        }
        l.reportable.push(f.rel.clone());
        let parsed = note::parse(&f.rel, &text);
        l.notes.push(Note { file: f, parsed, text });
    }
    // Conflict copies under a `[vault_search] exclude` folder sync like any
    // file; they are listed too (the floor and the content rules still
    // apply).
    if let Some(floor) = ex.floor_and_content() {
        let seen: std::collections::HashSet<String> = l.conflicts.iter().map(|f| f.rel.clone()).collect();
        let all = scan::walk(vault, &floor)?;
        for f in all.files {
            if super::conflict_name::is_conflict_file(&f.rel) && !seen.contains(&f.rel) && conflict_listable(&all.root, &floor, &f) {
                l.reportable.push(f.rel.clone());
                l.conflicts.push(f);
            }
        }
    }
    Ok(l)
}

/// How many other notes link to each path (wiki-links and relative
/// markdown links).
fn inbound_counts(notes: &[Note], resolver: &Resolver) -> HashMap<String, usize> {
    let mut inbound: HashMap<String, usize> = HashMap::new();
    for n in notes {
        let wiki = n.parsed.links.iter().map(|l| l.target.as_str());
        add_inbound(&mut inbound, resolver, &n.file.rel, wiki, n.parsed.md_links.iter().map(String::as_str));
    }
    inbound
}

/// Count the links of the note at `from` into `inbound`.
fn add_inbound<'a>(
    inbound: &mut HashMap<String, usize>,
    resolver: &Resolver,
    from: &str,
    wiki: impl Iterator<Item = &'a str>,
    md: impl Iterator<Item = &'a str>,
) {
    let wiki = wiki.filter_map(|t| resolver.resolve(t, from));
    let md = md.filter_map(|m| resolver.resolve_relative(m, from));
    for t in wiki.chain(md) {
        if t != from {
            *inbound.entry(t).or_default() += 1;
        }
    }
}

/// The link targets of one note, as [`LinkIndex`] keeps them.
struct NoteLinks {
    wiki: Vec<String>,
    md: Vec<String>,
}

/// Inbound links of the vault as it is at each call. A call walks the
/// vault (stat only) and re-reads only the notes whose file identity
/// changed since the previous call, so `apply` can recompute the links
/// right before every quarantine move without re-reading the whole vault
/// each time. The notes counted are the ones [`load`] reads: markdown,
/// within the size limit, readable, and not excluded by the rules.
#[derive(Default)]
struct LinkIndex {
    /// Vault-relative path → identity at the last read, and its links;
    /// `None` for a note that is not counted.
    notes: HashMap<String, (scan::IndexIdentity, Option<NoteLinks>)>,
}

impl LinkIndex {
    fn inbound(&mut self, vault: &Path, ex: &Exclusions) -> Result<HashMap<String, usize>> {
        let walk = scan::walk(vault, ex)?;
        let mut targets = walk.excluded.clone();
        let mut present: HashSet<&str> = HashSet::new();
        for f in &walk.files {
            targets.push(f.rel.clone());
            if !f.is_markdown() {
                continue;
            }
            present.insert(&f.rel);
            let id = f.identity();
            if self.notes.get(&f.rel).is_some_and(|(known, _)| *known == id) {
                continue;
            }
            let links = if f.size > super::MAX_NOTE_BYTES {
                None
            } else {
                match walk.read_note(f) {
                    Ok(Some(text)) if !ex.content_excluded(&text) => {
                        let p = note::parse(&f.rel, &text);
                        Some(NoteLinks { wiki: p.links.into_iter().map(|l| l.target).collect(), md: p.md_links })
                    }
                    _ => None,
                }
            };
            self.notes.insert(f.rel.clone(), (id, links));
        }
        self.notes.retain(|rel, _| present.contains(rel.as_str()));
        let resolver = Resolver::new(&targets, &[]);
        let mut inbound = HashMap::new();
        for (rel, (_, links)) in &self.notes {
            if let Some(l) = links {
                add_inbound(&mut inbound, &resolver, rel, l.wiki.iter().map(String::as_str), l.md.iter().map(String::as_str));
            }
        }
        Ok(inbound)
    }
}

/// Read the vault and build the report, without changing anything.
pub fn analyze(vault: &Path, ex: &Exclusions, opts: &CheckOptions) -> Result<Analysis> {
    let started = std::time::Instant::now();
    let started_at = crate::timestamp::now();
    let Loaded { notes, empty_others, targets, reportable, oversized, conflicts, files_excluded } = load(vault, ex)?;
    // Excluded paths resolve links, but only reportable paths name the
    // folder in a broken-link hint.
    let resolver = Resolver::new(&targets, &reportable);

    let mut findings: Vec<Finding> = Vec::new();
    let mut counts = CheckCounts::default();

    for f in &oversized {
        counts.oversized += 1;
        findings.push(simple(
            KIND_OVERSIZED,
            &f.rel,
            format!("{} bytes, over the {} byte limit; not checked", f.size, super::MAX_NOTE_BYTES),
        ));
    }

    for f in &conflicts {
        counts.sync_conflicts += 1;
        let (note, detail) = match super::conflict_name::parse_name(&f.rel) {
            Some(c) => (
                Some(c.original.clone()),
                format!(
                    "Syncthing conflict copy of {} (device {}, {}); not merged: compare it with the note, merge by hand, then delete the copy",
                    c.original, c.device, c.stamp
                ),
            ),
            None => (None, "Syncthing conflict copy; not merged".to_string()),
        };
        findings.push(Finding {
            kind: KIND_SYNC_CONFLICT.into(),
            path: Some(f.rel.clone()),
            detail,
            related: note.into_iter().collect(),
            fixed: false,
            fix_action: None,
        });
    }

    // Broken links.
    let inbound = inbound_counts(&notes, &resolver);
    for n in &notes {
        let mut seen: HashSet<String> = HashSet::new();
        for l in &n.parsed.links {
            if resolver.resolve(&l.target, &n.file.rel).is_some() || !seen.insert(l.target.to_lowercase()) {
                continue;
            }
            counts.broken_links += 1;
            // `[[Folder]]` does not open a folder in Obsidian; name the
            // folder so the fix (link its list note) is obvious.
            let folder = resolver.folder(&l.target);
            let hint = if folder.is_some() { "; a folder with this name exists" } else { "" };
            findings.push(Finding {
                kind: KIND_BROKEN_LINK.into(),
                path: Some(n.file.rel.clone()),
                detail: format!("[[{}]] (line {}) resolves to no file{hint}", l.target, l.line),
                related: folder.into_iter().collect(),
                fixed: false,
                fix_action: None,
            });
        }
    }

    // Orphans.
    for n in &notes {
        if inbound.get(&n.file.rel).copied().unwrap_or(0) == 0
            && !opts.orphan_exempt.matches(&n.file.rel)
            && !is_renamed_list_note(&n.file.rel)
        {
            counts.orphans += 1;
            findings.push(simple(KIND_ORPHAN, &n.file.rel, "no other note links here".into()));
        }
    }

    // Frontmatter + source vocabulary.
    let mut by_source: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for n in &notes {
        if opts.frontmatter_exempt.matches(&n.file.rel) || is_renamed_list_note(&n.file.rel) {
            continue;
        }
        let fm = &n.parsed.frontmatter;
        let detail = match fm {
            Frontmatter::Missing => Some("no frontmatter block".to_string()),
            Frontmatter::Invalid => Some("frontmatter is not a valid YAML mapping".to_string()),
            Frontmatter::Valid(_) => {
                // Absent keys and keys present with no value are reported
                // apart.
                let (mut missing, mut empty) = (Vec::new(), Vec::new());
                for k in opts.required_frontmatter.iter().filter(|k| !fm.has_key(k)) {
                    if fm.contains_key(k) { empty.push(k.as_str()) } else { missing.push(k.as_str()) }
                }
                let mut parts = Vec::new();
                if !missing.is_empty() {
                    parts.push(format!("missing: {}", missing.join(", ")));
                }
                if !empty.is_empty() {
                    parts.push(format!("empty: {}", empty.join(", ")));
                }
                (!parts.is_empty()).then(|| parts.join("; "))
            }
        };
        if let Some(detail) = detail {
            counts.missing_frontmatter += 1;
            findings.push(simple(KIND_FRONTMATTER, &n.file.rel, detail));
        }
        if let Some(src) = n.parsed.source() {
            if !source_known(&src, &opts.source_vocabulary) {
                by_source.entry(src).or_default().push(n.file.rel.clone());
            }
        }
    }
    for (value, paths) in by_source {
        counts.unknown_source += paths.len() as i64;
        findings.push(Finding {
            kind: KIND_UNKNOWN_SOURCE.into(),
            path: None,
            detail: format!("source: {value} ({} notes) is not in [vault_check] source_vocabulary", paths.len()),
            related: paths,
            fixed: false,
            fix_action: None,
        });
    }

    // Empty files.
    let mut deletes: Vec<DeleteCandidate> = Vec::new();
    let empties = notes
        .iter()
        .filter(|n| n.file.size == 0 || note_is_empty(&n.text))
        .map(|n| &n.file)
        .chain(empty_others.iter());
    for f in empties {
        counts.empty_files += 1;
        findings.push(simple(KIND_EMPTY_FILE, &f.rel, if f.size == 0 { "0 bytes".into() } else { "no content".into() }));
        let untitled = f.file_name().to_lowercase().starts_with("untitled");
        let linked = inbound.get(&f.rel).copied().unwrap_or(0) > 0;
        if untitled && !linked {
            deletes.push(DeleteCandidate { file: f.clone(), finding: findings.len() - 1 });
        }
    }

    // Duplicates. A group whose every member is covered by the
    // `duplicate_exempt` globs is an intentional repeat (per-project template
    // notes, a dated check-in series) — suppress it.
    for g in duplicate_groups(&notes) {
        if duplicate_group_exempt(&g.related, &opts.duplicate_exempt) {
            continue;
        }
        counts.duplicates += 1;
        findings.push(g);
    }

    Ok(Analysis { notes, findings, counts, files_excluded, deletes, started, started_at })
}

fn simple(kind: &str, path: &str, detail: String) -> Finding {
    Finding {
        kind: kind.into(),
        path: Some(path.to_string()),
        detail,
        related: vec![],
        fixed: false,
        fix_action: None,
    }
}

/// Each `+`- or `,`-separated part must match a vocabulary entry; an entry
/// ending in `*` matches by prefix.
pub fn source_known(value: &str, vocab: &[String]) -> bool {
    value
        .split(['+', ','])
        .map(|p| p.trim().to_lowercase())
        .filter(|p| !p.is_empty())
        .all(|part| {
            vocab.iter().any(|v| {
                let v = v.trim().to_lowercase();
                match v.strip_suffix('*') {
                    Some(prefix) => part.starts_with(prefix),
                    None => part == v,
                }
            })
        })
}

/// A note with no text, or only a frontmatter block.
fn note_is_empty(text: &str) -> bool {
    let (_, body, _) = note::split_frontmatter(text);
    body.trim().is_empty()
}

/// Largest file the empty-file rules read.
const EMPTY_PROBE_BYTES: u64 = 4096;

/// A canvas with no nodes (`{}` or `{"nodes":[]}`); other non-markdown
/// files count as empty only at 0 bytes.
fn other_is_empty(root: &super::fsx::Root, f: &VaultFile) -> bool {
    if !f.rel.to_lowercase().ends_with(".canvas") || f.size > EMPTY_PROBE_BYTES {
        return false;
    }
    let Ok(Some(text)) = root.read_note(&f.raw_rel) else { return false };
    canvas_is_empty(&text)
}

fn canvas_is_empty(text: &str) -> bool {
    match serde_json::from_str::<serde_json::Value>(text) {
        Ok(v) => v
            .get("nodes")
            .and_then(|n| n.as_array())
            .map(|a| a.is_empty())
            .unwrap_or(true),
        Err(_) => text.trim().is_empty(),
    }
}

/// The empty-file rule applied to bytes read from an open file.
fn bytes_are_empty(rel: &str, bytes: &[u8]) -> bool {
    if bytes.is_empty() {
        return true;
    }
    let lower = rel.to_lowercase();
    let Ok(text) = std::str::from_utf8(bytes) else { return false };
    if lower.ends_with(".md") {
        note_is_empty(text)
    } else if lower.ends_with(".canvas") {
        canvas_is_empty(text)
    } else {
        false
    }
}

// ─── fixes ──────────────────────────────────────────────────────────────────
//
// The fix acts on a file only when it is still the file the analysis read:
// the same device and inode, size, and nanosecond mtime, reached without
// following a symlink. Nothing is unlinked: an empty file is renamed into
// the quarantine with an exclusive rename (see [`quarantine_empty`]). The
// quarantine is `memory/vault-quarantine/<run>/` in the workspace
// (Nucleus-owned, outside the vault, so Obsidian and its sync never see
// it); run folders older than [`QUARANTINE_RETENTION_DAYS`] are removed at
// the start of the next applying run.

/// Workspace-relative quarantine root used by `vault-check`.
pub const QUARANTINE_DIR: &str = "memory/vault-quarantine";
pub const QUARANTINE_RETENTION_DAYS: i64 = 30;
/// Run folder names: `<UTC timestamp>-<pid>`.
const RUN_DIR_FORMAT: &str = "%Y%m%dT%H%M%SZ";

enum Outcome {
    Done(String),
    Skipped(&'static str),
}

fn apply(a: &mut Analysis, vault: &Path, ex: &Exclusions, opts: &CheckOptions) -> Result<()> {
    apply_with(a, vault, ex, opts, &mut |_| {})
}

/// [`apply`] with a hook called with each candidate's path before its links
/// are rechecked (tests change the vault there).
fn apply_with(
    a: &mut Analysis,
    vault: &Path,
    ex: &Exclusions,
    opts: &CheckOptions,
    before_candidate: &mut dyn FnMut(&str),
) -> Result<()> {
    if a.deletes.is_empty() {
        return Ok(());
    }
    let quarantine = opts
        .quarantine_dir
        .as_deref()
        .context("vault check: applying fixes needs a quarantine directory")?;
    purge_quarantine(quarantine, chrono::Utc::now());
    let run_dir = quarantine.join(format!("{}-{}", chrono::Utc::now().format(RUN_DIR_FORMAT), std::process::id()));

    // Inbound links as they are right before each move, not as they were
    // at analysis time or before the first move: a note written since then
    // may link to a candidate. A link written between this check and the
    // rename is not seen (see ADR-035, "Residual window").
    let mut links = LinkIndex::default();
    let root = Root::open(vault).with_context(|| format!("opening the vault at {}", vault.display()))?;
    for c in std::mem::take(&mut a.deletes) {
        before_candidate(&c.file.rel);
        let inbound_now = links.inbound(vault, ex)?;
        let outcome = if inbound_now.get(&c.file.rel).copied().unwrap_or(0) > 0 {
            Ok(Outcome::Skipped("a note links to it now"))
        } else {
            quarantine_empty(&root, &c.file, &run_dir, &mut |_| {})
        };
        record_outcome(&mut a.findings[c.finding], &mut a.counts, outcome);
    }
    Ok(())
}

fn record_outcome(f: &mut Finding, counts: &mut CheckCounts, outcome: Result<Outcome>) {
    match outcome {
        Ok(Outcome::Done(action)) => {
            f.fixed = true;
            f.fix_action = Some(action);
            counts.fixed += 1;
        }
        Ok(Outcome::Skipped(why)) => f.fix_action = Some(format!("not applied: {why}")),
        Err(e) => {
            // Logged without the note's path: scheduled logs carry counts only.
            tracing::warn!(kind = %f.kind, err = %e, "vault-check: fix failed");
            f.fix_action = Some(format!("not applied: {e}"));
        }
    }
}

/// Remove quarantine run folders older than the retention.
fn purge_quarantine(quarantine: &Path, now: chrono::DateTime<chrono::Utc>) {
    let Ok(entries) = std::fs::read_dir(quarantine) else { return };
    for e in entries.flatten() {
        let name = e.file_name().to_string_lossy().into_owned();
        let Some(stamp) = name.split('-').next() else { continue };
        let Ok(t) = chrono::NaiveDateTime::parse_from_str(stamp, RUN_DIR_FORMAT) else { continue };
        if (now.naive_utc() - t).num_days() > QUARANTINE_RETENTION_DAYS {
            let _ = std::fs::remove_dir_all(e.path());
        }
    }
}

/// The two points in [`quarantine_empty`] where another process can
/// change the vault. Tests act there; production does nothing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Stage {
    /// After the last identity check, before the move.
    BeforeMove,
    /// After a mismatched move, before the move back.
    BeforeRestore,
}

/// Move an empty file into the quarantine, never displacing another file.
///
/// The file's folder is opened once, relative to the vault root without
/// following symlinks. The entry is checked with `fstatat(..,
/// AT_SYMLINK_NOFOLLOW)` against the scanned identity (device, inode, size,
/// nanosecond mtime), opened with `O_NOFOLLOW` and read to confirm it is
/// still empty, and checked again right before the move. The move is an
/// exclusive rename ([`fsx::rename_exclusive`]) from the folder descriptor
/// into the quarantine, which never replaces an existing entry. The moved
/// entry's identity is then checked in the quarantine: when another
/// process replaced or wrote to the file after the last check, the moved
/// entry is not the scanned file, and it is moved back with the same
/// exclusive rename. If the path was recreated in the meantime, the move
/// back fails instead of replacing the new file, and the moved file stays
/// in the quarantine run folder (reported as an error). Without an
/// exclusive rename on this platform or filesystem, the fix is not
/// applied.
fn quarantine_empty(root: &Root, f: &VaultFile, run_dir: &Path, hook: &mut dyn FnMut(Stage)) -> Result<Outcome> {
    use std::io::Read;
    const CHANGED: &str = "changed since the scan";
    let name = f.raw_rel.file_name().context("vault file has no name")?;
    let src_dir = match root.open_dir(f.raw_rel.parent().unwrap_or(Path::new(""))) {
        Ok(d) => d,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound || fsx::is_symlink_refusal(&e) => {
            return Ok(Outcome::Skipped(CHANGED));
        }
        Err(e) => return Err(e.into()),
    };
    let same_at = |dir: &std::os::fd::OwnedFd| fsx::stat_at(dir, name).is_ok_and(|id| f.same_file(&id));
    if !same_at(&src_dir) {
        return Ok(Outcome::Skipped(CHANGED));
    }
    if f.size > EMPTY_PROBE_BYTES {
        return Ok(Outcome::Skipped("no longer empty"));
    }
    let (file, id) = match fsx::open_file_at(&src_dir, name) {
        Ok(opened) => opened,
        Err(_) => return Ok(Outcome::Skipped(CHANGED)),
    };
    if !f.same_file(&id) {
        return Ok(Outcome::Skipped(CHANGED));
    }
    let mut bytes = Vec::new();
    (&file).take(EMPTY_PROBE_BYTES + 1).read_to_end(&mut bytes)?;
    if !bytes_are_empty(&f.rel, &bytes) {
        return Ok(Outcome::Skipped("no longer empty"));
    }

    let dest = run_dir.join("deleted").join(&f.rel);
    let dest_parent = dest.parent().context("quarantine path")?;
    std::fs::create_dir_all(dest_parent)?;
    let dest_dir = Root::open(dest_parent)?;
    let dest_dir = dest_dir.fd();

    // Last check, then the move.
    if !same_at(&src_dir) {
        return Ok(Outcome::Skipped(CHANGED));
    }
    hook(Stage::BeforeMove);
    if let Err(e) = fsx::rename_exclusive(&src_dir, name, dest_dir, name) {
        return match e.raw_os_error() {
            _ if fsx::is_unsupported(&e) => {
                Ok(Outcome::Skipped("this filesystem has no exclusive rename; reported only"))
            }
            Some(libc::EXDEV) => anyhow::bail!("the quarantine is on another filesystem than the vault"),
            Some(libc::ENOENT) => Ok(Outcome::Skipped(CHANGED)),
            _ => Err(e.into()),
        };
    }
    if same_at(dest_dir) {
        return Ok(Outcome::Done("moved to the vault-check quarantine".into()));
    }
    // Not the scanned file: another process replaced or wrote to it after
    // the last check. Move it back without replacing anything.
    hook(Stage::BeforeRestore);
    match fsx::rename_exclusive(dest_dir, name, &src_dir, name) {
        Ok(()) => Ok(Outcome::Skipped("changed during the move; moved back")),
        Err(e) if e.raw_os_error() == Some(libc::EEXIST) => anyhow::bail!(
            "changed during the move and the path was recreated; the moved file is kept in the quarantine run folder"
        ),
        Err(e) => Err(anyhow::Error::from(e).context("moving a changed file back from the quarantine")),
    }
}

// ─── link resolution ────────────────────────────────────────────────────────

/// Obsidian-style link resolution over a fixed file list.
pub struct Resolver {
    /// lowercase file name (with extension) → paths
    by_name: HashMap<String, Vec<String>>,
    /// lowercase path → original path
    by_path: HashMap<String, String>,
    /// lowercase folder name → shortest folder path with that name
    folders: HashMap<String, String>,
}

impl Resolver {
    /// `paths` are every link target, excluded files included (a link to
    /// an excluded note is not broken). The folder hints come only from
    /// `hint_paths`, the paths a finding may name, so an excluded folder's
    /// name never appears in a report.
    pub fn new(paths: &[String], hint_paths: &[String]) -> Self {
        let mut by_name: HashMap<String, Vec<String>> = HashMap::new();
        let mut by_path = HashMap::new();
        let mut folders: HashMap<String, String> = HashMap::new();
        for p in paths {
            let lower = p.to_lowercase();
            let name = lower.rsplit('/').next().unwrap_or(&lower).to_string();
            by_name.entry(name).or_default().push(p.clone());
            by_path.insert(lower, p.clone());
        }
        for p in hint_paths {
            let mut dir = p.as_str();
            while let Some((parent, _)) = dir.rsplit_once('/') {
                let key = parent.rsplit('/').next().unwrap_or(parent).to_lowercase();
                let slot = folders.entry(key).or_insert_with(|| parent.to_string());
                if parent.len() < slot.len() {
                    *slot = parent.to_string();
                }
                dir = parent;
            }
        }
        for v in by_name.values_mut() {
            // Obsidian prefers the shortest path when a name is ambiguous.
            v.sort_by_key(|p| (p.matches('/').count(), p.clone()));
        }
        Self { by_name, by_path, folders }
    }

    /// A folder whose name equals the link target, for the broken-link hint.
    pub fn folder(&self, target: &str) -> Option<String> {
        let t: String = target.nfc().collect::<String>().to_lowercase();
        let t = t.trim().trim_end_matches('/');
        let key = t.rsplit('/').next().unwrap_or(t);
        self.folders.get(key).cloned()
    }

    /// Resolve a wiki-link target (`Note`, `folder/Note`, `file.png`).
    pub fn resolve(&self, target: &str, from: &str) -> Option<String> {
        let t: String = target.nfc().collect::<String>().to_lowercase();
        let t = t.trim().trim_start_matches("./").trim_start_matches('/');
        if t.is_empty() {
            return None;
        }
        if t.starts_with("../") {
            return self.resolve_relative(t, from).or_else(|| self.resolve_relative(&format!("{t}.md"), from));
        }
        let with_md = if t.ends_with(".md") { t.to_string() } else { format!("{t}.md") };
        self.lookup(&with_md).or_else(|| self.lookup(t))
    }

    fn lookup(&self, t: &str) -> Option<String> {
        if t.contains('/') {
            if let Some(p) = self.by_path.get(t) {
                return Some(p.clone());
            }
            let name = t.rsplit('/').next()?;
            let suffix = format!("/{t}");
            return self
                .by_name
                .get(name)?
                .iter()
                .find(|p| p.to_lowercase().ends_with(&suffix))
                .cloned();
        }
        self.by_name.get(t).and_then(|v| v.first().cloned())
    }

    /// Resolve a path relative to the linking note's folder
    /// (`[x](../other.md)`), URL-decoding `%20`.
    pub fn resolve_relative(&self, target: &str, from: &str) -> Option<String> {
        let decoded = target.replace("%20", " ");
        let mut parts: Vec<&str> = from.split('/').collect();
        parts.pop();
        for seg in decoded.split('/') {
            match seg {
                "" | "." => {}
                ".." => {
                    parts.pop()?;
                }
                s => parts.push(s),
            }
        }
        let joined = parts.join("/").nfc().collect::<String>().to_lowercase();
        self.by_path.get(&joined).cloned().or_else(|| self.lookup(&joined))
    }
}

// ─── duplicates ─────────────────────────────────────────────────────────────

/// Lowercase, fold diacritics, words only.
pub fn normalize_words(s: &str) -> Vec<String> {
    let folded: String = s
        .nfd()
        .filter(|c| !unicode_normalization::char::is_combining_mark(*c))
        .collect::<String>()
        .to_lowercase();
    folded
        .split(|c: char| !c.is_alphanumeric())
        .filter(|w| !w.is_empty())
        .map(String::from)
        .collect()
}

/// Split a stem into (date prefix present, the rest as words). Recognizes
/// `YYYY-MM-DD`, `YYYY-MM` and `YYYY-Www` at the start or the end.
fn strip_date(stem: &str) -> (bool, Vec<String>) {
    let words = normalize_words(stem);
    let is_year = |w: &str| w.len() == 4 && w.starts_with("20") && w.chars().all(|c| c.is_ascii_digit());
    let is_part = |w: &str| {
        (w.len() <= 2 && w.chars().all(|c| c.is_ascii_digit()))
            || (w.len() == 3 && w.starts_with('w') && w[1..].chars().all(|c| c.is_ascii_digit()))
    };
    let mut start = 0;
    let mut end = words.len();
    let mut dated = false;
    if words.first().is_some_and(|w| is_year(w)) {
        dated = true;
        start = 1;
        while start < words.len() && start < 3 && is_part(&words[start]) {
            start += 1;
        }
    } else if end >= 2 {
        // Trailing date: find a year within the last three words.
        if let Some(pos) = (end.saturating_sub(3)..end).find(|&i| is_year(&words[i])) {
            if words[pos + 1..].iter().all(|w| is_part(w)) {
                dated = true;
                end = pos;
            }
        }
    }
    (dated, words[start.min(end)..end].to_vec())
}

fn jaccard(a: &HashSet<&str>, b: &HashSet<&str>) -> f64 {
    let inter = a.intersection(b).count();
    let union = a.len() + b.len() - inter;
    if union == 0 { 0.0 } else { inter as f64 / union as f64 }
}

struct UnionFind(Vec<usize>);
impl UnionFind {
    fn new(n: usize) -> Self {
        Self((0..n).collect())
    }
    fn find(&mut self, x: usize) -> usize {
        let p = self.0[x];
        if p == x {
            return x;
        }
        let r = self.find(p);
        self.0[x] = r;
        r
    }
    fn union(&mut self, a: usize, b: usize) {
        let (ra, rb) = (self.find(a), self.find(b));
        if ra != rb {
            self.0[rb] = ra;
        }
    }
    fn groups(&mut self, members: &[usize]) -> Vec<Vec<usize>> {
        let mut m: BTreeMap<usize, Vec<usize>> = BTreeMap::new();
        for &i in members {
            let r = self.find(i);
            m.entry(r).or_default().push(i);
        }
        m.into_values().filter(|g| g.len() > 1).collect()
    }
}

fn folder_of(rel: &str) -> &str {
    rel.rsplit_once('/').map(|(d, _)| d).unwrap_or("")
}

fn stem_of(rel: &str) -> &str {
    let file = rel.rsplit('/').next().unwrap_or(rel);
    file.strip_suffix(".md").unwrap_or(file)
}

const SIMILAR_TITLE_JACCARD: f64 = 0.8;
const DATED_SERIES_MIN: usize = 3;
const CONTENT_MIN_WORDS: usize = 60;
const CONTENT_JACCARD: f64 = 0.6;
const MINHASH_K: usize = 64;

/// True for a list note of its folder under the vault's newer naming
/// (`7-Archives/Archives index.md`, `4-Areas/Team/Team index.md`;
/// `super::list_note`). Such a note is exempt from `orphan`, `frontmatter`,
/// `duplicate_name`, `dated_series` and `similar_title` whatever the
/// configured globs say. `duplicate_content` compares it like every other
/// note of `CONTENT_MIN_WORDS` words or more. `README.md` and `index.md` are
/// exempt from the same three duplicate findings by `is_generic_name`; from
/// `orphan` (both) and `frontmatter` (`README.md`) by the default globs. A
/// note whose name only ends in "index" is not exempt.
fn is_renamed_list_note(rel: &str) -> bool {
    let mut parts = rel.rsplit('/');
    let file = parts.next().unwrap_or(rel);
    let folder = parts.next().unwrap_or("");
    !super::list_note::is_old_name(file) && super::list_note::is_list_note_of(folder, file)
}

/// A duplicate/similar/series finding is an intentional repeat when it has
/// members and every member path is matched by the `duplicate_exempt` globs.
/// An empty group is never exempt (there is nothing to vouch for).
fn duplicate_group_exempt(related: &[String], exempt: &GlobSet) -> bool {
    !related.is_empty() && related.iter().all(|p| exempt.matches(p))
}

/// True for a daily note (ADR-055), by its place alone: a note directly in
/// `2-Daily-Notes/`, directly in a year folder of it (`2026/`: four digits),
/// or directly in a month folder of a year folder (`2026/12-December/`: `01`
/// to `12`, a hyphen and a name of letters). A note in any other subfolder is
/// not one: `_needs-me/` holds task notes, at any depth, which are checked
/// like any other note.
fn is_daily_note(rel: &str) -> bool {
    let is_year = |dir: &str| dir.len() == 4 && dir.bytes().all(|b| b.is_ascii_digit());
    let is_month = |dir: &str| {
        dir.split_once('-').is_some_and(|(number, name)| {
            number.len() == 2
                && number.bytes().all(|b| b.is_ascii_digit())
                && ("01"..="12").contains(&number)
                && !name.is_empty()
                && name.chars().all(char::is_alphabetic)
        })
    };
    match folder_of(rel).split('/').collect::<Vec<_>>()[..] {
        ["2-Daily-Notes"] => true,
        ["2-Daily-Notes", year] => is_year(year),
        ["2-Daily-Notes", year, month] => is_year(year) && is_month(month),
        _ => false,
    }
}

fn duplicate_groups(notes: &[Note]) -> Vec<Finding> {
    let mut out = Vec::new();
    let candidates: Vec<usize> = (0..notes.len())
        .filter(|&i| {
            let rel = &notes[i].file.rel;
            !is_daily_note(rel) && !super::is_generic_name(notes[i].file.file_name()) && !is_renamed_list_note(rel)
        })
        .collect();
    let paths = |g: &[usize]| g.iter().map(|&i| notes[i].file.rel.clone()).collect::<Vec<_>>();

    // (a) Same file name in several folders: `[[name]]` is ambiguous.
    let mut by_stem: BTreeMap<String, Vec<usize>> = BTreeMap::new();
    for &i in &candidates {
        by_stem.entry(normalize_words(stem_of(&notes[i].file.rel)).join(" ")).or_default().push(i);
    }
    let mut paired: HashSet<(usize, usize)> = HashSet::new();
    for (_, g) in by_stem.iter().filter(|(k, g)| !k.is_empty() && g.len() > 1) {
        for &a in g {
            for &b in g {
                paired.insert((a, b));
            }
        }
        out.push(Finding {
            kind: KIND_DUPLICATE_NAME.into(),
            path: None,
            detail: format!("{} notes share the name \"{}\"", g.len(), stem_of(&notes[g[0]].file.rel)),
            related: paths(g),
            fixed: false,
            fix_action: None,
        });
    }

    // (b) Dated series: ≥3 date-stamped notes on one theme in one folder.
    let stripped: Vec<(bool, Vec<String>)> = notes.iter().map(|n| strip_date(stem_of(&n.file.rel))).collect();
    let mut series: BTreeMap<(String, String), Vec<usize>> = BTreeMap::new();
    for &i in &candidates {
        let (dated, words) = &stripped[i];
        if *dated && !words.is_empty() {
            series
                .entry((folder_of(&notes[i].file.rel).to_string(), words.join(" ")))
                .or_default()
                .push(i);
        }
    }
    let mut in_series: HashMap<usize, usize> = HashMap::new();
    for (sid, ((folder, theme), g)) in series.iter().enumerate() {
        if g.len() < DATED_SERIES_MIN {
            continue;
        }
        for &i in g {
            in_series.insert(i, sid);
        }
        out.push(Finding {
            kind: KIND_DATED_SERIES.into(),
            path: None,
            detail: format!(
                "{} dated notes on \"{}\" in {} — candidates for one note with appends",
                g.len(),
                theme,
                if folder.is_empty() { "the vault root" } else { folder }
            ),
            related: paths(g),
            fixed: false,
            fix_action: None,
        });
    }
    let same_series = |a: usize, b: usize| {
        in_series.get(&a).is_some_and(|x| in_series.get(&b) == Some(x))
    };

    // (c) Similar titles: the parsed title (frontmatter `title`, first H1,
    // else the file stem), date stripped, word Jaccard.
    let titles: Vec<Vec<String>> = notes.iter().map(|n| strip_date(&n.parsed.title).1).collect();
    let title_words: Vec<HashSet<&str>> = titles.iter().map(|w| w.iter().map(|s| s.as_str()).collect()).collect();
    let mut uf = UnionFind::new(notes.len());
    let mut similar_members = Vec::new();
    for (x, &a) in candidates.iter().enumerate() {
        if title_words[a].len() < 2 {
            continue;
        }
        for &b in &candidates[x + 1..] {
            if title_words[b].len() < 2 || paired.contains(&(a, b)) || same_series(a, b) {
                continue;
            }
            if jaccard(&title_words[a], &title_words[b]) >= SIMILAR_TITLE_JACCARD {
                uf.union(a, b);
                similar_members.push(a);
                similar_members.push(b);
                paired.insert((a, b));
                paired.insert((b, a));
            }
        }
    }
    similar_members.sort();
    similar_members.dedup();
    for g in uf.groups(&similar_members) {
        out.push(Finding {
            kind: KIND_SIMILAR_TITLE.into(),
            path: None,
            detail: format!("{} notes with near-identical titles", g.len()),
            related: paths(&g),
            fixed: false,
            fix_action: None,
        });
    }

    // (d) Near-identical bodies: MinHash over 5-word shingles.
    let sigs: Vec<Option<[u64; MINHASH_K]>> = notes.iter().map(|n| minhash(n.parsed.body(&n.text))).collect();
    let mut uf = UnionFind::new(notes.len());
    let mut content_members = Vec::new();
    let all: Vec<usize> = (0..notes.len()).filter(|&i| sigs[i].is_some()).collect();
    for (x, &a) in all.iter().enumerate() {
        let sa = sigs[a].as_ref().unwrap();
        for &b in &all[x + 1..] {
            if paired.contains(&(a, b)) || same_series(a, b) {
                continue;
            }
            let sb = sigs[b].as_ref().unwrap();
            let same = sa.iter().zip(sb.iter()).filter(|(p, q)| p == q).count();
            if same as f64 / MINHASH_K as f64 >= CONTENT_JACCARD {
                uf.union(a, b);
                content_members.push(a);
                content_members.push(b);
            }
        }
    }
    content_members.sort();
    content_members.dedup();
    for g in uf.groups(&content_members) {
        out.push(Finding {
            kind: KIND_DUPLICATE_CONTENT.into(),
            path: None,
            detail: format!("{} notes with near-identical text", g.len()),
            related: paths(&g),
            fixed: false,
            fix_action: None,
        });
    }
    out
}

/// MinHash signature of a body's 5-word shingles; `None` for short bodies.
fn minhash(body: &str) -> Option<[u64; MINHASH_K]> {
    let words = normalize_words(body);
    if words.len() < CONTENT_MIN_WORDS {
        return None;
    }
    let mut sig = [u64::MAX; MINHASH_K];
    for w in words.windows(5) {
        let base = fnv1a(w.join(" ").as_bytes());
        for (k, slot) in sig.iter_mut().enumerate() {
            let h = mix(base ^ (k as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15));
            if h < *slot {
                *slot = h;
            }
        }
    }
    Some(sig)
}

fn fnv1a(bytes: &[u8]) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in bytes {
        h ^= *b as u64;
        h = h.wrapping_mul(0x0100_0000_01b3);
    }
    h
}

/// splitmix64 finalizer.
fn mix(mut z: u64) -> u64 {
    z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    z ^ (z >> 31)
}

// ─── history store ──────────────────────────────────────────────────────────

pub const MIGRATIONS: &[crate::migrate::Migration] = &[
    crate::migrate::Migration {
    version: 1,
    name: "adr035-vault-check",
    step: crate::migrate::Step::Sql(
        "CREATE TABLE IF NOT EXISTS check_runs (
            id                  INTEGER PRIMARY KEY AUTOINCREMENT,
            started_at          TEXT NOT NULL,
            finished_at         TEXT NOT NULL,
            trigger             TEXT NOT NULL,
            applied             INTEGER NOT NULL,
            notes_scanned       INTEGER NOT NULL,
            files_excluded      INTEGER NOT NULL,
            duration_ms         INTEGER NOT NULL,
            duplicates          INTEGER NOT NULL,
            broken_links        INTEGER NOT NULL,
            orphans             INTEGER NOT NULL,
            stale_inbox         INTEGER NOT NULL,
            missing_frontmatter INTEGER NOT NULL,
            unknown_source      INTEGER NOT NULL,
            empty_files         INTEGER NOT NULL,
            fixed               INTEGER NOT NULL
        );
        CREATE TABLE IF NOT EXISTS check_findings (
            id         INTEGER PRIMARY KEY AUTOINCREMENT,
            run_id     INTEGER NOT NULL REFERENCES check_runs(id) ON DELETE CASCADE,
            kind       TEXT NOT NULL,
            path       TEXT,
            detail     TEXT NOT NULL,
            related    TEXT NOT NULL,
            fixed      INTEGER NOT NULL,
            fix_action TEXT
        );
        CREATE INDEX IF NOT EXISTS idx_check_findings_run ON check_findings(run_id)",
    ),
    },
    crate::migrate::Migration {
        version: 2,
        name: "adr035-oversized-and-schedule-claims",
        step: crate::migrate::Step::Sql(
            "ALTER TABLE check_runs ADD COLUMN oversized INTEGER NOT NULL DEFAULT 0;
            CREATE TABLE IF NOT EXISTS scheduled_claims (
                occurrence   TEXT PRIMARY KEY,
                claimed_at   TEXT NOT NULL,
                run_id       INTEGER,
                completed_at TEXT
            )",
        ),
    },
    crate::migrate::Migration {
        version: 3,
        name: "adr047-sync-conflicts",
        step: crate::migrate::Step::Sql(
            "ALTER TABLE check_runs ADD COLUMN sync_conflicts INTEGER NOT NULL DEFAULT 0",
        ),
    },
    // ADR-055: the vault has no inbox, so the check has no stale-inbox count.
    crate::migrate::Migration {
        version: 4,
        name: "adr055-no-stale-inbox",
        step: crate::migrate::Step::Sql("ALTER TABLE check_runs DROP COLUMN stale_inbox"),
    },
];

/// This database and its migrations (ADR-020).
pub const SCHEMA: crate::migrate::Schema = crate::migrate::Schema { db: DB_PATH, migrations: MIGRATIONS };

pub async fn open(workspace_root: &Path) -> Result<SqlitePool> {
    open_at(&workspace_root.join(DB_PATH)).await
}

pub async fn open_at(db: &Path) -> Result<SqlitePool> {
    let pool = crate::db::open(db).await?;
    crate::migrate::migrate(&pool, &SCHEMA).await?;
    Ok(pool)
}

/// Store a report; returns the run id. Findings of runs older than the
/// latest [`KEEP_FINDINGS_FOR_RUNS`] are deleted (their counts remain).
pub async fn record(pool: &SqlitePool, r: &CheckReport) -> Result<i64> {
    let mut tx = pool.begin().await?;
    let c = &r.counts;
    let id: i64 = sqlx::query_scalar(
        "INSERT INTO check_runs (started_at, finished_at, trigger, applied, notes_scanned,
            files_excluded, duration_ms, duplicates, broken_links, orphans,
            missing_frontmatter, unknown_source, empty_files, fixed, oversized, sync_conflicts)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16)
         RETURNING id",
    )
    .bind(&r.started_at)
    .bind(&r.finished_at)
    .bind(&r.trigger)
    .bind(r.applied)
    .bind(r.notes_scanned)
    .bind(r.files_excluded)
    .bind(r.duration_ms)
    .bind(c.duplicates)
    .bind(c.broken_links)
    .bind(c.orphans)
    .bind(c.missing_frontmatter)
    .bind(c.unknown_source)
    .bind(c.empty_files)
    .bind(c.fixed)
    .bind(c.oversized)
    .bind(c.sync_conflicts)
    .fetch_one(&mut *tx)
    .await?;
    for f in &r.findings {
        sqlx::query(
            "INSERT INTO check_findings (run_id, kind, path, detail, related, fixed, fix_action)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
        )
        .bind(id)
        .bind(&f.kind)
        .bind(&f.path)
        .bind(&f.detail)
        .bind(serde_json::to_string(&f.related)?)
        .bind(f.fixed)
        .bind(&f.fix_action)
        .execute(&mut *tx)
        .await?;
    }
    sqlx::query(
        "DELETE FROM check_findings WHERE run_id NOT IN
            (SELECT id FROM check_runs ORDER BY id DESC LIMIT ?1)",
    )
    .bind(KEEP_FINDINGS_FOR_RUNS)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(id)
}

/// The `check_runs` columns the readers use, named explicitly. With
/// `SELECT *`, a connection whose schema cache predates the `oversized`
/// migration prepares the statement with the old column list; SQLite
/// re-prepares it with one more column at the first step, and sqlx then
/// indexes past its cached column list and panics.
const RUN_COLUMNS: &str = "id, started_at, finished_at, trigger, applied, notes_scanned, files_excluded,
    duration_ms, duplicates, broken_links, orphans, missing_frontmatter, unknown_source,
    empty_files, oversized, sync_conflicts, fixed";

fn counts_from_row(r: &sqlx::sqlite::SqliteRow) -> CheckCounts {
    CheckCounts {
        duplicates: r.get("duplicates"),
        broken_links: r.get("broken_links"),
        orphans: r.get("orphans"),
        missing_frontmatter: r.get("missing_frontmatter"),
        unknown_source: r.get("unknown_source"),
        empty_files: r.get("empty_files"),
        oversized: r.get("oversized"),
        sync_conflicts: r.get("sync_conflicts"),
        fixed: r.get("fixed"),
    }
}

/// Most recent runs, newest first.
pub async fn runs(pool: &SqlitePool, limit: i64) -> Result<Vec<CheckRunSummary>> {
    let rows = sqlx::query(&format!("SELECT {RUN_COLUMNS} FROM check_runs ORDER BY id DESC LIMIT ?1"))
        .bind(limit)
        .fetch_all(pool)
        .await?;
    Ok(rows
        .iter()
        .map(|r| CheckRunSummary {
            id: r.get("id"),
            started_at: r.get("started_at"),
            trigger: r.get("trigger"),
            applied: r.get::<i64, _>("applied") != 0,
            notes_scanned: r.get("notes_scanned"),
            duration_ms: r.get("duration_ms"),
            counts: counts_from_row(r),
        })
        .collect())
}

/// The counts a report's findings add up to, the way [`analyze`] and
/// [`apply`] count them.
pub fn counts_of(findings: &[Finding]) -> CheckCounts {
    let mut c = CheckCounts::default();
    for f in findings {
        match f.kind.as_str() {
            KIND_DUPLICATE_NAME | KIND_SIMILAR_TITLE | KIND_DATED_SERIES | KIND_DUPLICATE_CONTENT => {
                c.duplicates += 1
            }
            KIND_BROKEN_LINK => c.broken_links += 1,
            KIND_ORPHAN => c.orphans += 1,
            KIND_FRONTMATTER => c.missing_frontmatter += 1,
            KIND_UNKNOWN_SOURCE => c.unknown_source += f.related.len() as i64,
            KIND_EMPTY_FILE => c.empty_files += 1,
            KIND_OVERSIZED => c.oversized += 1,
            KIND_SYNC_CONFLICT => c.sync_conflicts += 1,
            _ => {}
        }
        if f.fixed {
            c.fixed += 1;
        }
    }
    c
}

// ─── scheduled occurrences ──────────────────────────────────────────────────

/// Result of [`claim_occurrence`].
#[derive(Debug, PartialEq, Eq)]
pub enum Claim {
    /// This process runs the occurrence.
    Acquired,
    /// A previous run completed it; nothing to do.
    Completed,
    /// Another process holds a live claim.
    Busy,
}

/// Claim one scheduled occurrence, keyed by its cron match time. The row is
/// the lock: two `--scheduled` processes serialize on `BEGIN IMMEDIATE`,
/// and only one sees `Acquired`. A claim that was never completed (the
/// process died) can be taken over once it is older than `stale_after`.
pub async fn claim_occurrence(
    pool: &SqlitePool,
    occurrence: &str,
    now: chrono::DateTime<chrono::Utc>,
    stale_after: chrono::Duration,
) -> Result<Claim> {
    let mut conn = pool.acquire().await?;
    sqlx::query("BEGIN IMMEDIATE").execute(&mut *conn).await?;
    let result = async {
        let row: Option<(String, Option<String>)> =
            sqlx::query_as("SELECT claimed_at, completed_at FROM scheduled_claims WHERE occurrence = ?1")
                .bind(occurrence)
                .fetch_optional(&mut *conn)
                .await?;
        let claim = match row {
            None => {
                sqlx::query("INSERT INTO scheduled_claims (occurrence, claimed_at) VALUES (?1, ?2)")
                    .bind(occurrence)
                    .bind(now.to_rfc3339())
                    .execute(&mut *conn)
                    .await?;
                Claim::Acquired
            }
            Some((_, Some(_))) => Claim::Completed,
            Some((claimed_at, None)) => {
                let stale = chrono::DateTime::parse_from_rfc3339(&claimed_at)
                    .map(|t| t.with_timezone(&chrono::Utc) + stale_after <= now)
                    .unwrap_or(true);
                if stale {
                    sqlx::query("UPDATE scheduled_claims SET claimed_at = ?2 WHERE occurrence = ?1")
                        .bind(occurrence)
                        .bind(now.to_rfc3339())
                        .execute(&mut *conn)
                        .await?;
                    Claim::Acquired
                } else {
                    Claim::Busy
                }
            }
        };
        anyhow::Ok(claim)
    }
    .await;
    match result {
        Ok(c) => {
            sqlx::query("COMMIT").execute(&mut *conn).await?;
            Ok(c)
        }
        Err(e) => {
            let _ = sqlx::query("ROLLBACK").execute(&mut *conn).await;
            Err(e)
        }
    }
}

/// Mark a claimed occurrence completed.
pub async fn complete_occurrence(
    pool: &SqlitePool,
    occurrence: &str,
    run_id: Option<i64>,
    now: chrono::DateTime<chrono::Utc>,
) -> Result<()> {
    sqlx::query("UPDATE scheduled_claims SET completed_at = ?2, run_id = ?3 WHERE occurrence = ?1")
        .bind(occurrence)
        .bind(now.to_rfc3339())
        .bind(run_id)
        .execute(pool)
        .await?;
    Ok(())
}

/// One-line WhatsApp summary: non-zero counts only.
pub fn summary_line(c: &CheckCounts) -> String {
    let parts: Vec<String> = [
        (c.duplicates, "duplicate", "duplicates"),
        (c.broken_links, "broken link", "broken links"),
        (c.orphans, "orphan", "orphans"),
        (c.missing_frontmatter, "frontmatter issue", "frontmatter issues"),
        (c.unknown_source, "unknown source", "unknown sources"),
        (c.empty_files, "empty file", "empty files"),
        (c.oversized, "oversized note", "oversized notes"),
        (c.sync_conflicts, "sync conflict", "sync conflicts"),
        (c.fixed, "fixed", "fixed"),
    ]
    .iter()
    .filter(|(n, _, _)| *n > 0)
    .map(|(n, one, many)| format!("{n} {}", if *n == 1 { one } else { many }))
    .collect();
    let body = if parts.is_empty() { "clean".to_string() } else { parts.join(", ") };
    format!("🗂️ vault check: {body}")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::VaultCheckConfig;
    use std::fs;
    use std::io::Write;
    use std::path::PathBuf;

    fn write(root: &Path, rel: &str, text: &str) {
        let p = root.join(rel);
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::write(p, text).unwrap();
    }

    #[test]
    fn duplicate_group_exempt_needs_every_member_matched() {
        let exempt = GlobSet::new(&[
            "contract.md".to_string(),
            "4-Areas/Wellbeing/check-ins/**".to_string(),
        ])
        .unwrap();
        let s = |v: &[&str]| v.iter().map(|x| x.to_string()).collect::<Vec<_>>();

        // Component glob on the basename: every `*/contract.md` is covered.
        assert!(duplicate_group_exempt(
            &s(&["3-Projects/Products/A/contract.md", "3-Projects/Products/B/contract.md"]),
            &exempt
        ));
        // Path glob: every check-in under the folder is covered.
        assert!(duplicate_group_exempt(
            &s(&[
                "4-Areas/Wellbeing/check-ins/2026-05-31.md",
                "4-Areas/Wellbeing/check-ins/2026-06-03.md",
            ]),
            &exempt
        ));
        // One member outside the exempt set: the finding stands.
        assert!(!duplicate_group_exempt(
            &s(&["3-Projects/Products/A/contract.md", "3-Projects/Products/B/stack.md"]),
            &exempt
        ));
        // An empty group vouches for nothing.
        assert!(!duplicate_group_exempt(&[], &exempt));
    }

    fn fm(created: &str, source: &str) -> String {
        format!("---\ncreated: {created}\nsource: {source}\n---\n")
    }

    const LONG: &str = "The quarterly planning session covered the migration of the \
        billing service to the new queue, the retirement of the legacy cron host, the \
        on-call rotation for the next two months, and the budget for load testing. \
        Everyone agreed that the queue migration goes first because the cron host \
        depends on it, and that load testing waits until the queue is stable in \
        production for at least one full week without incidents or manual restarts.";

    /// Synthetic vault. Every name and body is invented for the test.
    fn fixture(root: &Path) {
        write(root, "2-Daily-Notes/README.md", "# Daily notes\n");
        write(root, "2-Daily-Notes/2026-01-01.md", &format!("{}A day.\n", fm("2026-01-01", "whatsapp-braindump")));
        write(
            root,
            "3-Projects/Products/Alpha/index.md",
            &format!(
                "{}# Alpha\n\n[[engine-notes]] [[Engine-Notes|alias]] [[folder-a/shared-name]]\n\
                 | table | [[budget plan\\|budget]] |\n[[missing-note]] [[Missing-Note#h]]\n\
                 ```\n[[inside-fence]]\n```\n`[[inline-code]]` ![[diagram.png]] [[Homelab/router]]\n\
                 [[#local]] [[Beta]] [[Team]]\n",
                fm("2026-01-01", "manual")
            ),
        );
        write(root, "3-Projects/Products/Alpha/engine-notes.md", &format!("{}# Engine\n\nSee [[index]].\n", fm("2026-01-02", "claude-code-research")));
        write(root, "3-Projects/Products/Alpha/budget plan.md", &format!("{}# Budget\n", fm("2026-01-03", "made-up-writer")));
        write(root, "3-Projects/Products/Alpha/diagram.png", "png");
        write(root, "3-Projects/Products/Beta.md", &format!("{}# Beta\n\n{LONG}\n", fm("2026-01-04", "manual")));
        write(root, "7-Archives/Beta copy.md", &format!("{}# Beta copy\n\n{LONG}\n", fm("2026-01-04", "manual")));
        write(root, "3-Projects/Products/folder-a/shared-name.md", &format!("{}x\n", fm("2026-01-05", "manual")));
        write(root, "5-Resources/folder-b/shared-name.md", &format!("{}y [[shared-name]]\n", fm("2026-01-05", "manual")));
        for d in ["2026-03-01", "2026-03-08", "2026-03-15"] {
            write(root, &format!("4-Areas/Team/{d}-standup.md"), &format!("{}notes [[Beta]]\n", fm(d, "manual")));
        }
        write(root, "4-Areas/Team/weekly review plan notes.md", &format!("{}a [[Beta]]\n", fm("2026-01-06", "manual")));
        write(root, "4-Areas/Team/weekly review plan notes v2.md", &format!("{}b [[Beta]]\n", fm("2026-01-06", "voice-dictation+research")));
        write(root, "6-Pages/no-frontmatter.md", "Just text [[Beta]].\n");
        write(root, "6-Pages/broken-yaml.md", "---\ncreated: [oops\n---\ntext\n");
        write(root, "6-Pages/lonely.md", &format!("{}Nobody links here.\n", fm("2026-01-07", "manual")));
        write(root, "Untitled.canvas", "{}");
        write(root, "Untitled 1.md", "");
        write(root, "6-Pages/placeholder.md", "   \n");
        write(root, "6-Pages/refers.md", &format!("{}[[placeholder]] [[lonely-typo]]\n", fm("2026-01-08", "manual")));
        // Excluded: never read, never reported, but links to them resolve.
        write(root, "4-Areas/Homelab/router.md", "# Router\n[[nowhere]]\n");
        write(root, "6-Pages/wifi.md", "- password: correct-horse\n[[also-nowhere]]\n");
        write(root, ".obsidian/app.json", "{}");
    }

    fn opts(apply: bool) -> CheckOptions {
        CheckOptions::from_config(&VaultCheckConfig::default(), apply, "manual").unwrap()
    }

    /// Options that apply fixes, with a quarantine outside the vault.
    fn apply_opts(quarantine: &Path) -> CheckOptions {
        let mut o = opts(true);
        o.quarantine_dir = Some(quarantine.to_path_buf());
        o
    }

    fn applied(r: &CheckReport) -> Vec<&Finding> {
        r.findings
            .iter()
            .filter(|f| f.fix_action.as_deref().is_some_and(|a| !a.starts_with("not applied")))
            .collect()
    }

    fn ex() -> Exclusions {
        Exclusions::new(&[], "").unwrap()
    }

    fn of<'a>(r: &'a CheckReport, kind: &str) -> Vec<&'a Finding> {
        r.findings.iter().filter(|f| f.kind == kind).collect()
    }

    /// A folder's list note named `<words> index.md` (the vault's naming rule
    /// of 2026-12-10) is exempt where `README.md` and `index.md` are.
    #[test]
    fn list_notes_under_their_new_names_are_exempt_like_readme() {
        let tmp = tempfile::tempdir().unwrap();
        let vault = tmp.path();
        write(vault, "2-Daily-Notes/_needs-me/Needs me index.md", "# Needs-me notes\n");
        write(vault, "5-Resources/README.md", "# Resources\n");
        write(vault, "4-Areas/Team/Team index.md", "# Team\n");
        write(vault, "6-Pages/Pages index.md", "# Pages\n");
        let r = run(vault, &ex(), &opts(false)).unwrap();
        assert!(of(&r, KIND_ORPHAN).is_empty(), "{:?}", of(&r, KIND_ORPHAN));
        assert!(of(&r, KIND_FRONTMATTER).is_empty(), "{:?}", of(&r, KIND_FRONTMATTER));
    }

    /// The exemption follows the folder rule, not the configured globs: a
    /// configuration written before the rename (no `* index.md`) still
    /// exempts a renamed list note, and a note whose name only ends in
    /// "index" is checked like any other note.
    #[test]
    fn only_a_folders_own_list_note_is_exempt() {
        let tmp = tempfile::tempdir().unwrap();
        let vault = tmp.path();
        write(vault, "4-Areas/Team/Team index.md", "# Team\n");
        write(vault, "5-Resources/Team/Team index.md", "# Team\n");
        write(vault, "4-Areas/Team/Stock index.md", &format!("{}# Stock\n", fm("2026-01-01", "manual")));
        let cfg = VaultCheckConfig {
            orphan_exempt: vec!["README.md".into(), "index.md".into()],
            frontmatter_exempt: vec!["README.md".into()],
            ..VaultCheckConfig::default()
        };
        let r = run(vault, &ex(), &CheckOptions::from_config(&cfg, false, "manual").unwrap()).unwrap();
        let paths = |kind: &str| of(&r, kind).iter().filter_map(|f| f.path.clone()).collect::<Vec<_>>();
        assert_eq!(paths(KIND_ORPHAN), ["4-Areas/Team/Stock index.md"]);
        assert!(paths(KIND_FRONTMATTER).is_empty(), "{:?}", paths(KIND_FRONTMATTER));
        assert!(of(&r, KIND_DUPLICATE_NAME).is_empty(), "{:?}", of(&r, KIND_DUPLICATE_NAME));
    }

    /// ADR-055: a needs-me note in `2-Daily-Notes/_needs-me/` is not a daily
    /// note. The duplicate checks read it, as they read any other note; it is
    /// never an orphan.
    #[test]
    fn needs_me_notes_are_not_daily_notes() {
        let tmp = tempfile::tempdir().unwrap();
        let vault = tmp.path();
        let f = fm("2026-01-01", "manual");
        write(vault, "2-Daily-Notes/Water the plants.md", &format!("{f}a\n"));
        write(vault, "2-Daily-Notes/_needs-me/Buy oat milk.md", &format!("{f}b\n"));
        write(vault, "2-Daily-Notes/_needs-me/filed/2026-01/Buy oat milk.md", &format!("{f}c\n"));
        write(vault, "4-Areas/Home/Water the plants.md", &format!("{f}d [[Home]]\n"));
        let r = run(vault, &ex(), &opts(false)).unwrap();
        let names = of(&r, KIND_DUPLICATE_NAME);
        assert_eq!(names.len(), 1, "{names:?}");
        assert_eq!(
            names[0].related,
            ["2-Daily-Notes/_needs-me/Buy oat milk.md", "2-Daily-Notes/_needs-me/filed/2026-01/Buy oat milk.md"]
        );
        let orphans: Vec<_> = of(&r, KIND_ORPHAN).iter().filter_map(|f| f.path.clone()).collect();
        assert_eq!(orphans, ["4-Areas/Home/Water the plants.md"]);
    }

    #[test]
    fn a_daily_note_is_known_by_its_folder() {
        for dir in [
            "2-Daily-Notes",
            "2-Daily-Notes/2026",
            "2-Daily-Notes/2026/01-January",
            "2-Daily-Notes/2026/12-December",
        ] {
            assert!(is_daily_note(&format!("{dir}/2026-12-29.md")), "{dir}");
        }
        for dir in [
            "4-Areas/2026/12-December",
            "7-Archives/2-Daily-Notes",
            "2-Daily-Notes/_needs-me",
            "2-Daily-Notes/_needs-me/2026/12-December",
            "2-Daily-Notes/Trips",
            "2-Daily-Notes/12-December",
            "2-Daily-Notes/226",
            "2-Daily-Notes/2026/2026",
            "2-Daily-Notes/2026/00-January",
            "2-Daily-Notes/2026/13-December",
            "2-Daily-Notes/2026/1-January",
            "2-Daily-Notes/2026/12",
            "2-Daily-Notes/2026/12-",
            "2-Daily-Notes/2026/12-29",
            "2-Daily-Notes/2026/12-December/Trips",
        ] {
            assert!(!is_daily_note(&format!("{dir}/2026-12-29.md")), "{dir}");
        }
        assert!(!is_daily_note("2026-12-29.md"));
    }

    /// ADR-055: a day's note may share its file name with a note elsewhere
    /// (a check-in named by date), whether it lies directly in the folder,
    /// in its year folder or in its month folder.
    #[test]
    fn a_days_note_is_no_duplicate_in_any_of_its_three_places() {
        let mut reported = Vec::new();
        for dir in ["2-Daily-Notes", "2-Daily-Notes/2026", "2-Daily-Notes/2026/12-December"] {
            let tmp = tempfile::tempdir().unwrap();
            let vault = tmp.path();
            let f = fm("2026-12-29", "manual");
            write(vault, &format!("{dir}/2026-12-29.md"), &format!("{f}A day.\n"));
            write(vault, "4-Areas/Team/check-ins/2026-12-29.md", &format!("{f}A check-in.\n"));
            let r = run(vault, &ex(), &opts(false)).unwrap();
            if !of(&r, KIND_DUPLICATE_NAME).is_empty() {
                reported.push(dir);
            }
        }
        assert!(reported.is_empty(), "reported as duplicate_name in {reported:?}");
    }

    /// ADR-055: a note in any other subfolder of `2-Daily-Notes/` is checked,
    /// also when that subfolder has folders named like a year and a month.
    #[test]
    fn notes_in_other_subfolders_of_the_daily_notes_are_checked() {
        for dir in [
            "2-Daily-Notes/_needs-me",
            "2-Daily-Notes/_needs-me/filed/2026-01",
            "2-Daily-Notes/_needs-me/2026/12-December",
            "2-Daily-Notes/Trips",
            "2-Daily-Notes/2026/Trips",
            "2-Daily-Notes/2026/12-December/Trips",
        ] {
            let tmp = tempfile::tempdir().unwrap();
            let vault = tmp.path();
            let f = fm("2026-01-01", "manual");
            let note = format!("{dir}/Buy oat milk.md");
            write(vault, &note, &format!("{f}a\n"));
            write(vault, "4-Areas/Home/Buy oat milk.md", &format!("{f}b\n"));
            let r = run(vault, &ex(), &opts(false)).unwrap();
            let names = of(&r, KIND_DUPLICATE_NAME);
            assert_eq!(names.len(), 1, "{dir}: {names:?}");
            assert_eq!(names[0].related, [note.as_str(), "4-Areas/Home/Buy oat milk.md"]);
        }
    }

    /// The list notes of the year and month folders need no header and no
    /// link to them, and their like names are no finding.
    #[test]
    fn list_notes_of_year_and_month_folders_give_no_finding() {
        let tmp = tempfile::tempdir().unwrap();
        let vault = tmp.path();
        write(vault, "2-Daily-Notes/2025/2025 daily notes index.md", "# 2025 daily notes\n");
        write(vault, "2-Daily-Notes/2026/2026 daily notes index.md", "# 2026 daily notes\n");
        for (dir, month) in [("10-October", "10 October"), ("11-November", "11 November"), ("12-December", "12 December")] {
            write(
                vault,
                &format!("2-Daily-Notes/2026/{dir}/2026-{month} daily notes index.md"),
                &format!("# 2026-{month} daily notes\n"),
            );
        }
        let r = run(vault, &ex(), &opts(false)).unwrap();
        for kind in [KIND_ORPHAN, KIND_FRONTMATTER, KIND_SIMILAR_TITLE, KIND_DUPLICATE_NAME, KIND_DATED_SERIES] {
            assert!(of(&r, kind).is_empty(), "{kind}: {:?}", of(&r, kind));
        }
    }

    /// A link to a day's note in its month folder resolves by the note's name
    /// and by its path.
    #[test]
    fn links_to_a_days_note_in_its_month_folder_resolve() {
        let day = "2-Daily-Notes/2026/12-December/2026-12-29.md";
        let tmp = tempfile::tempdir().unwrap();
        let vault = tmp.path();
        let f = fm("2026-12-29", "manual");
        write(vault, day, &format!("{f}A day.\n"));
        write(
            vault,
            "4-Areas/Team/Plan.md",
            &format!("{f}[[2026-12-29]] [[2-Daily-Notes/2026/12-December/2026-12-29]]\n"),
        );
        let r = run(vault, &ex(), &opts(false)).unwrap();
        assert!(of(&r, KIND_BROKEN_LINK).is_empty(), "{:?}", of(&r, KIND_BROKEN_LINK));

        let paths = [day.to_string(), "4-Areas/Team/Plan.md".to_string()];
        let resolver = Resolver::new(&paths, &paths);
        for target in ["2026-12-29", "2-Daily-Notes/2026/12-December/2026-12-29"] {
            assert_eq!(resolver.resolve(target, "4-Areas/Team/Plan.md").as_deref(), Some(day), "{target}");
        }
    }

    /// ADR-055: a series of dated handoff notes is intended, active or
    /// archived; the same series in another folder is reported.
    #[test]
    fn a_series_of_handoff_notes_is_not_reported() {
        let tmp = tempfile::tempdir().unwrap();
        let vault = tmp.path();
        for dir in ["1-Main-Notes/Alpha/handoff", "7-Archives/1-Main-Notes/Beta/handoff", "4-Areas/Team"] {
            for day in ["2026-03-01", "2026-03-08", "2026-03-15"] {
                let theme = dir.split('/').rev().nth(1).unwrap();
                write(vault, &format!("{dir}/{day}-{theme}-notes.md"), &format!("{}{dir}\n", fm(day, "manual")));
            }
        }
        let r = run(vault, &ex(), &opts(false)).unwrap();
        let series = of(&r, KIND_DATED_SERIES);
        assert_eq!(series.len(), 1, "{series:?}");
        assert!(series[0].related.iter().all(|p| p.starts_with("4-Areas/Team/")), "{series:?}");
    }

    #[test]
    fn report_covers_every_finding_kind() {
        let tmp = tempfile::tempdir().unwrap();
        let vault = tmp.path();
        fixture(vault);
        let r = run(vault, &ex(), &opts(false)).unwrap();

        // Excluded notes never appear anywhere in the report.
        for f in &r.findings {
            for p in f.path.iter().chain(f.related.iter()) {
                assert!(!p.contains("Homelab") && !p.contains("wifi"), "leaked {p}");
            }
        }
        assert_eq!(r.files_excluded, 2);

        // Broken links: code ignored, aliases/escapes/headings handled, case
        // folded, one finding per distinct target per note.
        let broken: Vec<String> = of(&r, KIND_BROKEN_LINK).iter().map(|f| f.detail.clone()).collect();
        assert_eq!(broken.len(), 3, "{broken:?}");
        assert!(broken[0].contains("[[missing-note]]"));
        assert!(broken[1].contains("[[Team]]") && broken[1].contains("a folder with this name exists"));
        assert!(broken[2].contains("[[lonely-typo]]"));
        assert_eq!(r.counts.broken_links, 3);
        let folder_hint = of(&r, KIND_BROKEN_LINK)[1];
        assert_eq!(folder_hint.related, vec!["4-Areas/Team".to_string()]);

        // Orphans: Alpha/index is linked from engine-notes via [[index]];
        // lonely is not; exempt folders are skipped.
        let orphans: Vec<&str> = of(&r, KIND_ORPHAN).iter().map(|f| f.path.as_deref().unwrap()).collect();
        assert!(orphans.contains(&"6-Pages/lonely.md"), "{orphans:?}");
        assert!(!orphans.contains(&"3-Projects/Products/Alpha/engine-notes.md"));
        assert!(!orphans.iter().any(|p| p.starts_with("2-Daily-Notes/") || p.starts_with("7-Archives/")));

        // Frontmatter.
        let fmf: Vec<(&str, &str)> = of(&r, KIND_FRONTMATTER)
            .iter()
            .map(|f| (f.path.as_deref().unwrap(), f.detail.as_str()))
            .collect();
        assert!(fmf.contains(&("6-Pages/no-frontmatter.md", "no frontmatter block")));
        assert!(fmf.iter().any(|(p, d)| *p == "6-Pages/broken-yaml.md" && d.contains("not a valid")));
        assert!(!fmf.iter().any(|(p, _)| p.ends_with("README.md")));

        // Source vocabulary: prefix entries and `+` joins accepted.
        let unknown = of(&r, KIND_UNKNOWN_SOURCE);
        assert_eq!(unknown.len(), 1, "{unknown:?}");
        assert!(unknown[0].detail.contains("made-up-writer"));
        assert_eq!(r.counts.unknown_source, 1);

        // Empty files.
        let empty: Vec<&str> = of(&r, KIND_EMPTY_FILE).iter().map(|f| f.path.as_deref().unwrap()).collect();
        assert_eq!(empty, vec!["6-Pages/placeholder.md", "Untitled 1.md", "Untitled.canvas"]);

        // Duplicates.
        let names = of(&r, KIND_DUPLICATE_NAME);
        assert_eq!(names.len(), 1);
        assert_eq!(names[0].related.len(), 2);
        let series = of(&r, KIND_DATED_SERIES);
        assert_eq!(series.len(), 1);
        assert_eq!(series[0].related.len(), 3);
        assert!(series[0].detail.contains("standup"));
        let similar = of(&r, KIND_SIMILAR_TITLE);
        assert_eq!(similar.len(), 1, "{similar:?}");
        let content = of(&r, KIND_DUPLICATE_CONTENT);
        assert_eq!(content.len(), 1, "{content:?}");
        assert!(content[0].related.contains(&"7-Archives/Beta copy.md".to_string()));
        assert_eq!(r.counts.duplicates, 4);

        // Report-only: nothing changed on disk.
        assert!(vault.join("Untitled.canvas").exists());
        assert_eq!(fs::read_to_string(vault.join("6-Pages/no-frontmatter.md")).unwrap(), "Just text [[Beta]].\n");
        assert_eq!(r.counts.fixed, 0);
    }

    #[test]
    fn apply_fixes_only_unambiguous_cases() {
        let tmp = tempfile::tempdir().unwrap();
        let vault = &tmp.path().join("vault");
        let quarantine = tmp.path().join("quarantine");
        fixture(vault);
        let r = run(vault, &ex(), &apply_opts(&quarantine)).unwrap();

        // Untitled empties moved to the quarantine; a linked placeholder is kept.
        assert!(!vault.join("Untitled.canvas").exists());
        assert!(!vault.join("Untitled 1.md").exists());
        assert!(vault.join("6-Pages/placeholder.md").exists());
        let run_dir = fs::read_dir(&quarantine).unwrap().next().unwrap().unwrap().path();
        assert!(run_dir.join("deleted/Untitled.canvas").exists());
        assert!(run_dir.join("deleted/Untitled 1.md").exists());

        // Notes are never rewritten: no frontmatter is added or repaired.
        assert_eq!(fs::read_to_string(vault.join("6-Pages/no-frontmatter.md")).unwrap(), "Just text [[Beta]].\n");
        assert_eq!(fs::read_to_string(vault.join("6-Pages/broken-yaml.md")).unwrap(), "---\ncreated: [oops\n---\ntext\n");

        // Excluded files untouched.
        assert_eq!(fs::read_to_string(vault.join("4-Areas/Homelab/router.md")).unwrap(), "# Router\n[[nowhere]]\n");

        let fixed = applied(&r);
        assert_eq!(r.counts.fixed as usize, fixed.len());
        assert_eq!(fixed.len(), 2, "{fixed:?}");
        assert!(fixed.iter().all(|f| f.kind == KIND_EMPTY_FILE && f.fixed));

        // A second pass finds nothing left to fix; the frontmatter finding
        // is still there for the operator.
        let r2 = run(vault, &ex(), &apply_opts(&quarantine)).unwrap();
        assert_eq!(r2.counts.fixed, 0);
        let d = r2
            .findings
            .iter()
            .find(|f| f.path.as_deref() == Some("6-Pages/no-frontmatter.md") && f.kind == KIND_FRONTMATTER)
            .unwrap();
        assert_eq!(d.detail, "no frontmatter block");
        assert!(d.fix_action.is_none());
    }

    #[test]
    fn resolver_follows_obsidian_rules() {
        let paths: Vec<String> = ["a/Note.md", "b/c/Note.md", "x/Other Name.md", "img/pic.png", "Top.md"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        let r = Resolver::new(&paths, &paths);
        assert_eq!(r.resolve("note", "z.md").as_deref(), Some("a/Note.md"));
        assert_eq!(r.resolve("c/Note", "z.md").as_deref(), Some("b/c/Note.md"));
        assert_eq!(r.resolve("other name", "z.md").as_deref(), Some("x/Other Name.md"));
        assert_eq!(r.resolve("pic.png", "z.md").as_deref(), Some("img/pic.png"));
        assert_eq!(r.resolve("Top.md", "z.md").as_deref(), Some("Top.md"));
        assert_eq!(r.resolve("nope", "z.md"), None);
        assert_eq!(r.resolve_relative("../x/Other%20Name.md", "a/Note.md").as_deref(), Some("x/Other Name.md"));
    }

    #[test]
    fn source_vocabulary_matching() {
        let v: Vec<String> = ["manual", "claude-code*"].iter().map(|s| s.to_string()).collect();
        assert!(source_known("manual", &v));
        assert!(source_known("Claude-Code-Research", &v));
        assert!(source_known("manual+claude-code", &v));
        assert!(!source_known("manual+other", &v));
        assert!(!source_known("other", &v));
    }

    #[test]
    fn dates_are_stripped_from_titles() {
        assert_eq!(strip_date("2026-03-01-standup"), (true, vec!["standup".to_string()]));
        assert_eq!(strip_date("2026-W19-discord"), (true, vec!["discord".to_string()]));
        assert_eq!(strip_date("review 2026-05"), (true, vec!["review".to_string()]));
        assert_eq!(strip_date("plain title"), (false, vec!["plain".to_string(), "title".to_string()]));
    }

    /// A broken `[[Homelab]]` in an ordinary note must not name the
    /// excluded folder in the report.
    #[test]
    fn folder_hints_never_name_excluded_folders() {
        let tmp = tempfile::tempdir().unwrap();
        let vault = tmp.path();
        write(vault, "4-Areas/Homelab/router.md", "# Router\n");
        write(vault, "4-Areas/Team/a.md", &format!("{}x\n", fm("2026-01-01", "manual")));
        write(vault, "6-Pages/n.md", &format!("{}[[Homelab]] [[Team]]\n", fm("2026-01-01", "manual")));
        let r = run(vault, &ex(), &opts(false)).unwrap();
        let broken = of(&r, KIND_BROKEN_LINK);
        assert_eq!(broken.len(), 2, "{broken:?}");
        let homelab = broken.iter().find(|f| f.detail.contains("[[Homelab]]")).unwrap();
        assert!(homelab.related.is_empty() && !homelab.detail.contains("folder"), "{homelab:?}");
        let team = broken.iter().find(|f| f.detail.contains("[[Team]]")).unwrap();
        assert_eq!(team.related, vec!["4-Areas/Team".to_string()]);
    }

    #[test]
    fn similar_titles_use_parsed_titles() {
        let tmp = tempfile::tempdir().unwrap();
        let vault = tmp.path();
        let f = fm("2026-01-01", "manual");
        // Different file names, same title.
        write(vault, "6-Pages/a1.md", &format!("{f}# Quarterly planning review notes\n"));
        write(vault, "6-Pages/b2.md", &format!("{f}# Quarterly planning review notes\n"));
        // Near-identical file names, different titles.
        write(vault, "3-Projects/Products/weekly sync meeting notes.md", &format!("{f}# Hiring pipeline\n"));
        write(vault, "3-Projects/Products/weekly sync meeting notes v2.md", &format!("{f}# Garden irrigation\n"));
        let r = run(vault, &ex(), &opts(false)).unwrap();
        let similar = of(&r, KIND_SIMILAR_TITLE);
        assert_eq!(similar.len(), 1, "{similar:?}");
        assert_eq!(similar[0].related, vec!["6-Pages/a1.md".to_string(), "6-Pages/b2.md".to_string()]);
    }

    #[test]
    fn escaped_and_angle_bracket_links() {
        let tmp = tempfile::tempdir().unwrap();
        let vault = tmp.path();
        let f = fm("2026-01-01", "manual");
        write(vault, "6-Pages/target note.md", &format!("{f}x\n"));
        write(vault, "6-Pages/src.md", &format!("{f}\\[[not a link]] [t](<target note.md>)\n"));
        let r = run(vault, &ex(), &opts(false)).unwrap();
        assert!(of(&r, KIND_BROKEN_LINK).is_empty(), "{:?}", of(&r, KIND_BROKEN_LINK));
        let orphans: Vec<&str> = of(&r, KIND_ORPHAN).iter().map(|f| f.path.as_deref().unwrap()).collect();
        assert!(!orphans.contains(&"6-Pages/target note.md"), "{orphans:?}");
    }

    #[test]
    fn oversized_notes_are_counted_not_read() {
        let tmp = tempfile::tempdir().unwrap();
        let vault = tmp.path();
        write(vault, "5-Resources/huge.md", &"word ".repeat(super::super::MAX_NOTE_BYTES as usize / 5 + 1));
        let r = run(vault, &ex(), &opts(false)).unwrap();
        assert_eq!(r.counts.oversized, 1);
        assert_eq!(r.notes_scanned, 0);
        assert_eq!(of(&r, KIND_OVERSIZED)[0].path.as_deref(), Some("5-Resources/huge.md"));
    }

    /// ADR-047: a Syncthing conflict copy the resolver left is listed as a
    /// `sync_conflict` naming its note, and is not analysed as a note (no
    /// duplicate, orphan or frontmatter findings); a copy of a credential
    /// note is not listed.
    #[test]
    fn sync_conflict_copies_are_listed_not_analysed() {
        let tmp = tempfile::tempdir().unwrap();
        let vault = tmp.path();
        let f = "---\ncreated: 2026-11-11\nsource: manual\n---\n";
        write(vault, "3-Projects/Products/Alpha/plan.md", &format!("{f}# Plan\n\nship on monday\n"));
        write(
            vault,
            "3-Projects/Products/Alpha/plan.sync-conflict-20261111-101700-HOMELAB.md",
            "# Plan\n\nship on thursday\n",
        );
        write(vault, "4-Areas/Box/setup.sync-conflict-20261111-101800-HOMELAB.md", "Password: hunter2hunter2\n");
        let r = run(vault, &ex(), &opts(false)).unwrap();
        let c = of(&r, KIND_SYNC_CONFLICT);
        assert_eq!(c.len(), 1, "{c:?}");
        assert_eq!(c[0].path.as_deref(), Some("3-Projects/Products/Alpha/plan.sync-conflict-20261111-101700-HOMELAB.md"));
        assert_eq!(c[0].related, vec!["3-Projects/Products/Alpha/plan.md"]);
        assert!(c[0].detail.contains("HOMELAB"));
        assert_eq!(r.counts.sync_conflicts, 1);
        assert_eq!(counts_of(&r.findings).sync_conflicts, 1);
        assert_eq!(r.notes_scanned, 1);
        for f in &r.findings {
            if f.kind != KIND_SYNC_CONFLICT {
                assert!(!f.path.as_deref().unwrap_or("").contains("sync-conflict"), "{f:?}");
                assert!(!f.related.iter().any(|p| p.contains("sync-conflict")), "{f:?}");
            }
        }
        assert!(!r.findings.iter().any(|f| f.path.as_deref().is_some_and(|p| p.contains("Box"))));
        assert!(summary_line(&r.counts).contains("1 sync conflict"));
    }

    /// Review L5, L6, L10: a clean copy of a credential note is not listed
    /// (nor the note named); an unreadable copy is listed, not dropped; a
    /// copy under a `[vault_search] exclude` folder is listed.
    #[test]
    fn sync_conflict_listing_edges() {
        let tmp = tempfile::tempdir().unwrap();
        let vault = tmp.path();
        write(vault, "4-Areas/Box/setup.md", "# Box\n\nPassword: hunter2hunter2\n");
        write(vault, "4-Areas/Box/setup.sync-conflict-20261111-101800-HOMELAB.md", "# Box\n\nshared\n");
        write(vault, "3-Projects/Products/Beta/a.md", "# A\n");
        let bad = vault.join("3-Projects/Products/Beta/a.sync-conflict-20261111-101900-HOMELAB.md");
        std::fs::write(&bad, [0xff, 0xfe, b'x']).unwrap();
        write(vault, "attachments/n.md", "# N\n");
        write(vault, "attachments/n.sync-conflict-20261111-102000-HOMELAB.md", "# N\n\nother\n");
        let ex = Exclusions::new(&["attachments/**".to_string()], "").unwrap();
        let r = run(vault, &ex, &opts(false)).unwrap();
        let c = of(&r, KIND_SYNC_CONFLICT);
        let paths: Vec<_> = c.iter().filter_map(|f| f.path.clone()).collect();
        assert_eq!(
            paths.iter().map(String::as_str).collect::<std::collections::BTreeSet<_>>(),
            [
                "3-Projects/Products/Beta/a.sync-conflict-20261111-101900-HOMELAB.md",
                "attachments/n.sync-conflict-20261111-102000-HOMELAB.md"
            ]
            .into_iter()
            .collect()
        );
        assert!(!r.findings.iter().any(|f| f.path.as_deref().is_some_and(|p| p.contains("Box"))
            || f.related.iter().any(|p| p.contains("Box"))), "{:?}", r.findings);
    }

    /// A missing or empty `created:` is reported (apart: `missing:` and
    /// `empty:`), and `--apply` leaves the note byte-for-byte unchanged.
    #[test]
    fn created_is_reported_never_written() {
        let tmp = tempfile::tempdir().unwrap();
        let vault = &tmp.path().join("vault");
        let quarantine = tmp.path().join("q");
        let notes = [
            ("6-Pages/empty-created.md", "---\ncreated:\nsource: manual\n---\nText.\n", "empty: created"),
            ("6-Pages/quoted.md", "---\ncreated: \"\"\nsource: manual\n---\nText.\n", "empty: created"),
            ("6-Pages/crlf.md", "---\r\nsource: manual\r\n---\r\nText.\r\n", "missing: created"),
            ("6-Pages/bare.md", "Text.\r\nMore.\r\n", "no frontmatter block"),
        ];
        for (p, text, _) in notes {
            write(vault, p, text);
        }
        let r = run(vault, &ex(), &apply_opts(&quarantine)).unwrap();
        for (p, text, detail) in notes {
            let f = r.findings.iter().find(|f| f.path.as_deref() == Some(p) && f.kind == KIND_FRONTMATTER).unwrap();
            assert_eq!(f.detail, detail, "{p}");
            assert!(f.fix_action.is_none() && !f.fixed, "{p}");
            assert_eq!(fs::read_to_string(vault.join(p)).unwrap(), text, "{p}");
        }
        assert_eq!(r.counts.fixed, 0);
        assert!(!quarantine.exists(), "nothing to move, so no quarantine run");
    }

    fn scanned(vault: &Path, rel: &str) -> VaultFile {
        scan::walk(vault, &ex()).unwrap().files.into_iter().find(|f| f.rel == rel).unwrap()
    }

    /// H4: an empty `Untitled` file that gained content after the scan —
    /// even with the same size and mtime — or that a note links to now,
    /// is not removed.
    #[test]
    fn delete_rechecks_the_file_and_the_links() {
        let tmp = tempfile::tempdir().unwrap();
        let vault = &tmp.path().join("vault");
        let run_dir = tmp.path().join("q/run");

        // Same size and restored mtime, different (non-empty) content.
        write(vault, "Untitled 2.md", "   \n");
        let f = scanned(vault, "Untitled 2.md");
        let mtime = fs::metadata(&f.abs).unwrap().modified().unwrap();
        fs::write(&f.abs, "abc\n").unwrap();
        fs::File::options().write(true).open(&f.abs).unwrap().set_modified(mtime).unwrap();
        assert!(matches!(quarantine_empty(&Root::open(vault).unwrap(), &f, &run_dir, &mut |_| {}).unwrap(), Outcome::Skipped("no longer empty")));
        assert_eq!(fs::read_to_string(&f.abs).unwrap(), "abc\n");

        // Replaced by another file (new inode).
        write(vault, "Untitled 3.md", "");
        let f = scanned(vault, "Untitled 3.md");
        fs::remove_file(&f.abs).unwrap();
        write(vault, "Untitled 3.md", "");
        assert!(matches!(quarantine_empty(&Root::open(vault).unwrap(), &f, &run_dir, &mut |_| {}).unwrap(), Outcome::Skipped(_)));
        assert!(f.abs.exists());

        // Replaced by a symlink.
        write(tmp.path(), "outside.md", "");
        write(vault, "Untitled 4.md", "");
        let f = scanned(vault, "Untitled 4.md");
        fs::remove_file(&f.abs).unwrap();
        std::os::unix::fs::symlink(tmp.path().join("outside.md"), &f.abs).unwrap();
        assert!(matches!(quarantine_empty(&Root::open(vault).unwrap(), &f, &run_dir, &mut |_| {}).unwrap(), Outcome::Skipped(_)));
        assert!(tmp.path().join("outside.md").exists());

        // Linked after the analysis: the apply step re-reads the links.
        let v2 = &tmp.path().join("vault2");
        write(v2, "Untitled 5.md", "");
        let o = apply_opts(&tmp.path().join("q2"));
        let mut a = analyze(v2, &ex(), &o).unwrap();
        assert_eq!(a.deletes.len(), 1);
        write(v2, "6-Pages/new.md", &format!("{}[[Untitled 5]]\n", fm("2026-01-01", "manual")));
        apply(&mut a, v2, &ex(), &o).unwrap();
        assert!(v2.join("Untitled 5.md").exists());
        let r = a.into_report(&o);
        let f = r.findings.iter().find(|f| f.kind == KIND_EMPTY_FILE).unwrap();
        assert_eq!(f.fix_action.as_deref(), Some("not applied: a note links to it now"));
        assert_eq!(r.counts.fixed, 0);
    }

    /// Low (round 3): links are rechecked right before each move, not once
    /// before all of them. A note that links to the second candidate,
    /// written after the first candidate moved, keeps the second in place.
    #[test]
    fn links_are_rechecked_before_each_move() {
        let tmp = tempfile::tempdir().unwrap();
        let vault = &tmp.path().join("vault");
        write(vault, "Untitled 6.md", "");
        write(vault, "Untitled 7.md", "");
        write(vault, "6-Pages/other.md", &format!("{}# Other\n", fm("2026-01-01", "manual")));
        let o = apply_opts(&tmp.path().join("q"));
        let mut a = analyze(vault, &ex(), &o).unwrap();
        assert_eq!(a.deletes.len(), 2);
        let v = vault.clone();
        apply_with(&mut a, vault, &ex(), &o, &mut |rel| {
            if rel == "Untitled 7.md" {
                // Edited in place, same second: the link index must see it.
                write(&v, "6-Pages/other.md", &format!("{}# Other\n[[Untitled 7]]\n", fm("2026-01-01", "manual")));
            }
        })
        .unwrap();
        assert!(!vault.join("Untitled 6.md").exists());
        assert!(vault.join("Untitled 7.md").exists());
        let r = a.into_report(&o);
        assert_eq!(r.counts.fixed, 1);
    }

    /// Replace the file at `p` by a new inode holding `text` (the way an
    /// editor or a sync client saves: write a temporary file, rename over).
    fn replace_file(p: &Path, text: &str) {
        let tmp = p.with_extension("replace-tmp");
        fs::write(&tmp, text).unwrap();
        fs::rename(&tmp, p).unwrap();
    }

    /// The quarantine move never displaces a file another process put at
    /// the path, at either point where that process can act.
    #[test]
    fn quarantine_move_never_displaces_a_recreated_file() {
        let tmp = tempfile::tempdir().unwrap();
        let vault = &tmp.path().join("vault");
        let run_dir = tmp.path().join("q/run");
        let root = || Root::open(vault).unwrap();
        let moved = |rel: &str| run_dir.join("deleted").join(rel);

        // No interference: moved.
        write(vault, "Untitled 1.md", "");
        let f = scanned(vault, "Untitled 1.md");
        assert!(matches!(quarantine_empty(&root(), &f, &run_dir, &mut |_| {}).unwrap(), Outcome::Done(_)));
        assert!(!f.abs.exists() && moved("Untitled 1.md").exists());

        // Replaced by a new file after the last check: the new file is
        // moved, found not to be the scanned one, and moved back.
        write(vault, "Untitled 2.md", "");
        let f = scanned(vault, "Untitled 2.md");
        let p = f.abs.clone();
        let out = quarantine_empty(&root(), &f, &run_dir, &mut |s| {
            if s == Stage::BeforeMove {
                replace_file(&p, "typed on another device\n");
            }
        })
        .unwrap();
        assert!(matches!(out, Outcome::Skipped("changed during the move; moved back")));
        assert_eq!(fs::read_to_string(&f.abs).unwrap(), "typed on another device\n");
        assert!(!moved("Untitled 2.md").exists());

        // Written in place (same inode) after the last check: moved back.
        write(vault, "Untitled 3.md", "");
        let f = scanned(vault, "Untitled 3.md");
        let p = f.abs.clone();
        let out = quarantine_empty(&root(), &f, &run_dir, &mut |s| {
            if s == Stage::BeforeMove {
                fs::OpenOptions::new().append(true).open(&p).unwrap().write_all(b"x").unwrap();
            }
        })
        .unwrap();
        assert!(matches!(out, Outcome::Skipped("changed during the move; moved back")));
        assert_eq!(fs::read_to_string(&f.abs).unwrap(), "x");

        // Replaced after the last check, and the path recreated again
        // before the move back: the move back fails instead of replacing
        // the newest file; the moved file stays in the quarantine.
        write(vault, "Untitled 4.md", "");
        let f = scanned(vault, "Untitled 4.md");
        let p = f.abs.clone();
        let out = quarantine_empty(&root(), &f, &run_dir, &mut |s| match s {
            Stage::BeforeMove => replace_file(&p, "second\n"),
            Stage::BeforeRestore => fs::write(&p, "third\n").unwrap(),
        });
        let err = out.err().expect("the move back must refuse to replace").to_string();
        assert!(err.contains("recreated"), "{err}");
        assert_eq!(fs::read_to_string(&f.abs).unwrap(), "third\n");
        assert_eq!(fs::read_to_string(moved("Untitled 4.md")).unwrap(), "second\n");
    }

    /// Another thread saves a file over the path at a varying moment while
    /// the quarantine moves it. Whatever the interleaving, the saved file
    /// ends at the path and the quarantine holds only the scanned (empty)
    /// file.
    #[test]
    fn concurrent_recreation_is_never_quarantined() {
        let tmp = tempfile::tempdir().unwrap();
        let vault = &tmp.path().join("vault");
        let run_dir = tmp.path().join("q/run");
        let root = Root::open({
            fs::create_dir_all(vault).unwrap();
            vault
        })
        .unwrap();
        let (mut moved, mut kept) = (0, 0);
        for i in 0..300 {
            let rel = format!("Untitled {i}.md");
            write(vault, &rel, "");
            let id = fsx::stat_at(root.fd(), std::ffi::OsStr::new(&rel)).unwrap();
            let f = VaultFile::from_ident(rel.clone(), PathBuf::from(&rel), vault.join(&rel), &id);
            let barrier = std::sync::Arc::new(std::sync::Barrier::new(2));
            let (b2, p) = (barrier.clone(), f.abs.clone());
            let spin = (i % 30) * 2_000;
            let t = std::thread::spawn(move || {
                b2.wait();
                for _ in 0..spin {
                    std::hint::spin_loop();
                }
                replace_file(&p, "saved\n");
            });
            barrier.wait();
            let out = quarantine_empty(&root, &f, &run_dir, &mut |_| {});
            t.join().unwrap();
            assert_eq!(fs::read_to_string(&f.abs).unwrap(), "saved\n", "iteration {i}: {:?}", out.as_ref().err());
            let q = run_dir.join("deleted").join(&rel);
            if q.exists() {
                assert_eq!(fs::read_to_string(&q).unwrap(), "", "iteration {i}: the saved file was quarantined");
                moved += 1;
            } else {
                kept += 1;
            }
        }
        assert_eq!(moved + kept, 300);
    }

    #[test]
    fn quarantine_retention() {
        let tmp = tempfile::tempdir().unwrap();
        let q = tmp.path();
        let now = chrono::Utc::now();
        let old = (now - chrono::Duration::days(QUARANTINE_RETENTION_DAYS + 2)).format(RUN_DIR_FORMAT).to_string();
        let new = (now - chrono::Duration::days(1)).format(RUN_DIR_FORMAT).to_string();
        for d in [format!("{old}-1"), format!("{new}-2"), "not-a-run".to_string()] {
            fs::create_dir_all(q.join(d).join("deleted")).unwrap();
        }
        purge_quarantine(q, now);
        assert!(!q.join(format!("{old}-1")).exists());
        assert!(q.join(format!("{new}-2")).exists());
        assert!(q.join("not-a-run").exists());
    }

    /// Two `--scheduled` processes claiming the same occurrence: one wins;
    /// after completion the occurrence stays done; a stale claim is taken over.
    #[tokio::test]
    async fn occurrence_claims() {
        let tmp = tempfile::tempdir().unwrap();
        let db = tmp.path().join("check.db");
        let (a, b) = (open_at(&db).await.unwrap(), open_at(&db).await.unwrap());
        let now = chrono::Utc::now();
        let stale = chrono::Duration::minutes(30);
        let (ra, rb) = tokio::join!(
            claim_occurrence(&a, "2026-09-27T20:00:00+00:00", now, stale),
            claim_occurrence(&b, "2026-09-27T20:00:00+00:00", now, stale)
        );
        let mut got = vec![ra.unwrap(), rb.unwrap()];
        got.sort_by_key(|c| format!("{c:?}"));
        assert_eq!(got, vec![Claim::Acquired, Claim::Busy]);
        let later = now + chrono::Duration::minutes(31);
        assert_eq!(claim_occurrence(&a, "2026-09-27T20:00:00+00:00", later, stale).await.unwrap(), Claim::Acquired);
        complete_occurrence(&a, "2026-09-27T20:00:00+00:00", Some(1), later).await.unwrap();
        assert_eq!(
            claim_occurrence(&b, "2026-09-27T20:00:00+00:00", later + stale * 3, stale).await.unwrap(),
            Claim::Completed
        );
    }

    /// The counts a report stores are the ones its findings add up to.
    #[test]
    fn counts_of_matches_the_run() {
        let tmp = tempfile::tempdir().unwrap();
        fixture(tmp.path());
        let r = run(tmp.path(), &ex(), &opts(false)).unwrap();
        assert!(!r.findings.is_empty());
        assert_eq!(counts_of(&r.findings), r.counts);
    }

    /// ADR-055: a database written before the stale-inbox count was removed
    /// keeps its runs and takes new ones.
    #[tokio::test]
    async fn an_older_history_survives_the_removal_of_the_stale_inbox_count() {
        let tmp = tempfile::tempdir().unwrap();
        let db = tmp.path().join("check.db");
        let pool = crate::db::open(&db).await.unwrap();
        let before = crate::migrate::Schema { db: DB_PATH, migrations: &MIGRATIONS[..3] };
        crate::migrate::migrate(&pool, &before).await.unwrap();
        sqlx::query(
            "INSERT INTO check_runs (started_at, finished_at, trigger, applied, notes_scanned, files_excluded,
                duration_ms, duplicates, broken_links, orphans, stale_inbox, missing_frontmatter,
                unknown_source, empty_files, fixed)
             VALUES ('a', 'b', 'scheduled', 0, 10, 0, 1, 2, 3, 4, 5, 6, 7, 8, 0)",
        )
        .execute(&pool)
        .await
        .unwrap();
        pool.close().await;

        let pool = open_at(&db).await.unwrap();
        let kept = runs(&pool, 10).await.unwrap();
        assert_eq!(kept.len(), 1);
        let c = &kept[0].counts;
        assert_eq!((c.duplicates, c.orphans, c.missing_frontmatter, c.empty_files), (2, 4, 6, 8));
        let vault = tmp.path().join("vault");
        fixture(&vault);
        record(&pool, &run(&vault, &ex(), &opts(false)).unwrap()).await.unwrap();
        assert_eq!(runs(&pool, 10).await.unwrap().len(), 2);
    }

    #[tokio::test]
    async fn history_roundtrip_and_summary() {
        let tmp = tempfile::tempdir().unwrap();
        let vault = tmp.path().join("vault");
        fixture(&vault);
        let r = run(&vault, &ex(), &opts(false)).unwrap();
        let pool = open_at(&tmp.path().join("check.db")).await.unwrap();
        let id = record(&pool, &r).await.unwrap();
        let first = runs(&pool, 10).await.unwrap();
        assert_eq!(first[0].id, id);
        record(&pool, &r).await.unwrap();
        assert_eq!(runs(&pool, 10).await.unwrap().len(), 2);

        let line = summary_line(&CheckCounts { duplicates: 3, broken_links: 5, fixed: 2, ..Default::default() });
        assert_eq!(line, "🗂️ vault check: 3 duplicates, 5 broken links, 2 fixed");
        assert_eq!(summary_line(&CheckCounts::default()), "🗂️ vault check: clean");
    }
}
