//! The read-only scan of the three stores and its report (ADR-045 §5).

use super::detect::{Detector, Hit, TextClass};
use super::fingerprint::Key;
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

/// The stores one scan reads. A `None` store is not read.
#[derive(Debug, Clone, Default)]
pub struct Sources {
    /// Claude Code transcript directory of the workspace.
    pub transcripts: Option<PathBuf>,
    /// `memory/session_index.db`, opened read-only.
    pub session_index: Option<PathBuf>,
    /// The Obsidian vault.
    pub vault: Option<PathBuf>,
}

/// Where a finding is. Holds no part of the value.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(tag = "source", rename_all = "snake_case")]
pub enum Location {
    /// A transcript file. For a JSONL file, `line` is the JSONL line (from
    /// 1), `pointer` the JSON pointer of the string that holds the value,
    /// and `offset` the byte offset in that decoded string. For another
    /// file, `line` is the text line and `pointer` is absent.
    Transcript { file: String, line: u64, pointer: Option<String>, offset: usize },
    /// A row of the session index's `turns_fts` table.
    SessionIndex { rowid: i64, session_id: String, seq: i64, offset: usize },
    /// A vault file (path relative to the vault) and its line (from 1).
    Vault { file: String, line: u64 },
}

impl Location {
    pub fn source(&self) -> &'static str {
        match self {
            Location::Transcript { .. } => "transcript",
            Location::SessionIndex { .. } => "session_index",
            Location::Vault { .. } => "vault",
        }
    }
}

/// One finding: no value, only what identifies and locates it.
#[derive(Debug, Clone)]
pub struct Finding {
    pub fingerprint: String,
    pub kinds: Vec<&'static str>,
    pub length: usize,
    pub location: Location,
}

/// Counts of what a scan read.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct Stats {
    pub transcript_files: u64,
    pub transcript_lines: u64,
    pub index_rows: u64,
    pub vault_files: u64,
    /// Files not read: over the size limit, binary, or not UTF-8.
    pub skipped_files: u64,
    /// JSONL lines that did not parse; they are scanned as raw text.
    pub unparsed_lines: u64,
}

/// Result of [`scan`]: the findings and, for each vault credential note
/// (by the vault detector) in which no value was located, its path.
pub struct ScanResult {
    pub findings: Vec<Finding>,
    pub credential_notes: BTreeSet<String>,
    pub credential_notes_without_value: Vec<String>,
    pub stats: Stats,
}

/// Where in a store a text unit is, before the finding's offset is added.
enum Base<'a> {
    /// Whole transcript file (not JSONL) or vault file: the line is
    /// computed from the offset.
    WholeFile { vault: bool, file: &'a str },
    JsonString { file: &'a str, line: u64, pointer: &'a str },
    RawLine { file: &'a str, line: u64 },
    IndexRow { rowid: i64, session_id: &'a str, seq: i64 },
}

fn location(base: &Base<'_>, text: &str, offset: usize) -> Location {
    let line_of = |o: usize| 1 + text.as_bytes()[..o].iter().filter(|b| **b == b'\n').count() as u64;
    match base {
        Base::WholeFile { vault: true, file } => Location::Vault { file: file.to_string(), line: line_of(offset) },
        Base::WholeFile { vault: false, file } => {
            Location::Transcript { file: file.to_string(), line: line_of(offset), pointer: None, offset: 0 }
        }
        Base::JsonString { file, line, pointer } => Location::Transcript {
            file: file.to_string(),
            line: *line,
            pointer: Some(pointer.to_string()),
            offset,
        },
        Base::RawLine { file, line } => {
            Location::Transcript { file: file.to_string(), line: *line, pointer: None, offset }
        }
        Base::IndexRow { rowid, session_id, seq } => {
            Location::SessionIndex { rowid: *rowid, session_id: session_id.to_string(), seq: *seq, offset }
        }
    }
}

/// Run both passes over `sources`. `env_values` are the `.env` credential
/// values. Reads only; writes nothing.
pub async fn scan(sources: &Sources, env_values: &[String], key: &Key) -> Result<ScanResult> {
    // Pass 1: every value the rules find.
    let first = Detector::new(env_values.iter().map(String::as_str), []);
    let mut known: HashMap<String, Zeroizing<String>> = HashMap::new();
    let mut stats = Stats::default();
    let mut notes = BTreeSet::new();
    visit(sources, &mut stats, &mut notes, &mut |_, text, class| {
        for h in first.find(text, class) {
            let v = &text[h.range];
            if searchable(v) {
                known.entry(key.fingerprint(v)).or_insert_with(|| Zeroizing::new(v.to_string()));
            }
        }
    })
    .await?;

    // Pass 2: the same rules plus every value of pass 1, wherever it is.
    let second = Detector::new(env_values.iter().map(String::as_str), known.values().map(|v| v.as_str()));
    drop(known);
    let mut stats = Stats::default();
    let mut notes = BTreeSet::new();
    let mut findings = Vec::new();
    let mut notes_with_value = BTreeSet::new();
    visit(sources, &mut stats, &mut notes, &mut |base, text, class| {
        for Hit { kinds, range } in second.find(text, class) {
            let v = &text[range.clone()];
            if let Base::WholeFile { vault: true, file } = base {
                notes_with_value.insert(file.to_string());
            }
            findings.push(Finding {
                fingerprint: key.fingerprint(v),
                length: v.chars().count(),
                kinds,
                location: location(base, text, range.start),
            });
        }
    })
    .await?;
    let without = notes.iter().filter(|n| !notes_with_value.contains(*n)).cloned().collect();
    Ok(ScanResult { findings, credential_notes: notes, credential_notes_without_value: without, stats })
}

/// A value searched for in pass 2: at least 8 characters, or at least 6
/// with both letters and digits. Short digit strings would match unrelated
/// numbers.
fn searchable(v: &str) -> bool {
    let n = v.chars().count();
    n >= 8 || (n >= super::detect::MIN_KNOWN_LEN && v.chars().any(|c| c.is_alphabetic()) && v.chars().any(|c| c.is_ascii_digit()))
}

type Visit<'f> = dyn FnMut(&Base<'_>, &str, TextClass) + 'f;

async fn visit(sources: &Sources, stats: &mut Stats, notes: &mut BTreeSet<String>, f: &mut Visit<'_>) -> Result<()> {
    if let Some(dir) = &sources.transcripts {
        visit_transcripts(dir, stats, f)?;
    }
    if let Some(db) = &sources.session_index {
        visit_index(db, stats, f).await?;
    }
    if let Some(vault) = &sources.vault {
        visit_vault(vault, stats, notes, f)?;
    }
    Ok(())
}

/// Every regular file below `root` (symbolic links are not followed),
/// relative path first, sorted. `skip_dir` names directories not entered.
fn walk_files(root: &Path, skip_dir: &dyn Fn(&str) -> bool) -> Vec<(String, PathBuf, u64)> {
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

fn visit_transcripts(dir: &Path, stats: &mut Stats, f: &mut Visit<'_>) -> Result<()> {
    for (rel, path, size) in walk_files(dir, &|_| false) {
        if size > MAX_FILE_BYTES {
            stats.skipped_files += 1;
            continue;
        }
        stats.transcript_files += 1;
        if path.extension().and_then(|e| e.to_str()) != Some("jsonl") {
            if let Some(text) = read_text(&path, size, stats) {
                f(&Base::WholeFile { vault: false, file: &rel }, &text, TextClass::Tool);
            }
            continue;
        }
        let file = std::fs::File::open(&path).with_context(|| format!("opening {}", path.display()))?;
        let mut reader = std::io::BufReader::new(file);
        let mut buf = Vec::new();
        let mut line_no = 0u64;
        loop {
            buf.clear();
            if reader.read_until(b'\n', &mut buf)? == 0 {
                break;
            }
            line_no += 1;
            stats.transcript_lines += 1;
            let line = String::from_utf8_lossy(&buf);
            match serde_json::from_str::<serde_json::Value>(&line) {
                Ok(v) => {
                    let mut ptr = String::new();
                    walk_json(&v, &mut ptr, false, &rel, line_no, f);
                }
                Err(_) => {
                    stats.unparsed_lines += 1;
                    f(&Base::RawLine { file: &rel, line: line_no }, &line, TextClass::Tool);
                }
            }
        }
    }
    Ok(())
}

/// Tool input and output in a Claude Code transcript: content blocks of
/// type `tool_use` and `tool_result`, and the `toolUseResult` copy.
fn is_tool_object(o: &serde_json::Map<String, serde_json::Value>) -> bool {
    matches!(o.get("type").and_then(|t| t.as_str()), Some("tool_use" | "tool_result"))
}

fn walk_json(v: &serde_json::Value, ptr: &mut String, tool: bool, file: &str, line: u64, f: &mut Visit<'_>) {
    use serde_json::Value;
    match v {
        Value::String(s) => {
            let class = if tool { TextClass::Tool } else { TextClass::Prose };
            f(&Base::JsonString { file, line, pointer: ptr }, s, class);
        }
        Value::Array(a) => {
            for (i, x) in a.iter().enumerate() {
                let n = ptr.len();
                ptr.push('/');
                ptr.push_str(&i.to_string());
                walk_json(x, ptr, tool, file, line, f);
                ptr.truncate(n);
            }
        }
        Value::Object(o) => {
            let tool = tool || is_tool_object(o);
            for (k, x) in o {
                let n = ptr.len();
                ptr.push('/');
                ptr.push_str(&k.replace('~', "~0").replace('/', "~1"));
                walk_json(x, ptr, tool || k == "toolUseResult", file, line, f);
                ptr.truncate(n);
            }
        }
        _ => {}
    }
}

async fn visit_index(db: &Path, stats: &mut Stats, f: &mut Visit<'_>) -> Result<()> {
    use futures::TryStreamExt;
    if !db.exists() {
        return Ok(());
    }
    let pool = crate::db::open_read_only(db).await.with_context(|| format!("opening {} read-only", db.display()))?;
    {
        let mut rows = sqlx::query_as::<_, (i64, String, String, i64)>(
            "SELECT rowid, text, session_id, CAST(seq AS INTEGER) FROM turns_fts ORDER BY rowid",
        )
        .fetch(&pool);
        while let Some((rowid, text, session_id, seq)) = rows.try_next().await? {
            stats.index_rows += 1;
            f(&Base::IndexRow { rowid, session_id: &session_id, seq }, &text, TextClass::Prose);
        }
    }
    pool.close().await;
    Ok(())
}

fn visit_vault(vault: &Path, stats: &mut Stats, notes: &mut BTreeSet<String>, f: &mut Visit<'_>) -> Result<()> {
    for (rel, path, size) in walk_files(vault, &|name| name == ".git") {
        let Some(text) = read_text(&path, size, stats) else { continue };
        stats.vault_files += 1;
        if crate::vault::exclude::looks_like_credentials(&crate::vault::exclude::fold(&text)) {
            notes.insert(rel.clone());
        }
        f(&Base::WholeFile { vault: true, file: &rel }, &text, TextClass::Vault);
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
    pub sources: ReportSources,
    pub stats: Stats,
    pub groups: Vec<Group>,
    /// Vault notes the vault detector calls credential notes in which no
    /// value was located; the operator reviews them by hand.
    pub credential_notes_without_value: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct ReportSources {
    pub transcripts: Option<String>,
    pub session_index: Option<String>,
    pub vault: Option<String>,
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
    /// Vault files that hold the value.
    pub vault_files: Vec<String>,
    /// One of those files is a credential note.
    pub in_credential_note: bool,
    /// At most [`MAX_LOCATIONS_PER_GROUP`] locations, sorted.
    pub locations: Vec<Location>,
    pub locations_truncated: bool,
}

pub const REPORT_VERSION: u32 = 1;

/// Group findings by fingerprint. Groups are ordered by their first
/// location, so the same stores give the same ids.
pub fn group(findings: &[Finding], credential_notes: &BTreeSet<String>) -> Vec<Group> {
    let mut by_fp: BTreeMap<&str, Vec<&Finding>> = BTreeMap::new();
    for f in findings {
        by_fp.entry(&f.fingerprint).or_default().push(f);
    }
    let mut groups: Vec<Group> = by_fp
        .into_iter()
        .map(|(fp, fs)| {
            let mut kinds: BTreeSet<&str> = BTreeSet::new();
            let mut by_source = BTreeMap::new();
            let mut vault_files = BTreeSet::new();
            let mut locations: Vec<Location> = Vec::new();
            for f in &fs {
                kinds.extend(f.kinds.iter().copied());
                *by_source.entry(f.location.source().to_string()).or_insert(0) += 1;
                if let Location::Vault { file, .. } = &f.location {
                    vault_files.insert(file.clone());
                }
                locations.push(f.location.clone());
            }
            locations.sort();
            locations.dedup();
            let count = fs.len();
            let truncated = locations.len() > MAX_LOCATIONS_PER_GROUP;
            locations.truncate(MAX_LOCATIONS_PER_GROUP);
            let kinds: Vec<&str> = kinds.into_iter().collect();
            let length = fs[0].length;
            Group {
                id: String::new(),
                fingerprint: fp.to_string(),
                masked: format!("{}, {} characters", kinds.join("+"), length),
                kinds: kinds.iter().map(|k| k.to_string()).collect(),
                length,
                count,
                by_source,
                in_credential_note: vault_files.iter().any(|f| credential_notes.contains(f)),
                vault_files: vault_files.into_iter().collect(),
                locations,
                locations_truncated: truncated,
            }
        })
        .collect();
    groups.sort_by(|a, b| a.locations.first().cmp(&b.locations.first()).then(a.fingerprint.cmp(&b.fingerprint)));
    for (i, g) in groups.iter_mut().enumerate() {
        g.id = format!("G{:04}", i + 1);
    }
    groups
}

/// A scan id from the current time: `20261111T153012Z`.
pub fn new_scan_id() -> String {
    chrono::Utc::now().format("%Y%m%dT%H%M%SZ").to_string()
}

pub fn report_path(dir: &Path, scan_id: &str) -> PathBuf {
    dir.join(format!("scan-{scan_id}.json"))
}

pub fn marks_path(dir: &Path, scan_id: &str) -> PathBuf {
    dir.join(format!("marks-{scan_id}.toml"))
}

/// The marks template: every group `unmarked`, with a comment that shows
/// its masked form and where it was found (counts and vault file names
/// only).
pub fn marks_template(report: &Report) -> String {
    let mut s = format!(
        "# ADR-045 §5 marks for scan {id}.\n\
         # Set every group to \"important\" (moved into Vaultwarden and rotated)\n\
         # or \"unimportant\" (may stay in its vault note). Either way the\n\
         # cleanup removes it from the transcripts and the session index.\n\
         # `nucleus secrets cleanup` refuses while any group is \"unmarked\".\n\n\
         scan_id = \"{id}\"\n\n[marks]\n",
        id = report.scan_id
    );
    for g in &report.groups {
        let places: Vec<String> = g.by_source.iter().map(|(k, v)| format!("{v} {k}")).collect();
        let mut comment = format!("{}; {}", g.masked, places.join(", "));
        if !g.vault_files.is_empty() {
            comment.push_str(&format!("; vault: {}", g.vault_files.join(", ")));
        }
        if g.in_credential_note {
            comment.push_str("; in a credential note");
        }
        s.push_str(&format!("{} = \"unmarked\"  # {}\n", g.id, comment.replace('\n', " ")));
    }
    s
}

/// Build the report of a scan.
pub fn report(scan_id: &str, key: &Key, sources: &Sources, r: &ScanResult) -> Report {
    let show = |p: &Option<PathBuf>| p.as_ref().map(|p| p.display().to_string());
    Report {
        version: REPORT_VERSION,
        scan_id: scan_id.to_string(),
        created_at: chrono::Utc::now().to_rfc3339(),
        key_id: key.id(),
        sources: ReportSources {
            transcripts: show(&sources.transcripts),
            session_index: show(&sources.session_index),
            vault: show(&sources.vault),
        },
        stats: r.stats.clone(),
        groups: group(&r.findings, &r.credential_notes),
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

    /// A fixture with a transcript, an index and a vault that hold the
    /// synthetic credentials.
    pub async fn fixture(root: &Path) -> Sources {
        let tr = root.join("transcripts");
        std::fs::create_dir_all(tr.join("s1/subagents")).unwrap();
        let user = serde_json::json!({"type": "user", "message": {"role": "user", "content": format!("senha do roteador: {ROUTER}")}});
        let tool = serde_json::json!({"type": "user", "message": {"content": [{"type": "tool_result", "content": format!("note text {ROUTER} and struct X {{ password: String }}")}]}});
        let asst = serde_json::json!({"type": "assistant", "message": {"content": [{"type": "text", "text": format!("Your token is {}", gh())}]}});
        std::fs::write(tr.join("s1.jsonl"), format!("{user}\n{tool}\nnot json {}\n{asst}\n", gh())).unwrap();
        std::fs::write(tr.join("s1/subagents/a.jsonl"), format!("{asst}\n")).unwrap();

        let db = root.join("session_index.db");
        let pool = crate::db::open(&db).await.unwrap();
        sqlx::query("CREATE VIRTUAL TABLE turns_fts USING fts5(text, session_id UNINDEXED, agent UNINDEXED, role UNINDEXED, seq UNINDEXED, session_ts UNINDEXED)")
            .execute(&pool)
            .await
            .unwrap();
        for (i, t) in [format!("senha do roteador: {ROUTER}"), "nothing here".to_string()].iter().enumerate() {
            sqlx::query("INSERT INTO turns_fts (text, session_id, agent, role, seq, session_ts) VALUES (?1, 's1', '', 'user', ?2, '')")
                .bind(t)
                .bind(i as i64)
                .execute(&pool)
                .await
                .unwrap();
        }
        pool.close().await;

        let vault = root.join("vault");
        std::fs::create_dir_all(vault.join("4-Areas/Home")).unwrap();
        std::fs::create_dir_all(vault.join(".git")).unwrap();
        std::fs::write(vault.join("4-Areas/Home/router.md"), format!("# Router\n\n- **Senha:** {ROUTER}\n")).unwrap();
        std::fs::write(vault.join("4-Areas/Home/plain.md"), "# Plain\n\nPassword policy: 12 characters minimum\n").unwrap();
        std::fs::write(vault.join(".git/config"), format!("token = {}", gh())).unwrap();
        Sources { transcripts: Some(tr), session_index: Some(db), vault: Some(vault) }
    }

    #[tokio::test]
    async fn finds_every_copy_and_groups_by_fingerprint() {
        let dir = tempfile::tempdir().unwrap();
        let sources = fixture(dir.path()).await;
        let key = Key::from_bytes([1; 32]);
        let r = scan(&sources, &[], &key).await.unwrap();
        let rep = report("t", &key, &sources, &r);
        assert_eq!(rep.groups.len(), 2, "{:#?}", rep.groups);
        let router = rep.groups.iter().find(|g| g.fingerprint == key.fingerprint(ROUTER)).unwrap();
        // transcript user text, transcript tool result (known value), index row, vault note
        assert_eq!(router.by_source.get("transcript"), Some(&2));
        assert_eq!(router.by_source.get("session_index"), Some(&1));
        assert_eq!(router.vault_files, vec!["4-Areas/Home/router.md".to_string()]);
        assert!(router.in_credential_note);
        let token = rep.groups.iter().find(|g| g.fingerprint == key.fingerprint(&gh())).unwrap();
        // the assistant line in both transcripts and the unparsed line; not .git
        assert_eq!(token.count, 3, "{token:#?}");
        assert!(token.vault_files.is_empty());
        assert_eq!(r.stats.unparsed_lines, 1);
        assert!(rep.credential_notes_without_value.is_empty());

        // Nothing written by the scan holds a value.
        let json = serde_json::to_string(&rep).unwrap();
        let marks = marks_template(&rep);
        for out in [&json, &marks] {
            assert!(!out.contains(ROUTER) && !out.contains(&gh()[4..20]), "{out}");
        }
        assert!(marks.contains("G0001 = \"unmarked\""));
    }

    #[tokio::test]
    async fn the_index_is_not_changed() {
        let dir = tempfile::tempdir().unwrap();
        let sources = fixture(dir.path()).await;
        let db = sources.session_index.clone().unwrap();
        let before = std::fs::read(&db).unwrap();
        let mtime = std::fs::metadata(&db).unwrap().modified().unwrap();
        scan(&sources, &[], &Key::from_bytes([1; 32])).await.unwrap();
        assert_eq!(std::fs::read(&db).unwrap(), before);
        assert_eq!(std::fs::metadata(&db).unwrap().modified().unwrap(), mtime);
    }
}
