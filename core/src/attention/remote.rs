//! The list on the homelab, used from the Mac (ADR-051, "One list on the
//! homelab" and "Operation ids and the three outcomes").
//!
//! With `[needs_me] mode = "remote"` in `nucleus.toml`, every reader and
//! writer of the list on the Mac goes through [`Remote`]: it runs the
//! standalone `needs-me` program on the homelab over SSH. The local
//! `memory/attention.db` is not opened in this mode.
//!
//! Every change carries an operation id the Mac made (`ops`). A change has
//! one of three outcomes, never reported as one message:
//!
//! - **applied**: the homelab answered for that operation id;
//! - **not applied**: SSH could not reach the homelab before the program
//!   ran, the program reported an error (its transaction did not commit),
//!   or the list's rules refused the change (with the homelab's reason);
//! - **unknown**: the change was sent and no answer came. The Mac then asks
//!   the homelab about the id (`op resolve`, which records an id without a
//!   row as given up, so the answer "not applied" stays true). When that
//!   question gets no answer either, the change is recorded in
//!   `unconfirmed` and every later read asks again and shows the outcome.
//!
//! An add is written to `pending/` before the call and is deleted only when
//! the homelab applied that id. An add the homelab cannot place yet (an
//! unknown category) stays pending; an add refused for any other reason
//! moves to `pending/failed/` with the reason. An add with an unknown
//! outcome stays pending with the same id, so it is applied once.
//!
//! When the homelab does not answer a read, it comes from the snapshot the
//! homelab publishes into the sync folder, opened read-only, and says so
//! with its `origin`. Every read shows the pending adds, the failed files
//! and the unconfirmed changes in a separate block, never merged into the
//! list.
use super::ops::Resolution;
use super::pending::{self, PendingAdd, PendingBlock, SyncDir};
use super::unconfirmed::{Record, Unconfirmed};
use super::{check_new, holidays, history_in, listing_in, series, AttentionHistory, Item, Listing, NewItem};
use anyhow::{bail, ensure, Context, Result};
use chrono::{NaiveDate, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::HashSet;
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

/// The longest allowed call deadline of a change. FreeDesk stops a write
/// after 10 s; [`WRITE_BUDGET`] leaves room for the question about an
/// unanswered change.
pub const MAX_CALL_SECS: u64 = 7;

/// The whole time a read may take, the snapshot included. FreeDesk stops a
/// read after 8 s.
pub const READ_BUDGET: Duration = Duration::from_secs(7);

/// The part of [`READ_BUDGET`] kept for the snapshot when the homelab does
/// not answer: the SSH call of a read gets at most the rest.
pub const SNAPSHOT_RESERVE: Duration = Duration::from_secs(2);

/// The whole time a change may take, the question about an unanswered
/// change included. FreeDesk stops a write after 10 s.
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
    /// (`<vault>/.needs-me`).
    pub sync_dir: Option<PathBuf>,
    /// A private folder of this machine for the records of unconfirmed
    /// changes (default `<workspace>/memory/needs-me`).
    #[serde(default)]
    pub state_dir: Option<PathBuf>,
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
            state_dir: None,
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

/// True when `text` may name the `needs_me` table outside comment lines,
/// in any TOML form (`[needs_me]`, `["needs_me"]`, `["needs_me"]`,
/// `needs_me = { … }`, `needs_me.mode`). It looks for `needs` in any case,
/// so every escaped spelling of the key is caught.
fn mentions_section(text: &str) -> bool {
    text.lines().any(|line| {
        let line = line.trim_start();
        !line.starts_with('#') && line.to_ascii_lowercase().contains("needs")
    })
}

/// Read `[needs_me]` from `<workspace>/nucleus.toml` on its own. A file or
/// table that does not exist means local mode; the local ledger then
/// refuses to open when the list was handed over to the homelab
/// (`super::HandedOver`). A file that does not parse (for example during an
/// edit) means local mode only when it does not mention `needs` at all;
/// otherwise the mode cannot be known and the call fails, so no write goes
/// to the old local file by mistake. A table without `mode` is an error.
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
    match toml::from_str::<Partial>(&text) {
        Ok(partial) => Ok(partial.needs_me.unwrap_or_else(Section::local)),
        Err(e) if mentions_section(&text) => Err(anyhow::Error::new(e).context(format!(
            "parsing {}: its needs_me settings decide where the list is, so the list is not used until the file parses",
            path.display()
        ))),
        Err(_) => Ok(Section::local()),
    }
}

/// SSH could not reach the homelab before the program ran; the change was
/// not made and not kept.
#[derive(Debug, thiserror::Error)]
#[error("The homelab is not reachable ({0}). The change was not made. Do it again when the homelab is back.")]
pub struct Offline(pub String);

/// The homelab program ran and reported an error; its transaction did not
/// commit.
#[derive(Debug, thiserror::Error)]
#[error("The homelab could not make the change ({0}). The change was not made.")]
pub struct NotMade(pub String);

/// The list's rules on the homelab refused the change.
#[derive(Debug, thiserror::Error)]
#[error("The homelab refused the change: {0}. The change was not made.")]
pub struct RefusedThere(pub String);

/// The change was sent and no answer came, and the question about it got no
/// answer either. It is recorded; every later read asks again.
#[derive(Debug, thiserror::Error)]
#[error("The homelab did not answer ({0}). It is not confirmed whether the change was made; the next read asks the homelab and shows the outcome.")]
pub struct NotConfirmed(pub String);

/// Where a read came from.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, ts_rs::TS)]
#[ts(export, rename = "LedgerOrigin")]
pub struct Origin {
    /// `homelab`, `snapshot`, or `unavailable` (no answer and no usable
    /// copy: the list is empty because it cannot be shown).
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
    /// For `refused`: `unknown_category`, `operation_reused`, `given_up` or
    /// `rules`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub refusal: Option<String>,
    /// For a change: the operation id the homelab answered for.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub op_id: Option<String>,
    /// For a read: the asked pending ids that the list has applied.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub applied_ids: Vec<String>,
    /// For a read: the outcome of the asked unconfirmed operation ids.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub resolved: Vec<Resolution>,
}

/// What a read sends on standard input.
#[derive(Serialize, Deserialize, Debug, Default)]
pub struct ReadRequest {
    /// Change ids of the adds in the Mac's `pending/`.
    #[serde(default)]
    pub pending_ids: Vec<String>,
    /// Operation ids without a known outcome; the homelab answers each and
    /// records an id without a row as given up.
    #[serde(default)]
    pub resolve_ids: Vec<String>,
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

/// SSH's messages for a failure before the remote command starts.
const BEFORE_SESSION: &[&str] = &[
    "Could not resolve hostname",
    "connect to host ",
    "Host key verification failed",
    "Permission denied (",
    "kex_exchange_identification",
    "Connection timed out during banner exchange",
    "No route to host",
    "Network is unreachable",
    "Connection refused",
];

/// Classify an SSH exit that is not 0. Exit 255 is SSH's own error: only
/// the messages of [`BEFORE_SESSION`] prove that the program did not run.
/// 126 and 127 mean the program could not be started there.
fn failed_exit(code: Option<i32>, stderr: &str) -> Call {
    let last = stderr.lines().rev().find(|l| !l.trim().is_empty()).unwrap_or("").trim().to_owned();
    let why = if last.is_empty() { format!("ssh exit {code:?}") } else { last };
    match code {
        Some(255) if BEFORE_SESSION.iter().any(|m| stderr.contains(m)) => Call::NotRun(why),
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

    /// Run the read on one connection (inside the caller's read
    /// transaction).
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
    pub pending: PendingBlock,
}

impl Viewed {
    /// The value with `origin` and, when not empty, `pending` added. An
    /// array answer is returned unchanged and the two are printed on
    /// standard error.
    pub fn into_output(self) -> Value {
        match self.value {
            Value::Object(mut map) => {
                map.insert("origin".into(), json!(self.origin));
                if !self.pending.is_empty() {
                    map.insert("pending".into(), json!(self.pending));
                }
                Value::Object(map)
            }
            other => {
                if let Some(note) = &self.origin.note {
                    eprintln!("{note}");
                }
                if !self.pending.is_empty() {
                    eprintln!("{}: {}", self.pending.label, json!(self.pending));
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
    /// Kept as a pending file, with one sentence for the operator.
    Kept(PendingAdd, String),
}

impl Added {
    pub fn into_output(self) -> Value {
        match self {
            Added::Filed(item) => json!(item),
            Added::Kept(add, note) => json!({
                "pending": {
                    "label": pending::PENDING_LABEL,
                    "change_id": add.change_id,
                    "made_at": add.made_at,
                    "category": add.input.category,
                    "title": add.input.title,
                },
                "note": note,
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
    pub unconfirmed: Unconfirmed,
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
        let mut section = load_section(workspace)?;
        if section.mode == Mode::Local {
            return Ok(None);
        }
        if section.state_dir.is_none() {
            section.state_dir = Some(workspace.join("memory/needs-me"));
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
        let state_dir = section.state_dir.context("[needs_me] mode = \"remote\" needs state_dir")?;
        ensure!(state_dir.is_absolute(), "[needs_me] state_dir must be an absolute path");
        ensure!(
            !state_dir.starts_with(&sync_dir),
            "[needs_me] state_dir must be outside the synced folder sync_dir"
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
            unconfirmed: Unconfirmed::new(&state_dir),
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

    /// A read: from the homelab, else from the snapshot, within
    /// [`READ_BUDGET`]. The same call asks about the unconfirmed changes.
    /// The pending block leaves out adds that the answering ledger has
    /// applied.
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
        let ids = pending::pending_ids(&self.sync).unwrap_or_default();
        let resolve_ids = self.unconfirmed.open_ids().unwrap_or_default();
        let request = serde_json::to_string(&ReadRequest { pending_ids: ids.clone(), resolve_ids: resolve_ids.clone() })?;
        let deadline = self.call_timeout.min(READ_BUDGET.saturating_sub(SNAPSHOT_RESERVE));
        let why = match self.call(&read.args(), &request, deadline).await {
            Call::Done(reply) => {
                let applied: HashSet<String> = reply.applied_ids.into_iter().collect();
                let pending = self.block(&applied, &reply.resolved);
                return Ok(Viewed { value: reply.result, origin: Origin::homelab(), pending });
            }
            Call::Refused { message, .. } => bail!(message),
            Call::NotRun(why) | Call::Failed(why) | Call::Unknown(why) => why,
        };
        let opened = tokio::time::timeout(left(started, READ_BUDGET), super::snapshot::open(&self.sync.snapshot())).await;
        let (db, info) = match opened {
            Ok(Ok(found)) => found,
            Ok(Err(e)) => return self.unavailable(read, &why, &format!("{e:#}")),
            Err(_) => return self.unavailable(read, &why, "opening it took too long"),
        };
        let result = async {
            let mut conn = db.acquire().await?;
            let value = read.run_in(&mut conn).await?;
            let applied: HashSet<String> = super::ops::applied_among(&mut conn, &ids).await?.into_iter().collect();
            let resolved = super::ops::known(&mut conn, &resolve_ids).await?;
            Ok::<_, anyhow::Error>((value, applied, resolved))
        }
        .await;
        db.close().await;
        let (value, applied, resolved) = result?;
        let note = format!(
            "The homelab is not reachable ({why}). This is the copy of the list from {}; changes after that time are not shown.",
            info.taken_at
        );
        Ok(Viewed {
            value,
            origin: Origin { source: "snapshot".into(), taken_at: Some(info.taken_at), note: Some(note) },
            pending: self.block(&applied, &resolved),
        })
    }

    /// No answer and no usable copy. A list read still returns the pending
    /// block, with an empty list and an `unavailable` origin that says why;
    /// any other read is an error.
    fn unavailable(&self, read: &Read, why: &str, copy: &str) -> Result<Viewed> {
        let note = format!(
            "The homelab is not reachable ({why}), and its copy of the list cannot be read ({copy}). The list cannot be shown; only the kept adds and changes are shown."
        );
        match read {
            Read::List { .. } => Ok(Viewed {
                value: serde_json::to_value(Listing { categories: Vec::new(), items: Vec::new() })?,
                origin: Origin { source: "unavailable".into(), taken_at: None, note: Some(note) },
                pending: self.block(&HashSet::new(), &[]),
            }),
            _ => bail!(note),
        }
    }

    fn block(&self, applied: &HashSet<String>, resolved: &[Resolution]) -> PendingBlock {
        let mut block = pending::block(&self.sync, applied).unwrap_or_else(|e| PendingBlock {
            label: pending::PENDING_LABEL.into(),
            adds: Vec::new(),
            failed: vec![pending::PendingEntry {
                file: self.sync.pending().display().to_string(),
                reason: Some(format!("the pending folder cannot be read: {e:#}")),
                ..Default::default()
            }],
            changes: Vec::new(),
        });
        match self.unconfirmed.settle(resolved, Utc::now()) {
            Ok(records) => block.changes = records.iter().map(pending::ChangeEntry::from_record).collect(),
            Err(e) => block.changes.push(pending::ChangeEntry {
                outcome: "unconfirmed".into(),
                note: format!("The records of unconfirmed changes cannot be read: {e:#}"),
                ..Default::default()
            }),
        }
        block
    }

    /// The list and its categories, with where they came from.
    pub async fn listing(&self, history: bool) -> Result<(Listing, Origin, PendingBlock)> {
        let viewed = self.read(&Read::List { history }).await?;
        Ok((serde_json::from_value(viewed.value)?, viewed.origin, viewed.pending))
    }

    /// One task's history, with where it came from (also in its `origin`).
    pub async fn history(&self, id: &str) -> Result<(AttentionHistory, Origin)> {
        let viewed = self.read(&Read::History { id: id.into() }).await?;
        let mut history: AttentionHistory = serde_json::from_value(viewed.value)?;
        history.origin = Some(viewed.origin.clone());
        Ok((history, viewed.origin))
    }

    /// Ask the homelab about `id`. With `give_up`, an id without a record is
    /// recorded as given up. `None` when the question got no answer.
    async fn ask(&self, id: &str, give_up: bool, deadline: Duration) -> Option<Resolution> {
        if deadline < Duration::from_secs(1) {
            return None;
        }
        let verb = if give_up { "resolve" } else { "status" };
        let args = vec!["op".to_owned(), verb.into(), id.to_owned()];
        match self.call(&args, "", deadline).await {
            Call::Done(reply) => serde_json::from_value::<Vec<Resolution>>(reply.result)
                .ok()
                .and_then(|found| found.into_iter().find(|r| r.op_id == id)),
            _ => None,
        }
    }

    /// File a task. The add is checked here and written to `pending/`
    /// before the call (its change id is its operation id). The file is
    /// deleted when the homelab applied this id; it moves to `failed/` when
    /// the homelab refused it for a reason other than an unknown category;
    /// in every other case it stays and the homelab applies it once.
    pub async fn add(&self, input: NewItem) -> Result<Added> {
        let checked = check_new(input)?;
        let add = PendingAdd::new(checked.input().clone(), Utc::now());
        pending::keep(&self.sync, &add).context("keeping the add before sending it")?;
        self.send_add(add).await
    }

    async fn send_add(&self, add: PendingAdd) -> Result<Added> {
        let started = Instant::now();
        let args = vec![
            "--op-id".to_owned(),
            add.change_id.clone(),
            "--requested-at".into(),
            add.made_at.clone(),
            "add".into(),
        ];
        let filed = |item: Item, add: &PendingAdd| {
            if let Err(e) = pending::forget(&self.sync, add) {
                // The homelab finds this change id applied and deletes it.
                tracing::warn!(err = %format!("{e:#}"), "deleting the delivered add");
            }
            Ok(Added::Filed(item))
        };
        let why = match self.call(&args, &serde_json::to_string(&add.input)?, self.call_timeout).await {
            Call::Done(reply) if reply.op_id.as_deref() == Some(add.change_id.as_str()) => {
                return filed(serde_json::from_value(reply.result)?, &add);
            }
            Call::Done(_) => "the homelab answered about another change".to_owned(),
            Call::Refused { message, kind } if kind.as_deref() == Some("unknown_category") => {
                let note = format!(
                    "The homelab does not have this category yet ({message}). The task is kept and is added when the category exists; after {} hours without it, it moves to the failed files.",
                    pending::Settings::default().category_wait.num_hours()
                );
                return Ok(Added::Kept(add, note));
            }
            Call::Refused { message, .. } => {
                let moved = pending::fail_kept(&self.sync, &add, &message)
                    .with_context(|| format!("the homelab refused the task ({message}), and moving it to the failed files failed"))?;
                bail!(
                    "The homelab refused the task: {message}. It was not added. It is kept as {} in the failed files; fix it and file it again with `needs-me refile {moved}`.",
                    self.sync.failed().join(&moved).display()
                );
            }
            Call::NotRun(why) => {
                return Ok(Added::Kept(
                    add,
                    format!("The homelab is not reachable ({why}). The task is kept and is added to the list when the homelab is back."),
                ));
            }
            Call::Failed(why) => {
                return Ok(Added::Kept(
                    add,
                    format!("The homelab could not add the task now ({why}). The task is kept and the homelab adds it on its next pass."),
                ));
            }
            Call::Unknown(why) => why,
        };
        match self.ask(&add.change_id, false, self.call_timeout.min(left(started, WRITE_BUDGET))).await {
            Some(found) if found.outcome == "applied" => match found.result.map(serde_json::from_value::<Item>) {
                Some(Ok(item)) => filed(item, &add),
                _ => Ok(Added::Kept(add, format!("The homelab did not answer ({why}) but has the task; the pending copy is removed on the next pass."))),
            },
            _ => Ok(Added::Kept(
                add,
                format!("The homelab did not answer ({why}). It is not confirmed yet whether the task was added. It is kept with the same id and is on the list once, whatever happened."),
            )),
        }
    }

    /// File again the add kept in `failed/<file>`, with the fields of
    /// `overrides` (a JSON object, or null) replaced. The failed file and its
    /// reason are deleted when the new add is on the list or kept.
    pub async fn refile(&self, file: &str, overrides: &Value) -> Result<Added> {
        let kept = pending::read_failed(&self.sync, file)?;
        let mut input = serde_json::to_value(&kept.input)?;
        match overrides {
            Value::Null => {}
            Value::Object(fields) => {
                for (key, value) in fields {
                    input[key] = value.clone();
                }
            }
            _ => bail!("the changes to the failed add must be a JSON object"),
        }
        let input: NewItem = serde_json::from_value(input).context("the changed add")?;
        let added = self.add(input).await?;
        pending::forget_failed(&self.sync, file)?;
        Ok(added)
    }

    /// A change that is repeat-safe by its own keys (the reminders tick):
    /// no operation id; an unanswered call is simply repeated later.
    pub async fn write_repeatable(&self, args: &[String], stdin: &str) -> Result<Value> {
        match self.call(args, stdin, self.call_timeout).await {
            Call::Done(reply) => Ok(reply.result),
            Call::Refused { message, .. } => Err(RefusedThere(message).into()),
            Call::NotRun(why) => Err(Offline(why).into()),
            Call::Failed(why) => Err(NotMade(why).into()),
            Call::Unknown(why) => Err(NotConfirmed(why).into()),
        }
    }

    /// Any change other than `add`, with a new operation id. The record of
    /// the change is written before the call and deleted on a definite
    /// answer; see the module text for the three outcomes.
    pub async fn write(&self, args: &[String], stdin: &str) -> Result<Value> {
        let started = Instant::now();
        let op_id = uuid::Uuid::new_v4().to_string();
        let now = Utc::now();
        let mut record = Record::new(&op_id, args, now);
        self.unconfirmed.keep(&record).context("recording the change before sending it")?;
        let mut full = vec![
            "--op-id".to_owned(),
            op_id.clone(),
            "--requested-at".into(),
            now.to_rfc3339_opts(chrono::SecondsFormat::Micros, true),
        ];
        full.extend(args.iter().cloned());
        let definite = |result: Result<Value>| {
            self.unconfirmed.forget(&op_id)?;
            result
        };
        let why = match self.call(&full, stdin, self.call_timeout).await {
            Call::Done(reply) if reply.op_id.as_deref() == Some(op_id.as_str()) => return definite(Ok(reply.result)),
            Call::Done(_) => "the homelab answered about another change".to_owned(),
            Call::Refused { message, .. } => return definite(Err(RefusedThere(message).into())),
            Call::NotRun(why) => return definite(Err(Offline(why).into())),
            Call::Failed(why) => return definite(Err(NotMade(why).into())),
            Call::Unknown(why) => why,
        };
        match self.ask(&op_id, true, self.call_timeout.min(left(started, WRITE_BUDGET))).await {
            Some(found) if found.outcome == "applied" => definite(Ok(found.result.unwrap_or(Value::Null))),
            Some(found) if found.outcome == "not_applied" => definite(Err(NotMade(format!(
                "it did not answer ({why}), then confirmed that the change did not arrive; it will not be made later"
            ))
            .into())),
            _ => {
                record.reason = Some(why.clone());
                self.unconfirmed.keep(&record)?;
                Err(NotConfirmed(why).into())
            }
        }
    }
}
