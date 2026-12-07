//! Offline notes (ADR-051, "Offline notes and the filing job").
//!
//! The notes folder is a visible folder of the vault (`0-Inbox/Needs-me/`)
//! that Syncthing carries between the Mac and the homelab. Each markdown
//! note in it holds one or more tasks for the list, written by a person in
//! Obsidian or by `nucleus needs-me add` on the Mac while the homelab is not
//! reachable ([`write`]).
//!
//! On the homelab, the filing job starts one temporary Claude session that
//! reads each waiting note ([`waiting`]) and files it with
//! `needs-me note file` ([`file`]): the tasks are added in one transaction
//! with the source [`SOURCE`] and a source key made of the note's file
//! name, the digest of its text and the task's position, so a second run
//! adds nothing twice; then the created ids are appended to the note and it
//! moves to `filed/<YYYY-MM>/`. A note that cannot be read as tasks stays
//! where it is and gets a problem record ([`problem`]).
//!
//! The notes are the only offline input. Nothing else is kept on the Mac:
//! no queue, no record of an unanswered change.
use super::{add_in, problems, NewItem, Refused};
use anyhow::{ensure, Context, Result};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::json;
use sha2::{Digest as _, Sha256};
use sqlx::SqlitePool;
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

/// What a name in the notes folder is.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Kind {
    /// A note to file.
    Note,
    /// A Syncthing conflict copy: never filed; shown to the operator.
    ConflictCopy,
    /// Anything else (the README, temporary files, other files): left alone.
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
        found.push(Found { name, path: entry.path(), kind, modified: meta.modified()? });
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
    /// Set for a note that the filing job does not file (a conflict copy).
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

/// The Mac's block: every note and conflict copy in `dir`. Reads only.
pub fn block(dir: &Path) -> NotesBlock {
    let mut block = NotesBlock { label: NOTES_LABEL.into(), folder: dir.display().to_string(), ..Default::default() };
    match scan(dir) {
        Ok(found) => {
            for note in found {
                let text = std::fs::read(&note.path).map(|b| String::from_utf8_lossy(&b).into_owned()).unwrap_or_default();
                block.notes.push(NoteEntry {
                    title: title_of(&text, &note.name),
                    modified: stamp(note.modified.into()),
                    note: (note.kind == Kind::ConflictCopy).then(|| {
                        "A Syncthing conflict copy; it is not filed. Merge it into the note it copies, or rename it to file it as its own note.".to_owned()
                    }),
                    file: note.name,
                });
            }
        }
        Err(e) => block.error = Some(format!("the notes folder cannot be read: {e:#}")),
    }
    block
}

/// A part of a file name made from a task's title: letters, digits,
/// spaces, `-` and `_`, at most 60 characters.
fn name_part(title: &str) -> String {
    let kept: String = title
        .chars()
        .map(|c| if c.is_alphanumeric() || c == '-' || c == '_' { c } else { ' ' })
        .collect();
    let words: Vec<&str> = kept.split_whitespace().collect();
    let joined: String = words.join(" ").chars().take(60).collect();
    let joined = joined.trim().to_owned();
    if joined.is_empty() { "task".into() } else { joined }
}

fn one_line(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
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
/// folder). The note never replaces a file. An add with a source key (the
/// dashboard's form sends one per form) whose note is still waiting in
/// `dir` returns that note: the same request sent twice while the homelab
/// is offline gives one note.
pub fn write(dir: &Path, input: &NewItem, now: DateTime<Utc>, zone: chrono_tz::Tz) -> Result<PathBuf> {
    let parent = dir.parent().context("the notes folder has no parent folder")?;
    ensure!(parent.is_dir(), "the folder {} does not exist; check notes_dir in [needs_me]", parent.display());
    std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
    let mark = key_mark(input).unwrap_or_default();
    if !mark.is_empty() {
        let suffix = format!("{mark}.md");
        if let Some(found) = scan(dir)?.into_iter().find(|n| n.kind == Kind::Note && n.name.ends_with(&suffix)) {
            return Ok(found.path);
        }
    }
    let base = format!("{} {}{mark}", now.with_timezone(&zone).format("%Y-%m-%d %H%M%S"), name_part(&input.title));
    let text = render(input, now, zone);
    for n in 1..100 {
        let name = if n == 1 { format!("{base}.md") } else { format!("{base} {n}.md") };
        match super::files::write_new(dir, &name, text.as_bytes(), 0o600) {
            Ok(path) => return Ok(path),
            Err(e) if e.chain().any(|c| {
                c.downcast_ref::<std::io::Error>().is_some_and(|io| io.kind() == std::io::ErrorKind::AlreadyExists)
            }) => continue,
            Err(e) => return Err(e),
        }
    }
    anyhow::bail!("no free note name for {base} in {}", dir.display())
}

/// One task of a note, as the filing session reads it.
#[derive(Deserialize, Serialize, Debug, Clone, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct NoteItem {
    pub category: String,
    pub title: String,
    pub description: Option<String>,
    pub source_url: Option<String>,
    pub due_at: Option<String>,
    pub planned_at: Option<String>,
    pub urgent: Option<bool>,
}

/// A waiting note, for the filing session.
#[derive(Serialize, Debug)]
pub struct WaitingNote {
    pub file: String,
    pub path: String,
    pub modified: String,
}

/// What `needs-me note waiting` prints.
#[derive(Serialize, Debug)]
pub struct Waiting {
    /// The notes folder.
    pub folder: String,
    /// The list's categories; a note's task must use one of them.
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
}

/// The problem subject of a note's text.
fn problem_subject(name: &str, bytes: &[u8]) -> String {
    format!("{name} {}", &sha256(bytes)[..16])
}

/// The notes to file now: every note in `dir` not changed in the last
/// `settle` and without a problem record for its current text.
pub async fn waiting(db: &SqlitePool, dir: &Path, now: SystemTime, settle: Duration) -> Result<Waiting> {
    let categories = sqlx::query_scalar("SELECT name FROM categories ORDER BY name COLLATE NOCASE").fetch_all(db).await?;
    let mut out = Waiting {
        folder: dir.display().to_string(),
        categories,
        notes: Vec::new(),
        settling: 0,
        with_problem: Vec::new(),
        conflict_copies: Vec::new(),
    };
    for found in scan(dir)? {
        match found.kind {
            Kind::ConflictCopy => out.conflict_copies.push(found.name),
            Kind::Note if now.duration_since(found.modified).is_ok_and(|age| age >= settle) => {
                let bytes = match std::fs::read(&found.path) {
                    Ok(bytes) => bytes,
                    // Gone since the listing (Syncthing moved it).
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
                    Err(e) => return Err(e).with_context(|| format!("reading {}", found.path.display())),
                };
                let recorded: Option<String> =
                    sqlx::query_scalar("SELECT id FROM problems WHERE kind = 'note' AND subject = ?")
                        .bind(problem_subject(&found.name, &bytes))
                        .fetch_optional(db)
                        .await?;
                if recorded.is_some() {
                    out.with_problem.push(found.name);
                    continue;
                }
                out.notes.push(WaitingNote {
                    path: found.path.display().to_string(),
                    modified: stamp(found.modified.into()),
                    file: found.name,
                })
            }
            Kind::Note => out.settling += 1,
            Kind::Other => {}
        }
    }
    Ok(out)
}

/// The note `name` directly in `dir`, refused when the name is not a note
/// of that folder.
fn note_path(dir: &Path, name: &str) -> Result<PathBuf> {
    if name.is_empty() || name.contains('/') || name.contains('\0') || classify(OsStr::new(name)) != Kind::Note {
        return Err(Refused(format!("{name:?} is not the file name of a note in the notes folder")).into());
    }
    let path = dir.join(name);
    let meta = std::fs::symlink_metadata(&path).map_err(|e| Refused(format!("{name}: {e}")))?;
    if !meta.file_type().is_file() {
        return Err(Refused(format!("{name} is not a regular file")).into());
    }
    Ok(path)
}

fn sha256(bytes: &[u8]) -> String {
    Sha256::digest(bytes).iter().map(|b| format!("{b:02x}")).collect()
}

/// The start of every source key of the tasks of one note text.
fn key_prefix(name: &str, bytes: &[u8]) -> String {
    format!("{name}#{}#", &sha256(bytes)[..16])
}

/// What filing a note did.
#[derive(Serialize, Debug)]
pub struct Filed {
    pub note: String,
    /// The task ids, in the note's order.
    pub ids: Vec<String>,
    /// True when an earlier run had added the tasks and stopped before the
    /// note was moved; nothing was added now.
    pub already_filed: bool,
    /// The note's new path.
    pub moved_to: String,
}

/// Homelab: file the note `name` of `dir` with `items` (the tasks the
/// filing session read from it, in order). The tasks are added in one
/// transaction, each with the source [`SOURCE`] and the source key
/// `<name>#<digest of the note's text>#<position>`. When tasks with that
/// key prefix exist, an earlier run filed them and stopped before the move:
/// nothing is added and `items` are not used. Then the ids are appended to
/// the note and it moves to `filed/<YYYY-MM>/`.
pub async fn file(
    db: &SqlitePool,
    dir: &Path,
    name: &str,
    items: Vec<NoteItem>,
    now: DateTime<Utc>,
    zone: chrono_tz::Tz,
) -> Result<Filed> {
    let path = note_path(dir, name)?;
    let bytes = std::fs::read(&path).with_context(|| format!("reading {}", path.display()))?;
    let prefix = key_prefix(name, &bytes);
    let mut tx = super::begin_write(db).await?;
    let existing: Vec<String> = sqlx::query_scalar(
        "SELECT id FROM attention_items WHERE source = ? AND substr(source_key, 1, length(?)) = ?
         ORDER BY CAST(substr(source_key, length(?) + 1) AS INTEGER), id",
    )
    .bind(SOURCE)
    .bind(&prefix)
    .bind(&prefix)
    .bind(&prefix)
    .fetch_all(&mut *tx)
    .await?;
    let already_filed = !existing.is_empty();
    let ids = if already_filed {
        existing
    } else {
        if items.is_empty() {
            return Err(Refused(
                "a note gives at least one task; record a problem for a note without one (`needs-me note problem`)".into(),
            )
            .into());
        }
        let mut ids = Vec::new();
        for (position, item) in items.into_iter().enumerate() {
            let input = NewItem {
                category: item.category,
                title: item.title,
                description: item.description,
                source: SOURCE.into(),
                source_key: Some(format!("{prefix}{}", position + 1)),
                source_url: item.source_url,
                due_at: item.due_at,
                planned_at: item.planned_at,
                urgent: item.urgent,
            };
            let filed = add_in(&mut tx, input, None)
                .await
                .with_context(|| format!("task {} of the note", position + 1))?;
            ids.push(filed.id);
        }
        ids
    };
    tx.commit().await?;
    let moved_to = move_filed(dir, name, &path, &bytes, &ids, now, zone)?;
    Ok(Filed { note: name.into(), ids, already_filed, moved_to: moved_to.display().to_string() })
}

/// Append the ids to the note's text, write it as a new file in
/// `filed/<YYYY-MM>/` (never replacing one), then delete the original.
fn move_filed(
    dir: &Path,
    name: &str,
    path: &Path,
    bytes: &[u8],
    ids: &[String],
    now: DateTime<Utc>,
    zone: chrono_tz::Tz,
) -> Result<PathBuf> {
    let local = now.with_timezone(&zone);
    let target_dir = dir.join(FILED).join(local.format("%Y-%m").to_string());
    std::fs::create_dir_all(&target_dir).with_context(|| format!("creating {}", target_dir.display()))?;
    let mut text = bytes.to_vec();
    if !text.ends_with(b"\n") {
        text.push(b'\n');
    }
    text.extend_from_slice(
        format!(
            "\n---\nFiled on the needs-me list on {} as: {}\n",
            local.format("%Y-%m-%d %H:%M %:z"),
            ids.join(", ")
        )
        .as_bytes(),
    );
    let stem = name.strip_suffix(".md").unwrap_or(name);
    let mut written = None;
    for n in 1..100 {
        let candidate = if n == 1 { name.to_owned() } else { format!("{stem} {n}.md") };
        match super::files::write_new(&target_dir, &candidate, &text, 0o600) {
            Ok(target) => {
                written = Some(target);
                break;
            }
            Err(e) if e.chain().any(|c| {
                c.downcast_ref::<std::io::Error>().is_some_and(|io| io.kind() == std::io::ErrorKind::AlreadyExists)
            }) => continue,
            Err(e) => return Err(e),
        }
    }
    let target = written.with_context(|| format!("no free name for {name} in {}", target_dir.display()))?;
    match std::fs::remove_file(path) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(e).with_context(|| format!("deleting {} after filing it", path.display())),
    }
    super::files::sync_dir(dir)?;
    Ok(target)
}

/// Homelab: record that the note `name` cannot be read as tasks. The note
/// stays where it is, and [`waiting`] leaves it out until its text changes.
/// One record per note text: the same note unchanged is recorded once.
/// Returns whether the record is new (false: it was recorded before).
pub async fn problem(db: &SqlitePool, dir: &Path, name: &str, reason: &str, now: DateTime<Utc>) -> Result<bool> {
    let path = note_path(dir, name)?;
    let bytes = std::fs::read(&path).with_context(|| format!("reading {}", path.display()))?;
    let digest = sha256(&bytes);
    problems::record(
        db,
        "note",
        &problem_subject(name, &bytes),
        json!({"file": name, "reason": reason, "sha256": digest}),
        now,
    )
    .await
}
