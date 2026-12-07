//! The list on the homelab, used from the Mac (ADR-051, "One list on the
//! homelab").
//!
//! With `[needs_me] mode = "remote"` in `nucleus.toml`, every reader and
//! writer of the list on the Mac goes through [`Remote`]: it runs the
//! standalone `needs-me` program on the homelab over SSH. The local
//! `memory/attention.db` is not opened in this mode.
//!
//! Every change carries an operation id the Mac made (`ops`). A change has
//! one of three outcomes, each with its own message:
//!
//! - **made**: the homelab answered for that operation id;
//! - **not made**: SSH could not reach the homelab before the program ran
//!   ([`Offline`]), the program reported an error and committed nothing
//!   ([`NotMade`]), or the list's rules refused the change
//!   ([`RefusedThere`]);
//! - **not confirmed** ([`NotConfirmed`]): the change was sent and no
//!   answer came. Inside the same command the Mac asks the homelab about
//!   the id (`op status`, which writes nothing) and, when the homelab has
//!   no record of it, sends the change once more with the same id (a repeat
//!   is harmless: the homelab applies an id once). When that gets no answer
//!   either, the command says the change is not confirmed, when it was
//!   sent, and the time of the copy of the list on this machine: only a
//!   read answered by the homelab shows whether it was made. The Mac keeps
//!   no record of it.
//!
//! When SSH cannot reach the homelab, an add is written as one markdown
//! note into the vault's notes folder
//! (`super::notes`); the homelab's filing job adds it later. Edit, done,
//! delete and every other change are refused. A read comes from the
//! snapshot the homelab publishes into the sync folder, opened read-only,
//! and says so with its `origin`. Every read lists the notes waiting in the
//! notes folder in a separate block, never merged into the list.
use super::notes::{self, NotesBlock};
use super::snapshot::SyncDir;
use super::{check_new, holidays, history_in, listing_in, series, AttentionHistory, Item, Listing, NewItem};
use anyhow::{bail, ensure, Context, Result};
use chrono::{NaiveDate, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

#[derive(Deserialize, Clone, Copy, PartialEq, Eq, Debug)]
#[serde(rename_all = "lowercase")]
pub enum Mode {
    /// The list is `memory/attention.db` of this workspace.
    Local,
    /// The list is on the homelab, reached over SSH.
    Remote,
}

/// The longest allowed call deadline. FreeDesk stops a read after 8 s.
pub const MAX_CALL_SECS: u64 = 7;

/// The whole time a read may take, the snapshot included. FreeDesk stops a
/// read after 8 s.
pub const READ_BUDGET: Duration = Duration::from_secs(7);

/// The part of [`READ_BUDGET`] kept for the snapshot and the notes folder
/// when the homelab does not answer: the SSH call of a read gets at most
/// the rest.
pub const SNAPSHOT_RESERVE: Duration = Duration::from_secs(2);

/// The whole time a change may take, the question about an unanswered
/// change and its repeat included. FreeDesk stops a write after 10 s.
pub const WRITE_BUDGET: Duration = Duration::from_secs(9);

/// `[needs_me]` of `nucleus.toml`.
#[derive(Deserialize, Clone, Debug)]
#[serde(deny_unknown_fields)]
pub struct Section {
    /// Required when the table exists: a table without it is an error, so a
    /// half-written table never selects the local file by default.
    pub mode: Mode,
    /// SSH host name or alias of the homelab.
    pub ssh_host: Option<String>,
    /// The account the program runs as there, through `runuser` (empty:
    /// the SSH login account).
    #[serde(default)]
    pub run_as: String,
    /// Absolute path of the program on the homelab.
    pub program: Option<String>,
    /// Absolute path of the hidden sync folder on this machine
    /// (`<vault>/.needs-me`); it holds the homelab's snapshot.
    pub sync_dir: Option<PathBuf>,
    /// Absolute path of the notes folder on this machine. Default: the
    /// folder `0-Inbox/Needs-me` of the vault that holds `sync_dir`.
    #[serde(default)]
    pub notes_dir: Option<PathBuf>,
    #[serde(default = "default_connect")]
    pub connect_timeout_secs: u64,
    /// The deadline of one call, connection included (2 to 7 seconds).
    #[serde(default = "default_call")]
    pub call_timeout_secs: u64,
    /// The SSH client. Default `ssh`.
    #[serde(default = "default_ssh")]
    pub ssh_program: String,
}

impl Section {
    /// The section of a file without `[needs_me]`.
    pub fn local() -> Self {
        Self {
            mode: Mode::Local,
            ssh_host: None,
            run_as: String::new(),
            program: None,
            sync_dir: None,
            notes_dir: None,
            connect_timeout_secs: default_connect(),
            call_timeout_secs: default_call(),
            ssh_program: default_ssh(),
        }
    }
}

fn default_connect() -> u64 {
    3
}
fn default_call() -> u64 {
    6
}
fn default_ssh() -> String {
    "ssh".into()
}

/// The vault folder for offline notes, relative to the vault.
pub const NOTES_FOLDER: &str = "0-Inbox/Needs-me";

/// Read `[needs_me]` from `<workspace>/nucleus.toml` on its own. A file or
/// table that does not exist means local mode. A file that does not parse
/// is an error: the mode cannot be known, so the list is not used until the
/// file parses (no spelling of the table's name can then select the old
/// local file by mistake). A table without `mode` is an error.
pub fn load_section(workspace: &Path) -> Result<Section> {
    #[derive(Deserialize)]
    struct Partial {
        needs_me: Option<Section>,
    }
    let path = workspace.join("nucleus.toml");
    let text = match std::fs::read_to_string(&path) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Section::local()),
        Err(e) => return Err(e).with_context(|| format!("reading {}", path.display())),
    };
    let partial: Partial = toml::from_str(&text).with_context(|| {
        format!(
            "parsing {}: its needs_me settings decide where the list is, so the list is not used until the file parses",
            path.display()
        )
    })?;
    Ok(partial.needs_me.unwrap_or_else(Section::local))
}

/// SSH could not reach the homelab before the program ran; the change was
/// not made.
#[derive(Debug, thiserror::Error)]
#[error("The homelab is not reachable ({0}). The change was not made: only new tasks can be added while the homelab is offline. Do it again when the homelab is back.")]
pub struct Offline(pub String);

/// The homelab program ran and reported an error; its transaction did not
/// commit.
#[derive(Debug, thiserror::Error)]
#[error("The homelab could not make the change ({0}). The change was not made.")]
pub struct NotMade(pub String);

/// The list's rules on the homelab refused the change.
#[derive(Debug, thiserror::Error)]
#[error("The homelab refused the change: {0}")]
pub struct RefusedThere(pub String);

/// The change was sent and no answer came, also to the question about it
/// and to its repeat. Nothing is recorded on the Mac. The message names the
/// time the change was sent and the time of the copy of the list on this
/// machine: a copy made before the change cannot show whether it was made,
/// only a read answered by the homelab can.
#[derive(Debug)]
pub struct NotConfirmed {
    pub why: String,
    /// When the change was sent (RFC 3339).
    pub sent_at: String,
    /// When the homelab made the copy of the list on this machine, if
    /// there is a usable copy.
    pub copy_taken_at: Option<String>,
}

impl std::fmt::Display for NotConfirmed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "The homelab did not answer ({}). It is not confirmed whether the change was made; it was sent at {}. ",
            self.why, self.sent_at
        )?;
        match &self.copy_taken_at {
            Some(taken_at) if taken_at.as_str() < self.sent_at.as_str() => write!(
                f,
                "The copy of the list on this machine is from {taken_at}, before the change was sent, so it cannot show whether the change was made. "
            )?,
            Some(taken_at) => write!(
                f,
                "The copy of the list on this machine is from {taken_at}; a change the homelab made after that time is not in it. "
            )?,
            None => write!(f, "There is no copy of the list on this machine. ")?,
        }
        write!(
            f,
            "Read the list again when the homelab answers (its origin is then the homelab), and do the change again only if it is not there."
        )
    }
}

impl std::error::Error for NotConfirmed {}

/// Where a read came from.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, ts_rs::TS)]
#[ts(export, rename = "LedgerOrigin")]
pub struct Origin {
    /// `homelab`, `snapshot`, or `unavailable` (no answer and no usable
    /// copy: the list cannot be shown).
    pub source: String,
    /// For `snapshot`: when the homelab made the copy.
    #[ts(optional)]
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub taken_at: Option<String>,
    /// For `snapshot` and `unavailable`: one sentence for the operator.
    #[ts(optional)]
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
}

impl Origin {
    fn homelab() -> Self {
        Self { source: "homelab".into(), taken_at: None, note: None }
    }
}

/// What the program prints with `--envelope` (always exit 0).
#[derive(Serialize, Deserialize, Debug, Default)]
pub struct Reply {
    /// Always 1; marks the reply format.
    pub needs_me_reply: u32,
    /// `ok`, `refused` (the list's rules refused the input) or `error` (the
    /// program failed; nothing was committed).
    pub status: String,
    #[serde(default)]
    pub result: Value,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    /// For `refused`: `unknown_category`, `operation_reused` or `rules`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub refusal: Option<String>,
    /// For a change: the operation id the homelab answered for.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub op_id: Option<String>,
}

/// The result of one SSH call.
#[derive(Debug)]
pub enum Call {
    /// The program answered `ok`.
    Done(Reply),
    /// The program ran and the list's rules refused the input.
    Refused { message: String, kind: Option<String> },
    /// The program did not run: SSH could not start or reach the homelab,
    /// or the program is missing there.
    NotRun(String),
    /// The program ran and reported an error; nothing was committed.
    Failed(String),
    /// Sent, and no usable answer: the deadline passed, the connection
    /// broke, or the output is not a reply.
    Unknown(String),
}

/// The start of the lines that SSH prints only when it fails before the
/// remote command starts (name resolution, connection, host key, key
/// exchange).
const BEFORE_SESSION: &[&str] = &[
    "ssh: Could not resolve hostname",
    "ssh: connect to host ",
    "Host key verification failed.",
    "kex_exchange_identification:",
    "Connection timed out during banner exchange",
];

/// The start of lines that SSH prints only after the session started.
const IN_SESSION: &[&str] = &["channel ", "Connection to ", "Shared connection to ", "client_loop:"];

/// Whether SSH's error output proves that the remote command never started:
/// some line is one of [`BEFORE_SESSION`] (or an authentication refusal,
/// `<user>@<host>: Permission denied (<methods>).`) and no line is one of
/// [`IN_SESSION`]. Words like "Connection refused" inside other lines (a
/// forwarded channel's error) prove nothing.
fn before_session(stderr: &str) -> bool {
    let lines: Vec<&str> = stderr.lines().map(str::trim).filter(|l| !l.is_empty()).collect();
    let refused_login = |l: &&str| {
        l.split_once(": Permission denied (").is_some_and(|(who, rest)| !who.contains(' ') && rest.ends_with(")."))
    };
    let started = lines.iter().any(|l| IN_SESSION.iter().any(|m| l.starts_with(m)));
    let before = lines.iter().any(|l| BEFORE_SESSION.iter().any(|m| l.starts_with(m)) || refused_login(l));
    before && !started
}

/// Classify an SSH exit that is not 0. Exit 255 is SSH's own error: only
/// [`before_session`] proves that the program did not run. 126 and 127
/// mean the program could not be started there.
fn failed_exit(code: Option<i32>, stderr: &str) -> Call {
    let last = stderr.lines().rev().find(|l| !l.trim().is_empty()).unwrap_or("").trim().to_owned();
    let why = if last.is_empty() { format!("ssh exit {code:?}") } else { last };
    match code {
        Some(255) if before_session(stderr) => Call::NotRun(why),
        Some(126 | 127) => Call::NotRun(why),
        _ => Call::Unknown(why),
    }
}

/// A read that has the same meaning on the homelab and on the snapshot.
#[derive(Debug, Clone)]
pub enum Read {
    List { history: bool },
    History { id: String },
    SeriesList,
    HolidayList { calendars: Vec<String>, from: NaiveDate, to: NaiveDate },
}

impl Read {
    fn args(&self) -> Vec<String> {
        match self {
            Read::List { history } => {
                let mut args = vec!["list".to_owned()];
                if *history {
                    args.push("--history".into());
                }
                args
            }
            Read::History { id } => vec!["history".into(), id.clone()],
            Read::SeriesList => vec!["series".into(), "list".into()],
            Read::HolidayList { calendars, from, to } => vec![
                "holiday".into(),
                "list".into(),
                "--calendars".into(),
                calendars.join(","),
                "--from".into(),
                from.to_string(),
                "--to".into(),
                to.to_string(),
            ],
        }
    }

    /// Run the read on a ledger (the homelab program, or the snapshot).
    pub async fn run(&self, db: &sqlx::SqlitePool) -> Result<Value> {
        self.run_in(&mut *db.acquire().await?).await
    }

    /// Run the read on one connection.
    pub async fn run_in(&self, conn: &mut sqlx::SqliteConnection) -> Result<Value> {
        Ok(match self {
            Read::List { history: h } => serde_json::to_value(listing_in(conn, *h).await?)?,
            Read::History { id } => serde_json::to_value(history_in(conn, id).await?)?,
            Read::SeriesList => serde_json::to_value(series::list_in(conn).await?)?,
            Read::HolidayList { calendars, from, to } => {
                serde_json::to_value(holidays::between_in(conn, calendars, *from, *to).await?)?
            }
        })
    }
}

/// A read's answer.
#[derive(Debug)]
pub struct Viewed {
    pub value: Value,
    pub origin: Origin,
    /// The notes waiting in the notes folder.
    pub notes: NotesBlock,
}

impl Viewed {
    /// The value with `origin` and, when not empty, `notes` added. An array
    /// answer is returned unchanged and the two are printed on standard
    /// error.
    pub fn into_output(self) -> Value {
        match self.value {
            Value::Object(mut map) => {
                map.insert("origin".into(), json!(self.origin));
                if !self.notes.is_empty() {
                    map.insert("notes".into(), json!(self.notes));
                }
                Value::Object(map)
            }
            other => {
                if let Some(note) = &self.origin.note {
                    eprintln!("{note}");
                }
                if !self.notes.is_empty() {
                    eprintln!("{}: {}", self.notes.label, json!(self.notes));
                }
                other
            }
        }
    }
}

/// What `add` did.
#[derive(Debug)]
pub enum Added {
    /// On the list.
    Filed(Item),
    /// Written as an offline note, with one sentence for the operator.
    Noted { path: PathBuf, message: String },
}

/// An add written as an offline note: what the CLI prints and what the
/// dashboard answers with 202.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, ts_rs::TS)]
#[ts(export)]
pub struct OfflineNoteReply {
    pub offline_note: OfflineNote,
    /// One sentence for the operator.
    pub note: String,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, ts_rs::TS)]
#[ts(export)]
pub struct OfflineNote {
    pub label: String,
    /// The note's file name in the notes folder.
    pub file: String,
    /// The note's path on this machine.
    pub path: String,
    /// Always `waiting`: the note waits in the notes folder until the
    /// homelab's filing job adds its task to the list.
    pub state: String,
}

impl Added {
    pub fn into_output(self) -> Value {
        match self {
            Added::Filed(item) => json!(item),
            Added::Noted { path, message } => json!(OfflineNoteReply {
                offline_note: OfflineNote {
                    label: notes::NOTES_LABEL.into(),
                    file: path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default(),
                    path: path.display().to_string(),
                    state: "waiting".into(),
                },
                note: message,
            }),
        }
    }
}

#[derive(Clone, Debug)]
pub struct Remote {
    pub ssh_host: String,
    pub run_as: String,
    pub program: String,
    pub sync: SyncDir,
    pub notes_dir: PathBuf,
    pub connect_timeout: Duration,
    pub call_timeout: Duration,
    pub ssh_program: String,
}

fn quote(arg: &str) -> String {
    format!("'{}'", arg.replace('\'', "'\\''"))
}

fn left(started: Instant, budget: Duration) -> Duration {
    budget.saturating_sub(started.elapsed())
}

impl Remote {
    /// The remote list of `workspace`, or `None` in local mode.
    pub fn for_workspace(workspace: &Path) -> Result<Option<Self>> {
        let section = load_section(workspace)?;
        if section.mode == Mode::Local {
            return Ok(None);
        }
        Self::from_section(section).map(Some)
    }

    pub fn from_section(section: Section) -> Result<Self> {
        let need = |value: Option<String>, key: &str| {
            value
                .filter(|v| !v.trim().is_empty())
                .with_context(|| format!("[needs_me] mode = \"remote\" needs {key}"))
        };
        let program = need(section.program, "program")?;
        ensure!(program.starts_with('/'), "[needs_me] program must be an absolute path");
        let sync_dir = section.sync_dir.context("[needs_me] mode = \"remote\" needs sync_dir")?;
        ensure!(sync_dir.is_absolute(), "[needs_me] sync_dir must be an absolute path");
        let notes_dir = match section.notes_dir {
            Some(dir) => dir,
            None => sync_dir
                .parent()
                .context("[needs_me] sync_dir has no parent folder; set notes_dir")?
                .join(NOTES_FOLDER),
        };
        ensure!(notes_dir.is_absolute(), "[needs_me] notes_dir must be an absolute path");
        ensure!(
            !notes_dir.starts_with(&sync_dir) && !sync_dir.starts_with(&notes_dir),
            "[needs_me] notes_dir and sync_dir must be separate folders"
        );
        ensure!(
            (2..=MAX_CALL_SECS).contains(&section.call_timeout_secs),
            "[needs_me] call_timeout_secs must be 2 to {MAX_CALL_SECS}, so a read still answers within FreeDesk's 8-second limit"
        );
        ensure!(
            section.connect_timeout_secs >= 1 && section.connect_timeout_secs < section.call_timeout_secs,
            "[needs_me] connect_timeout_secs must be at least 1 and below call_timeout_secs"
        );
        Ok(Self {
            ssh_host: need(section.ssh_host, "ssh_host")?,
            run_as: section.run_as,
            program,
            sync: SyncDir::new(sync_dir),
            notes_dir,
            connect_timeout: Duration::from_secs(section.connect_timeout_secs),
            call_timeout: Duration::from_secs(section.call_timeout_secs),
            ssh_program: section.ssh_program,
        })
    }

    /// Run the program on the homelab with `--envelope` and `args`, writing
    /// `stdin`, within `deadline` for the whole call.
    pub async fn call(&self, args: &[String], stdin: &str, deadline: Duration) -> Call {
        use tokio::io::AsyncWriteExt;
        let mut remote = Vec::new();
        if !self.run_as.is_empty() {
            remote.extend(["runuser".to_owned(), "-u".into(), quote(&self.run_as), "--".into()]);
        }
        remote.push(quote(&self.program));
        remote.push("--envelope".into());
        remote.extend(args.iter().map(|a| quote(a)));
        let mut command = tokio::process::Command::new(&self.ssh_program);
        command
            .args(["-o", "BatchMode=yes", "-o"])
            .arg(format!("ConnectTimeout={}", self.connect_timeout.as_secs()))
            .args(["-o", "ServerAliveInterval=2", "-o", "ServerAliveCountMax=1", "--"])
            .arg(&self.ssh_host)
            .arg(remote.join(" "))
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .kill_on_drop(true);
        let mut child = match command.spawn() {
            Ok(child) => child,
            Err(e) => return Call::NotRun(format!("cannot start {}: {e}", self.ssh_program)),
        };
        let Some(mut input) = child.stdin.take() else {
            return Call::NotRun("no standard input for ssh".into());
        };
        let bytes = stdin.as_bytes().to_vec();
        let run = async move {
            // A connection that fails closes stdin early; the exit status
            // reports it, not this write.
            let _ = input.write_all(&bytes).await;
            drop(input);
            child.wait_with_output().await
        };
        let output = match tokio::time::timeout(deadline, run).await {
            Err(_) => return Call::Unknown(format!("no answer within {} s", deadline.as_secs_f32().round())),
            Ok(Err(e)) => return Call::Unknown(format!("waiting for ssh: {e}")),
            Ok(Ok(output)) => output,
        };
        if output.status.code() != Some(0) {
            return failed_exit(output.status.code(), &String::from_utf8_lossy(&output.stderr));
        }
        match serde_json::from_slice::<Reply>(&output.stdout) {
            Ok(reply) if reply.needs_me_reply == 1 => match reply.status.as_str() {
                "ok" => Call::Done(reply),
                "refused" => Call::Refused {
                    message: reply.error.unwrap_or_else(|| "refused".into()),
                    kind: reply.refusal,
                },
                _ => Call::Failed(reply.error.unwrap_or_else(|| "the homelab program failed".into())),
            },
            _ => Call::Unknown("the homelab's answer is not a needs-me reply".into()),
        }
    }

    /// The notes block, read on a blocking thread within `deadline`, so a
    /// folder that does not answer cannot hold the read past its budget.
    async fn notes_block(&self, deadline: Duration) -> NotesBlock {
        let dir = self.notes_dir.clone();
        let empty = || NotesBlock {
            label: notes::NOTES_LABEL.into(),
            folder: self.notes_dir.display().to_string(),
            ..Default::default()
        };
        match tokio::time::timeout(deadline, tokio::task::spawn_blocking(move || notes::block(&dir))).await {
            Ok(Ok(block)) => block,
            Ok(Err(e)) => NotesBlock { error: Some(format!("reading the notes folder failed: {e}")), ..empty() },
            Err(_) => NotesBlock {
                error: Some(format!("the notes folder did not answer within {} s", deadline.as_secs_f32().round())),
                ..empty()
            },
        }
    }

    /// A read: from the homelab, else from the snapshot, within
    /// [`READ_BUDGET`]. Every answer carries the waiting notes.
    pub async fn read(&self, read: &Read) -> Result<Viewed> {
        let started = Instant::now();
        match tokio::time::timeout(READ_BUDGET, self.read_within(read, started)).await {
            Ok(result) => result,
            Err(_) => bail!(
                "The homelab did not answer and its copy of the list could not be read within {} s",
                READ_BUDGET.as_secs()
            ),
        }
    }

    async fn read_within(&self, read: &Read, started: Instant) -> Result<Viewed> {
        let deadline = self.call_timeout.min(READ_BUDGET.saturating_sub(SNAPSHOT_RESERVE));
        let why = match self.call(&read.args(), "", deadline).await {
            Call::Done(reply) => {
                let notes = self.notes_block(left(started, READ_BUDGET)).await;
                return Ok(Viewed { value: reply.result, origin: Origin::homelab(), notes });
            }
            Call::Refused { message, .. } => bail!(message),
            Call::NotRun(why) | Call::Failed(why) | Call::Unknown(why) => why,
        };
        // The snapshot gets the time left minus a share for the notes.
        let for_snapshot = left(started, READ_BUDGET).saturating_sub(Duration::from_millis(500));
        let opened = tokio::time::timeout(for_snapshot, async {
            let (db, info) = super::snapshot::open(&self.sync.snapshot()).await?;
            let value = read.run(&db).await;
            db.close().await;
            Ok::<_, anyhow::Error>((value?, info))
        })
        .await;
        let notes = self.notes_block(left(started, READ_BUDGET)).await;
        let (value, info) = match opened {
            Ok(Ok(found)) => found,
            Ok(Err(e)) => return self.unavailable(read, &why, &format!("{e:#}"), notes),
            Err(_) => return self.unavailable(read, &why, "reading it took too long", notes),
        };
        let note = format!(
            "The homelab is not reachable ({why}). This is the copy of the list from {}; changes after that time are not shown.",
            info.taken_at
        );
        Ok(Viewed {
            value,
            origin: Origin { source: "snapshot".into(), taken_at: Some(info.taken_at), note: Some(note) },
            notes,
        })
    }

    /// No answer and no usable copy. A list read still returns the notes,
    /// with an empty list and an `unavailable` origin that says why; any
    /// other read is an error.
    fn unavailable(&self, read: &Read, why: &str, copy: &str, notes: NotesBlock) -> Result<Viewed> {
        let note = format!(
            "The homelab is not reachable ({why}), and its copy of the list cannot be read ({copy}). The list cannot be shown; only the offline notes are shown."
        );
        match read {
            Read::List { .. } => Ok(Viewed {
                value: serde_json::to_value(Listing { categories: Vec::new(), items: Vec::new() })?,
                origin: Origin { source: "unavailable".into(), taken_at: None, note: Some(note) },
                notes,
            }),
            _ => bail!(note),
        }
    }

    /// The list and its categories, with where they came from.
    pub async fn listing(&self, history: bool) -> Result<(Listing, Origin, NotesBlock)> {
        let viewed = self.read(&Read::List { history }).await?;
        Ok((serde_json::from_value(viewed.value)?, viewed.origin, viewed.notes))
    }

    /// One task's history, with where it came from (also in its `origin`).
    pub async fn history(&self, id: &str) -> Result<(AttentionHistory, Origin)> {
        let viewed = self.read(&Read::History { id: id.into() }).await?;
        let mut history: AttentionHistory = serde_json::from_value(viewed.value)?;
        history.origin = Some(viewed.origin.clone());
        Ok((history, viewed.origin))
    }

    /// Send the change `args` (which carry its operation id) with `stdin`.
    /// When no answer comes, ask the homelab about `op_id` (`op status`,
    /// read-only) and, when it has no record of it, send the change once
    /// more with the same id. Only an answer is definite: after an
    /// unanswered first call, a later failure is still `Unknown`.
    async fn send(&self, op_id: &str, args: &[String], stdin: &str) -> Call {
        let started = Instant::now();
        let why = match self.call(args, stdin, self.call_timeout).await {
            Call::Done(reply) if reply.op_id.as_deref() == Some(op_id) => return Call::Done(reply),
            Call::Done(_) => "the homelab answered about another change".to_owned(),
            Call::Unknown(why) => why,
            definite => return definite,
        };
        let status = vec!["op".to_owned(), "status".into(), op_id.to_owned()];
        let deadline = self.call_timeout.min(left(started, WRITE_BUDGET));
        if deadline < Duration::from_secs(1) {
            return Call::Unknown(why);
        }
        if let Call::Done(reply) = self.call(&status, "", deadline).await {
            match reply.result.get("outcome").and_then(Value::as_str) {
                Some("applied") => {
                    return Call::Done(Reply {
                        needs_me_reply: 1,
                        status: "ok".into(),
                        result: reply.result.get("result").cloned().unwrap_or(Value::Null),
                        op_id: Some(op_id.to_owned()),
                        ..Default::default()
                    });
                }
                Some("unknown") => {}
                _ => return Call::Unknown(why),
            }
        }
        let deadline = self.call_timeout.min(left(started, WRITE_BUDGET));
        if deadline < Duration::from_secs(1) {
            return Call::Unknown(why);
        }
        match self.call(args, stdin, deadline).await {
            Call::Done(reply) if reply.op_id.as_deref() == Some(op_id) => Call::Done(reply),
            refused @ Call::Refused { .. } => refused,
            _ => Call::Unknown(why),
        }
    }

    /// `--op-id <new id> --requested-at <now>` followed by `args`.
    fn with_op(args: &[String]) -> (String, Vec<String>) {
        Self::with_op_id(uuid::Uuid::new_v4().to_string(), args)
    }

    /// `--op-id <op_id> --requested-at <now>` followed by `args`.
    fn with_op_id(op_id: String, args: &[String]) -> (String, Vec<String>) {
        let mut full = vec![
            "--op-id".to_owned(),
            op_id.clone(),
            "--requested-at".into(),
            Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Micros, true),
        ];
        full.extend(args.iter().cloned());
        (op_id, full)
    }

    /// File a task. Checked here first. When SSH cannot reach the homelab,
    /// or the program fails without committing, the add is written as an
    /// offline note (`notes::write`). When the add was sent and no answer
    /// came, no note is written: the task may be on the list.
    ///
    /// The offline note's name carries the add's operation id
    /// (`notes::written_name`). An add with a source key (the dashboard's
    /// form) has an operation id derived from its source and key
    /// (`ops::add_op_id`): when a note of that id is in the notes folder or
    /// in its `filed/` folders, the request was written as that note
    /// already, and it is not sent again (the note is returned). When the
    /// add reaches the list online before its note is filed, the filing
    /// adds nothing for the note (`notes`).
    pub async fn add(&self, input: NewItem) -> Result<Added> {
        let input = check_new(input)?.input().clone();
        let (op_id, args) =
            Self::with_op_id(super::ops::add_op_id(&input.source, input.source_key.as_deref()), &["add".to_owned()]);
        if input.source_key.is_some() {
            // A folder that cannot be read is no proof that a note exists;
            // the add is sent.
            if let Ok(Some(path)) = notes::find_written(&self.notes_dir, &op_id) {
                let message = format!(
                    "This request was written as the offline note {} in {} before; it is not sent again. The homelab adds it to the list from the note (a note in filed/ is on the list already).",
                    path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default(),
                    path.parent().map(|p| p.display().to_string()).unwrap_or_default()
                );
                return Ok(Added::Noted { path, message });
            }
        }
        let sent_at = now_text();
        let why = match self.send(&op_id, &args, &serde_json::to_string(&input)?).await {
            Call::Done(reply) => return Ok(Added::Filed(serde_json::from_value(reply.result)?)),
            Call::Refused { message, .. } => return Err(RefusedThere(message).into()),
            Call::Unknown(why) => return Err(self.not_confirmed(why, sent_at).await),
            Call::NotRun(why) => format!("The homelab is not reachable ({why})"),
            Call::Failed(why) => format!("The homelab could not add the task now ({why})"),
        };
        let path = notes::write_for(&self.notes_dir, &input, &op_id, Utc::now(), crate::claude_session::nucleus_tz())
            .with_context(|| format!("{why}, and writing the task as an offline note failed"))?;
        let message = format!(
            "{why}. The task was written as the note {} in {}; the homelab adds it to the list when the note reaches it.",
            path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default(),
            path.parent().map(|p| p.display().to_string()).unwrap_or_default()
        );
        Ok(Added::Noted { path, message })
    }

    /// A change that is repeat-safe by its own keys (the reminders tick):
    /// no operation id; an unanswered call is simply repeated later.
    pub async fn write_repeatable(&self, args: &[String], stdin: &str) -> Result<Value> {
        let sent_at = now_text();
        match self.call(args, stdin, self.call_timeout).await {
            Call::Done(reply) => Ok(reply.result),
            Call::Refused { message, .. } => Err(RefusedThere(message).into()),
            Call::NotRun(why) => Err(Offline(why).into()),
            Call::Failed(why) => Err(NotMade(why).into()),
            Call::Unknown(why) => Err(self.not_confirmed(why, sent_at).await),
        }
    }

    /// Any change other than `add`, with a new operation id; see the module
    /// text for its outcomes.
    pub async fn write(&self, args: &[String], stdin: &str) -> Result<Value> {
        let (op_id, full) = Self::with_op(args);
        let sent_at = now_text();
        match self.send(&op_id, &full, stdin).await {
            Call::Done(reply) => Ok(reply.result),
            Call::Refused { message, .. } => Err(RefusedThere(message).into()),
            Call::NotRun(why) => Err(Offline(why).into()),
            Call::Failed(why) => Err(NotMade(why).into()),
            Call::Unknown(why) => Err(self.not_confirmed(why, sent_at).await),
        }
    }

    /// The error of an unanswered change, with the time of the copy of the
    /// list on this machine (read within half a second; no copy when that
    /// fails).
    async fn not_confirmed(&self, why: String, sent_at: String) -> anyhow::Error {
        let path = self.sync.snapshot();
        let copy = tokio::time::timeout(Duration::from_millis(500), async {
            let (db, info) = super::snapshot::open(&path).await?;
            db.close().await;
            Ok::<_, anyhow::Error>(info.taken_at)
        })
        .await;
        NotConfirmed { why, sent_at, copy_taken_at: copy.ok().and_then(Result::ok) }.into()
    }
}

/// Now as RFC 3339 with microseconds, the format of the snapshot's time.
fn now_text() -> String {
    Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Micros, true)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_ssh_lines_from_before_the_session_prove_that_the_program_did_not_run() {
        for stderr in [
            "ssh: Could not resolve hostname host.invalid: nodename nor servname provided\n",
            "ssh: connect to host 192.0.2.1 port 22: Operation timed out\n",
            "ssh: connect to host 192.0.2.1 port 22: Connection refused\n",
            "user@host: Permission denied (publickey).\n",
            "Host key verification failed.\n",
            "kex_exchange_identification: read: Connection reset by peer\n",
        ] {
            assert!(matches!(failed_exit(Some(255), stderr), Call::NotRun(_)), "{stderr}");
        }
        for stderr in [
            "channel 2: open failed: connect failed: Connection refused\nConnection to host closed by remote host.\n",
            "Connection to host closed by remote host.\n",
            "client_loop: send disconnect: Broken pipe\n",
            "ssh: connect to host 192.0.2.1 port 22: Connection refused\nchannel 0: open failed\n",
            "some remote text: Connection refused\n",
            "",
        ] {
            assert!(matches!(failed_exit(Some(255), stderr), Call::Unknown(_)), "{stderr}");
        }
    }
}
