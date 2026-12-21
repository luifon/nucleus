//! The read-only scan of the stores and its report (ADR-045 §5).
//!
//! The stores ([`Sources::discover`]) are every place that keeps a copy of
//! what a session saw or wrote: the Claude Code transcript folders of the
//! workspace and of each of its git worktrees, the Claude Code prompt
//! history, the Codex sessions and history, the Tier-2 memory notes, every
//! `memory/session_index*.db` (the index and its kept copies) and the text
//! columns of every other `memory/*.db`, and the vault. Each is read
//! read-only. Places known to hold copies that this scan does not read are
//! listed in the report (`not_scanned`).

use super::detect::{self, Detector, Hit, TextClass};
use super::fingerprint::Key;
use super::public_keys::PublicKind;
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::io::BufRead;
use std::path::{Path, PathBuf};
use zeroize::Zeroizing;

/// Files larger than this are not read (counted as skipped).
pub const MAX_FILE_BYTES: u64 = 256 * 1024 * 1024;
/// Vault and non-JSONL transcript files are read whole up to this size.
pub const MAX_WHOLE_FILE_BYTES: u64 = 32 * 1024 * 1024;
/// A group lists at most this many locations; the count is always complete.
pub const MAX_LOCATIONS_PER_GROUP: usize = 500;
/// A group lists at most this many session ids.
pub const MAX_SESSIONS_PER_GROUP: usize = 20;
/// A word-like value found in at least this many transcript files is an
/// identifier, not a credential (auto rule A4).
pub const LIKELY_IDENTIFIER_FILES: usize = 10;

// ---------------------------------------------------------------- stores

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StoreKind {
    /// A Claude Code project folder: JSONL transcripts, subagent
    /// transcripts, saved tool results, memory notes.
    ClaudeTranscripts,
    /// `~/.claude/history.jsonl`: the prompts typed into Claude Code.
    ClaudeHistory,
    /// `~/.codex/sessions`: Codex session logs (JSONL).
    CodexSessions,
    /// `~/.codex/history.jsonl`.
    CodexHistory,
    /// The Tier-2 memory notes, when they are not inside a project folder.
    MemoryNotes,
    /// `memory/session_index*.db`: `turns_fts` rows, then the text columns
    /// of the other tables.
    SessionIndex,
    /// Another `memory/*.db`: the text columns of every table.
    Database,
}

impl StoreKind {
    fn id_prefix(self) -> &'static str {
        match self {
            StoreKind::ClaudeTranscripts => "transcripts",
            StoreKind::ClaudeHistory => "claude-history",
            StoreKind::CodexSessions => "codex-sessions",
            StoreKind::CodexHistory => "codex-history",
            StoreKind::MemoryNotes => "memory-notes",
            StoreKind::SessionIndex => "session-index",
            StoreKind::Database => "db",
        }
    }
}

/// One store the scan reads.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Store {
    /// Short name used in locations (`transcripts-1`, `db-whatsapp`).
    pub id: String,
    pub kind: StoreKind,
    pub path: PathBuf,
}

/// A place that holds copies but was not read, and why.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct NotScanned {
    pub path: String,
    pub reason: String,
}

/// What one scan reads.
#[derive(Debug, Clone, Default)]
pub struct Sources {
    pub stores: Vec<Store>,
    /// The Obsidian vault.
    pub vault: Option<PathBuf>,
    /// The public repository (the workspace checkout) whose objects and
    /// tracked files the auto-classification reads (rules A2 and A3).
    pub repo: Option<PathBuf>,
    pub not_scanned: Vec<NotScanned>,
}

/// Inputs of [`Sources::discover`].
pub struct Discover<'a> {
    pub workspace_root: &'a Path,
    pub home: &'a Path,
    pub vault: Option<PathBuf>,
    /// `$NUCLEUS_TIER2_DIR` when set.
    pub tier2: Option<PathBuf>,
}

/// The checkouts of the repository at `root`: the main checkout and every
/// registered git worktree (read from the git directory, no git command).
pub fn checkouts(root: &Path) -> Vec<PathBuf> {
    let dotgit = root.join(".git");
    let common = if dotgit.is_dir() {
        dotgit
    } else if let Ok(t) = std::fs::read_to_string(&dotgit) {
        let Some(gd) = t.trim().strip_prefix("gitdir:") else { return vec![root.to_path_buf()] };
        let gd = root.join(gd.trim());
        match std::fs::read_to_string(gd.join("commondir")) {
            Ok(c) => std::fs::canonicalize(gd.join(c.trim())).unwrap_or(gd),
            Err(_) => gd,
        }
    } else {
        return vec![root.to_path_buf()];
    };
    let mut out = vec![root.to_path_buf()];
    if common.file_name().is_some_and(|n| n == ".git") {
        if let Some(main) = common.parent() {
            out.push(main.to_path_buf());
        }
    }
    if let Ok(rd) = std::fs::read_dir(common.join("worktrees")) {
        let mut wts: Vec<PathBuf> = rd
            .flatten()
            .filter_map(|e| std::fs::read_to_string(e.path().join("gitdir")).ok())
            .filter_map(|g| PathBuf::from(g.trim()).parent().map(Path::to_path_buf))
            .collect();
        wts.sort();
        out.extend(wts);
    }
    let mut seen = BTreeSet::new();
    out.retain(|p| seen.insert(p.clone()));
    out
}

impl Sources {
    /// Every store of this workspace that exists (review M4).
    pub fn discover(d: &Discover<'_>) -> Self {
        let mut stores: Vec<Store> = Vec::new();
        let add = |stores: &mut Vec<Store>, kind: StoreKind, path: PathBuf, name: Option<String>| {
            let n = stores.iter().filter(|s| s.kind == kind).count() + 1;
            let id = match name {
                Some(name) => format!("{}-{name}", kind.id_prefix()),
                None => format!("{}-{n}", kind.id_prefix()),
            };
            stores.push(Store { id, kind, path });
        };
        let projects = d.home.join(".claude/projects");
        for c in checkouts(d.workspace_root) {
            let dir = projects.join(crate::claude_session::project_dir_name(&c));
            if dir.is_dir() {
                add(&mut stores, StoreKind::ClaudeTranscripts, dir, None);
            }
        }
        let one = |p: PathBuf, file: bool| if (file && p.is_file()) || (!file && p.is_dir()) { Some(p) } else { None };
        if let Some(p) = one(d.home.join(".claude/history.jsonl"), true) {
            add(&mut stores, StoreKind::ClaudeHistory, p, None);
        }
        if let Some(p) = one(d.home.join(".codex/sessions"), false) {
            add(&mut stores, StoreKind::CodexSessions, p, None);
        }
        if let Some(p) = one(d.home.join(".codex/history.jsonl"), true) {
            add(&mut stores, StoreKind::CodexHistory, p, None);
        }
        let tier2 = d
            .tier2
            .clone()
            .unwrap_or_else(|| projects.join(crate::claude_session::project_dir_name(d.workspace_root)).join("memory"));
        let inside_project = stores.iter().any(|s| s.kind == StoreKind::ClaudeTranscripts && tier2.starts_with(&s.path));
        if tier2.is_dir() && !inside_project {
            add(&mut stores, StoreKind::MemoryNotes, tier2, None);
        }
        if let Ok(rd) = std::fs::read_dir(d.workspace_root.join("memory")) {
            let mut dbs: Vec<PathBuf> = rd
                .flatten()
                .map(|e| e.path())
                .filter(|p| p.is_file() && p.extension().is_some_and(|e| e == "db"))
                .collect();
            dbs.sort();
            for p in dbs {
                let stem = p.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
                let name: String = stem.chars().map(|c| if c.is_ascii_alphanumeric() { c } else { '-' }).collect();
                let kind = if stem.starts_with("session_index") { StoreKind::SessionIndex } else { StoreKind::Database };
                add(&mut stores, kind, p, Some(name));
            }
        }
        let mut not_scanned = Vec::new();
        for (p, why) in [
            (d.home.join(".claude/file-history"), "file snapshots of edited files; not read by this scan"),
            (d.home.join(".claude/shell-snapshots"), "shell environment snapshots; not read by this scan"),
            (d.home.join(".claude/debug"), "debug logs; not read by this scan"),
            (d.home.join(".claude/todos"), "todo lists; not read by this scan"),
            (d.home.join(".claude/paste-cache"), "pasted text cache; not read by this scan"),
            (d.workspace_root.join("memory/logs"), "run logs; not read by this scan"),
        ] {
            if p.exists() {
                not_scanned.push(NotScanned { path: p.display().to_string(), reason: why.into() });
            }
        }
        let repo = d.workspace_root.join(".git").exists().then(|| d.workspace_root.to_path_buf());
        Sources { stores, vault: d.vault.clone().filter(|v| v.is_dir()), repo, not_scanned }
    }

    /// The store paths, for comparing the stores of two scans.
    pub fn paths(&self) -> BTreeSet<String> {
        let mut out: BTreeSet<String> = self.stores.iter().map(|s| s.path.display().to_string()).collect();
        if let Some(v) = &self.vault {
            out.insert(v.display().to_string());
        }
        out
    }
}

// ----------------------------------------------------------- locations

fn is_false(b: &bool) -> bool {
    !*b
}

/// Where a finding is. Holds no part of the value.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(tag = "source", rename_all = "snake_case")]
pub enum Location {
    /// A file of a transcript-like store (`store`), relative to the store.
    /// For a JSONL file, `line` is the JSONL line (from 1), `pointer` the
    /// JSON pointer of the string that holds the value and `offset` the
    /// byte offset in that decoded string. A pointer segment `#<n>` is the
    /// n-th member of an object (from 0), written instead of a key that is
    /// not a plain identifier or that holds a finding (review L1); with
    /// `in_key`, the finding is in that member's key. For another file,
    /// `line` is the text line and `pointer` is absent.
    Transcript {
        store: String,
        file: String,
        line: u64,
        pointer: Option<String>,
        #[serde(default, skip_serializing_if = "is_false")]
        in_key: bool,
        offset: usize,
    },
    /// A row of a session index's `turns_fts` table.
    SessionIndex { store: String, rowid: i64, session_id: String, seq: i64, offset: usize },
    /// A text column of a database row.
    Database { store: String, table: String, column: String, rowid: i64, offset: usize },
    /// A vault file (path relative to the vault) and its line (from 1).
    Vault { file: String, line: u64 },
}

impl Location {
    pub fn source(&self) -> &'static str {
        match self {
            Location::Transcript { .. } => "transcript",
            Location::SessionIndex { .. } => "session_index",
            Location::Database { .. } => "database",
            Location::Vault { .. } => "vault",
        }
    }

    pub fn store(&self) -> &str {
        match self {
            Location::Transcript { store, .. } | Location::SessionIndex { store, .. } | Location::Database { store, .. } => store,
            Location::Vault { .. } => "vault",
        }
    }
}

// ------------------------------------------------------------- findings

/// What the scan knows about a value without keeping it: its format class
/// for the auto-classification, and the classes of its first and last
/// characters.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ValueFacts {
    /// Auto rule A2: `uuid`, `iso-date`, `version`, `path`, `url`,
    /// `numeric-id`.
    pub format: Option<&'static str>,
    /// 7–40 hex digits: checked against the repository's objects (A2).
    pub hex: bool,
    /// `email`, `jid`, `phone`: personal information, not a credential.
    pub pii: Option<&'static str>,
    /// No whitespace and [`crate::secret_filter::looks_random`].
    pub random: bool,
    /// No whitespace, not random, letters (and `_`, `-`, `.`) only (A4).
    pub word_like: bool,
    /// A key whose kind its own content shows ([`super::public_keys`]):
    /// a Supabase `anon` or `service_role` API key.
    pub public: Option<PublicKind>,
    pub first: &'static str,
    pub last: &'static str,
}

fn char_class(c: Option<char>) -> &'static str {
    match c {
        Some(c) if c.is_ascii_lowercase() => "lowercase",
        Some(c) if c.is_ascii_uppercase() => "uppercase",
        Some(c) if c.is_ascii_digit() => "digit",
        Some(c) if c.is_whitespace() => "space",
        Some(c) if c.is_alphabetic() => "letter",
        Some(_) => "symbol",
        None => "none",
    }
}

/// Formats that are never a credential: they decide even over a random
/// labeled value. `uuid` and `numeric-id` are not among them.
pub const STRONG_FORMATS: &[&str] = &["iso-date", "version", "path", "url"];

fn re(p: &str) -> regex::Regex {
    regex::Regex::new(p).unwrap()
}

/// The facts of `v`.
pub fn value_facts(v: &str) -> ValueFacts {
    use std::sync::OnceLock;
    static FORMATS: OnceLock<Vec<(&'static str, regex::Regex)>> = OnceLock::new();
    static PII: OnceLock<Vec<(&'static str, regex::Regex)>> = OnceLock::new();
    let formats = FORMATS.get_or_init(|| {
        vec![
            ("uuid", re(r"^[0-9a-fA-F]{8}-[0-9a-fA-F]{4}-[0-9a-fA-F]{4}-[0-9a-fA-F]{4}-[0-9a-fA-F]{12}$")),
            ("iso-date", re(r"^\d{4}-\d{2}-\d{2}(?:[T ]\d{2}:\d{2}(?::\d{2}(?:\.\d+)?)?(?:Z|[+-]\d{2}:?\d{2})?)?$")),
            ("version", re(r"^v?\d+(?:\.\d+){1,3}(?:[-+][0-9A-Za-z.-]+)?$")),
            ("path", re(r"^(?:~|\.{1,2})?/[^\s]*/[^\s]*$")),
            ("url", re(r"^[a-z][a-z0-9+.-]*://[^\s@/?#]+(?:/[^\s?#]*)?$")),
            ("numeric-id", re(r"^\d{17,20}$")),
        ]
    });
    let pii = PII.get_or_init(|| {
        vec![
            ("jid", re(r"^[0-9]+(?::[0-9]+)?@(?:s\.whatsapp\.net|g\.us|lid|c\.us)$")),
            ("email", re(r"^[^@\s]+@[^@\s]+\.[A-Za-z]{2,}$")),
            ("phone", re(r"^\+?[0-9][0-9 ().-]{8,18}[0-9]$")),
        ]
    });
    let ws = v.chars().any(char::is_whitespace);
    let n = v.chars().count();
    let format = formats.iter().find(|(_, r)| r.is_match(v)).map(|(k, _)| *k);
    let pii = pii
        .iter()
        .find(|(k, r)| r.is_match(v) && (*k != "phone" || v.chars().filter(|c| c.is_ascii_digit()).count() >= 10))
        .map(|(k, _)| *k);
    // A date, a version, a path, a URL or personal information is not a
    // random secret however its characters are spread. A UUID or a long
    // number can be a token (many API keys are UUIDs), so they stay random.
    let random = !ws
        && crate::secret_filter::looks_random(v)
        && !matches!(format, Some(f) if STRONG_FORMATS.contains(&f))
        && pii.is_none();
    ValueFacts {
        format,
        hex: (7..=40).contains(&n) && v.chars().all(|c| c.is_ascii_hexdigit()),
        pii,
        random,
        word_like: !ws
            && !random
            && v.chars().any(char::is_alphabetic)
            && v.chars().all(|c| c.is_alphabetic() || matches!(c, '_' | '-' | '.')),
        public: super::public_keys::supabase_key(v),
        first: char_class(v.chars().next()),
        last: char_class(v.chars().next_back()),
    }
}

/// One finding: no value, only what identifies and locates it.
#[derive(Debug, Clone)]
pub struct Finding {
    pub fingerprint: String,
    pub kinds: Vec<&'static str>,
    pub length: usize,
    pub location: Location,
    /// The label words of a `label: value` finding, redacted.
    pub label: Option<String>,
    pub facts: ValueFacts,
    /// Found in a vault note the vault detector calls a credential note.
    pub in_credential_note: bool,
    /// Found in a session transcript (Claude Code project folder, Codex
    /// sessions) or a session index: text the model and its tools wrote,
    /// including code and code review. A `label: value` match there is not
    /// enough for tier `decision`.
    pub session_text: bool,
    /// A Google key whose surrounding text shows a browser key
    /// ([`super::public_keys::google_browser_context`]): `maps-js` or
    /// `firebase-web`.
    pub browser_key: Option<&'static str>,
    pub session: Option<String>,
    pub timestamp: Option<String>,
}

/// Counts of what a scan read.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct Stats {
    pub transcript_files: u64,
    pub transcript_lines: u64,
    pub index_rows: u64,
    #[serde(default)]
    pub database_rows: u64,
    pub vault_files: u64,
    /// Files not read: over the size limit, binary, or not UTF-8.
    pub skipped_files: u64,
    /// JSONL lines that did not parse; they are scanned as raw text.
    pub unparsed_lines: u64,
}

/// The `.env` file as the scan uses it: the credential values it searches
/// for, and the variable name of every value by fingerprint (review M6 G1,
/// A1). Values are held in memory that is zeroed on drop.
#[derive(Default)]
pub struct EnvValues {
    pub credentials: Vec<Zeroizing<String>>,
    /// fingerprint → (variable name, the variable is a credential).
    pub names: HashMap<String, (String, bool)>,
}

impl EnvValues {
    /// From `.env` text, fingerprinted with `key`.
    pub fn from_text(text: &str, key: &Key) -> Self {
        let rules = crate::secret_filter::CredentialRules::from_env_text(text);
        let mut names = HashMap::new();
        for line in text.lines().map(str::trim) {
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            let Some((k, v)) = line.split_once('=') else { continue };
            let name = k.trim().trim_start_matches("export ").trim().to_string();
            let v = v.trim();
            let v = v
                .strip_prefix('"')
                .and_then(|x| x.strip_suffix('"'))
                .or_else(|| v.strip_prefix('\'').and_then(|x| x.strip_suffix('\'')))
                .unwrap_or(v);
            let credential = crate::secret_filter::is_credential_key(&name);
            for part in std::iter::once(v).chain(v.split(',').map(str::trim)) {
                if !part.is_empty() {
                    names.entry(key.fingerprint(part)).or_insert_with(|| (name.clone(), credential));
                }
            }
        }
        Self { credentials: rules.values().iter().map(|v| Zeroizing::new(v.clone())).collect(), names }
    }

    /// Credential values only, without names (tests).
    pub fn values(values: &[&str]) -> Self {
        Self { credentials: values.iter().map(|v| Zeroizing::new(v.to_string())).collect(), names: HashMap::new() }
    }
}

/// Result of [`scan`].
pub struct ScanResult {
    pub findings: Vec<Finding>,
    pub credential_notes: BTreeSet<String>,
    pub credential_notes_without_value: Vec<String>,
    pub stats: Stats,
    /// Auto reasons found after the passes, by fingerprint: `git-object`
    /// (A2) and `public-repo` (A3).
    pub repo_auto: HashMap<String, &'static str>,
    pub not_scanned: Vec<NotScanned>,
}

/// Where in a store a text unit is, before the finding's offset is added.
enum Base<'a> {
    /// Whole text file of a store, or a vault file: the line is computed
    /// from the offset.
    WholeFile { store: &'a str, file: &'a str, vault: bool, credential_note: bool, session: Option<&'a str> },
    JsonString {
        store: &'a str,
        file: &'a str,
        line: u64,
        pointer: &'a str,
        in_key: bool,
        session: Option<&'a str>,
        timestamp: Option<&'a str>,
    },
    RawLine { store: &'a str, file: &'a str, line: u64, session: Option<&'a str> },
    IndexRow { store: &'a str, rowid: i64, session_id: &'a str, seq: i64, timestamp: Option<&'a str> },
    DbRow { store: &'a str, table: &'a str, column: &'a str, rowid: i64 },
}

impl Base<'_> {
    fn session(&self) -> Option<String> {
        match self {
            Base::WholeFile { session, .. } | Base::JsonString { session, .. } | Base::RawLine { session, .. } => {
                session.map(str::to_string)
            }
            Base::IndexRow { session_id, .. } => Some(session_id.to_string()),
            Base::DbRow { .. } => None,
        }
    }

    fn timestamp(&self) -> Option<String> {
        match self {
            Base::JsonString { timestamp, .. } | Base::IndexRow { timestamp, .. } => timestamp.map(str::to_string),
            _ => None,
        }
    }

    fn in_credential_note(&self) -> bool {
        matches!(self, Base::WholeFile { vault: true, credential_note: true, .. })
    }
}

fn location(base: &Base<'_>, text: &str, offset: usize) -> Location {
    let line_of = |o: usize| 1 + text.as_bytes()[..o].iter().filter(|b| **b == b'\n').count() as u64;
    match base {
        Base::WholeFile { vault: true, file, .. } => Location::Vault { file: file.to_string(), line: line_of(offset) },
        Base::WholeFile { vault: false, store, file, .. } => Location::Transcript {
            store: store.to_string(),
            file: file.to_string(),
            line: line_of(offset),
            pointer: None,
            in_key: false,
            offset: 0,
        },
        Base::JsonString { store, file, line, pointer, in_key, .. } => Location::Transcript {
            store: store.to_string(),
            file: file.to_string(),
            line: *line,
            pointer: Some(pointer.to_string()),
            in_key: *in_key,
            offset,
        },
        Base::RawLine { store, file, line, .. } => {
            Location::Transcript { store: store.to_string(), file: file.to_string(), line: *line, pointer: None, in_key: false, offset }
        }
        Base::IndexRow { store, rowid, session_id, seq, .. } => Location::SessionIndex {
            store: store.to_string(),
            rowid: *rowid,
            session_id: session_id.to_string(),
            seq: *seq,
            offset,
        },
        Base::DbRow { store, table, column, rowid } => Location::Database {
            store: store.to_string(),
            table: table.to_string(),
            column: column.to_string(),
            rowid: *rowid,
            offset,
        },
    }
}

/// Promote a pass-1 value to the pass-2 search (review M6 D1): a provider
/// shape, a `.env` credential value or a value in a vault credential note.
/// A value found only by a `label: value` rule or the recovery-code rule is
/// never promoted, however random it looks: those rules also match code
/// and tool output, and a promoted value is searched everywhere.
fn promote(h: &Hit, v: &str, in_credential_note: bool) -> bool {
    searchable(v) && (h.provider_shape() || h.kinds.contains(&detect::KIND_ENV) || in_credential_note)
}

/// Pass 1 over `sources`: the detector of pass 2, which also finds every
/// promoted value wherever it is. The cleanup's redaction uses the same
/// detector, so it finds exactly what the scan finds.
pub async fn second_pass_detector(sources: &Sources, env: &EnvValues, key: &Key) -> Result<Detector> {
    let env_values: Vec<&str> = env.credentials.iter().map(|v| v.as_str()).collect();
    let first = Detector::new(env_values.iter().copied(), []);
    let mut known: HashMap<String, Zeroizing<String>> = HashMap::new();
    let mut stats = Stats::default();
    let mut notes = BTreeSet::new();
    let mut skipped = Vec::new();
    visit(sources, &mut stats, &mut notes, &mut skipped, &mut |base, text, class| {
        let hits = first.find(text, class);
        for h in &hits {
            let v = &text[h.range.clone()];
            if promote(h, v, base.in_credential_note()) {
                known.entry(key.fingerprint(v)).or_insert_with(|| Zeroizing::new(v.to_string()));
            }
        }
        !hits.is_empty()
    })
    .await?;
    Ok(Detector::new(env_values.iter().copied(), known.values().map(|v| v.as_str())))
}

/// Run both passes over `sources`. Reads only; writes nothing.
pub async fn scan(sources: &Sources, env: &EnvValues, key: &Key) -> Result<ScanResult> {
    let redactor = crate::secret_filter::CredentialRules::from_values(env.credentials.iter().map(|v| v.to_string()).collect());
    // Pass 1: the values worth searching everywhere. Pass 2: the same rules
    // plus every promoted value, wherever it is.
    let second = second_pass_detector(sources, env, key).await?;
    let mut stats = Stats::default();
    let mut notes = BTreeSet::new();
    let mut skipped = Vec::new();
    let mut findings = Vec::new();
    let mut notes_with_value = BTreeSet::new();
    // Values the repository checks need, by fingerprint (zeroed on drop).
    let mut repo_candidates: HashMap<String, (Zeroizing<String>, bool)> = HashMap::new();
    let session_stores: BTreeSet<&str> = sources
        .stores
        .iter()
        .filter(|s| matches!(s.kind, StoreKind::ClaudeTranscripts | StoreKind::CodexSessions | StoreKind::SessionIndex))
        .map(|s| s.id.as_str())
        .collect();
    visit(sources, &mut stats, &mut notes, &mut skipped, &mut |base, text, class| {
        let hits = second.find(text, class);
        for h in &hits {
            let v = &text[h.range.clone()];
            if let Base::WholeFile { vault: true, file, .. } = base {
                notes_with_value.insert(file.to_string());
            }
            let fingerprint = key.fingerprint(v);
            let facts = value_facts(v);
            if facts.format.is_none() && v.chars().count() >= detect::MIN_KNOWN_LEN {
                repo_candidates.entry(fingerprint.clone()).or_insert_with(|| (Zeroizing::new(v.to_string()), facts.hex));
            }
            let label = if h.labeled() {
                detect::label_before(text, h.range.start).map(|l| {
                    let red = redactor.redact(&l).text;
                    red.chars().take(40).collect::<String>()
                })
            } else {
                None
            };
            let location = location(base, text, h.range.start);
            let session_text = session_stores.contains(location.store());
            findings.push(Finding {
                fingerprint,
                length: v.chars().count(),
                kinds: h.kinds.clone(),
                location,
                label,
                facts,
                in_credential_note: base.in_credential_note(),
                session_text,
                browser_key: if h.kinds.contains(&"credential-google") {
                    super::public_keys::google_browser_context(text, &h.range)
                } else {
                    None
                },
                session: base.session(),
                timestamp: base.timestamp(),
            });
        }
        !hits.is_empty()
    })
    .await?;
    let repo_auto = match &sources.repo {
        Some(repo) => repo_checks(repo, &repo_candidates, key),
        None => HashMap::new(),
    };
    drop(repo_candidates);
    let without = notes.iter().filter(|n| !notes_with_value.contains(*n)).cloned().collect();
    let mut not_scanned = sources.not_scanned.clone();
    not_scanned.extend(skipped);
    not_scanned.sort();
    not_scanned.dedup();
    Ok(ScanResult { findings, credential_notes: notes, credential_notes_without_value: without, stats, repo_auto, not_scanned })
}

/// A value searched for in pass 2: at least 8 characters, or at least 6
/// with both letters and digits. Short digit strings would match unrelated
/// numbers.
fn searchable(v: &str) -> bool {
    let n = v.chars().count();
    n >= 8 || (n >= detect::MIN_KNOWN_LEN && v.chars().any(|c| c.is_alphabetic()) && v.chars().any(|c| c.is_ascii_digit()))
}

/// Auto rules A2 (`git-object`: a hex value that names an object of the
/// repository) and A3 (`public-repo`: a value that occurs in a tracked file
/// of the public repository). Values reach git only on stdin, never as an
/// argument; the tracked files are searched in this process.
fn repo_checks(repo: &Path, candidates: &HashMap<String, (Zeroizing<String>, bool)>, key: &Key) -> HashMap<String, &'static str> {
    use std::io::{Read, Write};
    let mut out = HashMap::new();
    let git = |args: &[&str]| {
        std::process::Command::new("git")
            .arg("-C")
            .arg(repo)
            .args(args)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::null())
            .spawn()
    };
    // A2: hex values that are git objects.
    let hex: Vec<(&String, &Zeroizing<String>)> = candidates.iter().filter(|(_, (_, h))| *h).map(|(fp, (v, _))| (fp, v)).collect();
    if !hex.is_empty() {
        if let Ok(mut child) = git(&["cat-file", "--batch-check=%(objecttype)"]) {
            let mut input = Zeroizing::new(String::new());
            for (_, v) in &hex {
                input.push_str(v);
                input.push('\n');
            }
            let mut stdin = child.stdin.take().unwrap();
            let writer = std::thread::spawn(move || {
                let _ = stdin.write_all(input.as_bytes());
            });
            let mut answer = Zeroizing::new(String::new());
            let _ = child.stdout.take().unwrap().read_to_string(&mut answer);
            let _ = writer.join();
            let _ = child.wait();
            for ((fp, _), line) in hex.iter().zip(answer.lines()) {
                if matches!(line.trim(), "commit" | "tree" | "blob" | "tag") {
                    out.insert((*fp).clone(), "git-object");
                }
            }
        }
    }
    // A3: values in tracked files.
    let rest: Vec<&str> = candidates.iter().filter(|(fp, _)| !out.contains_key(*fp)).map(|(_, (v, _))| v.as_str()).collect();
    let Some(re) = detect::alternation(rest.iter().copied()) else { return out };
    let Ok(listing) = git(&["ls-files", "-z"]).and_then(|c| c.wait_with_output()) else { return out };
    for rel in listing.stdout.split(|b| *b == 0).filter(|s| !s.is_empty()) {
        let path = repo.join(String::from_utf8_lossy(rel).as_ref());
        let Ok(meta) = std::fs::symlink_metadata(&path) else { continue };
        if !meta.is_file() || meta.len() > MAX_WHOLE_FILE_BYTES {
            continue;
        }
        let Ok(text) = std::fs::read_to_string(&path) else { continue };
        for r in detect::literal_matches(&re, &text) {
            out.entry(key.fingerprint(&text[r])).or_insert("public-repo");
        }
    }
    out
}

/// The visitor gets each text unit and returns whether it found anything
/// (used for JSON keys).
type Visit<'f> = dyn FnMut(&Base<'_>, &str, TextClass) -> bool + 'f;

async fn visit(
    sources: &Sources,
    stats: &mut Stats,
    notes: &mut BTreeSet<String>,
    skipped: &mut Vec<NotScanned>,
    f: &mut Visit<'_>,
) -> Result<()> {
    for s in &sources.stores {
        match s.kind {
            StoreKind::ClaudeTranscripts
            | StoreKind::ClaudeHistory
            | StoreKind::CodexSessions
            | StoreKind::CodexHistory
            | StoreKind::MemoryNotes => visit_text_store(s, stats, f)?,
            StoreKind::SessionIndex | StoreKind::Database => visit_db(s, stats, skipped, f).await?,
        }
    }
    if let Some(vault) = &sources.vault {
        visit_vault(vault, stats, notes, f)?;
    }
    Ok(())
}

/// Where `detector` finds a value whose fingerprint `keep` accepts (with
/// the location). The cleanup's check after its writes runs this with the
/// detector it built before them (review M3): a value whose labeled copies
/// are gone is still searched for.
pub(super) async fn locate_with(
    sources: &Sources,
    detector: &Detector,
    key: &Key,
    keep: &dyn Fn(&Location, &str) -> bool,
) -> Result<Vec<Location>> {
    let mut stats = Stats::default();
    let mut notes = BTreeSet::new();
    let mut skipped = Vec::new();
    let mut out = Vec::new();
    visit(sources, &mut stats, &mut notes, &mut skipped, &mut |base, text, class| {
        let hits = detector.find(text, class);
        for h in &hits {
            let loc = location(base, text, h.range.start);
            if keep(&loc, &key.fingerprint(&text[h.range.clone()])) {
                out.push(loc);
            }
        }
        !hits.is_empty()
    })
    .await?;
    Ok(out)
}

/// Every regular file below `root` (symbolic links are not followed),
/// relative path first, sorted. `skip_dir` names directories not entered.
/// A `root` that is a file gives that file, named by its file name.
pub(super) fn walk_files(root: &Path, skip_dir: &dyn Fn(&str) -> bool) -> Vec<(String, PathBuf, u64)> {
    if let Ok(meta) = std::fs::symlink_metadata(root) {
        if meta.is_file() {
            let name = root.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
            return vec![(name, root.to_path_buf(), meta.len())];
        }
    }
    let mut out = Vec::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(rd) = std::fs::read_dir(&dir) else { continue };
        for e in rd.flatten() {
            let path = e.path();
            let Ok(meta) = std::fs::symlink_metadata(&path) else { continue };
            if meta.is_dir() {
                if !skip_dir(&e.file_name().to_string_lossy()) {
                    stack.push(path);
                }
            } else if meta.is_file() {
                let rel = path.strip_prefix(root).unwrap_or(&path).to_string_lossy().into_owned();
                out.push((rel, path, meta.len()));
            }
        }
    }
    out.sort();
    out
}

/// A whole file as text, or `None` (counted as skipped) when it is too
/// large, binary or not UTF-8.
fn read_text(path: &Path, size: u64, stats: &mut Stats) -> Option<String> {
    if size > MAX_WHOLE_FILE_BYTES {
        stats.skipped_files += 1;
        return None;
    }
    let bytes = std::fs::read(path).ok()?;
    if bytes.contains(&0) {
        stats.skipped_files += 1;
        return None;
    }
    match String::from_utf8(bytes) {
        Ok(s) => Some(s),
        Err(_) => {
            stats.skipped_files += 1;
            None
        }
    }
}

/// The session a transcript-store file belongs to: its first path
/// component without `.jsonl` (Claude Code), or the file stem.
fn file_session(kind: StoreKind, rel: &str) -> Option<String> {
    match kind {
        StoreKind::ClaudeTranscripts => rel.split('/').next().map(|s| s.trim_end_matches(".jsonl").to_string()),
        StoreKind::CodexSessions => Path::new(rel).file_stem().map(|s| s.to_string_lossy().into_owned()),
        _ => None,
    }
}

/// The timestamp of a JSONL line: its top-level `timestamp` (an RFC 3339
/// text, or milliseconds since the epoch as Claude Code's history writes).
fn line_timestamp(v: &serde_json::Value) -> Option<String> {
    match v.get("timestamp")? {
        serde_json::Value::String(s) => Some(s.clone()),
        serde_json::Value::Number(n) => {
            let ms = n.as_i64()?;
            chrono::DateTime::from_timestamp_millis(ms).map(|t| t.to_rfc3339())
        }
        _ => None,
    }
}

fn line_session(v: &serde_json::Value) -> Option<String> {
    ["sessionId", "session_id"].iter().find_map(|k| v.get(*k).and_then(|s| s.as_str()).map(str::to_string))
}

fn visit_text_store(store: &Store, stats: &mut Stats, f: &mut Visit<'_>) -> Result<()> {
    for (rel, path, size) in walk_files(&store.path, &|_| false) {
        if size > MAX_FILE_BYTES {
            stats.skipped_files += 1;
            continue;
        }
        stats.transcript_files += 1;
        let session = file_session(store.kind, &rel);
        if path.extension().and_then(|e| e.to_str()) != Some("jsonl") {
            if let Some(text) = read_text(&path, size, stats) {
                // Notes (`.md`) are prose; saved tool results and other
                // files are tool output.
                let class = if path.extension().is_some_and(|e| e == "md") { TextClass::Prose } else { TextClass::Tool };
                let base = Base::WholeFile { store: &store.id, file: &rel, vault: false, credential_note: false, session: session.as_deref() };
                f(&base, &text, class);
            }
            continue;
        }
        let file = std::fs::File::open(&path).with_context(|| format!("opening {}", path.display()))?;
        let mut reader = std::io::BufReader::new(file);
        let mut buf = Zeroizing::new(Vec::new());
        let mut line_no = 0u64;
        loop {
            buf.clear();
            if reader.read_until(b'\n', &mut buf)? == 0 {
                break;
            }
            line_no += 1;
            stats.transcript_lines += 1;
            let line = Zeroizing::new(String::from_utf8_lossy(&buf).into_owned());
            match serde_json::from_str::<serde_json::Value>(&line) {
                Ok(v) => {
                    let ts = line_timestamp(&v);
                    let sess = line_session(&v).or_else(|| session.clone());
                    let ctx = JsonCtx { store: &store.id, file: &rel, line: line_no, session: sess.as_deref(), timestamp: ts.as_deref() };
                    let mut ptr = String::new();
                    walk_json(&v, &mut ptr, false, &ctx, f);
                }
                Err(_) => {
                    stats.unparsed_lines += 1;
                    f(&Base::RawLine { store: &store.id, file: &rel, line: line_no, session: session.as_deref() }, &line, TextClass::Tool);
                }
            }
        }
    }
    Ok(())
}

/// Tool input and output: Claude Code content blocks `tool_use` and
/// `tool_result` (and the `toolUseResult` copy), and the Codex items and
/// events of function, shell, MCP and patch calls (review M4: Codex
/// sessions).
fn is_tool_object(o: &serde_json::Map<String, serde_json::Value>) -> bool {
    matches!(
        o.get("type").and_then(|t| t.as_str()),
        Some(
            "tool_use"
                | "tool_result"
                | "function_call"
                | "function_call_output"
                | "custom_tool_call"
                | "custom_tool_call_output"
                | "local_shell_call"
                | "local_shell_call_output"
                | "exec_command_begin"
                | "exec_command_end"
                | "exec_command_output_delta"
                | "mcp_tool_call_begin"
                | "mcp_tool_call_end"
                | "patch_apply_begin"
                | "patch_apply_end"
                | "web_search_call"
        )
    )
}

struct JsonCtx<'a> {
    store: &'a str,
    file: &'a str,
    line: u64,
    session: Option<&'a str>,
    timestamp: Option<&'a str>,
}

/// A key written into a pointer as it is: a plain identifier.
fn plain_key(k: &str) -> bool {
    let mut cs = k.chars();
    matches!(cs.next(), Some(c) if c.is_ascii_alphabetic() || c == '_')
        && k.len() <= 64
        && cs.all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '-'))
}

fn walk_json(v: &serde_json::Value, ptr: &mut String, tool: bool, ctx: &JsonCtx<'_>, f: &mut Visit<'_>) {
    use serde_json::Value;
    let class = if tool { TextClass::Tool } else { TextClass::Prose };
    let base = |ptr: &str, in_key: bool| -> (String, bool) { (ptr.to_string(), in_key) };
    match v {
        Value::String(s) => {
            let (p, k) = base(ptr, false);
            f(
                &Base::JsonString { store: ctx.store, file: ctx.file, line: ctx.line, pointer: &p, in_key: k, session: ctx.session, timestamp: ctx.timestamp },
                s,
                class,
            );
        }
        Value::Array(a) => {
            for (i, x) in a.iter().enumerate() {
                let n = ptr.len();
                ptr.push('/');
                ptr.push_str(&i.to_string());
                walk_json(x, ptr, tool, ctx, f);
                ptr.truncate(n);
            }
        }
        Value::Object(o) => {
            let tool = tool || is_tool_object(o);
            let class = if tool { TextClass::Tool } else { TextClass::Prose };
            for (i, (k, x)) in o.iter().enumerate() {
                let n = ptr.len();
                // The key is text too (review L1): scanned, and written as
                // `#<member index>` unless it is a plain identifier with no
                // finding.
                ptr.push_str(&format!("/#{i}"));
                let hit = f(
                    &Base::JsonString { store: ctx.store, file: ctx.file, line: ctx.line, pointer: ptr, in_key: true, session: ctx.session, timestamp: ctx.timestamp },
                    k,
                    class,
                );
                if !hit && plain_key(k) {
                    ptr.truncate(n);
                    ptr.push('/');
                    ptr.push_str(k);
                }
                walk_json(x, ptr, tool || k == "toolUseResult", ctx, f);
                ptr.truncate(n);
            }
        }
        _ => {}
    }
}

pub(super) fn quote_ident(s: &str) -> String {
    format!("\"{}\"", s.replace('"', "\"\""))
}

/// A database store, opened read-only: for a session index, the
/// `turns_fts` rows with their session and turn; then the text values of
/// every column of every other table (virtual tables included, their shadow
/// tables skipped). A table that cannot be read by rowid is listed as not
/// scanned.
async fn visit_db(store: &Store, stats: &mut Stats, skipped: &mut Vec<NotScanned>, f: &mut Visit<'_>) -> Result<()> {
    use futures::TryStreamExt;
    let db = &store.path;
    if !db.exists() {
        return Ok(());
    }
    let pool = crate::db::open_read_only(db).await.with_context(|| format!("opening {} read-only", db.display()))?;
    let tables: Vec<(String, String)> =
        sqlx::query_as("SELECT name, COALESCE(sql, '') FROM sqlite_master WHERE type = 'table' AND name NOT LIKE 'sqlite_%' ORDER BY name")
            .fetch_all(&pool)
            .await?;
    let virtuals: Vec<&str> =
        tables.iter().filter(|(_, sql)| sql.to_ascii_uppercase().starts_with("CREATE VIRTUAL TABLE")).map(|(n, _)| n.as_str()).collect();
    let shadow = |name: &str| {
        virtuals.iter().any(|v| {
            name.strip_prefix(*v)
                .and_then(|rest| rest.strip_prefix('_'))
                .is_some_and(|s| matches!(s, "content" | "data" | "idx" | "docsize" | "config" | "segments" | "segdir" | "stat"))
        })
    };
    let index = store.kind == StoreKind::SessionIndex && tables.iter().any(|(n, _)| n == "turns_fts");
    if index {
        let mut rows = sqlx::query_as::<_, (i64, Option<String>, Option<String>, i64, Option<String>)>(
            "SELECT rowid, text, session_id, CAST(seq AS INTEGER), CAST(session_ts AS TEXT) FROM turns_fts ORDER BY rowid",
        )
        .fetch(&pool);
        while let Some((rowid, text, session_id, seq, ts)) = rows.try_next().await? {
            stats.index_rows += 1;
            let sid = session_id.unwrap_or_default();
            let ts = ts.filter(|t| !t.is_empty());
            let base = Base::IndexRow { store: &store.id, rowid, session_id: &sid, seq, timestamp: ts.as_deref() };
            f(&base, &Zeroizing::new(text.unwrap_or_default()), TextClass::Prose);
        }
    }
    for (table, _) in &tables {
        if shadow(table) || (index && table == "turns_fts") {
            continue;
        }
        let cols: Vec<(i64, String, String, i64, Option<String>, i64)> =
            sqlx::query_as(&format!("PRAGMA table_info({})", quote_ident(table))).fetch_all(&pool).await?;
        for (_, col, decl, ..) in cols {
            let decl = decl.to_ascii_uppercase();
            let texty = decl.is_empty() || ["TEXT", "CHAR", "CLOB", "JSON"].iter().any(|t| decl.contains(t));
            if !texty {
                continue;
            }
            let sql = format!(
                "SELECT rowid, {c} FROM {t} WHERE typeof({c}) = 'text' ORDER BY rowid",
                c = quote_ident(&col),
                t = quote_ident(table)
            );
            let mut rows = sqlx::query_as::<_, (i64, String)>(&sql).fetch(&pool);
            loop {
                match rows.try_next().await {
                    Ok(Some((rowid, text))) => {
                        stats.database_rows += 1;
                        let text = Zeroizing::new(text);
                        f(&Base::DbRow { store: &store.id, table, column: &col, rowid }, &text, TextClass::Prose);
                    }
                    Ok(None) => break,
                    Err(_) => {
                        skipped.push(NotScanned {
                            path: format!("{} table {table}", db.display()),
                            reason: "the table cannot be read by rowid".into(),
                        });
                        break;
                    }
                }
            }
        }
    }
    pool.close().await;
    Ok(())
}

fn visit_vault(vault: &Path, stats: &mut Stats, notes: &mut BTreeSet<String>, f: &mut Visit<'_>) -> Result<()> {
    for (rel, path, size) in walk_files(vault, &|name| name == ".git") {
        let Some(text) = read_text(&path, size, stats) else { continue };
        let text = Zeroizing::new(text);
        stats.vault_files += 1;
        let note = crate::vault::exclude::looks_like_credentials(&crate::vault::exclude::fold(&text));
        if note {
            notes.insert(rel.clone());
        }
        f(&Base::WholeFile { store: "vault", file: &rel, vault: true, credential_note: note, session: None }, &text, TextClass::Vault);
    }
    Ok(())
}

// ---------------------------------------------------------------- report

/// The report file: groups of findings, no values.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Report {
    pub version: u32,
    pub scan_id: String,
    pub created_at: String,
    /// [`Key::id`] of the key the fingerprints were made with.
    pub key_id: String,
    pub stores: Vec<Store>,
    pub vault: Option<String>,
    /// Places that hold copies and were not read.
    pub not_scanned: Vec<NotScanned>,
    pub stats: Stats,
    pub groups: Vec<Group>,
    /// Groups pre-marked `not_secret`, by auto reason.
    pub auto_counts: BTreeMap<String, usize>,
    /// Vault notes the vault detector calls credential notes in which no
    /// value was located; the operator reviews them by hand.
    pub credential_notes_without_value: Vec<String>,
}

/// The order groups are shown and numbered in (review M6 G3).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Tier {
    /// In a credential note, a provider shape, a `.env` credential value,
    /// a random value labeled with the name of a `.env` credential variable,
    /// or a random labeled value found outside the session transcripts and
    /// indexes.
    Decision,
    /// Other findings without an auto reason.
    Review,
    /// Personal information (e-mail, JID, phone): not a credential, but the
    /// operator decides.
    Pii,
    /// Pre-marked `not_secret` with a reason.
    Auto,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Group {
    /// `G0001`, …: the name the marks file uses.
    pub id: String,
    pub fingerprint: String,
    pub kinds: Vec<String>,
    pub length: usize,
    /// Kinds and length, for the operator.
    pub masked: String,
    /// Number of places the value was found.
    pub count: usize,
    pub by_source: BTreeMap<String, usize>,
    /// Number of places per store id.
    pub by_store: BTreeMap<String, usize>,
    /// Distinct transcript-store files that hold the value.
    pub transcript_files: usize,
    /// Vault files that hold the value.
    pub vault_files: Vec<String>,
    /// One of those files is a credential note.
    pub in_credential_note: bool,
    /// The most frequent label of its labeled findings (redacted words).
    pub label: Option<String>,
    /// The `.env` variable it is the value of (G1); with `env_older_value`,
    /// a value labeled with that variable's name that is not its current
    /// value (an older value from before a rotation).
    pub env_name: Option<String>,
    pub env_older_value: bool,
    pub tier: Tier,
    /// Why it needs a decision (tier `decision`).
    pub decision: Vec<String>,
    /// For tier `decision`: `high` (provider shape or `.env` value),
    /// `medium` (credential note or an older value of a `.env` variable) or
    /// `low` (a random labeled value only). Decision groups are listed in
    /// this order.
    #[serde(default)]
    pub confidence: Option<String>,
    /// Why it is pre-marked `not_secret` (tier `auto`).
    pub auto: Option<String>,
    /// Why a provider shape is not a decision on its own: a Google browser
    /// key (`google-browser-key:maps-js`, `google-browser-key:firebase-web`)
    /// whose HTTP referrer restriction the operator checks.
    #[serde(default)]
    pub review: Option<String>,
    /// `email`, `jid` or `phone` (tier `pii`).
    pub pii: Option<String>,
    /// Classes of the first and last characters.
    pub shape: String,
    pub first_seen: Option<String>,
    pub last_seen: Option<String>,
    /// At most [`MAX_SESSIONS_PER_GROUP`] session ids.
    pub sessions: Vec<String>,
    /// At most [`MAX_LOCATIONS_PER_GROUP`] locations, sorted.
    pub locations: Vec<Location>,
    pub locations_truncated: bool,
}

pub const REPORT_VERSION: u32 = 2;

/// Group findings by fingerprint, classify, order by tier and number them
/// (review M6 G1–G3, A1–A4).
pub fn group(r: &ScanResult, env: &EnvValues) -> Vec<Group> {
    let mut by_fp: BTreeMap<&str, Vec<&Finding>> = BTreeMap::new();
    for f in &r.findings {
        by_fp.entry(&f.fingerprint).or_default().push(f);
    }
    // Variable names (lowercase), for older values labeled with a name.
    let env_names: HashMap<String, (String, bool)> =
        env.names.values().map(|(n, c)| (n.to_ascii_lowercase(), (n.clone(), *c))).collect();
    let mut groups: Vec<Group> = by_fp
        .into_iter()
        .map(|(fp, fs)| {
            let mut kinds: BTreeSet<&str> = BTreeSet::new();
            let mut by_source = BTreeMap::new();
            let mut by_store = BTreeMap::new();
            let mut vault_files = BTreeSet::new();
            let mut files = BTreeSet::new();
            let mut labels: BTreeMap<&str, usize> = BTreeMap::new();
            let mut sessions = BTreeSet::new();
            let mut times: Vec<&str> = Vec::new();
            let mut locations: Vec<Location> = Vec::new();
            let mut labeled_random = false;
            let mut any_labeled_random = false;
            let mut browser_key: Option<&'static str> = None;
            // Review M1: every occurrence must show browser context; one
            // occurrence never changes the reasons of the other copies.
            let mut every_browser = true;
            for f in &fs {
                kinds.extend(f.kinds.iter().copied());
                *by_source.entry(f.location.source().to_string()).or_insert(0) += 1;
                *by_store.entry(f.location.store().to_string()).or_insert(0) += 1;
                match &f.location {
                    Location::Vault { file, .. } => {
                        vault_files.insert(file.clone());
                    }
                    Location::Transcript { store, file, .. } => {
                        files.insert((store.clone(), file.clone()));
                    }
                    _ => {}
                }
                if let Some(l) = &f.label {
                    *labels.entry(l.as_str()).or_insert(0) += 1;
                }
                // A label match in a session transcript or index (code, tool
                // output, code review) does not make a decision on its own.
                let labeled = f.kinds.iter().any(|k| *k == detect::KIND_LABELED || *k == detect::KIND_CREDENTIAL_LABELED);
                labeled_random |= labeled && f.facts.random && !f.session_text;
                any_labeled_random |= labeled && f.facts.random;
                match f.browser_key {
                    Some(b) => browser_key = browser_key.or(Some(b)),
                    None => every_browser = false,
                }
                if let Some(s) = &f.session {
                    sessions.insert(s.clone());
                }
                if let Some(t) = &f.timestamp {
                    times.push(t);
                }
                locations.push(f.location.clone());
            }
            locations.sort();
            locations.dedup();
            times.sort();
            let count = fs.len();
            let truncated = locations.len() > MAX_LOCATIONS_PER_GROUP;
            locations.truncate(MAX_LOCATIONS_PER_GROUP);
            let kinds: Vec<&str> = kinds.into_iter().collect();
            let facts = &fs[0].facts;
            let length = fs[0].length;
            let label = labels.iter().max_by_key(|(l, n)| (**n, std::cmp::Reverse(**l))).map(|(l, _)| l.to_string());
            let in_credential_note = fs.iter().any(|f| f.in_credential_note);

            // G1: the value of a `.env` variable, or a value labeled with
            // a variable's name (an older value from before a rotation).
            let env_hit = env.names.get(fp).cloned();
            let (env_name, env_older_value, env_is_credential) = match &env_hit {
                Some((n, c)) => (Some(n.clone()), false, *c),
                None => match labels.keys().filter_map(|l| l.split(' ').next_back()).find_map(|w| env_names.get(w)) {
                    Some((n, c)) => (Some(n.clone()), true, *c),
                    None => (None, false, false),
                },
            };
            // The value itself is in `.env`, or a random value is labeled with
            // a `.env` credential variable's name (an older value, wherever it
            // was found).
            let env_credential = (env_is_credential && !env_older_value) || kinds.contains(&detect::KIND_ENV);
            let env_older_credential = env_is_credential && env_older_value && any_labeled_random;

            let mut decision = Vec::new();
            if in_credential_note {
                decision.push("credential-note".to_string());
            }
            if kinds.iter().any(|k| detect::is_provider_kind(k)) {
                decision.push("provider-shape".to_string());
            }
            if env_credential {
                decision.push("env-credential".to_string());
            }
            if env_older_credential {
                decision.push("env-older-value".to_string());
            }
            if labeled_random {
                decision.push("random-labeled".to_string());
            }
            let transcript_files = files.len();
            // Reasons strong enough to decide over a bare random labeled
            // value: the operator's own `.env` says the variable is not a
            // credential, or the value names a git object of the repository.
            let strong: Option<String> = match (&env_hit, r.repo_auto.get(fp)) {
                (Some((n, false)), _) => Some(format!("env-nonsecret:{n}")),
                (_, Some(&"git-object")) => Some("git-object".to_string()),
                _ => None,
            };
            if decision == ["random-labeled"] && strong.is_some() {
                decision.clear();
            }
            // Keys public by design (ADR-045 §5). The Supabase role decides
            // wherever the value was found: an `anon` key is not a secret
            // even in a `.env` file or a credential note, a `service_role`
            // key is a decision of high confidence. A Google key whose every
            // occurrence shows browser context drops the reasons its shape
            // and label give; its `.env` reason only when the `.env` name
            // itself names a browser key (review M1); a credential note or
            // an older `.env` value still decides.
            let public = facts.public;
            let mut review = None;
            match public {
                Some(PublicKind::SupabaseAnon) => decision.clear(),
                Some(PublicKind::SupabaseServiceRole) => decision.push(PublicKind::SupabaseServiceRole.reason().to_string()),
                None => {
                    if let (true, Some(ctx)) = (every_browser, browser_key) {
                        let browser_env = env_name.as_deref().is_some_and(super::public_keys::browser_key_env_name);
                        decision.retain(|d| match d.as_str() {
                            "provider-shape" | "random-labeled" => false,
                            "env-credential" => !browser_env,
                            _ => true,
                        });
                        review = Some(format!("google-browser-key:{ctx}"));
                    }
                }
            }
            let auto: Option<String> = if !decision.is_empty() {
                None
            } else if public == Some(PublicKind::SupabaseAnon) {
                Some(PublicKind::SupabaseAnon.reason().to_string())
            } else if review.is_some() {
                None
            } else if strong.is_some() {
                strong
            } else if let Some(fmt) = facts.format {
                Some(fmt.to_string())
            } else if let Some(reason) = r.repo_auto.get(fp) {
                Some(reason.to_string())
            } else if facts.word_like && transcript_files >= LIKELY_IDENTIFIER_FILES {
                Some("likely-identifier".to_string())
            } else {
                None
            };
            let pii = facts.pii.map(str::to_string);
            let confidence = confidence_of(&decision).map(str::to_string);
            let tier = if !decision.is_empty() {
                Tier::Decision
            } else if auto.is_some() {
                Tier::Auto
            } else if pii.is_some() {
                Tier::Pii
            } else {
                Tier::Review
            };
            Group {
                id: String::new(),
                fingerprint: fp.to_string(),
                masked: format!("{}, {} characters", kinds.join("+"), length),
                kinds: kinds.iter().map(|k| k.to_string()).collect(),
                length,
                count,
                by_source,
                by_store,
                transcript_files,
                in_credential_note,
                vault_files: vault_files.into_iter().collect(),
                label,
                env_name,
                env_older_value,
                tier,
                decision,
                confidence,
                auto,
                review,
                pii,
                shape: format!("first {}, last {}", facts.first, facts.last),
                first_seen: times.first().map(|t| t.to_string()),
                last_seen: times.last().map(|t| t.to_string()),
                sessions: sessions.into_iter().take(MAX_SESSIONS_PER_GROUP).collect(),
                locations,
                locations_truncated: truncated,
            }
        })
        .collect();
    groups.sort_by(|a, b| {
        a.tier
            .cmp(&b.tier)
            // Decision groups: by confidence, then by how many reasons
            // agree, then by how often the value occurs.
            .then_with(|| confidence_rank(a).cmp(&confidence_rank(b)))
            .then_with(|| match a.tier {
                Tier::Decision => b.decision.len().cmp(&a.decision.len()).then_with(|| b.count.cmp(&a.count)),
                _ => std::cmp::Ordering::Equal,
            })
            .then_with(|| a.env_name.is_none().cmp(&b.env_name.is_none()))
            .then_with(|| a.env_name.cmp(&b.env_name))
            .then_with(|| a.auto.cmp(&b.auto))
            .then_with(|| a.locations.first().cmp(&b.locations.first()))
            .then_with(|| a.fingerprint.cmp(&b.fingerprint))
    });
    for (i, g) in groups.iter_mut().enumerate() {
        g.id = format!("G{:04}", i + 1);
    }
    groups
}

/// The confidence of a decision group from its reasons: `high` for a
/// provider shape, a `.env` value or a Supabase `service_role` key, `medium` for a credential note or an
/// older value of a `.env` variable, `low` for a random labeled value alone.
pub fn confidence_of(decision: &[String]) -> Option<&'static str> {
    let has = |r: &str| decision.iter().any(|d| d == r);
    if has("provider-shape") || has("env-credential") || has("supabase-service-role") {
        Some("high")
    } else if has("credential-note") || has("env-older-value") {
        Some("medium")
    } else if decision.is_empty() {
        None
    } else {
        Some("low")
    }
}

fn confidence_rank(g: &Group) -> u8 {
    match g.confidence.as_deref() {
        Some("high") => 0,
        Some("medium") => 1,
        Some("low") => 2,
        _ => 3,
    }
}

/// A scan id from the current time: `20261111T153012Z`.
pub fn new_scan_id() -> String {
    chrono::Utc::now().format("%Y%m%dT%H%M%SZ").to_string()
}

/// A scan id as [`new_scan_id`] writes it, so it can name a file (review
/// L7).
pub fn valid_scan_id(id: &str) -> bool {
    let b = id.as_bytes();
    b.len() == 16
        && b[..8].iter().all(u8::is_ascii_digit)
        && b[8] == b'T'
        && b[9..15].iter().all(u8::is_ascii_digit)
        && b[15] == b'Z'
}

pub fn report_path(dir: &Path, scan_id: &str) -> Result<PathBuf> {
    if !valid_scan_id(scan_id) {
        anyhow::bail!("{scan_id:?} is not a scan id (YYYYMMDDTHHMMSSZ)");
    }
    Ok(dir.join(format!("scan-{scan_id}.json")))
}

pub fn marks_path(dir: &Path, scan_id: &str) -> Result<PathBuf> {
    if !valid_scan_id(scan_id) {
        anyhow::bail!("{scan_id:?} is not a scan id (YYYYMMDDTHHMMSSZ)");
    }
    Ok(dir.join(format!("marks-{scan_id}.toml")))
}

/// Text safe for a one-line TOML comment.
fn comment_text(s: &str) -> String {
    s.chars().map(|c| if c.is_control() { ' ' } else { c }).collect()
}

/// What the operator sees of a group in the marks file and in `secrets
/// show`: kinds, length, label, variable, places, vault files.
pub fn describe(g: &Group) -> String {
    let mut out = g.masked.clone();
    if let Some(n) = &g.env_name {
        out.push_str(&format!("; env:{n}{}", if g.env_older_value { " (older value)" } else { "" }));
    }
    if let Some(l) = &g.label {
        out.push_str(&format!("; label \"{}\"", comment_text(l)));
    }
    let places: Vec<String> = g.by_store.iter().map(|(k, v)| format!("{v} {k}")).collect();
    out.push_str(&format!(
        "; {} place{} in {} store{}: {}",
        g.count,
        if g.count == 1 { "" } else { "s" },
        g.by_store.len(),
        if g.by_store.len() == 1 { "" } else { "s" },
        places.join(", ")
    ));
    if !g.vault_files.is_empty() {
        out.push_str(&format!("; vault: {}", g.vault_files.iter().map(|f| comment_text(f)).collect::<Vec<_>>().join(", ")));
    }
    if g.in_credential_note {
        out.push_str("; in a credential note");
    }
    out
}

/// The marks template, in tier order. Groups that need a decision and the
/// review and personal-information groups are `unmarked`; auto-classified
/// groups are pre-filled `not_secret` with their reason, which the operator
/// can change.
pub fn marks_template(report: &Report) -> String {
    let mut s = format!(
        "# ADR-045 §5 marks for scan {id}.\n\
         # Set every group to \"important\" (moved into Vaultwarden and rotated),\n\
         # \"unimportant\" (may stay in its vault note) or \"not_secret\" (not a\n\
         # credential: nothing is done). Important and unimportant values are\n\
         # removed from the transcripts, the session indexes and the databases.\n\
         # `nucleus secrets cleanup` refuses while any group is \"unmarked\".\n\
         # `nucleus secrets show <group>` prints more about a group (never the value).\n\n\
         scan_id = \"{id}\"\n\n[marks]\n",
        id = report.scan_id
    );
    let mut tier = None;
    let mut confidence: Option<&str> = None;
    for g in &report.groups {
        if tier != Some(g.tier) {
            tier = Some(g.tier);
            confidence = None;
            let n = report.groups.iter().filter(|x| x.tier == g.tier).count();
            s.push_str(&match g.tier {
                Tier::Decision => format!(
                    "\n# --- {n} need a decision: provider shapes, .env values, credential notes, random labeled values outside session transcripts\n"
                ),
                Tier::Review => format!("\n# --- {n} other findings\n"),
                Tier::Pii => format!("\n# --- {n} personal information (not credentials; decide what happens to them)\n"),
                Tier::Auto => {
                    let counts: Vec<String> = report.auto_counts.iter().map(|(k, v)| format!("{k} {v}")).collect();
                    format!("\n# --- {n} auto-classified as not a secret ({}); change any you disagree with\n", counts.join(", "))
                }
            });
        }
        match g.tier {
            Tier::Auto => {
                s.push_str(&format!("{} = \"not_secret\"  # auto: {}; {}\n", g.id, g.auto.as_deref().unwrap_or(""), describe(g)))
            }
            Tier::Pii => s.push_str(&format!("{} = \"unmarked\"  # pii: {}; {}\n", g.id, g.pii.as_deref().unwrap_or(""), describe(g))),
            Tier::Decision => {
                let c = g.confidence.as_deref().unwrap_or("low");
                if confidence != Some(c) {
                    confidence = Some(c);
                    let n = report.groups.iter().filter(|x| x.tier == Tier::Decision && x.confidence.as_deref().unwrap_or("low") == c).count();
                    s.push_str(&format!("# {c} confidence: {n}\n"));
                }
                s.push_str(&format!("{} = \"unmarked\"  # {c}: {}; {}\n", g.id, g.decision.join("+"), describe(g)))
            }
            Tier::Review => match &g.review {
                Some(r) => s.push_str(&format!(
                    "{} = \"unmarked\"  # {r} (public in web pages; check its HTTP referrer restriction); {}\n",
                    g.id,
                    describe(g)
                )),
                None => s.push_str(&format!("{} = \"unmarked\"  # {}\n", g.id, describe(g))),
            },
        }
    }
    s
}

/// Build the report of a scan.
pub fn report(scan_id: &str, key: &Key, sources: &Sources, env: &EnvValues, r: &ScanResult) -> Report {
    let groups = group(r, env);
    let mut auto_counts = BTreeMap::new();
    for g in &groups {
        if let Some(a) = &g.auto {
            let reason = a.split(':').next().unwrap_or(a).to_string();
            *auto_counts.entry(reason).or_insert(0) += 1;
        }
    }
    Report {
        version: REPORT_VERSION,
        scan_id: scan_id.to_string(),
        created_at: chrono::Utc::now().to_rfc3339(),
        key_id: key.id(),
        stores: sources.stores.clone(),
        vault: sources.vault.as_ref().map(|p| p.display().to_string()),
        not_scanned: r.not_scanned.clone(),
        stats: r.stats.clone(),
        groups,
        auto_counts,
        credential_notes_without_value: r.credential_notes_without_value.clone(),
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// Synthetic credentials, built at run time.
    pub fn gh() -> String {
        format!("ghp_{}", "Z9y8X7w6V5".repeat(4))
    }
    pub const ROUTER: &str = "Rt7-casa-99";
    /// A synthetic `.env` credential value and a non-credential value.
    pub fn env_token() -> String {
        format!("ntfy-{}", "Qm4Rz8".repeat(3))
    }
    pub const ENV_HOST: &str = "relay-box-0042";

    pub fn env_text() -> String {
        format!("NUCLEUS_NTFY_TOKEN={}\nNUCLEUS_RELAY_HOST={ENV_HOST}\n", env_token())
    }

    fn jsonl(rows: &[serde_json::Value]) -> String {
        rows.iter().map(|r| format!("{r}\n")).collect()
    }

    /// A fixture with transcripts (two checkouts), a history file, Codex
    /// sessions, an index and its kept copy, a database and a vault that
    /// hold the synthetic credentials.
    pub async fn fixture(root: &Path) -> Sources {
        let home = root.join("home");
        let ws = root.join("ws");
        let wt = root.join("wt-feature");
        std::fs::create_dir_all(ws.join(".git/worktrees/feature")).unwrap();
        std::fs::create_dir_all(ws.join("memory")).unwrap();
        std::fs::create_dir_all(&wt).unwrap();
        std::fs::write(ws.join(".git/worktrees/feature/gitdir"), format!("{}\n", wt.join(".git").display())).unwrap();
        let projects = home.join(".claude/projects");
        let tr = projects.join(crate::claude_session::project_dir_name(&ws));
        let tr_wt = projects.join(crate::claude_session::project_dir_name(&wt));
        std::fs::create_dir_all(tr.join("s1/subagents")).unwrap();
        std::fs::create_dir_all(&tr_wt).unwrap();
        let user = serde_json::json!({"type": "user", "sessionId": "s1", "timestamp": "2026-11-01T10:00:00Z", "message": {"role": "user", "content": format!("senha do roteador: {ROUTER}")}});
        let tool = serde_json::json!({"type": "user", "message": {"content": [{"type": "tool_result", "content": format!("note text {ROUTER} and struct X {{ password: String }}")}]}});
        let asst = serde_json::json!({"type": "assistant", "timestamp": "2026-11-02T10:00:00Z", "message": {"content": [{"type": "text", "text": format!("Your token is {}", gh())}]}});
        std::fs::write(tr.join("s1.jsonl"), format!("{}not json {}\n{}", jsonl(&[user, tool]), gh(), jsonl(&[asst.clone()]))).unwrap();
        std::fs::write(tr.join("s1/subagents/a.jsonl"), jsonl(&[asst])).unwrap();
        // The worktree's sessions: the .env token quoted in a tool result.
        let wt_tool = serde_json::json!({"type": "user", "message": {"content": [{"type": "tool_result", "content": format!("NUCLEUS_NTFY_TOKEN={}", env_token())}]}});
        std::fs::write(tr_wt.join("s2.jsonl"), jsonl(&[wt_tool])).unwrap();
        // Prompt history and a Codex session.
        let hist = serde_json::json!({"display": format!("use {ROUTER} for the router"), "timestamp": 1762000000000i64, "project": "/x"});
        std::fs::write(home.join(".claude/history.jsonl"), jsonl(&[hist])).unwrap();
        std::fs::create_dir_all(home.join(".codex/sessions/2026/11/01")).unwrap();
        let codex = serde_json::json!({"timestamp": "2026-11-03T09:00:00Z", "type": "response_item", "payload": {"type": "function_call_output", "output": format!("cat .env\nNUCLEUS_NTFY_TOKEN={}", env_token())}});
        std::fs::write(home.join(".codex/sessions/2026/11/01/rollout-c1.jsonl"), jsonl(&[codex])).unwrap();

        for name in ["session_index.db", "session_index.keep-2026-10-30.db"] {
            let pool = crate::db::open(&ws.join("memory").join(name)).await.unwrap();
            sqlx::query("CREATE VIRTUAL TABLE turns_fts USING fts5(text, session_id UNINDEXED, agent UNINDEXED, role UNINDEXED, seq UNINDEXED, session_ts UNINDEXED)")
                .execute(&pool)
                .await
                .unwrap();
            for (i, t) in [format!("senha do roteador: {ROUTER}"), "nothing here".to_string()].iter().enumerate() {
                sqlx::query("INSERT INTO turns_fts (text, session_id, agent, role, seq, session_ts) VALUES (?1, 's1', '', 'user', ?2, '2026-11-01')")
                    .bind(t)
                    .bind(i as i64)
                    .execute(&pool)
                    .await
                    .unwrap();
            }
            pool.close().await;
        }
        let pool = crate::db::open(&ws.join("memory/whatsapp.db")).await.unwrap();
        sqlx::query("CREATE TABLE messages (id INTEGER PRIMARY KEY, body TEXT, sent_at INTEGER)").execute(&pool).await.unwrap();
        sqlx::query("INSERT INTO messages (body, sent_at) VALUES (?1, 1)").bind(format!("here: {}", gh())).execute(&pool).await.unwrap();
        pool.close().await;

        let vault = root.join("vault");
        std::fs::create_dir_all(vault.join("4-Areas/Home")).unwrap();
        std::fs::create_dir_all(vault.join(".git")).unwrap();
        std::fs::write(vault.join("4-Areas/Home/router.md"), format!("# Router\n\n- **Senha:** {ROUTER}\n")).unwrap();
        std::fs::write(vault.join("4-Areas/Home/plain.md"), "# Plain\n\nPassword policy: 12 characters minimum\n").unwrap();
        std::fs::write(vault.join(".git/config"), format!("token = {}", gh())).unwrap();
        let mut s = Sources::discover(&Discover { workspace_root: &ws, home: &home, vault: Some(vault), tier2: None });
        s.repo = None;
        s
    }

    fn store_ids(s: &Sources) -> Vec<String> {
        s.stores.iter().map(|s| s.id.clone()).collect()
    }

    /// Review M4: worktree transcripts, the history, Codex sessions, the
    /// index's kept copy and the other memory databases are stores.
    #[tokio::test]
    async fn discovers_every_store() {
        let dir = tempfile::tempdir().unwrap();
        let s = fixture(dir.path()).await;
        assert_eq!(
            store_ids(&s),
            vec![
                "transcripts-1",
                "transcripts-2",
                "claude-history-1",
                "codex-sessions-1",
                "session-index-session-index",
                "session-index-session-index-keep-2026-10-30",
                "db-whatsapp"
            ]
        );
        assert!(s.vault.is_some());
    }

    async fn run(dir: &Path) -> (Sources, Key, EnvValues, ScanResult, Report) {
        let sources = fixture(dir).await;
        let key = Key::from_bytes([1; 32]);
        let env = EnvValues::from_text(&env_text(), &key);
        let r = scan(&sources, &env, &key).await.unwrap();
        let rep = report("20261111T000000Z", &key, &sources, &env, &r);
        (sources, key, env, r, rep)
    }

    fn by_value<'a>(rep: &'a Report, key: &Key, v: &str) -> &'a Group {
        rep.groups.iter().find(|g| g.fingerprint == key.fingerprint(v)).unwrap_or_else(|| panic!("no group for a value; {:#?}", rep.groups))
    }

    /// Keys public by design: a Supabase `anon` key is `not_secret` even
    /// as a `.env` credential value and in a vault note, a `service_role`
    /// key is a high-confidence decision, a Google key in a Maps JavaScript
    /// URL or a Firebase web configuration is tier `review`, and the same
    /// shape without that context stays a decision. Synthetic tokens only.
    #[tokio::test]
    async fn public_by_design_keys_are_classified_by_what_they_are() {
        use super::super::public_keys::tests::{google_key, jwt};
        let dir = tempfile::tempdir().unwrap();
        let sources = fixture(dir.path()).await;
        let anon = jwt(
            r#"{"iss":"supabase","ref":"abcdefghijklmnopqrst","role":"anon","iat":1700000000,"exp":2000000000}"#,
        );
        let service = jwt(
            r#"{"iss":"supabase","ref":"abcdefghijklmnopqrst","role":"service_role","iat":1700000000,"exp":2000000000}"#,
        );
        let user = jwt(
            r#"{"iss":"https://abcdefghijklmnopqrst.supabase.co/auth/v1","role":"authenticated","sub":"u1"}"#,
        );
        let (maps, firebase, bare) = (google_key('m'), google_key('f'), google_key('b'));
        let vault = dir.path().join("vault/3-Projects/Products/App");
        std::fs::create_dir_all(&vault).unwrap();
        std::fs::write(
            vault.join("keys.md"),
            format!("# App keys\n\n- anon key: {anon}\n- service role key: {service}\n- session: {user}\n"),
        )
        .unwrap();
        let tr =
            dir.path()
                .join("home/.claude/projects")
                .join(crate::claude_session::project_dir_name(
                    &dir.path().join("ws"),
                ));
        let text = format!(
            "<script src=\"https://maps.googleapis.com/maps/api/js?key={maps}&callback=init\"></script>\n\
             const firebaseConfig = {{ apiKey: \"{firebase}\", authDomain: \"demo-app.firebaseapp.com\" }};\n\
             and this one: {bare}\n"
        );
        let row = serde_json::json!({"type": "assistant", "timestamp": "2026-11-04T10:00:00Z", "message": {"content": [{"type": "text", "text": text}]}});
        std::fs::write(tr.join("s3.jsonl"), jsonl(&[row])).unwrap();
        let key = Key::from_bytes([1; 32]);
        let env = EnvValues::from_text(
            &format!("{}NEXT_PUBLIC_SUPABASE_ANON_KEY={anon}\n", env_text()),
            &key,
        );
        let r = scan(&sources, &env, &key).await.unwrap();
        let rep = report("20261111T000000Z", &key, &sources, &env, &r);

        let g = by_value(&rep, &key, &anon);
        assert_eq!(
            (g.tier, g.auto.as_deref(), g.decision.len()),
            (Tier::Auto, Some("supabase-anon"), 0),
            "{g:#?}"
        );
        assert_eq!(g.env_name.as_deref(), Some("NEXT_PUBLIC_SUPABASE_ANON_KEY"));
        let g = by_value(&rep, &key, &service);
        assert_eq!(
            (g.tier, g.confidence.as_deref()),
            (Tier::Decision, Some("high")),
            "{g:#?}"
        );
        assert!(
            g.decision.contains(&"supabase-service-role".to_string()),
            "{g:#?}"
        );
        let g = by_value(&rep, &key, &user);
        assert_eq!(
            (g.tier, g.confidence.as_deref()),
            (Tier::Decision, Some("high"))
        );
        assert!(!g.decision.iter().any(|d| d.starts_with("supabase")));
        let g = by_value(&rep, &key, &maps);
        assert_eq!(
            (g.tier, g.review.as_deref()),
            (Tier::Review, Some("google-browser-key:maps-js")),
            "{g:#?}"
        );
        let g = by_value(&rep, &key, &firebase);
        assert_eq!(
            (g.tier, g.review.as_deref()),
            (Tier::Review, Some("google-browser-key:firebase-web")),
            "{g:#?}"
        );
        let g = by_value(&rep, &key, &bare);
        assert_eq!(
            (g.tier, g.confidence.as_deref(), g.review.as_deref()),
            (Tier::Decision, Some("high"), None)
        );
        assert_eq!(rep.auto_counts.get("supabase-anon"), Some(&1));

        // The report, the marks file and `show` hold none of the values and
        // no claim of a token.
        let marks = marks_template(&rep);
        let json = serde_json::to_string(&rep).unwrap();
        let shown: String = rep
            .groups
            .iter()
            .map(crate::cmd::secrets::show_text)
            .collect();
        for out in [&marks, &json, &shown] {
            for v in [&anon, &service, &user, &maps, &firebase, &bare] {
                assert!(!out.contains(v.as_str()));
                // No segment of a token either (header, payload, signature).
                for part in v.split('.') {
                    assert!(
                        part.len() < 12 || !out.contains(part),
                        "a token part leaked"
                    );
                }
            }
            assert!(!out.contains("abcdefghijklmnopqrst"), "a claim leaked");
        }
        assert!(
            marks.contains("= \"not_secret\"  # auto: supabase-anon"),
            "{marks}"
        );
        assert!(marks.contains("# google-browser-key:maps-js (public in web pages; check its HTTP referrer restriction)"), "{marks}");
    }

    /// Review M1: a Google key is a browser key only when every copy shows
    /// it, and keeps its `.env` reason unless the `.env` name itself names
    /// a browser key. Synthetic keys only.
    #[tokio::test]
    async fn one_browser_context_does_not_change_the_other_copies() {
        use super::super::public_keys::tests::google_key;
        let dir = tempfile::tempdir().unwrap();
        let sources = fixture(dir.path()).await;
        let (mixed, env_server, env_public) = (google_key('x'), google_key('y'), google_key('z'));
        let tr = dir.path().join("home/.claude/projects").join(crate::claude_session::project_dir_name(&dir.path().join("ws")));
        let config = |k: &str| format!("const firebaseConfig = {{ apiKey: \"{k}\", authDomain: \"demo-app.firebaseapp.com\" }};\n");
        let text = format!("{}and the same key alone: {mixed}\n{}{}", config(&mixed), config(&env_server), config(&env_public));
        let row = serde_json::json!({"type": "assistant", "timestamp": "2026-11-04T10:00:00Z", "message": {"content": [{"type": "text", "text": text}]}});
        std::fs::write(tr.join("s4.jsonl"), jsonl(&[row])).unwrap();
        let key = Key::from_bytes([1; 32]);
        let env = EnvValues::from_text(
            &format!("{}GEMINI_API_KEY={env_server}\nNEXT_PUBLIC_FIREBASE_API_KEY={env_public}\n", env_text()),
            &key,
        );
        let r = scan(&sources, &env, &key).await.unwrap();
        let rep = report("20261111T000000Z", &key, &sources, &env, &r);
        let g = by_value(&rep, &key, &mixed);
        assert_eq!((g.tier, g.review.as_deref()), (Tier::Decision, None), "{g:#?}");
        assert!(g.decision.contains(&"provider-shape".to_string()), "{g:#?}");
        let g = by_value(&rep, &key, &env_server);
        assert_eq!(g.tier, Tier::Decision, "{g:#?}");
        assert!(g.decision.contains(&"env-credential".to_string()), "{g:#?}");
        let g = by_value(&rep, &key, &env_public);
        assert_eq!((g.tier, g.review.as_deref()), (Tier::Review, Some("google-browser-key:firebase-web")), "{g:#?}");
    }

    #[tokio::test]
    async fn finds_every_copy_and_groups_by_fingerprint() {
        let dir = tempfile::tempdir().unwrap();
        let (_s, key, _env, r, rep) = run(dir.path()).await;
        assert_eq!(rep.groups.len(), 3, "{:#?}", rep.groups);
        let router = by_value(&rep, &key, ROUTER);
        // transcript user text, tool result (known value), the history,
        // both index copies, the vault note.
        assert_eq!(router.by_store.get("transcripts-1"), Some(&2));
        assert_eq!(router.by_store.get("claude-history-1"), Some(&1));
        assert_eq!(router.by_store.get("session-index-session-index"), Some(&1));
        assert_eq!(router.by_store.get("session-index-session-index-keep-2026-10-30"), Some(&1));
        assert_eq!(router.vault_files, vec!["4-Areas/Home/router.md".to_string()]);
        assert!(router.in_credential_note);
        assert_eq!(router.tier, Tier::Decision);
        assert_eq!(router.label.as_deref(), Some("senha do roteador"));
        assert!(router.first_seen.is_some() && router.last_seen.is_some());
        assert!(router.sessions.contains(&"s1".to_string()));
        let token = by_value(&rep, &key, &gh());
        // the assistant line in both transcripts, the unparsed line and the
        // database row; not .git.
        assert_eq!(token.count, 4, "{token:#?}");
        assert_eq!(token.by_store.get("db-whatsapp"), Some(&1));
        assert!(token.vault_files.is_empty());
        assert!(token.decision.contains(&"provider-shape".to_string()), "{token:#?}");
        assert_eq!(r.stats.unparsed_lines, 1);
        assert!(rep.credential_notes_without_value.is_empty());

        // Nothing written by the scan holds a value.
        let json = serde_json::to_string(&rep).unwrap();
        let marks = marks_template(&rep);
        for out in [&json, &marks] {
            assert!(!out.contains(ROUTER) && !out.contains(&gh()[4..20]) && !out.contains(&env_token()[5..]), "{out}");
        }
        assert!(marks.contains("G0001 = \"unmarked\""));
    }

    /// Review T6 and M6 G1: the `.env` rule at the scan level, in a
    /// worktree's transcript and a Codex session, shown as `env:<NAME>`.
    #[tokio::test]
    async fn env_values_are_found_and_named() {
        let dir = tempfile::tempdir().unwrap();
        let (_s, key, _env, _r, rep) = run(dir.path()).await;
        let tok = by_value(&rep, &key, &env_token());
        assert_eq!(tok.env_name.as_deref(), Some("NUCLEUS_NTFY_TOKEN"));
        assert!(!tok.env_older_value);
        assert!(tok.kinds.contains(&detect::KIND_ENV.to_string()), "{tok:#?}");
        assert_eq!(tok.by_store.get("transcripts-2"), Some(&1));
        assert_eq!(tok.by_store.get("codex-sessions-1"), Some(&1));
        assert!(tok.decision.contains(&"env-credential".to_string()), "{tok:#?}");
        assert!(describe(tok).contains("env:NUCLEUS_NTFY_TOKEN"));
    }

    /// Review M6 D1 and the label-only rule: a value found only by a
    /// `label: value` rule stays one finding where it was written, random
    /// or not; it is not searched in every other text. In a session
    /// transcript it is tier `review`.
    #[tokio::test]
    async fn label_only_values_are_not_promoted() {
        let dir = tempfile::tempdir().unwrap();
        let tr = dir.path().join("t");
        std::fs::create_dir_all(&tr).unwrap();
        let prose = serde_json::json!({"type": "user", "message": {"content": "token: deploy-deploy\nsenha: Pq81-zzLm4"}});
        let mut rows = vec![prose];
        for i in 0..12 {
            rows.push(serde_json::json!({"type": "user", "message": {"content": [{"type": "tool_result", "content": format!("step {i}: deploy-deploy done; key Pq81-zzLm4")}]}}));
        }
        std::fs::write(tr.join("s.jsonl"), jsonl(&rows)).unwrap();
        let sources = Sources { stores: vec![Store { id: "transcripts-1".into(), kind: StoreKind::ClaudeTranscripts, path: tr }], ..Sources::default() };
        let key = Key::from_bytes([2; 32]);
        let env = EnvValues::default();
        let r = scan(&sources, &env, &key).await.unwrap();
        let rep = report("20261111T000000Z", &key, &sources, &env, &r);
        let word = by_value(&rep, &key, "deploy-deploy");
        assert_eq!(word.count, 1, "the word is not searched in the tool output: {word:#?}");
        let random = by_value(&rep, &key, "Pq81-zzLm4");
        assert_eq!(random.count, 1, "not searched in the tool output: {random:#?}");
        assert_eq!(random.tier, Tier::Review);
    }

    /// Label-only matches in session transcripts are tier `review` unless a
    /// stronger rule also holds (provider shape, `.env` value, credential
    /// note, or an older value of a `.env` credential variable); in text the
    /// operator typed they stay a decision. Decision groups come first, by
    /// confidence, in the report and in the marks template.
    #[tokio::test]
    async fn label_only_session_text_is_review_and_decisions_are_ordered() {
        let dir = tempfile::tempdir().unwrap();
        // Synthetic random values (A: label only, B: also in .env, C: also
        // in a credential note, E: typed by the operator, F: labeled with a
        // .env credential variable's name).
        let [a, b, c, e, f] = ["Hq3-Wd8r-Kx5m-Py2", "Jt6-Ln4v-Rb9c-Zs1", "Mf2-Qp7x-Dw3k-Vy8", "Tc5-Gh1n-Xr6z-Bq4", "Wk9-Sd2m-Fy7p-Lj3"];
        let codex_dir = dir.path().join("codex");
        std::fs::create_dir_all(&codex_dir).unwrap();
        let msg = |t: String| serde_json::json!({"type": "response_item", "payload": {"type": "message", "content": [{"type": "output_text", "text": t}]}});
        let tool = |t: String| serde_json::json!({"type": "response_item", "payload": {"type": "function_call_output", "output": t}});
        let rows = vec![
            msg(format!("Review: the fixture sets token: {a}, then calls login().")),
            msg(format!("password: {b}")),
            msg(format!("token: {c}")),
            msg(format!("Your token is {}", gh())),
            msg(format!("the value {e} again")),
            tool(format!("old line NUCLEUS_NTFY_TOKEN={f}")),
            tool("api_key: this.config.apiKey,\npassword=process.env.DB_PASSWORD;".to_string()),
        ];
        std::fs::write(codex_dir.join("rollout-1.jsonl"), jsonl(&rows)).unwrap();
        let hist = dir.path().join("history.jsonl");
        std::fs::write(&hist, jsonl(&[serde_json::json!({"display": format!("senha do wifi: {e}")})])).unwrap();
        let vault = dir.path().join("vault");
        std::fs::create_dir_all(&vault).unwrap();
        std::fs::write(vault.join("router.md"), format!("# Router\n\n- **Senha:** {c}\n")).unwrap();
        let sources = Sources {
            stores: vec![
                Store { id: "codex-sessions-1".into(), kind: StoreKind::CodexSessions, path: codex_dir },
                Store { id: "claude-history-1".into(), kind: StoreKind::ClaudeHistory, path: hist },
            ],
            vault: Some(vault),
            ..Sources::default()
        };
        let key = Key::from_bytes([7; 32]);
        let env = EnvValues::from_text(&format!("{}NUCLEUS_DB_PASSWORD={b}\n", env_text()), &key);
        let r = scan(&sources, &env, &key).await.unwrap();
        let rep = report("20261111T000000Z", &key, &sources, &env, &r);

        let g = |v: &str| by_value(&rep, &key, v);
        assert_eq!((g(a).tier, g(a).confidence.as_deref()), (Tier::Review, None), "{:#?}", g(a));
        assert_eq!((g(b).tier, g(b).confidence.as_deref()), (Tier::Decision, Some("high")));
        assert!(g(b).decision.contains(&"env-credential".to_string()));
        assert_eq!((g(&gh()).tier, g(&gh()).confidence.as_deref()), (Tier::Decision, Some("high")));
        assert_eq!((g(c).tier, g(c).confidence.as_deref()), (Tier::Decision, Some("medium")));
        assert_eq!(g(c).by_store.get("codex-sessions-1"), Some(&1), "the note's value is promoted");
        assert_eq!((g(f).tier, g(f).confidence.as_deref()), (Tier::Decision, Some("medium")));
        assert_eq!(g(f).decision, vec!["env-older-value".to_string()]);
        assert_eq!(g(f).env_name.as_deref(), Some("NUCLEUS_NTFY_TOKEN"));
        // E: labeled in the prompt history, a low-confidence decision; the
        // label-only value is not promoted, so its unlabeled copy in the
        // Codex session is not found.
        assert_eq!((g(e).tier, g(e).confidence.as_deref()), (Tier::Decision, Some("low")));
        assert_eq!(g(e).count, 1, "{:#?}", g(e));
        // The code after the labels produced no group.
        assert_eq!(rep.groups.len(), 6, "{:#?}", rep.groups);

        // Order: decisions first, high before medium before low.
        let order: Vec<(Tier, Option<&str>)> = rep.groups.iter().map(|g| (g.tier, g.confidence.as_deref())).collect();
        assert_eq!(
            order,
            vec![
                (Tier::Decision, Some("high")),
                (Tier::Decision, Some("high")),
                (Tier::Decision, Some("medium")),
                (Tier::Decision, Some("medium")),
                (Tier::Decision, Some("low")),
                (Tier::Review, None),
            ]
        );
        let marks = marks_template(&rep);
        let at = |s: &str| marks.find(s).unwrap_or_else(|| panic!("{s} missing: {marks}"));
        assert!(at("# high confidence: 2") < at("# medium confidence: 2"));
        assert!(at("# medium confidence: 2") < at("# low confidence: 1"));
        assert!(at("# low confidence: 1") < at("other findings"));
        assert!(marks.contains("env:NUCLEUS_DB_PASSWORD") && marks.contains("1 place in 1 store: 1 claude-history-1"), "{marks}");
        for v in [a, b, c, e, f] {
            assert!(!marks.contains(v) && !serde_json::to_string(&rep).unwrap().contains(v));
        }
    }

    /// Review M6 A1–A4 and the tiers.
    #[tokio::test]
    async fn auto_classification_and_tiers() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        let git = |args: &[&str]| {
            let ok = std::process::Command::new("git")
                .arg("-C")
                .arg(&repo)
                .args(args)
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .output()
                .unwrap();
            assert!(ok.status.success(), "{}", String::from_utf8_lossy(&ok.stderr));
            String::from_utf8(ok.stdout).unwrap()
        };
        git(&["init", "-q"]);
        std::fs::write(repo.join("README.md"), "the guide uses Docs-Widget42 as a name\n").unwrap();
        git(&["add", "README.md"]);
        git(&["-c", "user.name=t", "-c", "user.email=t@example.com", "commit", "-q", "-m", "x"]);
        let commit = git(&["rev-parse", "HEAD"]).trim()[..12].to_string();

        let tr = dir.path().join("t");
        std::fs::create_dir_all(&tr).unwrap();
        let uuid = "123e4567-e89b-12d3-a456-426614174000";
        let lines = [
            format!("token: {uuid}"),
            "password: 2026-11-01T10:00:00Z".to_string(),
            format!("secret: {commit}"),
            "password: Docs-Widget42".to_string(),
            "senha: someone@example.com".to_string(),
            "password: hunter two three".to_string(),
            format!("NUCLEUS_RELAY_HOST token: {ENV_HOST}"),
        ];
        let mut rows: Vec<serde_json::Value> =
            lines.iter().map(|l| serde_json::json!({"type": "user", "message": {"content": l}})).collect();
        std::fs::write(tr.join("s.jsonl"), jsonl(&rows)).unwrap();
        // A4: a word written after a label in 10 transcript files.
        for i in 0..10 {
            rows = vec![serde_json::json!({"type": "user", "message": {"content": "password: prod-prod"}})];
            std::fs::write(tr.join(format!("w{i}.jsonl")), jsonl(&rows)).unwrap();
        }
        // Prompts the operator typed: a random labeled value there is a
        // decision.
        let sources = Sources {
            stores: vec![Store { id: "claude-history-1".into(), kind: StoreKind::ClaudeHistory, path: tr }],
            repo: Some(repo),
            ..Sources::default()
        };
        let key = Key::from_bytes([5; 32]);
        let env = EnvValues::from_text(&env_text(), &key);
        let r = scan(&sources, &env, &key).await.unwrap();
        let rep = report("20261111T000000Z", &key, &sources, &env, &r);
        let auto = |v: &str| by_value(&rep, &key, v).auto.clone();
        // The UUID after "token:" is random and labeled: a decision, not auto.
        assert_eq!(by_value(&rep, &key, uuid).tier, Tier::Decision);
        assert_eq!(auto("2026-11-01T10:00:00Z").as_deref(), Some("iso-date"));
        assert_eq!(auto(&commit).as_deref(), Some("git-object"));
        assert_eq!(auto("prod-prod").as_deref(), Some("likely-identifier"));
        assert_eq!(auto(ENV_HOST).as_deref(), Some("env-nonsecret:NUCLEUS_RELAY_HOST"));
        let pii = by_value(&rep, &key, "someone@example.com");
        assert_eq!((pii.tier, pii.pii.as_deref()), (Tier::Pii, Some("email")));
        let phrase = by_value(&rep, &key, "hunter two three");
        assert_eq!(phrase.tier, Tier::Review);
        // Docs-Widget42 is random-looking and labeled: a decision even
        // though the public repository has it (A3 never hides a decision).
        assert_eq!(by_value(&rep, &key, "Docs-Widget42").tier, Tier::Decision);
        // Tier order: decisions first, auto last; ids follow it.
        let tiers: Vec<Tier> = rep.groups.iter().map(|g| g.tier).collect();
        let mut sorted = tiers.clone();
        sorted.sort();
        assert_eq!(tiers, sorted);
        assert_eq!(rep.groups[0].id, "G0001");
        assert_eq!(rep.auto_counts.get("iso-date"), Some(&1));
        let marks = marks_template(&rep);
        assert!(marks.contains("= \"not_secret\"  # auto: git-object"), "{marks}");
        assert!(marks.contains("# pii: email"), "{marks}");
    }

    /// Review M6 A3: a value that is not random and occurs in a tracked
    /// file of the public repository is auto-classified.
    #[tokio::test]
    async fn public_repo_values() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        let ok = std::process::Command::new("git").arg("-C").arg(&repo).args(["init", "-q"]).output().unwrap();
        assert!(ok.status.success());
        std::fs::write(repo.join("example.toml"), "password = \"correct horse battery\"\n").unwrap();
        let ok = std::process::Command::new("git").arg("-C").arg(&repo).args(["add", "example.toml"]).output().unwrap();
        assert!(ok.status.success());
        let tr = dir.path().join("t");
        std::fs::create_dir_all(&tr).unwrap();
        std::fs::write(tr.join("s.jsonl"), jsonl(&[serde_json::json!({"message": {"content": "password: correct horse battery"}})])).unwrap();
        let sources = Sources {
            stores: vec![Store { id: "transcripts-1".into(), kind: StoreKind::ClaudeTranscripts, path: tr }],
            repo: Some(repo),
            ..Sources::default()
        };
        let key = Key::from_bytes([6; 32]);
        let r = scan(&sources, &EnvValues::default(), &key).await.unwrap();
        let rep = report("20261111T000000Z", &key, &sources, &EnvValues::default(), &r);
        assert_eq!(by_value(&rep, &key, "correct horse battery").auto.as_deref(), Some("public-repo"));
    }

    /// Review L1: object keys are scanned, and a key that holds a finding
    /// or is not a plain identifier is written as a member index.
    #[tokio::test]
    async fn json_keys_are_scanned_and_not_copied_into_pointers() {
        let dir = tempfile::tempdir().unwrap();
        let tr = dir.path().join("t");
        std::fs::create_dir_all(&tr).unwrap();
        let row = serde_json::json!({"snapshot": {"trackedFileBackups": {"/srv/someone/private/notes.md": {"v": 1}, gh(): "x"}}});
        std::fs::write(tr.join("s.jsonl"), jsonl(&[row])).unwrap();
        let sources = Sources { stores: vec![Store { id: "transcripts-1".into(), kind: StoreKind::ClaudeTranscripts, path: tr }], ..Sources::default() };
        let key = Key::from_bytes([7; 32]);
        let r = scan(&sources, &EnvValues::default(), &key).await.unwrap();
        let rep = report("20261111T000000Z", &key, &sources, &EnvValues::default(), &r);
        let token = by_value(&rep, &key, &gh());
        let Location::Transcript { pointer, in_key, .. } = &token.locations[0] else { panic!() };
        assert!(*in_key);
        assert!(pointer.as_deref().unwrap().starts_with("/snapshot/trackedFileBackups/#"), "{pointer:?}");
        let json = serde_json::to_string(&rep).unwrap();
        assert!(!json.contains("someone") && !json.contains(&gh()[4..20]), "{json}");
    }

    #[test]
    fn scan_ids_are_validated() {
        assert!(valid_scan_id("20261111T153012Z"));
        for bad in ["t", "../x", "20261111T153012Z/..", "2026111aT153012Z", ""] {
            assert!(!valid_scan_id(bad), "{bad}");
            assert!(report_path(Path::new("/x"), bad).is_err());
        }
    }

    #[tokio::test]
    async fn the_stores_are_not_changed() {
        let dir = tempfile::tempdir().unwrap();
        let sources = fixture(dir.path()).await;
        let dbs: Vec<PathBuf> = sources.stores.iter().filter(|s| matches!(s.kind, StoreKind::SessionIndex | StoreKind::Database)).map(|s| s.path.clone()).collect();
        // Flush the fixture's writes before comparing physical files. A
        // deferred fixture checkpoint can otherwise change the main file
        // while the scan itself only holds read-only connections.
        for db in &dbs {
            let pool = crate::db::open(db).await.unwrap();
            let (busy, _, _): (i64, i64, i64) = sqlx::query_as("PRAGMA wal_checkpoint(TRUNCATE)").fetch_one(&pool).await.unwrap();
            assert_eq!(busy, 0);
            pool.close().await;
        }
        let before: Vec<(Vec<u8>, std::time::SystemTime)> =
            dbs.iter().map(|d| (std::fs::read(d).unwrap(), std::fs::metadata(d).unwrap().modified().unwrap())).collect();
        let key = Key::from_bytes([1; 32]);
        scan(&sources, &EnvValues::from_text(&env_text(), &key), &key).await.unwrap();
        for (d, (bytes, mtime)) in dbs.iter().zip(before) {
            assert_eq!(std::fs::read(d).unwrap(), bytes);
            assert_eq!(std::fs::metadata(d).unwrap().modified().unwrap(), mtime);
        }
    }
}
