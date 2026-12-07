//! Offline notes (ADR-051, "Offline notes and the filing job").
//!
//! The notes folder is a visible folder of the vault (`0-Inbox/Needs-me/`)
//! that Syncthing carries between the Mac and the homelab. Each markdown
//! note in it holds one or more tasks for the list, written by a person in
//! Obsidian or by `nucleus needs-me add` on the Mac while the homelab is not
//! reachable ([`write`]).
//!
//! On the homelab the filing job files them in three steps:
//!
//! 1. [`take`]: the program copies every waiting note into the job's
//!    session folder as `note-<n>.md` and records the SHA-256 of the bytes it
//!    copied in a manifest. A note larger than [`MAX_NOTE_BYTES`] or with a
//!    name longer than [`MAX_NAME_BYTES`] is not copied (a problem record;
//!    the note stays).
//! 2. One temporary Claude session reads only those copies and writes one
//!    answer file: per note, its tasks or the reason it cannot be read as a
//!    task. It runs no command and cannot write anywhere else.
//! 3. [`apply`]: the program checks the answer against a strict schema and
//!    files each note with [`file`]: only when the note in the vault still
//!    has the recorded SHA-256, otherwise the note waits for the next run.
//!
//! A task filed from a note has the source [`SOURCE`] and the source key
//! `<note file name>#<position>`. While the note is in the folder these
//! keys are active: a run that stopped after adding, followed by an edit of
//! the note, adds only the positions not yet on the list. The move to
//! `filed/<YYYY-MM>/` renames the note to a hidden name, checks its bytes
//! again, writes the filed copy with the task ids, then retires the keys
//! (`<name>#<position>@<tag>`) and deletes the hidden file. A later note with
//! the same name is a new note. [`take`] first finishes a move that was
//! interrupted ([`recover`]).
//!
//! A note written by the Mac carries the add's operation id and the digest
//! of the add in its frontmatter. Filing uses that id as the add's operation
//! id: the same add sent online after the connection returns (the
//! dashboard's form repeats its request) is the same operation and gives one
//! task, whichever arrives first.
//!
//! The notes are the only offline input. Nothing else is kept on the Mac:
//! no queue, no record of an unanswered change.
use super::files::{self, read_bounded};
use super::{add_in, ops, problems, NewItem, Refused};
use anyhow::{bail, ensure, Context, Result};
use chrono::{DateTime, NaiveDate, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest as _, Sha256};
use sqlx::{SqliteConnection, SqlitePool};
use std::collections::BTreeMap;
use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

/// The source of every task filed from a note.
pub const SOURCE: &str = "offline-note";

/// The folder's own explanation; never filed.
pub const README: &str = "README.md";

/// The sub-folder that receives filed notes, by month.
pub const FILED: &str = "filed";

/// The label of the block of notes on the Mac.
pub const NOTES_LABEL: &str = "offline notes, not yet on the list";

/// A note changed less than this long ago may still be written or synced;
/// the filing job leaves it for a later run.
pub const SETTLE: Duration = Duration::from_secs(120);

/// The largest note the filing job reads. A larger note is never read in
/// full: it gets a problem record and stays in the folder.
pub const MAX_NOTE_BYTES: u64 = 64 * 1024;

/// The longest note name the filing job files, in bytes. The hidden name of
/// the move adds 8 bytes and a numbered filed copy 3, so every name the job
/// makes stays within Linux's 255-byte limit.
pub const MAX_NAME_BYTES: usize = 240;

/// The longest name of a note the Mac writes, in bytes.
pub const MAX_WRITTEN_NAME_BYTES: usize = 200;

/// The most tasks one note gives.
pub const MAX_ITEMS: usize = 20;

const MAX_DESCRIPTION_BYTES: usize = 4000;
const MAX_REASON_BYTES: usize = 1000;
const MAX_URL_BYTES: usize = 2000;
const MAX_ANSWER_BYTES: u64 = 512 * 1024;
const MAX_MANIFEST_BYTES: u64 = 4 * 1024 * 1024;

/// The end of the hidden name a note has while it is moved.
const MOVING: &str = ".filing";

/// The session folder inside the job's working folder, and its parts.
pub const SESSION_DIR: &str = "session";
pub const COPIES_DIR: &str = "notes";
pub const ANSWER_FILE: &str = "answer.json";
pub const MANIFEST_FILE: &str = "manifest.json";

/// The note changed after it was read, or is gone: it is not filed in this
/// run.
#[derive(Debug, thiserror::Error)]
#[error("the note {0} changed after it was read, or it is gone; it is not filed in this run")]
pub struct NoteChanged(pub String);

/// The filing session's answer cannot be used; nothing of it was filed.
#[derive(Debug, thiserror::Error)]
#[error("the filing session's answer cannot be used: {0}")]
pub struct AnswerInvalid(pub String);

/// What a name in the notes folder is.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Kind {
    /// A note to file.
    Note,
    /// A Syncthing conflict copy: never filed; shown to the operator.
    ConflictCopy,
    /// Anything else (the README, temporary and hidden files, other files):
    /// left alone.
    Other,
}

/// Classify a file name of the notes folder.
pub fn classify(name: &OsStr) -> Kind {
    let Some(name) = name.to_str() else { return Kind::Other };
    let lower = name.to_lowercase();
    if name.starts_with('.') || name.starts_with('~') || lower.ends_with(".tmp") || lower == README.to_lowercase() {
        return Kind::Other;
    }
    if !lower.ends_with(".md") {
        return Kind::Other;
    }
    if name.contains(".sync-conflict-") {
        return Kind::ConflictCopy;
    }
    Kind::Note
}

/// One regular file directly in the notes folder.
#[derive(Debug, Clone)]
pub struct Found {
    pub name: String,
    pub path: PathBuf,
    pub kind: Kind,
    pub modified: SystemTime,
    /// Its size in bytes, from the folder listing.
    pub len: u64,
}

/// The notes and conflict copies directly in `dir` (not in sub-folders),
/// by name. A folder that does not exist has none.
pub fn scan(dir: &Path) -> Result<Vec<Found>> {
    let entries = match std::fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(e).with_context(|| format!("reading {}", dir.display())),
    };
    let mut found = Vec::new();
    for entry in entries {
        let entry = entry?;
        let kind = classify(&entry.file_name());
        if kind == Kind::Other {
            continue;
        }
        // A file gone since the listing is skipped; links and folders are
        // not notes.
        let Ok(meta) = std::fs::symlink_metadata(entry.path()) else { continue };
        if !meta.file_type().is_file() {
            continue;
        }
        let Some(name) = entry.file_name().to_str().map(str::to_owned) else { continue };
        found.push(Found { name, path: entry.path(), kind, modified: meta.modified()?, len: meta.len() });
    }
    found.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(found)
}

/// The title of a note: its first `# ` heading after the frontmatter, else
/// its first line of text, else the file name without `.md`.
pub fn title_of(text: &str, file: &str) -> String {
    let mut lines = text.lines().peekable();
    if lines.peek().is_some_and(|l| l.trim() == "---") {
        lines.next();
        for line in lines.by_ref() {
            if line.trim() == "---" {
                break;
            }
        }
    }
    let body: Vec<&str> = lines.map(str::trim).filter(|l| !l.is_empty()).collect();
    let chosen = body
        .iter()
        .find_map(|l| l.strip_prefix("# "))
        .or_else(|| body.first().copied())
        .map(|l| l.trim_start_matches('#').trim().to_owned())
        .filter(|l| !l.is_empty())
        .unwrap_or_else(|| file.strip_suffix(".md").unwrap_or(file).to_owned());
    chosen.chars().take(200).collect()
}

/// One note in the Mac's block.
#[derive(Serialize, Deserialize, Debug, Clone, Default, PartialEq, ts_rs::TS)]
#[ts(export)]
pub struct NoteEntry {
    /// The file name in the notes folder.
    pub file: String,
    pub title: String,
    /// When the file last changed (RFC 3339).
    pub modified: String,
    /// Set for a note that the filing job does not file (a conflict copy, a
    /// note that is too large or has too long a name).
    #[ts(optional)]
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
}

/// The notes waiting in the notes folder, shown apart from the list.
#[derive(Serialize, Deserialize, Debug, Clone, Default, PartialEq, ts_rs::TS)]
#[ts(export)]
pub struct NotesBlock {
    pub label: String,
    /// The notes folder on this machine.
    pub folder: String,
    pub notes: Vec<NoteEntry>,
    /// Set when the folder cannot be read.
    #[ts(optional)]
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

impl NotesBlock {
    pub fn is_empty(&self) -> bool {
        self.notes.is_empty() && self.error.is_none()
    }
}

fn stamp(time: DateTime<Utc>) -> String {
    time.to_rfc3339_opts(chrono::SecondsFormat::Secs, true)
}

fn too_large_text() -> String {
    format!(
        "Larger than {} KiB; the filing job does not read it. Split it into smaller notes.",
        MAX_NOTE_BYTES / 1024
    )
}

fn long_name_text() -> String {
    format!("Its file name is longer than {MAX_NAME_BYTES} bytes; the filing job does not file it. Give it a shorter name.")
}

/// The Mac's block: every note and conflict copy in `dir`. Reads only, and
/// at most [`MAX_NOTE_BYTES`] of each note.
pub fn block(dir: &Path) -> NotesBlock {
    let mut block = NotesBlock { label: NOTES_LABEL.into(), folder: dir.display().to_string(), ..Default::default() };
    match scan(dir) {
        Ok(found) => {
            for note in found {
                let (text, mut remark) = match read_bounded(&note.path, MAX_NOTE_BYTES) {
                    Ok(Some(bytes)) => (String::from_utf8_lossy(&bytes).into_owned(), None),
                    Ok(None) => (String::new(), Some(too_large_text())),
                    Err(_) => (String::new(), None),
                };
                if note.kind == Kind::ConflictCopy {
                    remark = Some("A Syncthing conflict copy; it is not filed. Merge it into the note it copies, or rename it to file it as its own note.".to_owned());
                } else if note.name.len() > MAX_NAME_BYTES {
                    remark = Some(long_name_text());
                }
                block.notes.push(NoteEntry {
                    title: title_of(&text, &note.name),
                    modified: stamp(note.modified.into()),
                    note: remark,
                    file: note.name,
                });
            }
        }
        Err(e) => block.error = Some(format!("the notes folder cannot be read: {e:#}")),
    }
    block
}

/// A part of a file name made from a task's title: letters, digits,
/// spaces, `-` and `_`, at most 60 characters and `max_bytes` bytes.
fn name_part(title: &str, max_bytes: usize) -> String {
    let kept: String = title
        .chars()
        .map(|c| if c.is_alphanumeric() || c == '-' || c == '_' { c } else { ' ' })
        .collect();
    let words: Vec<&str> = kept.split_whitespace().collect();
    let mut joined = String::new();
    for c in words.join(" ").chars().take(60) {
        if joined.len() + c.len_utf8() > max_bytes {
            break;
        }
        joined.push(c);
    }
    let joined = joined.trim().to_owned();
    if joined.is_empty() { "task".into() } else { joined }
}

fn one_line(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// The operation an offline note written by the Mac carries.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NoteOp {
    pub op_id: String,
    /// The digest of the add (`ops::digest("add", add_payload(input))`).
    pub add_sha256: String,
}

impl NoteOp {
    /// The operation of the add `input` written as a note.
    pub fn for_add(input: &NewItem) -> Self {
        Self {
            op_id: ops::add_op_id(&input.source, input.source_key.as_deref()),
            add_sha256: ops::digest("add", &super::add_payload(input)),
        }
    }
}

/// The value of `key` in the note's frontmatter (`key: value` lines between
/// a first line `---` and the next `---`).
fn frontmatter<'a>(text: &'a str, key: &str) -> Option<&'a str> {
    let mut lines = text.lines();
    if lines.next()?.trim() != "---" {
        return None;
    }
    for line in lines {
        if line.trim() == "---" {
            return None;
        }
        if let Some((name, value)) = line.split_once(':') {
            if name.trim() == key {
                return Some(value.trim());
            }
        }
    }
    None
}

/// The operation in a note's frontmatter: both `op_id` and `add_sha256`,
/// well formed. A note without them (a note written by hand) has none.
pub fn note_op(bytes: &[u8]) -> Option<NoteOp> {
    let text = std::str::from_utf8(bytes).ok()?;
    let op_id = frontmatter(text, "op_id")?;
    let add_sha256 = frontmatter(text, "add_sha256")?;
    let hex = add_sha256.len() == 64 && add_sha256.bytes().all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase());
    (ops::check_id(op_id).is_ok() && hex).then(|| NoteOp { op_id: op_id.to_owned(), add_sha256: add_sha256.to_owned() })
}

/// The text of a note for `input`, written by the Mac.
pub fn render(input: &NewItem, op: &NoteOp, now: DateTime<Utc>, zone: chrono_tz::Tz) -> String {
    let local = now.with_timezone(&zone);
    let mut text = format!(
        "---\ncreated: {}\nsource: needs-me-offline\nop_id: {}\nadd_sha256: {}\n---\n# {}\n\n- Category: {}\n",
        local.format("%Y-%m-%d"),
        op.op_id,
        op.add_sha256,
        one_line(&input.title),
        one_line(&input.category)
    );
    if let Some(day) = &input.planned_at {
        text.push_str(&format!("- Do on: {day}\n"));
    }
    if let Some(day) = &input.due_at {
        text.push_str(&format!("- Deadline: {day}\n"));
    }
    if input.urgent == Some(true) {
        text.push_str("- Urgent: yes\n");
    }
    if let Some(url) = &input.source_url {
        text.push_str(&format!("- Link: {url}\n"));
    }
    if let Some(description) = input.description.as_deref().filter(|d| !d.trim().is_empty()) {
        text.push('\n');
        text.push_str(description.trim_end());
        text.push('\n');
    }
    text.push_str(&format!(
        "\nWritten by `needs-me add` on {} while the homelab was not reachable.\n",
        local.format("%Y-%m-%d %H:%M %:z")
    ));
    text
}

/// The part of a note's file name that identifies an add with a source key
/// (` k` and 12 hex digits of the digest of its source and key).
fn key_mark(input: &NewItem) -> Option<String> {
    input.source_key.as_ref().map(|key| {
        let digest = sha256(format!("{}\0{key}", input.source).as_bytes());
        format!(" k{}", &digest[..12])
    })
}

/// Mac: write one note for `input` into `dir` and return its path. The
/// folder's parent must exist (a mistyped vault path is an error, not a new
/// folder). The note never replaces a file. Its name has at most
/// [`MAX_WRITTEN_NAME_BYTES`] bytes. Its frontmatter carries the add's
/// operation ([`NoteOp::for_add`]).
///
/// An add with a source key (the dashboard's form sends one per form) whose
/// note is still waiting in `dir` returns that note when the note carries
/// the same operation and add; a waiting note of the same request with
/// another add is a refusal. Two requests that both miss the waiting note
/// write two notes with the same operation: filing adds one task for them.
pub fn write(dir: &Path, input: &NewItem, now: DateTime<Utc>, zone: chrono_tz::Tz) -> Result<PathBuf> {
    let parent = dir.parent().context("the notes folder has no parent folder")?;
    ensure!(parent.is_dir(), "the folder {} does not exist; check notes_dir in [needs_me]", parent.display());
    std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
    let op = NoteOp::for_add(input);
    let mark = key_mark(input).unwrap_or_default();
    if !mark.is_empty() {
        let suffix = format!("{mark}.md");
        for found in scan(dir)?.into_iter().filter(|n| n.kind == Kind::Note && n.name.ends_with(&suffix)) {
            let Ok(Some(bytes)) = read_bounded(&found.path, MAX_NOTE_BYTES) else { continue };
            match note_op(&bytes) {
                Some(waiting) if waiting == op => return Ok(found.path),
                Some(waiting) if waiting.op_id == op.op_id => {
                    return Err(Refused(format!(
                        "the note {} from the same request holds a different task; it waits for the homelab. Change that note instead",
                        found.name
                    ))
                    .into());
                }
                _ => {}
            }
        }
    }
    let date = now.with_timezone(&zone).format("%Y-%m-%d %H%M%S").to_string();
    // The date, a space, the title part, the mark, " 99" and ".md".
    let budget = MAX_WRITTEN_NAME_BYTES.saturating_sub(date.len() + 1 + mark.len() + 3 + 3);
    let base = format!("{date} {}{mark}", name_part(&input.title, budget));
    let text = render(input, &op, now, zone);
    for n in 1..100 {
        let name = if n == 1 { format!("{base}.md") } else { format!("{base} {n}.md") };
        match files::write_new(dir, &name, text.as_bytes(), 0o600) {
            Ok(path) => return Ok(path),
            Err(e) if is_exists(&e) => continue,
            Err(e) => return Err(e),
        }
    }
    bail!("no free note name for {base} in {}", dir.display())
}

fn is_exists(e: &anyhow::Error) -> bool {
    e.chain()
        .any(|c| c.downcast_ref::<std::io::Error>().is_some_and(|io| io.kind() == std::io::ErrorKind::AlreadyExists))
}

/// One task of a note, as the filing session proposes it.
#[derive(Deserialize, Serialize, Debug, Clone, PartialEq, Default)]
#[serde(deny_unknown_fields)]
pub struct NoteItem {
    /// One of the list's categories. A name the list does not have is
    /// replaced by the closest existing one ([`resolve_category`]).
    pub category: String,
    /// The category the note itself named, when it named one that the list
    /// does not have.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub named_category: Option<String>,
    pub title: String,
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default)]
    pub source_url: Option<String>,
    #[serde(default)]
    pub due_at: Option<String>,
    #[serde(default)]
    pub planned_at: Option<String>,
    #[serde(default)]
    pub urgent: Option<bool>,
}

/// A waiting note.
#[derive(Serialize, Deserialize, Debug, Clone)]
pub struct WaitingNote {
    pub file: String,
    pub path: String,
    pub modified: String,
    /// The SHA-256 of the bytes read now.
    pub sha256: String,
    pub bytes: u64,
}

/// What `needs-me note waiting` prints.
#[derive(Serialize, Deserialize, Debug, Clone, Default)]
pub struct Waiting {
    /// The notes folder.
    pub folder: String,
    /// The list's categories; a note's task uses one of them.
    pub categories: Vec<String>,
    /// Notes to file now, by name.
    pub notes: Vec<WaitingNote>,
    /// Notes changed in the last [`SETTLE`]; filed by a later run.
    pub settling: usize,
    /// Notes whose current text already has a problem record; they wait
    /// for the operator, and a change of their text makes them waiting
    /// again.
    pub with_problem: Vec<String>,
    /// Conflict copies; never filed.
    pub conflict_copies: Vec<String>,
    /// Notes larger than [`MAX_NOTE_BYTES`]; never read in full or filed.
    #[serde(default)]
    pub too_large: Vec<String>,
    /// Notes whose name is longer than [`MAX_NAME_BYTES`]; never filed.
    #[serde(default)]
    pub name_too_long: Vec<String>,
    /// Notes that could not be read (with the reason); the others are
    /// listed as usual.
    #[serde(default)]
    pub unreadable: Vec<String>,
}

/// The problem subject of a note's text.
fn problem_subject(name: &str, sha256: &str) -> String {
    format!("{name} {}", &sha256[..16])
}

fn sha256(bytes: &[u8]) -> String {
    Sha256::digest(bytes).iter().map(|b| format!("{b:02x}")).collect()
}

/// The SHA-256 of `bytes`, as notes record it.
pub fn digest_of(bytes: &[u8]) -> String {
    sha256(bytes)
}

async fn categories(db: &SqlitePool) -> Result<Vec<String>> {
    Ok(sqlx::query_scalar("SELECT name FROM categories ORDER BY name COLLATE NOCASE").fetch_all(db).await?)
}

/// The notes to file now, with the bytes read: every note in `dir` not
/// changed in the last `settle`, not larger than [`MAX_NOTE_BYTES`], with a
/// name of at most [`MAX_NAME_BYTES`], and without a problem record for its
/// current text. A note that cannot be read is listed apart and does not
/// stop the others.
async fn waiting_read(db: &SqlitePool, dir: &Path, now: SystemTime, settle: Duration) -> Result<(Waiting, Vec<Vec<u8>>)> {
    let mut out = Waiting { folder: dir.display().to_string(), categories: categories(db).await?, ..Default::default() };
    let mut contents = Vec::new();
    for found in scan(dir)? {
        match found.kind {
            Kind::ConflictCopy => out.conflict_copies.push(found.name),
            Kind::Note if now.duration_since(found.modified).is_ok_and(|age| age >= settle) => {
                if found.name.len() > MAX_NAME_BYTES {
                    out.name_too_long.push(found.name);
                    continue;
                }
                if found.len > MAX_NOTE_BYTES {
                    out.too_large.push(found.name);
                    continue;
                }
                let bytes = match read_bounded(&found.path, MAX_NOTE_BYTES) {
                    Ok(Some(bytes)) => bytes,
                    Ok(None) => {
                        out.too_large.push(found.name);
                        continue;
                    }
                    // Gone since the listing (Syncthing moved it).
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
                    Err(e) => {
                        out.unreadable.push(format!("{}: {e}", found.name));
                        continue;
                    }
                };
                let digest = sha256(&bytes);
                let recorded: Option<String> =
                    sqlx::query_scalar("SELECT id FROM problems WHERE kind = 'note' AND subject = ?")
                        .bind(problem_subject(&found.name, &digest))
                        .fetch_optional(db)
                        .await?;
                if recorded.is_some() {
                    out.with_problem.push(found.name);
                    continue;
                }
                out.notes.push(WaitingNote {
                    path: found.path.display().to_string(),
                    modified: stamp(found.modified.into()),
                    sha256: digest,
                    bytes: bytes.len() as u64,
                    file: found.name,
                });
                contents.push(bytes);
            }
            Kind::Note => out.settling += 1,
            Kind::Other => {}
        }
    }
    Ok((out, contents))
}

/// The notes to file now (see `waiting_read`). Reads only.
pub async fn waiting(db: &SqlitePool, dir: &Path, now: SystemTime, settle: Duration) -> Result<Waiting> {
    Ok(waiting_read(db, dir, now, settle).await?.0)
}

/// Check that `name` names a note directly in `dir` that the job may file,
/// and return its path.
fn note_path(dir: &Path, name: &str) -> Result<PathBuf> {
    if name.is_empty() || name.contains('/') || name.contains('\0') || classify(OsStr::new(name)) != Kind::Note {
        return Err(Refused(format!("{name:?} is not the file name of a note in the notes folder")).into());
    }
    if name.len() > MAX_NAME_BYTES {
        return Err(Refused(format!("the note name {name:?} is longer than {MAX_NAME_BYTES} bytes")).into());
    }
    Ok(dir.join(name))
}

/// The bytes of the note at `path` when they have the SHA-256 `expected`,
/// else [`NoteChanged`].
fn read_expected(path: &Path, name: &str, expected: &str) -> Result<Vec<u8>> {
    match read_bounded(path, MAX_NOTE_BYTES) {
        Ok(Some(bytes)) if sha256(&bytes) == expected => Ok(bytes),
        Ok(_) => Err(NoteChanged(name.into()).into()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Err(NoteChanged(name.into()).into()),
        Err(e) if e.kind() == std::io::ErrorKind::InvalidInput => Err(Refused(format!("{name}: {e}")).into()),
        Err(e) => Err(e).with_context(|| format!("reading {}", path.display())),
    }
}

/// Levenshtein distance between two strings, by characters.
fn distance(a: &str, b: &str) -> usize {
    let b: Vec<char> = b.chars().collect();
    let mut row: Vec<usize> = (0..=b.len()).collect();
    for (i, ca) in a.chars().enumerate() {
        let mut previous = row[0];
        row[0] = i + 1;
        for (j, cb) in b.iter().enumerate() {
            let current = row[j + 1];
            row[j + 1] = if ca == *cb { previous } else { 1 + previous.min(row[j]).min(row[j + 1]) };
            previous = current;
        }
    }
    row[b.len()]
}

/// The list's category for `wanted`: the same name (case-insensitive), else
/// the closest name by edit distance (the first in `categories` on a tie).
/// The second value is true when the name was replaced. `None` when the
/// list has no categories.
pub fn resolve_category(categories: &[String], wanted: &str) -> Option<(String, bool)> {
    let wanted_trimmed = wanted.trim();
    if let Some(same) = categories.iter().find(|c| c.as_str() == wanted_trimmed || c.to_lowercase() == wanted_trimmed.to_lowercase()) {
        return Some((same.clone(), false));
    }
    let lower = wanted_trimmed.to_lowercase();
    categories
        .iter()
        .min_by_key(|c| distance(&c.to_lowercase(), &lower))
        .map(|c| (c.clone(), true))
}

fn check_day(value: Option<&str>, field: &str) -> Result<()> {
    if let Some(day) = value {
        let ok = day.len() == 10 && NaiveDate::parse_from_str(day, "%Y-%m-%d").is_ok();
        ensure!(ok, Refused(format!("{field} must be a date written YYYY-MM-DD, not {day:?}")));
    }
    Ok(())
}

fn check_text(value: Option<&str>, field: &str, max: usize) -> Result<()> {
    if let Some(text) = value {
        ensure!(
            !text.trim().is_empty() && text.len() <= max && !text.contains('\0'),
            Refused(format!("{field} must contain 1 to {max} bytes"))
        );
    }
    Ok(())
}

/// Check the tasks of one note and turn them into adds: 1 to [`MAX_ITEMS`]
/// tasks, each field within its size, dates `YYYY-MM-DD`, a link `http(s)`,
/// and a category of the list (a name the list does not have is replaced by
/// the closest existing one, and the description says so). The source key
/// is set when the task is filed.
pub fn prepare(categories: &[String], items: Vec<NoteItem>) -> Result<Vec<NewItem>> {
    ensure!(
        !items.is_empty(),
        Refused("a note gives at least one task; a note without one gets a problem record".into())
    );
    ensure!(items.len() <= MAX_ITEMS, Refused(format!("a note gives at most {MAX_ITEMS} tasks, not {}", items.len())));
    ensure!(!categories.is_empty(), Refused("the list has no categories; add one first".into()));
    let mut out = Vec::new();
    for (position, item) in items.into_iter().enumerate() {
        let checked = (|| {
            check_text(Some(&item.category), "category", 80)?;
            check_text(item.named_category.as_deref(), "named_category", 80)?;
            check_text(item.description.as_deref(), "description", MAX_DESCRIPTION_BYTES)?;
            check_text(item.source_url.as_deref(), "source_url", MAX_URL_BYTES)?;
            if let Some(url) = &item.source_url {
                ensure!(
                    url.starts_with("https://") || url.starts_with("http://"),
                    Refused("source_url must start with https:// or http://".into())
                );
            }
            check_day(item.due_at.as_deref(), "due_at")?;
            check_day(item.planned_at.as_deref(), "planned_at")?;
            let (category, replaced) = resolve_category(categories, &item.category)
                .ok_or_else(|| Refused("the list has no categories".into()))?;
            let named = item.named_category.clone().unwrap_or_else(|| item.category.trim().to_owned());
            let mut description = item.description.clone().map(|d| d.trim_end().to_owned());
            if replaced || !named.eq_ignore_ascii_case(&category) {
                let sentence = format!("The note named the category {named}, which does not exist; filed under {category}.");
                description = Some(match description {
                    Some(text) if !text.is_empty() => format!("{text}\n\n{sentence}"),
                    _ => sentence,
                });
            }
            let input = NewItem {
                category,
                title: item.title.trim().to_owned(),
                description,
                source: SOURCE.into(),
                source_key: Some(format!("check#{}", position + 1)),
                source_url: item.source_url.clone(),
                due_at: item.due_at.clone(),
                planned_at: item.planned_at.clone(),
                urgent: item.urgent,
            };
            let input = super::check_new(input)?.input().clone();
            Ok::<_, anyhow::Error>(NewItem { source_key: None, ..input })
        })();
        out.push(checked.with_context(|| format!("task {} of the note", position + 1))?);
    }
    Ok(out)
}

/// The active source keys of the note `name`: position → (task id, the
/// SHA-256 of the note text the task was filed from).
async fn active_keys(conn: &mut SqliteConnection, name: &str) -> Result<BTreeMap<usize, (String, Option<String>)>> {
    let prefix = format!("{name}#");
    let rows: Vec<(String, String, Option<String>)> = sqlx::query_as(
        "SELECT a.id, a.source_key,
                (SELECT json_extract(e.detail, '$.note.sha256') FROM attention_events e
                  WHERE e.item_id = a.id AND e.event_type = 'created' ORDER BY e.occurred_at, e.id LIMIT 1)
           FROM attention_items a
          WHERE a.source = ? AND substr(a.source_key, 1, length(?)) = ?",
    )
    .bind(SOURCE)
    .bind(&prefix)
    .bind(&prefix)
    .fetch_all(&mut *conn)
    .await?;
    let mut found = BTreeMap::new();
    for (id, key, note_sha) in rows {
        let rest = &key[prefix.len()..];
        if !rest.is_empty() && rest.bytes().all(|b| b.is_ascii_digit()) {
            if let Ok(position) = rest.parse::<usize>() {
                found.insert(position, (id, note_sha));
            }
        }
    }
    Ok(found)
}

/// Every note name with active source keys.
async fn active_notes(conn: &mut SqliteConnection) -> Result<Vec<String>> {
    let keys: Vec<String> =
        sqlx::query_scalar("SELECT source_key FROM attention_items WHERE source = ? AND source_key IS NOT NULL")
            .bind(SOURCE)
            .fetch_all(&mut *conn)
            .await?;
    let mut names: Vec<String> = keys
        .into_iter()
        .filter_map(|key| {
            let (name, rest) = key.rsplit_once('#')?;
            (!rest.is_empty() && rest.bytes().all(|b| b.is_ascii_digit())).then(|| name.to_owned())
        })
        .collect();
    names.sort();
    names.dedup();
    Ok(names)
}

/// Retire the active keys of the note `name`: `<name>#<position>@<tag>`.
async fn retire(db: &SqlitePool, name: &str, tag: &str) -> Result<usize> {
    let mut tx = super::begin_write(db).await?;
    let active = active_keys(&mut tx, name).await?;
    for (position, (id, _)) in &active {
        sqlx::query("UPDATE attention_items SET source_key = ? WHERE id = ?")
            .bind(format!("{name}#{position}@{tag}"))
            .bind(id)
            .execute(&mut *tx)
            .await?;
    }
    tx.commit().await?;
    Ok(active.len())
}

fn retire_tag(now: DateTime<Utc>) -> String {
    format!("filed-{}-{}", now.format("%Y%m%dT%H%M%SZ"), &uuid::Uuid::new_v4().simple().to_string()[..8])
}

/// Add one task of a note with the key `<name>#<position>`, and record in
/// its creation event which note text it came from.
async fn add_keyed(
    conn: &mut SqliteConnection,
    mut input: NewItem,
    name: &str,
    position: usize,
    note_sha: &str,
    op_id: Option<&str>,
) -> Result<super::Item> {
    input.source = SOURCE.into();
    input.source_key = Some(format!("{name}#{position}"));
    let item = add_in(&mut *conn, input, op_id).await?;
    sqlx::query(
        "UPDATE attention_events SET detail = json_set(detail, '$.note', json(?))
          WHERE item_id = ? AND event_type = 'created'",
    )
    .bind(json!({"file": name, "sha256": note_sha}).to_string())
    .bind(&item.id)
    .execute(&mut *conn)
    .await?;
    Ok(item)
}

/// What filing a note did.
#[derive(Serialize, Deserialize, Debug)]
pub struct Filed {
    pub note: String,
    /// The task ids, in the note's order.
    pub ids: Vec<String>,
    /// True when nothing was added now: an earlier run added the tasks of
    /// this text and stopped before the move, or the note's operation was
    /// already applied (its add arrived online first).
    pub already_filed: bool,
    /// The note's new path.
    pub moved_to: String,
}

/// Homelab: file the note `name` of `dir` whose bytes had the SHA-256
/// `sha256` when the tasks `items` were read from them. Nothing is filed
/// when the note now has other bytes or is gone ([`NoteChanged`]).
///
/// - A note with an operation ([`note_op`]) gives one task, added with that
///   operation id and recorded as that add. When the operation is already
///   recorded (the same add arrived online first, or an earlier run filed
///   it), nothing is added and its task is the note's task.
/// - Otherwise each task is added with the key `<name>#<position>`. A
///   position whose key is active already keeps its task. When every
///   active key came from these same bytes, nothing is added at all.
///
/// Then the note moves to `filed/<YYYY-MM>/` with the task ids appended.
pub async fn file(
    db: &SqlitePool,
    dir: &Path,
    name: &str,
    sha256: &str,
    items: Vec<NoteItem>,
    now: DateTime<Utc>,
    zone: chrono_tz::Tz,
) -> Result<Filed> {
    let path = note_path(dir, name)?;
    let prepared = prepare(&categories(db).await?, items)?;
    file_prepared(db, dir, name, &path, sha256, prepared, now, zone).await
}

#[allow(clippy::too_many_arguments)]
async fn file_prepared(
    db: &SqlitePool,
    dir: &Path,
    name: &str,
    path: &Path,
    expected: &str,
    items: Vec<NewItem>,
    now: DateTime<Utc>,
    zone: chrono_tz::Tz,
) -> Result<Filed> {
    let bytes = read_expected(path, name, expected)?;
    let op = note_op(&bytes);
    let mut tx = super::begin_write(db).await?;
    let active = active_keys(&mut tx, name).await?;
    let (ids, already_filed) = if let Some(op) = &op {
        match ops::stored_in(&mut tx, &op.op_id).await? {
            Some((digest, result)) if digest == op.add_sha256 => {
                let result: Value = serde_json::from_str(&result).context("reading the stored result of the operation")?;
                let id = result.get("id").and_then(Value::as_str).context("the stored add has no task id")?;
                (vec![id.to_owned()], true)
            }
            Some(_) => {
                return Err(ops::OperationReused(op.op_id.clone()).into());
            }
            None => match active.get(&1) {
                Some((id, _)) => (vec![id.clone()], true),
                None => {
                    ensure!(
                        items.len() == 1,
                        Refused(format!("a note written by needs-me add holds one task; the answer gave {}", items.len()))
                    );
                    let input = items.into_iter().next().expect("one task");
                    let item = add_keyed(&mut tx, input, name, 1, expected, Some(&op.op_id)).await?;
                    ops::record_in(&mut tx, &op.op_id, "add", &op.add_sha256, &json!(item), now).await?;
                    (vec![item.id], false)
                }
            },
        }
    } else if !active.is_empty() && active.values().all(|(_, from)| from.as_deref() == Some(expected)) {
        (active.values().map(|(id, _)| id.clone()).collect(), true)
    } else {
        let mut ids = Vec::new();
        let mut added = false;
        let count = items.len();
        for (index, input) in items.into_iter().enumerate() {
            let position = index + 1;
            match active.get(&position) {
                Some((id, _)) => ids.push(id.clone()),
                None => {
                    ids.push(add_keyed(&mut tx, input, name, position, expected, None).await?.id);
                    added = true;
                }
            }
        }
        // Tasks filed from an earlier text of the note at later positions
        // stay on the list and are named with the note.
        ids.extend(active.range(count + 1..).map(|(_, (id, _))| id.clone()));
        (ids, !added)
    };
    tx.commit().await?;
    let moved_to = move_filed(db, dir, name, path, &bytes, expected, &ids, now, zone).await?;
    Ok(Filed { note: name.into(), ids, already_filed, moved_to: moved_to.display().to_string() })
}

/// `dir/name` as a real folder (created when missing; a link or a file
/// there is an error).
fn real_dir(dir: &Path, name: &str) -> Result<PathBuf> {
    let path = dir.join(name);
    match std::fs::create_dir(&path) {
        Ok(()) => files::give_mode(&path, 0o700)?,
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
        Err(e) => return Err(e).with_context(|| format!("creating {}", path.display())),
    }
    let meta = std::fs::symlink_metadata(&path).with_context(|| format!("reading {}", path.display()))?;
    ensure!(meta.file_type().is_dir(), "{} is not a folder (a link or a file is not used)", path.display());
    Ok(path)
}

/// The folder `filed/<YYYY-MM>/` of `now`.
fn filed_dir(dir: &Path, now: DateTime<Utc>, zone: chrono_tz::Tz) -> Result<PathBuf> {
    let filed = real_dir(dir, FILED)?;
    real_dir(&filed, &now.with_timezone(&zone).format("%Y-%m").to_string())
}

fn moving_name(name: &str) -> String {
    format!(".{name}{MOVING}")
}

/// Write the filed copy of a note: its bytes and the ids, as a new file in
/// `month` (never replacing one).
fn write_filed_copy(month: &Path, name: &str, bytes: &[u8], ids: &[String], now: DateTime<Utc>, zone: chrono_tz::Tz) -> Result<PathBuf> {
    let local = now.with_timezone(&zone);
    let mut text = bytes.to_vec();
    if !text.ends_with(b"\n") {
        text.push(b'\n');
    }
    text.extend_from_slice(
        format!("\n---\nFiled on the needs-me list on {} as: {}\n", local.format("%Y-%m-%d %H:%M %:z"), ids.join(", "))
            .as_bytes(),
    );
    let stem = name.strip_suffix(".md").unwrap_or(name);
    for n in 1..100 {
        let candidate = if n == 1 { name.to_owned() } else { format!("{stem} {n}.md") };
        match files::write_new(month, &candidate, &text, 0o600) {
            Ok(target) => return Ok(target),
            Err(e) if is_exists(&e) => continue,
            Err(e) => return Err(e),
        }
    }
    bail!("no free name for {name} in {}", month.display())
}

/// Give a moved note back its place: its name when that is free, else a
/// new name, so a file that arrived meanwhile is never replaced.
fn put_back(dir: &Path, name: &str, moving: &Path) -> Result<PathBuf> {
    let stem = name.strip_suffix(".md").unwrap_or(name);
    for n in 0..100 {
        let candidate = match n {
            0 => name.to_owned(),
            1 => format!("{stem} (changed while filed).md"),
            n => format!("{stem} (changed while filed) {n}.md"),
        };
        let target = dir.join(&candidate);
        match std::fs::hard_link(moving, &target) {
            Ok(()) => {
                std::fs::remove_file(moving).with_context(|| format!("deleting {}", moving.display()))?;
                files::sync_dir(dir)?;
                return Ok(target);
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e).with_context(|| format!("putting back {}", target.display())),
        }
    }
    bail!("no free name to put back {name} in {}", dir.display())
}

/// Move a filed note: rename it to its hidden name, check that the renamed
/// file still has the bytes that were filed (else give it back its place
/// and stop), write the filed copy with the ids, retire the note's keys and
/// delete the hidden file. An interruption is finished by [`recover`].
#[allow(clippy::too_many_arguments)]
async fn move_filed(
    db: &SqlitePool,
    dir: &Path,
    name: &str,
    path: &Path,
    bytes: &[u8],
    expected: &str,
    ids: &[String],
    now: DateTime<Utc>,
    zone: chrono_tz::Tz,
) -> Result<PathBuf> {
    let month = filed_dir(dir, now, zone)?;
    let moving = dir.join(moving_name(name));
    ensure!(
        std::fs::symlink_metadata(&moving).is_err(),
        "{} exists: an earlier move did not finish; the next run of the filing job finishes it",
        moving.display()
    );
    std::fs::rename(path, &moving).with_context(|| format!("moving {}", path.display()))?;
    match read_bounded(&moving, MAX_NOTE_BYTES) {
        Ok(Some(now_bytes)) if sha256(&now_bytes) == expected => {}
        _ => {
            put_back(dir, name, &moving)?;
            return Err(NoteChanged(name.into()).into());
        }
    }
    let target = write_filed_copy(&month, name, bytes, ids, now, zone)?;
    retire(db, name, &retire_tag(now)).await?;
    std::fs::remove_file(&moving).with_context(|| format!("deleting {}", moving.display()))?;
    files::sync_dir(dir)?;
    Ok(target)
}

/// Finish what an interrupted run left: a note in its hidden name (moved,
/// not finished) gets its filed copy when its keys are still active, its
/// keys are retired and the hidden file is deleted; the active keys of a
/// note that is no longer in the folder are retired, so a later note with
/// that name is a new note. Returns the names it finished.
pub async fn recover(db: &SqlitePool, dir: &Path, now: DateTime<Utc>, zone: chrono_tz::Tz) -> Result<Vec<String>> {
    let mut finished = Vec::new();
    let entries = match std::fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(finished),
        Err(e) => return Err(e).with_context(|| format!("reading {}", dir.display())),
    };
    let mut moving = Vec::new();
    for entry in entries {
        let entry = entry?;
        let Some(file) = entry.file_name().to_str().map(str::to_owned) else { continue };
        let Some(name) = file.strip_prefix('.').and_then(|n| n.strip_suffix(MOVING)) else { continue };
        if classify(OsStr::new(name)) != Kind::Note {
            continue;
        }
        if std::fs::symlink_metadata(entry.path()).is_ok_and(|m| m.file_type().is_file()) {
            moving.push((name.to_owned(), entry.path()));
        }
    }
    for (name, path) in moving {
        let active: Vec<String> = {
            let mut conn = db.acquire().await?;
            active_keys(&mut conn, &name).await?.into_values().map(|(id, _)| id).collect()
        };
        if !active.is_empty() {
            let bytes = read_bounded(&path, MAX_NOTE_BYTES)
                .with_context(|| format!("reading {}", path.display()))?
                .with_context(|| format!("{} is larger than {MAX_NOTE_BYTES} bytes", path.display()))?;
            write_filed_copy(&filed_dir(dir, now, zone)?, &name, &bytes, &active, now, zone)?;
            retire(db, &name, &retire_tag(now)).await?;
        }
        std::fs::remove_file(&path).with_context(|| format!("deleting {}", path.display()))?;
        files::sync_dir(dir)?;
        finished.push(name);
    }
    let names = {
        let mut conn = db.acquire().await?;
        active_notes(&mut conn).await?
    };
    for name in names {
        if std::fs::symlink_metadata(dir.join(&name)).is_err() && retire(db, &name, &format!("gone-{}", retire_tag(now))).await? > 0 {
            finished.push(name);
        }
    }
    Ok(finished)
}

/// Homelab: record that the note `name` cannot be read as tasks, when it
/// still has the SHA-256 `sha256` that was read. The note stays where it
/// is, and [`waiting`] leaves it out until its text changes. One record
/// per note text. Returns whether the record is new.
pub async fn problem(db: &SqlitePool, dir: &Path, name: &str, sha256: &str, reason: &str, now: DateTime<Utc>) -> Result<bool> {
    let path = note_path(dir, name)?;
    check_text(Some(reason), "reason", MAX_REASON_BYTES)?;
    read_expected(&path, name, sha256)?;
    problems::record(
        db,
        "note",
        &problem_subject(name, sha256),
        json!({"file": name, "reason": reason, "sha256": sha256}),
        now,
    )
    .await
}

/// One note copied for the filing session.
#[derive(Serialize, Deserialize, Debug, Clone)]
pub struct TakenNote {
    /// The copy's name in the session's notes folder (`note-<n>.md`).
    pub copy: String,
    /// The note's name in the notes folder.
    pub file: String,
    /// The SHA-256 of the copied bytes.
    pub sha256: String,
    pub bytes: u64,
}

/// What [`take`] did; also the manifest the program reads in [`apply`].
#[derive(Serialize, Deserialize, Debug, Clone, Default)]
pub struct Taken {
    pub taken_at: String,
    /// Today's date in the list's time zone, for relative dates in notes.
    #[serde(default)]
    pub today: String,
    pub folder: String,
    /// The session's folder; it holds the copies and receives the answer.
    pub session: String,
    pub categories: Vec<String>,
    pub notes: Vec<TakenNote>,
    pub settling: usize,
    pub with_problem: Vec<String>,
    pub conflict_copies: Vec<String>,
    pub too_large: Vec<String>,
    pub name_too_long: Vec<String>,
    pub unreadable: Vec<String>,
    /// Notes whose interrupted move was finished first.
    pub recovered: Vec<String>,
}

/// Homelab: finish interrupted moves ([`recover`]), then copy every waiting
/// note into `<work>/session/notes/note-<n>.md` and write the manifest
/// `<work>/manifest.json` with each note's SHA-256. A note too large or
/// with too long a name gets a problem record (once) and is not copied.
/// Earlier copies and an earlier answer are deleted first.
pub async fn take(
    db: &SqlitePool,
    dir: &Path,
    work: &Path,
    now: DateTime<Utc>,
    settle: Duration,
    zone: chrono_tz::Tz,
) -> Result<Taken> {
    ensure!(std::fs::symlink_metadata(work).is_ok_and(|m| m.file_type().is_dir()), "{} is not a folder", work.display());
    let recovered = recover(db, dir, now, zone).await?;
    let (waiting, contents) = waiting_read(db, dir, now.into(), settle).await?;
    for name in &waiting.too_large {
        problems::record(
            db,
            "note",
            &format!("{name} too large"),
            json!({"file": name, "reason": too_large_text()}),
            now,
        )
        .await?;
    }
    for name in &waiting.name_too_long {
        problems::record(db, "note", &format!("{name} name too long"), json!({"file": name, "reason": long_name_text()}), now)
            .await?;
    }
    let session = real_dir(work, SESSION_DIR)?;
    let copies = real_dir(&session, COPIES_DIR)?;
    for entry in std::fs::read_dir(&copies)? {
        let entry = entry?;
        if entry.file_name().to_str().is_some_and(|n| n.starts_with("note-") && n.ends_with(".md")) {
            std::fs::remove_file(entry.path())?;
        }
    }
    match std::fs::remove_file(session.join(ANSWER_FILE)) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(e).context("deleting the earlier answer"),
    }
    let mut notes = Vec::new();
    for (index, (note, bytes)) in waiting.notes.iter().zip(&contents).enumerate() {
        let copy = format!("note-{}.md", index + 1);
        files::write_new(&copies, &copy, bytes, 0o600)?;
        notes.push(TakenNote { copy, file: note.file.clone(), sha256: note.sha256.clone(), bytes: note.bytes });
    }
    let taken = Taken {
        taken_at: stamp(now),
        today: now.with_timezone(&zone).format("%Y-%m-%d").to_string(),
        folder: dir.display().to_string(),
        session: session.display().to_string(),
        categories: waiting.categories,
        notes,
        settling: waiting.settling,
        with_problem: waiting.with_problem,
        conflict_copies: waiting.conflict_copies,
        too_large: waiting.too_large,
        name_too_long: waiting.name_too_long,
        unreadable: waiting.unreadable,
        recovered,
    };
    let manifest = work.join(MANIFEST_FILE);
    let temp = work.join(format!(".{MANIFEST_FILE}.tmp"));
    std::fs::write(&temp, serde_json::to_vec_pretty(&taken)?)?;
    files::give_mode(&temp, 0o600)?;
    std::fs::rename(&temp, &manifest)?;
    Ok(taken)
}

/// The filing session's answer.
#[derive(Deserialize, Debug)]
#[serde(deny_unknown_fields)]
struct Answer {
    notes: Vec<AnswerNote>,
}

#[derive(Deserialize, Debug)]
#[serde(deny_unknown_fields)]
struct AnswerNote {
    /// The copy's name (`note-<n>.md`).
    note: String,
    #[serde(default)]
    items: Option<Vec<NoteItem>>,
    /// Why the note cannot be read as a task.
    #[serde(default)]
    cannot_file: Option<String>,
}

/// What happened to one note in [`apply`].
#[derive(Serialize, Deserialize, Debug)]
pub struct AppliedNote {
    pub copy: String,
    pub file: String,
    /// `filed`, `already_filed`, `changed` (the note changed or is gone; it
    /// waits for the next run), `problem` (a new problem record),
    /// `problem_known` or `failed`.
    pub outcome: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub ids: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub moved_to: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// What [`apply`] did.
#[derive(Serialize, Deserialize, Debug)]
pub struct Applied {
    pub notes: Vec<AppliedNote>,
    /// Notes whose filing failed; they stay for the next run.
    pub failed: usize,
}

enum Plan {
    Items(Vec<NewItem>),
    Problem(String),
}

/// Homelab: read the session's answer `<work>/session/answer.json`, check
/// it against the manifest and the schema, then file each note. The whole
/// answer is checked before anything is filed: an answer that is missing,
/// too large, not the schema, does not name every copied note exactly once,
/// or has a task that fails its checks is [`AnswerInvalid`] and nothing is
/// filed. A note that changed since it was copied is not filed in this run.
pub async fn apply(db: &SqlitePool, dir: &Path, work: &Path, now: DateTime<Utc>, zone: chrono_tz::Tz) -> Result<Applied> {
    let manifest_bytes = read_bounded(&work.join(MANIFEST_FILE), MAX_MANIFEST_BYTES)
        .with_context(|| format!("reading {}", work.join(MANIFEST_FILE).display()))?
        .context("the manifest is too large")?;
    let taken: Taken = serde_json::from_slice(&manifest_bytes).context("reading the manifest")?;
    let answer_path = work.join(SESSION_DIR).join(ANSWER_FILE);
    let invalid = |why: String| anyhow::Error::from(AnswerInvalid(why));
    let answer_bytes = match read_bounded(&answer_path, MAX_ANSWER_BYTES) {
        Ok(Some(bytes)) => bytes,
        Ok(None) => return Err(invalid(format!("the answer file is larger than {MAX_ANSWER_BYTES} bytes"))),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Err(invalid("the session ended without writing its answer file".into()));
        }
        Err(e) => return Err(invalid(format!("the answer file cannot be read: {e}"))),
    };
    let answer: Answer = serde_json::from_slice(&answer_bytes).map_err(|e| invalid(format!("not the answer's schema: {e}")))?;
    let by_copy: BTreeMap<&str, &TakenNote> = taken.notes.iter().map(|n| (n.copy.as_str(), n)).collect();
    let mut plans: BTreeMap<String, Plan> = BTreeMap::new();
    let mut errors = Vec::new();
    let categories = categories(db).await?;
    for note in answer.notes {
        if !by_copy.contains_key(note.note.as_str()) {
            errors.push(format!("{:?} is not one of the copied notes", note.note));
            continue;
        }
        if plans.contains_key(&note.note) {
            errors.push(format!("{} is answered twice", note.note));
            continue;
        }
        let plan = match (note.items, note.cannot_file) {
            (Some(items), None) => match prepare(&categories, items) {
                Ok(prepared) => Plan::Items(prepared),
                Err(e) => {
                    errors.push(format!("{}: {e:#}", note.note));
                    continue;
                }
            },
            (None, Some(reason)) => match check_text(Some(&reason), "cannot_file", MAX_REASON_BYTES) {
                Ok(()) => Plan::Problem(reason),
                Err(e) => {
                    errors.push(format!("{}: {e:#}", note.note));
                    continue;
                }
            },
            _ => {
                errors.push(format!("{}: give exactly one of items and cannot_file", note.note));
                continue;
            }
        };
        plans.insert(note.note, plan);
    }
    for copy in by_copy.keys() {
        if !plans.contains_key(*copy) && !errors.iter().any(|e| e.starts_with(&format!("{copy}:"))) {
            errors.push(format!("{copy} has no answer"));
        }
    }
    if !errors.is_empty() {
        return Err(invalid(errors.join("; ")));
    }
    let mut applied = Applied { notes: Vec::new(), failed: 0 };
    for (copy, plan) in plans {
        let taken_note = by_copy[copy.as_str()];
        let name = taken_note.file.as_str();
        let mut entry = AppliedNote {
            copy: copy.clone(),
            file: name.to_owned(),
            outcome: String::new(),
            ids: Vec::new(),
            moved_to: None,
            error: None,
        };
        let result: Result<()> = async {
            let path = note_path(dir, name)?;
            match plan {
                Plan::Items(items) => {
                    let filed = file_prepared(db, dir, name, &path, &taken_note.sha256, items, now, zone).await?;
                    entry.outcome = if filed.already_filed { "already_filed" } else { "filed" }.into();
                    entry.ids = filed.ids;
                    entry.moved_to = Some(filed.moved_to);
                }
                Plan::Problem(reason) => {
                    let new = problem(db, dir, name, &taken_note.sha256, &reason, now).await?;
                    entry.outcome = if new { "problem" } else { "problem_known" }.into();
                }
            }
            Ok(())
        }
        .await;
        if let Err(e) = result {
            if e.chain().any(|c| c.is::<NoteChanged>()) {
                entry.outcome = "changed".into();
            } else {
                entry.outcome = "failed".into();
                applied.failed += 1;
            }
            entry.error = Some(format!("{e:#}"));
        }
        applied.notes.push(entry);
    }
    Ok(applied)
}
