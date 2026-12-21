//! Offline notes (ADR-051, "Offline notes and the filing job").
//!
//! The notes folder is a visible folder of the vault (`2-Daily-Notes/_needs-me/`)
//! that Syncthing carries between the Mac and the homelab. Each markdown
//! note in it holds one or more tasks for the list, written by a person in
//! Obsidian or by `nucleus needs-me add` on the Mac while the homelab is not
//! reachable ([`write`]).
//!
//! On the homelab the filing job files them. Its first step for each note
//! is to take it ([`take`]): one rename moves the note out of the vault into
//! a folder of its own under `notes-taken/` next to the database (outside
//! the vault, not synced). The job chooses that folder's name, the take id
//! (`<UTC time>-<8 hex digits>`). From then on nothing else writes the
//! note, so every later step reads the same bytes:
//!
//! 1. the session reads a copy of the taken note and proposes its tasks or
//!    the reason it cannot be read as a task, in one answer file;
//! 2. [`apply`] checks the answer and adds the tasks in one transaction,
//!    each with the source [`SOURCE`] and the key `<take id>#<position>`;
//! 3. the job writes the archived note into the vault's `filed/<YYYY-MM>/`
//!    folder as a new file named by the take id (`<name> [<take id>].md`,
//!    never replacing a file) and deletes the taken note.
//!
//! The folder of taken notes must be on the notes folder's file system, so
//! that a take is one rename; the job refuses to take anything otherwise.
//!
//! A run that stops at any point leaves the taken note; the next run
//! continues from it: with its keys on the list it only writes the archive
//! (a file of the archive's name that carries the take's line is the
//! archive, so a second run writes no second archive) and deletes the taken
//! note; without them the note goes to the session again. A note edited or
//! written again in the vault after it was taken is a new note for a later
//! run.
//!
//! A note written by the Mac carries in its file name the operation id of
//! the add it holds (`<title> (op <id>).md`), and the Mac creates it only
//! under that name, so the same add written twice is one note. When the
//! same add reached the list online before its note is filed, and the note
//! still holds exactly that add ([`parse_written`]), the filing adds nothing
//! for that note and records why. The name never makes the filing attach a
//! note to an existing task or record an operation.
//!
//! The notes are the only offline input. Nothing else is kept on the Mac:
//! no queue, no record of an unanswered change.
use super::files::{self, read_bounded};
use super::{add_in, problems, NewItem, Refused};
use anyhow::{ensure, Context, Result};
use chrono::{DateTime, NaiveDate, NaiveDateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::json;
use sha2::{Digest as _, Sha256};
use sqlx::{SqliteConnection, SqlitePool};
use std::collections::BTreeMap;
use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

/// The source of every task filed from a note.
pub const SOURCE: &str = "offline-note";

/// The sub-folder that receives filed notes, by month.
pub const FILED: &str = "filed";

/// The label of the block of notes on the Mac.
pub const NOTES_LABEL: &str = "offline notes, not yet on the list";

/// A note changed less than this long ago may still be written or synced;
/// the filing job leaves it for a later run.
pub const SETTLE: Duration = Duration::from_secs(120);

/// The largest note the filing job reads. A larger note in the notes folder
/// is not taken: it gets a problem record and stays there.
pub const MAX_NOTE_BYTES: u64 = 64 * 1024;

/// The longest note name the filing job takes, in bytes. The archive name
/// adds ` [<take id>]` (28 bytes), so every name the job makes stays within
/// Linux's 255-byte limit.
pub const MAX_NAME_BYTES: usize = 227;

/// The longest name of a note the Mac writes, in bytes.
pub const MAX_WRITTEN_NAME_BYTES: usize = 200;

/// The most tasks one note gives.
pub const MAX_ITEMS: usize = 20;

const MAX_DESCRIPTION_BYTES: usize = 4000;
const MAX_REASON_BYTES: usize = 1000;
const MAX_URL_BYTES: usize = 2000;
const MAX_ANSWER_BYTES: u64 = 512 * 1024;
const MAX_MANIFEST_BYTES: u64 = 4 * 1024 * 1024;

/// The folder of taken notes, next to the database.
pub const TAKEN_DIR: &str = "notes-taken";

/// The filing lock, next to the database: the filing job's script holds it
/// for a whole run, `note file` and `restore` take it.
pub const LOCK_FILE: &str = "notes-taken.lock";

/// The line of an archived note that names its take id.
const TAKE_MARK: &str = "needs-me-take:";

/// The part of a note name written by the Mac before the operation id.
const OP_OPEN: &str = " (op ";

/// The session folder inside the job's working folder, and its parts.
pub const SESSION_DIR: &str = "session";
pub const COPIES_DIR: &str = "notes";
pub const ANSWER_FILE: &str = "answer.json";
pub const MANIFEST_FILE: &str = "manifest.json";

/// The note changed after it was read, or is gone: it is not filed now.
#[derive(Debug, thiserror::Error)]
#[error("the note {0} changed after it was read, or it is gone; it is not filed now")]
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
    /// The folder's own note, which explains the folder: never filed, moved
    /// or deleted. More than one is reported (`Waiting::folder_notes`).
    FolderNote,
    /// Anything else (temporary and hidden files, other files): left alone.
    Other,
}

/// Classify a file name of the notes folder named `folder` (the last
/// component of its path, `_needs-me`). The folder's own note is `README.md`,
/// `index.md`, or a name whose last word is `index` and that holds every
/// word of the folder's name (`Needs me index.md`;
/// [`crate::vault::list_note::is_list_note_of`]). `Stock index.md` is a note.
pub fn classify(folder: &str, name: &OsStr) -> Kind {
    let Some(name) = name.to_str() else { return Kind::Other };
    let lower = name.to_lowercase();
    if name.starts_with('.') || name.starts_with('~') || lower.ends_with(".tmp") {
        return Kind::Other;
    }
    if !name.contains(".sync-conflict-") && crate::vault::list_note::is_list_note_of(folder, name) {
        return Kind::FolderNote;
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

/// The name of the notes folder `dir` (its last component).
fn folder_name(dir: &Path) -> &str {
    dir.file_name().and_then(OsStr::to_str).unwrap_or("")
}

/// The text that says why two or more folder notes are not filed.
fn folder_notes_text(names: &[String]) -> String {
    format!(
        "{} all look like this folder's own note, so none of them is filed. Keep one of them in this folder and move the others out.",
        names.join(", ")
    )
}

/// The notes, conflict copies and folder notes directly in `dir` (not in
/// sub-folders), by name. A folder that does not exist has none.
pub fn scan(dir: &Path) -> Result<Vec<Found>> {
    let entries = match std::fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(e).with_context(|| format!("reading {}", dir.display())),
    };
    let folder = folder_name(dir);
    let mut found = Vec::new();
    for entry in entries {
        let entry = entry?;
        let kind = classify(folder, &entry.file_name());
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

/// The Mac's block: every note and conflict copy in `dir`, and the folder's
/// own notes when there is more than one (none of them is filed). Reads
/// only, and at most [`MAX_NOTE_BYTES`] of each note.
pub fn block(dir: &Path) -> NotesBlock {
    let mut block = NotesBlock { label: NOTES_LABEL.into(), folder: dir.display().to_string(), ..Default::default() };
    match scan(dir) {
        Ok(found) => {
            let folder_notes: Vec<String> =
                found.iter().filter(|n| n.kind == Kind::FolderNote).map(|n| n.name.clone()).collect();
            for note in found {
                if note.kind == Kind::FolderNote && folder_notes.len() < 2 {
                    continue;
                }
                let (text, mut remark) = match read_bounded(&note.path, MAX_NOTE_BYTES) {
                    Ok(Some(bytes)) => (String::from_utf8_lossy(&bytes).into_owned(), None),
                    Ok(None) => (String::new(), Some(too_large_text())),
                    Err(_) => (String::new(), None),
                };
                if note.kind == Kind::ConflictCopy {
                    remark = Some("A Syncthing conflict copy; it is not filed. Merge it into the note it copies, or rename it to file it as its own note.".to_owned());
                } else if note.kind == Kind::FolderNote {
                    remark = Some(folder_notes_text(&folder_notes));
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

/// An operation id that a note name can carry: 1 to 100 letters, digits
/// and `-` (the Mac's ids are a UUID or `add-` and 40 hex digits).
fn is_name_op_id(id: &str) -> bool {
    !id.is_empty() && id.len() <= 100 && id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
}

/// The part of a note name that carries the operation id `op_id`.
fn op_mark(op_id: &str) -> String {
    format!("{OP_OPEN}{op_id})")
}

/// The operation id a note's file name carries: a name that ends with
/// ` (op <id>).md` (an archived note has ` [<take id>]` after it).
pub fn op_in_name(name: &str) -> Option<&str> {
    let stem = name.strip_suffix(".md")?;
    let (_, rest) = stem.rsplit_once(OP_OPEN)?;
    let id = rest.split_once(')').map(|(id, _)| id)?;
    is_name_op_id(id).then_some(id)
}

/// The text of a note for `input`, written by the Mac.
pub fn render(input: &NewItem, now: DateTime<Utc>, zone: chrono_tz::Tz) -> String {
    let local = now.with_timezone(&zone);
    let mut text = format!(
        "---\ncreated: {}\nsource: needs-me-offline\n---\n# {}\n\n- Category: {}\n",
        local.format("%Y-%m-%d"),
        one_line(&input.title),
        one_line(&input.category)
    );
    if let Some(day) = &input.planned_at {
        text.push_str(&format!("- Do on: {day}\n"));
    }
    if let Some(day) = &input.due_at {
        text.push_str(&format!("- Deadline: {day}\n"));
    }
    match input.urgent {
        Some(true) => text.push_str("- Urgent: yes\n"),
        Some(false) => text.push_str("- Urgent: no\n"),
        None => {}
    }
    if let Some(url) = &input.source_url {
        text.push_str(&format!("- Link: {url}\n"));
    }
    text.push_str(&format!("- Source: {}\n", input.source));
    if let Some(key) = &input.source_key {
        text.push_str(&format!("- Source key: {key}\n"));
    }
    if let Some(description) = input.description.as_deref().filter(|d| !d.trim().is_empty()) {
        text.push('\n');
        text.push_str(description);
        text.push('\n');
    }
    text.push_str(&format!(
        "\n{WRITTEN_BY}{} while the homelab was not reachable.\n",
        local.format("%Y-%m-%d %H:%M %:z")
    ));
    text
}

/// The start of the last line of a note the Mac writes.
const WRITTEN_BY: &str = "Written by `needs-me add` on ";

/// The add that a note written by the Mac ([`render`]) holds, read back
/// from its text; `None` when the text does not have that form exactly (a
/// note written or edited by hand).
pub fn parse_written(text: &str) -> Option<NewItem> {
    let rest = text.strip_prefix("---\ncreated: ")?;
    let (_, rest) = rest.split_once('\n')?;
    let rest = rest.strip_prefix("source: needs-me-offline\n---\n# ")?;
    let (title, rest) = rest.split_once('\n')?;
    let mut rest = rest.strip_prefix('\n')?;
    let mut fields: BTreeMap<&str, &str> = BTreeMap::new();
    while let Some(line_rest) = rest.strip_prefix("- ") {
        let (line, after) = line_rest.split_once('\n')?;
        let (field, value) = line.split_once(": ")?;
        if fields.insert(field, value).is_some() {
            return None;
        }
        rest = after;
    }
    let rest = rest.strip_prefix('\n')?;
    let (description, last) = match rest.rfind(&format!("\n\n{WRITTEN_BY}")) {
        Some(at) => (Some(rest[..at].to_owned()), &rest[at + 2..]),
        None => (None, rest),
    };
    let line = last.strip_prefix(WRITTEN_BY)?.strip_suffix('\n')?;
    if line.contains('\n') || !line.ends_with(" while the homelab was not reachable.") {
        return None;
    }
    let mut take = |field: &str| fields.remove(field).map(str::to_owned);
    let urgent = match take("Urgent").as_deref() {
        None => None,
        Some("yes") => Some(true),
        Some("no") => Some(false),
        Some(_) => return None,
    };
    let input = NewItem {
        category: take("Category")?,
        title: title.to_owned(),
        description,
        source: take("Source")?,
        source_key: take("Source key"),
        source_url: take("Link"),
        due_at: take("Deadline"),
        planned_at: take("Do on"),
        urgent,
    };
    fields.is_empty().then_some(input)
}

/// The note of the operation `op_id` in the notes folder `dir` or in its
/// `filed/<YYYY-MM>/` folders, if one exists: a regular file whose name
/// carries the operation id. Reads names only.
pub fn find_written(dir: &Path, op_id: &str) -> Result<Option<PathBuf>> {
    let mark = op_mark(op_id);
    let mut folders = vec![dir.to_owned()];
    match std::fs::read_dir(dir.join(FILED)) {
        Ok(months) => {
            let mut months: Vec<PathBuf> = months
                .filter_map(|m| m.ok())
                .filter(|m| m.file_type().is_ok_and(|t| t.is_dir()))
                .map(|m| m.path())
                .collect();
            months.sort();
            folders.extend(months);
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound || e.kind() == std::io::ErrorKind::NotADirectory => {}
        Err(e) => return Err(e).with_context(|| format!("reading {}", dir.join(FILED).display())),
    }
    for folder in folders {
        let entries = match std::fs::read_dir(&folder) {
            Ok(entries) => entries,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => return Err(e).with_context(|| format!("reading {}", folder.display())),
        };
        for entry in entries {
            let entry = entry?;
            let Some(name) = entry.file_name().to_str().map(str::to_owned) else { continue };
            if name.contains(&mark) && entry.file_type().is_ok_and(|t| t.is_file()) {
                return Ok(Some(entry.path()));
            }
        }
    }
    Ok(None)
}

/// The name of the note the Mac writes for `input` with the operation id
/// `op_id`: the title part, then ` (op <id>).md`, at most
/// [`MAX_WRITTEN_NAME_BYTES`] bytes.
///
/// Syncthing does not copy a file whose name holds a word of the exclusion
/// floor (`password`, `secret`, …; [`crate::vault::exclude::FLOOR`]), so the
/// homelab would never file it. The name therefore leaves out those words of
/// the title; the note's text keeps the whole title.
pub fn written_name(input: &NewItem, op_id: &str) -> String {
    let mark = op_mark(op_id);
    let budget = MAX_WRITTEN_NAME_BYTES.saturating_sub(mark.len() + 3);
    let name = |title: &str| format!("{}{mark}.md", name_part(title, budget));
    let plain = name(&input.title);
    let Ok(floor) = crate::vault::exclude::Exclusions::new(&[], "") else { return plain };
    if !floor.path_excluded(&plain) {
        return plain;
    }
    let kept: Vec<&str> = input
        .title
        .split(|c: char| !c.is_alphanumeric() && c != '-' && c != '_')
        .filter(|word| !floor.path_excluded(word))
        .collect();
    let shorter = name(&kept.join(" "));
    if floor.path_excluded(&shorter) { name("") } else { shorter }
}

/// Mac: write one note for `input` into `dir` with a new operation id of
/// the add (`ops::add_op_id`); see [`write_for`].
pub fn write(dir: &Path, input: &NewItem, now: DateTime<Utc>, zone: chrono_tz::Tz) -> Result<PathBuf> {
    write_for(dir, input, &super::ops::add_op_id(&input.source, input.source_key.as_deref()), now, zone)
}

/// Mac: write one note for the add `input` with the operation id `op_id`
/// into `dir` and return its path. The folder's parent must exist (a
/// mistyped vault path is an error, not a new folder).
///
/// The note's name carries the operation id ([`written_name`]) and is
/// created only when no file has it (never replacing a file). When a note
/// of this operation exists already, in the folder or filed, that note is
/// returned when it has the same name, and the add is refused when it has
/// another name (the same request with another title).
pub fn write_for(dir: &Path, input: &NewItem, op_id: &str, now: DateTime<Utc>, zone: chrono_tz::Tz) -> Result<PathBuf> {
    ensure!(is_name_op_id(op_id), "the operation id {op_id:?} cannot be written into a note name");
    let parent = dir.parent().context("the notes folder has no parent folder")?;
    ensure!(parent.is_dir(), "the folder {} does not exist; check notes_dir in [needs_me]", parent.display());
    std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
    let name = written_name(input, op_id);
    if let Some(existing) = find_written(dir, op_id)? {
        let existing_name = existing.file_name().and_then(OsStr::to_str).unwrap_or_default();
        let stem = name.strip_suffix(".md").unwrap_or(&name);
        // Two titles can give one name (the name leaves words out), so a
        // note that still has the written form is compared by its title too.
        let other_title = std::fs::read_to_string(&existing)
            .ok()
            .and_then(|text| parse_written(&text))
            .is_some_and(|written| written.title != one_line(&input.title));
        if !other_title && (existing_name == name || existing_name.strip_prefix(stem).is_some_and(|rest| rest.ends_with(".md"))) {
            return Ok(existing);
        }
        return Err(Refused(format!(
            "the note {existing_name} of the same request holds a different task; change that note instead"
        ))
        .into());
    }
    match files::write_new(dir, &name, render(input, now, zone).as_bytes(), 0o600) {
        Ok(path) => Ok(path),
        // Another writer of the same operation created it meanwhile.
        Err(e) if is_exists(&e) => Ok(dir.join(&name)),
        Err(e) => Err(e),
    }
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
    /// The SHA-256 of the bytes read now (for `note file` by hand).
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
    /// Notes the next run takes, by name.
    pub notes: Vec<WaitingNote>,
    /// Notes changed in the last [`SETTLE`]; taken by a later run.
    pub settling: usize,
    /// Conflict copies; never filed.
    pub conflict_copies: Vec<String>,
    /// Notes larger than [`MAX_NOTE_BYTES`]; never taken.
    pub too_large: Vec<String>,
    /// Notes whose name is longer than [`MAX_NAME_BYTES`]; never taken.
    pub name_too_long: Vec<String>,
    /// Notes that could not be read (with the reason); not taken.
    pub unreadable: Vec<String>,
    /// The folder's own notes; never taken. More than one gets a problem
    /// record from `take`.
    #[serde(default)]
    pub folder_notes: Vec<String>,
    /// Notes taken by an earlier run and not finished yet
    /// (`<take id>/<name>`); the next run finishes them.
    pub taken: Vec<String>,
}

fn sha256(bytes: &[u8]) -> String {
    Sha256::digest(bytes).iter().map(|b| format!("{b:02x}")).collect()
}

/// The SHA-256 of `bytes`, as `note waiting` reports it.
pub fn digest_of(bytes: &[u8]) -> String {
    sha256(bytes)
}

async fn categories(db: &SqlitePool) -> Result<Vec<String>> {
    Ok(sqlx::query_scalar("SELECT name FROM categories ORDER BY name COLLATE NOCASE").fetch_all(db).await?)
}

/// The folder of taken notes of the database at `db_path`.
pub fn taken_root_for(db_path: &Path) -> PathBuf {
    db_path.parent().unwrap_or(Path::new(".")).join(TAKEN_DIR)
}

/// The filing lock of the database at `db_path`.
pub fn lock_path_for(db_path: &Path) -> PathBuf {
    db_path.parent().unwrap_or(Path::new(".")).join(LOCK_FILE)
}

/// The file of the database `db` is open on.
async fn db_file(db: &SqlitePool) -> Result<PathBuf> {
    let file: String = sqlx::query_scalar("SELECT file FROM pragma_database_list WHERE name = 'main'").fetch_one(db).await?;
    ensure!(!file.is_empty(), "the list has no file; notes cannot be taken");
    Ok(PathBuf::from(file))
}

/// The folder of taken notes of `db`, made private when missing.
async fn taken_root(db: &SqlitePool) -> Result<PathBuf> {
    let root = taken_root_for(&db_file(db).await?);
    files::private_dir(&root)?;
    Ok(root)
}

/// The notes the next run takes: every note in `dir` not changed in the
/// last `settle`, not larger than [`MAX_NOTE_BYTES`], with a name of at most
/// [`MAX_NAME_BYTES`] and readable now. A note that cannot be read is listed
/// apart and does not stop the others. Reads only.
async fn waiting_read(db: &SqlitePool, dir: &Path, now: SystemTime, settle: Duration) -> Result<Waiting> {
    let mut out = Waiting { folder: dir.display().to_string(), categories: categories(db).await?, ..Default::default() };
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
                out.notes.push(WaitingNote {
                    path: found.path.display().to_string(),
                    modified: stamp(found.modified.into()),
                    sha256: sha256(&bytes),
                    bytes: bytes.len() as u64,
                    file: found.name,
                });
            }
            Kind::Note => out.settling += 1,
            Kind::FolderNote => out.folder_notes.push(found.name),
            Kind::Other => {}
        }
    }
    Ok(out)
}

/// The notes to file now and the notes taken and not finished (see
/// `waiting_read`). Reads only.
pub async fn waiting(db: &SqlitePool, dir: &Path, now: SystemTime, settle: Duration) -> Result<Waiting> {
    let mut out = waiting_read(db, dir, now, settle).await?;
    let root = taken_root_for(&db_file(db).await?);
    out.taken = taken_list(&root, false)?.into_iter().map(|t| format!("{}/{}", t.take_id, t.file)).collect();
    Ok(out)
}

/// Check that `name` names a note directly in `dir` that the job may file,
/// and return its path.
fn note_path(dir: &Path, name: &str) -> Result<PathBuf> {
    if name.is_empty() || name.contains('/') || name.contains('\0') || classify(folder_name(dir), OsStr::new(name)) != Kind::Note {
        return Err(Refused(format!("{name:?} is not the file name of a note in the notes folder")).into());
    }
    if name.len() > MAX_NAME_BYTES {
        return Err(Refused(format!("the note name {name:?} is longer than {MAX_NAME_BYTES} bytes")).into());
    }
    Ok(dir.join(name))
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
        Refused("a note gives at least one task; a note without one is answered with cannot_file".into())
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

// ── taking a note ─────────────────────────────────────────────────────────

/// One taken note: `<root>/<take id>/<file>`.
#[derive(Debug, Clone)]
pub struct TakenFile {
    pub take_id: String,
    /// The note's name in the notes folder when it was taken.
    pub file: String,
    pub path: PathBuf,
}

impl TakenFile {
    fn folder(&self) -> &Path {
        self.path.parent().expect("a taken note is in its take folder")
    }
}

fn new_take_id(now: DateTime<Utc>) -> String {
    format!("{}-{}", now.format("%Y%m%dT%H%M%SZ"), &uuid::Uuid::new_v4().simple().to_string()[..8])
}

/// The time a take id was made, from its first part.
fn take_time(take_id: &str) -> Option<DateTime<Utc>> {
    let (time, rest) = take_id.split_once('-')?;
    let hex = rest.len() == 8 && rest.bytes().all(|b| b.is_ascii_hexdigit());
    let time = NaiveDateTime::parse_from_str(time, "%Y%m%dT%H%M%SZ").ok()?;
    hex.then(|| time.and_utc())
}

/// Check that the folder of taken notes `root` is on the file system of the
/// notes folder `dir` (the same device id), so that a take is one rename.
pub(crate) fn check_same_file_system(dir: &Path, root: &Path) -> Result<()> {
    use std::os::unix::fs::MetadataExt;
    let device = |path: &Path| std::fs::metadata(path).map(|m| m.dev()).with_context(|| format!("reading {}", path.display()));
    ensure!(
        device(dir)? == device(root)?,
        "the folder of taken notes {} is on another file system than the notes folder {}; a note is taken only by \
         one rename on one file system, so no note is taken. Keep the database and {TAKEN_DIR}/ on the notes \
         folder's file system",
        root.display(),
        dir.display()
    );
    Ok(())
}

/// Take the note `dir/name`: make the folder `root/<take id>` and move the
/// note into it by one rename (both folders are on one file system,
/// [`check_same_file_system`]). `Ok(None)` when the note is gone.
pub(crate) fn take_note(dir: &Path, root: &Path, name: &str, now: DateTime<Utc>) -> Result<Option<TakenFile>> {
    let source = note_path(dir, name)?;
    let take_id = new_take_id(now);
    let folder = root.join(&take_id);
    std::fs::create_dir(&folder).with_context(|| format!("creating {}", folder.display()))?;
    files::give_mode(&folder, 0o700)?;
    files::sync_dir(root)?;
    let target = folder.join(name);
    let abandon = |folder: &Path| {
        let _ = std::fs::remove_dir(folder);
        let _ = files::sync_dir(root);
    };
    match std::fs::rename(&source, &target) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            abandon(&folder);
            return Ok(None);
        }
        Err(e) => {
            abandon(&folder);
            return Err(e).with_context(|| format!("taking {}", source.display()));
        }
    }
    files::sync_dir(&folder)?;
    files::sync_dir(dir)?;
    Ok(Some(TakenFile { take_id, file: name.to_owned(), path: target }))
}

/// The taken notes in `root`, by take id. With `tidy`, a take folder
/// without a note (a run stopped between making it and moving the note in)
/// is deleted.
fn taken_list(root: &Path, tidy: bool) -> Result<Vec<TakenFile>> {
    let entries = match std::fs::read_dir(root) {
        Ok(entries) => entries,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(e).with_context(|| format!("reading {}", root.display())),
    };
    let mut found = Vec::new();
    for entry in entries {
        let entry = entry?;
        let Some(take_id) = entry.file_name().to_str().map(str::to_owned) else { continue };
        if take_time(&take_id).is_none() || !entry.file_type()?.is_dir() {
            continue;
        }
        let mut names: Vec<String> = std::fs::read_dir(entry.path())?
            .filter_map(|e| e.ok())
            .filter_map(|e| e.file_name().to_str().map(str::to_owned))
            .collect();
        names.sort();
        match names.first() {
            Some(file) => found.push(TakenFile { path: entry.path().join(file), file: file.clone(), take_id }),
            None if tidy => {
                std::fs::remove_dir(entry.path()).with_context(|| format!("deleting {}", entry.path().display()))?;
            }
            None => {}
        }
    }
    found.sort_by(|a, b| a.take_id.cmp(&b.take_id));
    Ok(found)
}

/// Delete a finished taken note and its take folder.
fn remove_taken(taken: &TakenFile) -> Result<()> {
    std::fs::remove_file(&taken.path).with_context(|| format!("deleting {}", taken.path.display()))?;
    std::fs::remove_dir(taken.folder()).with_context(|| format!("deleting {}", taken.folder().display()))?;
    if let Some(root) = taken.folder().parent() {
        files::sync_dir(root)?;
    }
    Ok(())
}

// ── filing a taken note ───────────────────────────────────────────────────

fn key(take_id: &str, position: usize) -> String {
    format!("{take_id}#{position}")
}

/// The ids of the tasks filed from the taken note `take_id`, by position.
async fn filed_ids(conn: &mut SqliteConnection, take_id: &str) -> Result<Vec<String>> {
    let prefix = format!("{take_id}#");
    let rows: Vec<(String, String)> = sqlx::query_as(
        "SELECT id, source_key FROM attention_items WHERE source = ? AND substr(source_key, 1, length(?)) = ?",
    )
    .bind(SOURCE)
    .bind(&prefix)
    .bind(&prefix)
    .fetch_all(&mut *conn)
    .await?;
    let mut by_position: BTreeMap<usize, String> = BTreeMap::new();
    for (id, key) in rows {
        if let Ok(position) = key[prefix.len()..].parse::<usize>() {
            by_position.insert(position, id);
        }
    }
    Ok(by_position.into_values().collect())
}

/// What the filing transaction did.
enum Committed {
    /// The tasks, in the note's order; `earlier` when an earlier run added
    /// them.
    Filed { ids: Vec<String>, earlier: bool },
    /// The note's name carries the id of an add already on the list, and
    /// the note holds that add.
    Skipped { op_id: String },
}

/// Whether the taken note holds the add `op_id` that the operations table
/// records as applied: the add read back from the note's text
/// ([`parse_written`]) has the digest stored for that operation.
async fn holds_applied_add(conn: &mut SqliteConnection, taken: &TakenFile, op_id: &str) -> Result<bool> {
    let stored: Option<(String, String)> = sqlx::query_as("SELECT command, payload_sha256 FROM operations WHERE op_id = ?")
        .bind(op_id)
        .fetch_optional(&mut *conn)
        .await?;
    let Some((command, stored_digest)) = stored else { return Ok(false) };
    if command != "add" {
        return Ok(false);
    }
    let Some(bytes) = read_bounded(&taken.path, MAX_NOTE_BYTES).with_context(|| format!("reading {}", taken.path.display()))? else {
        return Ok(false);
    };
    let Some(input) = std::str::from_utf8(&bytes).ok().and_then(parse_written) else { return Ok(false) };
    Ok(super::ops::digest("add", &super::add_payload(&input)) == stored_digest)
}

/// Add the tasks of a taken note in one transaction, keyed
/// `<take id>#<position>`. Nothing is added when the take id has tasks
/// already (an earlier run committed them), or when the note's original
/// name carries the id of an add the operations table holds and the note
/// holds exactly that add ([`holds_applied_add`]).
async fn commit(db: &SqlitePool, taken: &TakenFile, items: Vec<NewItem>) -> Result<Committed> {
    let mut tx = super::begin_write(db).await?;
    let existing = filed_ids(&mut tx, &taken.take_id).await?;
    if !existing.is_empty() {
        tx.commit().await?;
        return Ok(Committed::Filed { ids: existing, earlier: true });
    }
    if let Some(op_id) = op_in_name(&taken.file) {
        if holds_applied_add(&mut tx, taken, op_id).await? {
            tx.commit().await?;
            return Ok(Committed::Skipped { op_id: op_id.to_owned() });
        }
    }
    ensure!(!items.is_empty(), "the taken note {} has no tasks to add", taken.take_id);
    let mut ids = Vec::new();
    for (index, mut input) in items.into_iter().enumerate() {
        input.source = SOURCE.into();
        input.source_key = Some(key(&taken.take_id, index + 1));
        let item = add_in(&mut tx, input, None).await?;
        sqlx::query(
            "UPDATE attention_events SET detail = json_set(detail, '$.note', json(?))
              WHERE item_id = ? AND event_type = 'created'",
        )
        .bind(json!({"file": taken.file, "take": taken.take_id}).to_string())
        .bind(&item.id)
        .execute(&mut *tx)
        .await?;
        ids.push(item.id);
    }
    tx.commit().await?;
    Ok(Committed::Filed { ids, earlier: false })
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

/// Whether the last 8 KiB of the regular file `path` hold the line `line`.
fn tail_has_line(path: &Path, line: &str) -> Result<bool> {
    use std::io::{Read, Seek, SeekFrom};
    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    let Ok(mut file) = options.open(path) else { return Ok(false) };
    if !file.metadata()?.file_type().is_file() {
        return Ok(false);
    }
    let len = file.metadata()?.len();
    file.seek(SeekFrom::Start(len.saturating_sub(8192)))?;
    let mut tail = Vec::new();
    file.read_to_end(&mut tail)?;
    Ok(String::from_utf8_lossy(&tail).lines().any(|l| l == line))
}

/// The archive's file name of `taken`: `<name without .md> [<take id>].md`.
fn archive_name(taken: &TakenFile) -> String {
    let stem = taken.file.strip_suffix(".md").unwrap_or(&taken.file);
    format!("{stem} [{}].md", taken.take_id)
}

/// Write the archived note of `taken` into `dir/filed/<YYYY-MM>/` (the
/// month of the take) as a new file named [`archive_name`]: the taken
/// note's bytes, then `footer` and the line `needs-me-take: <take id>`. It
/// never replaces a file. When that file exists and ends with this take's
/// line (an earlier run wrote it and stopped before deleting the taken
/// note), it is the archive and nothing is written; when it exists without
/// that line, nothing is written and the taken note stays.
fn archive(dir: &Path, taken: &TakenFile, footer: &str, zone: chrono_tz::Tz) -> Result<PathBuf> {
    let time = take_time(&taken.take_id).context("the take id has no time")?;
    let filed = real_dir(dir, FILED)?;
    let month = real_dir(&filed, &time.with_timezone(&zone).format("%Y-%m").to_string())?;
    let mark = format!("{TAKE_MARK} {}", taken.take_id);
    let meta = std::fs::symlink_metadata(&taken.path).with_context(|| format!("reading {}", taken.path.display()))?;
    ensure!(meta.file_type().is_file(), "{} is not a regular file", taken.path.display());
    let target = month.join(archive_name(taken));
    let other_file = || {
        anyhow::anyhow!("{} exists and is not the archive of the take {}; the taken note stays", target.display(), taken.take_id)
    };
    match std::fs::symlink_metadata(&target) {
        Ok(_) if tail_has_line(&target, &mark)? => return Ok(target),
        Ok(_) => return Err(other_file()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(e).with_context(|| format!("reading {}", target.display())),
    }
    let temp = month.join(format!(".needs-me-archive-{}.tmp", taken.take_id));
    let _ = std::fs::remove_file(&temp);
    let written = (|| {
        use std::io::Write;
        std::fs::copy(&taken.path, &temp).with_context(|| format!("copying {}", taken.path.display()))?;
        files::give_mode(&temp, 0o600)?;
        let ends_with_newline = {
            use std::io::{Read, Seek, SeekFrom};
            let mut file = std::fs::File::open(&temp)?;
            let len = file.metadata()?.len();
            let mut last = [0u8; 1];
            len == 0 || {
                file.seek(SeekFrom::Start(len - 1))?;
                file.read_exact(&mut last)?;
                last[0] == b'\n'
            }
        };
        let mut file = std::fs::OpenOptions::new().append(true).open(&temp)?;
        let mut text = String::new();
        if !ends_with_newline {
            text.push('\n');
        }
        text.push_str(&format!("\n---\n{footer}\n{mark}\n"));
        file.write_all(text.as_bytes())?;
        file.sync_all()?;
        Ok::<_, anyhow::Error>(())
    })();
    if let Err(e) = written {
        let _ = std::fs::remove_file(&temp);
        return Err(e);
    }
    // A hard link creates the name only when no file has it.
    let linked = std::fs::hard_link(&temp, &target);
    let _ = std::fs::remove_file(&temp);
    match linked {
        Ok(()) => {
            files::sync_dir(&month)?;
            Ok(target)
        }
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => Err(other_file()),
        Err(e) => Err(e).with_context(|| format!("naming {}", target.display())),
    }
}

fn local_time(taken: &TakenFile, zone: chrono_tz::Tz) -> String {
    take_time(&taken.take_id)
        .map(|t| t.with_timezone(&zone).format("%Y-%m-%d %H:%M %:z").to_string())
        .unwrap_or_default()
}

/// What happened to one taken note.
#[derive(Debug)]
pub(crate) enum Done {
    Filed { ids: Vec<String>, earlier: bool, archived: PathBuf },
    Skipped { archived: PathBuf },
    NotFiled { archived: PathBuf },
}

/// How a taken note is to be filed.
pub(crate) enum Plan {
    Items(Vec<NewItem>),
    CannotFile(String),
}

/// Record a problem of the taken note `taken` (once per take id and kind).
async fn record_problem(db: &SqlitePool, taken: &TakenFile, kind: &str, reason: &str, archived: Option<&Path>, now: DateTime<Utc>) -> Result<()> {
    let mut detail = json!({"file": taken.file, "take": taken.take_id, "reason": reason});
    if let Some(path) = archived {
        detail["archived"] = json!(path.display().to_string());
    }
    problems::record(db, "note", &format!("{} {kind}", taken.take_id), detail, now).await?;
    Ok(())
}

/// File the taken note `taken` by `plan`, write its archive into the
/// notes folder `dir` and delete it. Each step can run again after a stop
/// (see the module text).
pub(crate) async fn file_taken(db: &SqlitePool, dir: &Path, taken: &TakenFile, plan: Plan, now: DateTime<Utc>, zone: chrono_tz::Tz) -> Result<Done> {
    let done = match plan {
        Plan::Items(items) => match commit(db, taken, items).await? {
            Committed::Filed { ids, earlier } => {
                let footer = format!("Taken on {} and filed on the needs-me list as: {}", local_time(taken, zone), ids.join(", "));
                let archived = archive(dir, taken, &footer, zone)?;
                Done::Filed { ids, earlier, archived }
            }
            Committed::Skipped { op_id } => {
                let reason = format!(
                    "The add with the operation id {op_id} in this note's name was already made online; its task was not added again."
                );
                let archived = archive(dir, taken, &format!("Not filed on the needs-me list. {reason}"), zone)?;
                record_problem(db, taken, "skipped", &reason, Some(&archived), now).await?;
                Done::Skipped { archived }
            }
        },
        Plan::CannotFile(reason) => {
            let archived = archive(dir, taken, &format!("Not filed on the needs-me list: {reason}"), zone)?;
            record_problem(db, taken, "not-filed", &reason, Some(&archived), now).await?;
            Done::NotFiled { archived }
        }
    };
    remove_taken(taken)?;
    Ok(done)
}

/// Finish a taken note whose tasks an earlier run committed: write the
/// archive (or find it) and delete the note.
async fn finish_committed(db: &SqlitePool, dir: &Path, taken: &TakenFile, now: DateTime<Utc>, zone: chrono_tz::Tz) -> Result<Done> {
    file_taken(db, dir, taken, Plan::Items(Vec::new()), now, zone).await
}

/// What filing a note by hand did.
#[derive(Serialize, Deserialize, Debug)]
pub struct Filed {
    pub note: String,
    /// `filed`, `already_filed` or `skipped`.
    pub outcome: String,
    /// The task ids, in the note's order.
    pub ids: Vec<String>,
    /// True when nothing was added now.
    pub already_filed: bool,
    /// The archived note.
    pub moved_to: String,
}

fn as_filed(note: &str, done: Done) -> Filed {
    match done {
        Done::Filed { ids, earlier, archived } => Filed {
            note: note.into(),
            outcome: if earlier { "already_filed" } else { "filed" }.into(),
            ids,
            already_filed: earlier,
            moved_to: archived.display().to_string(),
        },
        Done::Skipped { archived, .. } => Filed {
            note: note.into(),
            outcome: "skipped".into(),
            ids: Vec::new(),
            already_filed: true,
            moved_to: archived.display().to_string(),
        },
        Done::NotFiled { archived } => Filed {
            note: note.into(),
            outcome: "not_filed".into(),
            ids: Vec::new(),
            already_filed: false,
            moved_to: archived.display().to_string(),
        },
    }
}

/// Homelab, by hand: file the note `name` of `dir` with the tasks `items`,
/// read from the note's bytes with the SHA-256 `sha256`. Refused while the
/// filing job or a restore holds the filing lock. The tasks are checked
/// first; then the note must still have those bytes ([`NoteChanged`]
/// otherwise; it stays). It is taken like the job takes it; when the taken
/// bytes differ (it was replaced in the moment between the check and the
/// take), nothing is filed and the filing job files the taken note in its
/// next run.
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
    let db_path = db_file(db).await?;
    let Some(_lock) = files::try_lock(&lock_path_for(&db_path))? else {
        return Err(Refused("the filing job or a restore is running; file the note when it has ended".into()).into());
    };
    match read_bounded(&path, MAX_NOTE_BYTES) {
        Ok(Some(bytes)) if self::sha256(&bytes) == sha256 => {}
        Ok(_) => return Err(NoteChanged(name.into()).into()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Err(NoteChanged(name.into()).into()),
        Err(e) if e.kind() == std::io::ErrorKind::InvalidInput => return Err(Refused(format!("{name}: {e}")).into()),
        Err(e) => return Err(e).with_context(|| format!("reading {}", path.display())),
    }
    let root = taken_root(db).await?;
    check_same_file_system(dir, &root)?;
    let taken = take_note(dir, &root, name, now)?.ok_or_else(|| NoteChanged(name.into()))?;
    match read_bounded(&taken.path, MAX_NOTE_BYTES) {
        Ok(Some(bytes)) if self::sha256(&bytes) == sha256 => {}
        _ => {
            return Err(anyhow::Error::from(NoteChanged(name.into()))
                .context(format!("the note was replaced while it was taken; the filing job files it in its next run ({})", taken.take_id)));
        }
    }
    let done = file_taken(db, dir, &taken, Plan::Items(prepared), now, zone).await?;
    Ok(as_filed(name, done))
}

// ── the job: take, the session's answer, apply ────────────────────────────

/// One taken note copied for the filing session.
#[derive(Serialize, Deserialize, Debug, Clone)]
pub struct TakenNote {
    /// The copy's name in the session's notes folder (`note-<n>.md`).
    pub copy: String,
    /// The take id: the taken note is `notes-taken/<take>/<file>`.
    pub take: String,
    /// The note's name in the notes folder when it was taken.
    pub file: String,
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
    /// The taken notes the session reads now.
    pub notes: Vec<TakenNote>,
    pub settling: usize,
    pub conflict_copies: Vec<String>,
    pub too_large: Vec<String>,
    pub name_too_long: Vec<String>,
    /// Notes in the notes folder, and taken notes, that could not be read.
    pub unreadable: Vec<String>,
    /// Taken notes finished without a session: their tasks were committed
    /// by an earlier run, or the note was larger than [`MAX_NOTE_BYTES`].
    pub finished: Vec<String>,
}

/// Read a taken note for the session. A note larger than
/// [`MAX_NOTE_BYTES`] is finished as not filed; a note that cannot be read
/// stays taken with a problem record (once).
async fn read_taken(
    db: &SqlitePool,
    dir: &Path,
    taken: TakenFile,
    now: DateTime<Utc>,
    zone: chrono_tz::Tz,
    finished: &mut Vec<String>,
    unreadable: &mut Vec<String>,
) -> Result<Option<(TakenFile, Vec<u8>)>> {
    match read_bounded(&taken.path, MAX_NOTE_BYTES) {
        Ok(Some(bytes)) => Ok(Some((taken, bytes))),
        Ok(None) => {
            file_taken(db, dir, &taken, Plan::CannotFile(too_large_text()), now, zone).await?;
            finished.push(taken.file);
            Ok(None)
        }
        Err(e) => {
            let reason = format!("The taken note {} cannot be read ({e}); it is kept for the operator.", taken.path.display());
            record_problem(db, &taken, "unreadable", &reason, None, now).await?;
            unreadable.push(format!("{}/{}: {e}", taken.take_id, taken.file));
            Ok(None)
        }
    }
}

/// Homelab: the filing job's first step, run under the filing lock. It
/// does nothing when the folder of taken notes is on another file system
/// than `dir` ([`check_same_file_system`]).
///
/// 1. Each note an earlier run took is continued: with tasks committed, its
///    archive is written and it is deleted; otherwise it goes to the
///    session again.
/// 2. Each waiting note of `dir` is taken ([`take_note`]); a note too large
///    or with too long a name gets a problem record (once) and stays.
/// 3. Every taken note to read is copied to
///    `<work>/session/notes/note-<n>.md`, and `<work>/manifest.json` names
///    the take of each copy. Earlier copies and an earlier answer are
///    deleted first.
pub async fn take(
    db: &SqlitePool,
    dir: &Path,
    work: &Path,
    now: DateTime<Utc>,
    settle: Duration,
    zone: chrono_tz::Tz,
) -> Result<Taken> {
    ensure!(std::fs::symlink_metadata(work).is_ok_and(|m| m.file_type().is_dir()), "{} is not a folder", work.display());
    let root = taken_root(db).await?;
    check_same_file_system(dir, &root)?;
    let mut finished = Vec::new();
    let mut unreadable = Vec::new();
    let mut to_read: Vec<(TakenFile, Vec<u8>)> = Vec::new();
    for taken in taken_list(&root, true)? {
        let committed = {
            let mut conn = db.acquire().await?;
            !filed_ids(&mut conn, &taken.take_id).await?.is_empty()
        };
        if committed {
            finish_committed(db, dir, &taken, now, zone).await?;
            finished.push(taken.file);
        } else if let Some(pair) = read_taken(db, dir, taken, now, zone, &mut finished, &mut unreadable).await? {
            to_read.push(pair);
        }
    }
    let waiting = waiting_read(db, dir, now.into(), settle).await?;
    for note in &waiting.notes {
        if let Some(taken) = take_note(dir, &root, &note.file, now)? {
            if let Some(pair) = read_taken(db, dir, taken, now, zone, &mut finished, &mut unreadable).await? {
                to_read.push(pair);
            }
        }
    }
    for name in &waiting.too_large {
        problems::record(db, "note", &format!("{name} too large"), json!({"file": name, "reason": too_large_text()}), now)
            .await?;
    }
    if waiting.folder_notes.len() > 1 {
        let subject = format!("folder notes {}", waiting.folder_notes.join(", "));
        let detail = json!({"files": waiting.folder_notes, "reason": folder_notes_text(&waiting.folder_notes)});
        problems::record(db, "note", &subject, detail, now).await?;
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
    for (index, (taken, bytes)) in to_read.iter().enumerate() {
        let copy = format!("note-{}.md", index + 1);
        files::write_new(&copies, &copy, bytes, 0o600)?;
        notes.push(TakenNote { copy, take: taken.take_id.clone(), file: taken.file.clone(), bytes: bytes.len() as u64 });
    }
    unreadable.extend(waiting.unreadable);
    let taken = Taken {
        taken_at: stamp(now),
        today: now.with_timezone(&zone).format("%Y-%m-%d").to_string(),
        folder: dir.display().to_string(),
        session: session.display().to_string(),
        categories: waiting.categories,
        notes,
        settling: waiting.settling,
        conflict_copies: waiting.conflict_copies,
        too_large: waiting.too_large,
        name_too_long: waiting.name_too_long,
        unreadable,
        finished,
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
    pub take: String,
    /// `filed`, `already_filed` (an earlier run added the tasks),
    /// `skipped` (its add was already made online), `not_filed` (the
    /// session could not read it as tasks; a problem record), `gone` (no
    /// taken note under this take any more) or `failed`.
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
    /// Notes whose filing failed; they stay taken for the next run.
    pub failed: usize,
}

/// Homelab: the filing job's last step, run under the filing lock. Read
/// the session's answer `<work>/session/answer.json`, check it against the
/// manifest and the schema, then file each taken note ([`file_taken`]). The
/// whole answer is checked before anything is filed: an answer that is
/// missing, too large, not the schema, does not name every copied note
/// exactly once, or has a task that fails its checks is [`AnswerInvalid`]
/// and nothing is filed; the taken notes stay for the next run.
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
                Ok(()) => Plan::CannotFile(reason),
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
    let root = taken_root(db).await?;
    let mut applied = Applied { notes: Vec::new(), failed: 0 };
    for (copy, plan) in plans {
        let taken_note = by_copy[copy.as_str()];
        let mut entry = AppliedNote {
            copy: copy.clone(),
            file: taken_note.file.clone(),
            take: taken_note.take.clone(),
            outcome: String::new(),
            ids: Vec::new(),
            moved_to: None,
            error: None,
        };
        let path = root.join(&taken_note.take).join(&taken_note.file);
        let valid = take_time(&taken_note.take).is_some() && note_path(dir, &taken_note.file).is_ok();
        if !valid || std::fs::symlink_metadata(&path).is_err() {
            entry.outcome = "gone".into();
            applied.notes.push(entry);
            continue;
        }
        let taken_file = TakenFile { take_id: taken_note.take.clone(), file: taken_note.file.clone(), path };
        match file_taken(db, dir, &taken_file, plan, now, zone).await {
            Ok(done) => {
                let filed = as_filed(&taken_note.file, done);
                entry.outcome = filed.outcome;
                entry.ids = filed.ids;
                entry.moved_to = Some(filed.moved_to);
            }
            Err(e) => {
                entry.outcome = "failed".into();
                entry.error = Some(format!("{e:#}"));
                applied.failed += 1;
            }
        }
        applied.notes.push(entry);
    }
    Ok(applied)
}
