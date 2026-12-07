//! The list on the homelab, used from the Mac (ADR-051, "One list on the
//! homelab").
//!
//! With `[needs_me] mode = "remote"` in `nucleus.toml`, every reader and
//! writer of the list on the Mac goes through [`Remote`]: it runs the
//! standalone `needs-me` program on the homelab over SSH. The local
//! `memory/attention.db` is not opened in this mode.
//!
//! When the homelab does not answer (SSH cannot connect or start, the call
//! passes its deadline, the program fails for a reason other than the
//! list's rules):
//!
//! - reads come from the snapshot the homelab publishes into the sync
//!   folder, opened read-only, and say so with their `origin`;
//! - `add` is kept as a pending file (it was written there before the call,
//!   so a call stopped by its caller loses nothing either);
//! - every other write is refused with [`Offline`]; nothing is kept.
//!
//! Every read shows the pending adds in a separate block, never merged
//! into the list.
use super::pending::{self, PendingAdd, PendingBlock, SyncDir};
use super::{check_new, holidays, history, listing, series, AttentionHistory, Item, Listing, NewItem};
use anyhow::{bail, ensure, Context, Result};
use chrono::{NaiveDate, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::time::Duration;

#[derive(Deserialize, Default, Clone, Copy, PartialEq, Eq, Debug)]
#[serde(rename_all = "lowercase")]
pub enum Mode {
    /// The list is `memory/attention.db` of this workspace (default).
    #[default]
    Local,
    /// The list is on the homelab, reached over SSH.
    Remote,
}

/// The longest allowed call deadline. FreeDesk stops a read after 8 s and a
/// write after 10 s; a read that passes the deadline still needs time to
/// open the snapshot.
pub const MAX_CALL_SECS: u64 = 7;

/// `[needs_me]` of `nucleus.toml`.
#[derive(Deserialize, Default, Clone, Debug)]
#[serde(deny_unknown_fields)]
pub struct Section {
    #[serde(default)]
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
    #[serde(default = "default_connect")]
    pub connect_timeout_secs: u64,
    /// The deadline of one call, connection included (2 to 7 seconds).
    #[serde(default = "default_call")]
    pub call_timeout_secs: u64,
    /// The SSH client. Default `ssh`.
    #[serde(default = "default_ssh")]
    pub ssh_program: String,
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

/// True when `text` names `needs_me` outside comment lines, in any TOML
/// form (`[needs_me]`, `["needs_me"]`, `needs_me = { … }`, `needs_me.mode`).
fn mentions_section(text: &str) -> bool {
    text.lines().any(|line| {
        let line = line.trim_start();
        !line.starts_with('#') && line.contains("needs_me")
    })
}

/// Read `[needs_me]` from `<workspace>/nucleus.toml` on its own. A missing
/// file or table means local mode. A file that does not parse (for example
/// during an edit) means local mode only when it does not mention
/// `needs_me` at all; otherwise the mode cannot be known and the call
/// fails, so no write goes to the old local file by mistake.
pub fn load_section(workspace: &Path) -> Result<Section> {
    #[derive(Deserialize)]
    struct Partial {
        #[serde(default)]
        needs_me: Section,
    }
    let path = workspace.join("nucleus.toml");
    let text = match std::fs::read_to_string(&path) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Section::default()),
        Err(e) => return Err(e).with_context(|| format!("reading {}", path.display())),
    };
    match toml::from_str::<Partial>(&text) {
        Ok(partial) => Ok(partial.needs_me),
        Err(e) if mentions_section(&text) => Err(anyhow::Error::new(e).context(format!(
            "parsing {}: its needs_me settings decide where the list is, so the list is not used until the file parses",
            path.display()
        ))),
        Err(_) => Ok(Section::default()),
    }
}

/// The homelab does not answer; the write was not made and not kept.
#[derive(Debug, thiserror::Error)]
#[error("The homelab is not reachable ({0}). The change was not made. Do it again when the homelab is back.")]
pub struct Offline(pub String);

/// Where a read came from.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, ts_rs::TS)]
#[ts(export, rename = "LedgerOrigin")]
pub struct Origin {
    /// `homelab` or `snapshot`.
    pub source: String,
    /// For `snapshot`: when the homelab made the copy.
    #[ts(optional)]
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub taken_at: Option<String>,
    /// For `snapshot`: one sentence for the operator.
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
    /// `ok`, `refused` (the list's rules refused the input) or `error`.
    pub status: String,
    #[serde(default)]
    pub result: Value,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    /// For an add: the change id the homelab applied.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub change_id: Option<String>,
    /// For a read: the asked pending change ids that the list has applied.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub applied_ids: Vec<String>,
}

/// What a read sends on standard input.
#[derive(Serialize, Deserialize, Debug, Default)]
pub struct ReadRequest {
    #[serde(default)]
    pub pending_ids: Vec<String>,
}

/// The result of one SSH call.
#[derive(Debug)]
pub enum Call {
    Done(Reply),
    /// The program ran and the list's rules refused the input.
    Refused(String),
    /// No usable answer: SSH could not connect or start, the deadline
    /// passed, the program failed for another reason.
    Unavailable(String),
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
        Ok(match self {
            Read::List { history: h } => serde_json::to_value(listing(db, *h).await?)?,
            Read::History { id } => serde_json::to_value(history(db, id).await?)?,
            Read::SeriesList => serde_json::to_value(series::list(db).await?)?,
            Read::HolidayList { calendars, from, to } => {
                serde_json::to_value(holidays::between(db, calendars, *from, *to).await?)?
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
    /// Kept as a pending file; the reason the homelab did not answer.
    Kept(PendingAdd, String),
}

impl Added {
    pub fn into_output(self) -> Value {
        match self {
            Added::Filed(item) => json!(item),
            Added::Kept(add, why) => json!({
                "pending": {
                    "label": pending::PENDING_LABEL,
                    "change_id": add.change_id,
                    "made_at": add.made_at,
                    "category": add.input.category,
                    "title": add.input.title,
                },
                "note": format!("The homelab is not reachable ({why}). The task is kept and is added to the list when the homelab is back."),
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
    pub connect_timeout: Duration,
    pub call_timeout: Duration,
    pub ssh_program: String,
}

fn quote(arg: &str) -> String {
    format!("'{}'", arg.replace('\'', "'\\''"))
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
            connect_timeout: Duration::from_secs(section.connect_timeout_secs),
            call_timeout: Duration::from_secs(section.call_timeout_secs),
            ssh_program: section.ssh_program,
        })
    }

    /// Run the program on the homelab with `--envelope` and `args`, writing
    /// `stdin`, within one deadline for the whole call.
    pub async fn call(&self, args: &[String], stdin: &str) -> Call {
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
            Err(e) => return Call::Unavailable(format!("cannot start {}: {e}", self.ssh_program)),
        };
        let Some(mut input) = child.stdin.take() else {
            return Call::Unavailable("no standard input for ssh".into());
        };
        let bytes = stdin.as_bytes().to_vec();
        let run = async move {
            // A connection that fails closes stdin early; the exit status
            // reports it, not this write.
            let _ = input.write_all(&bytes).await;
            drop(input);
            child.wait_with_output().await
        };
        let output = match tokio::time::timeout(self.call_timeout, run).await {
            Err(_) => return Call::Unavailable(format!("no answer within {} s", self.call_timeout.as_secs())),
            Ok(Err(e)) => return Call::Unavailable(format!("waiting for ssh: {e}")),
            Ok(Ok(output)) => output,
        };
        if output.status.code() != Some(0) {
            let stderr = String::from_utf8_lossy(&output.stderr);
            let last = stderr.lines().rev().find(|l| !l.trim().is_empty()).unwrap_or("").trim();
            return Call::Unavailable(if last.is_empty() {
                format!("ssh exit {:?}", output.status.code())
            } else {
                last.to_owned()
            });
        }
        match serde_json::from_slice::<Reply>(&output.stdout) {
            Ok(reply) if reply.needs_me_reply == 1 => match reply.status.as_str() {
                "ok" => Call::Done(reply),
                "refused" => Call::Refused(reply.error.unwrap_or_else(|| "refused".into())),
                _ => Call::Unavailable(reply.error.unwrap_or_else(|| "the homelab program failed".into())),
            },
            _ => Call::Unavailable("the homelab's answer is not a needs-me reply".into()),
        }
    }

    /// A read: from the homelab, else from the snapshot. The pending block
    /// leaves out adds that the answering ledger has applied.
    pub async fn read(&self, read: &Read) -> Result<Viewed> {
        let ids = pending::pending_ids(&self.sync).unwrap_or_default();
        let request = serde_json::to_string(&ReadRequest { pending_ids: ids.clone() })?;
        match self.call(&read.args(), &request).await {
            Call::Done(reply) => {
                let applied: HashSet<String> = reply.applied_ids.into_iter().collect();
                Ok(Viewed { value: reply.result, origin: Origin::homelab(), pending: self.block(&applied) })
            }
            Call::Refused(message) => bail!(message),
            Call::Unavailable(why) => {
                let (db, info) = super::snapshot::open(&self.sync.snapshot()).await.with_context(|| {
                    format!("The homelab is not reachable ({why}), and its copy of the list cannot be read")
                })?;
                let result = async {
                    let value = read.run(&db).await?;
                    let applied: HashSet<String> = pending::applied_among(&db, &ids).await?.into_iter().collect();
                    Ok::<_, anyhow::Error>((value, applied))
                }
                .await;
                db.close().await;
                let (value, applied) = result?;
                let note = format!(
                    "The homelab is not reachable ({why}). This is the copy of the list from {}; changes after that time are not shown.",
                    info.taken_at
                );
                Ok(Viewed {
                    value,
                    origin: Origin { source: "snapshot".into(), taken_at: Some(info.taken_at), note: Some(note) },
                    pending: self.block(&applied),
                })
            }
        }
    }

    fn block(&self, applied: &HashSet<String>) -> PendingBlock {
        pending::block(&self.sync, applied).unwrap_or_else(|e| PendingBlock {
            label: pending::PENDING_LABEL.into(),
            adds: Vec::new(),
            failed: vec![pending::PendingEntry {
                file: self.sync.pending().display().to_string(),
                reason: Some(format!("the pending folder cannot be read: {e:#}")),
                ..Default::default()
            }],
        })
    }

    /// The list and its categories, with where they came from.
    pub async fn listing(&self, history: bool) -> Result<(Listing, Origin, PendingBlock)> {
        let viewed = self.read(&Read::List { history }).await?;
        Ok((serde_json::from_value(viewed.value)?, viewed.origin, viewed.pending))
    }

    /// One task's history, with where it came from.
    pub async fn history(&self, id: &str) -> Result<(AttentionHistory, Origin)> {
        let viewed = self.read(&Read::History { id: id.into() }).await?;
        Ok((serde_json::from_value(viewed.value)?, viewed.origin))
    }

    /// File a task. The add is checked here and written to `pending/`
    /// before the call; the file is deleted when the homelab confirmed this
    /// change id or refused the input. Any other outcome keeps it, and the
    /// homelab applies it later.
    pub async fn add(&self, input: NewItem) -> Result<Added> {
        let checked = check_new(input)?;
        let add = PendingAdd::new(checked.input().clone(), Utc::now());
        pending::keep(&self.sync, &add).context("keeping the add before sending it")?;
        let args = vec![
            "add".to_owned(),
            "--change-id".into(),
            add.change_id.clone(),
            "--requested-at".into(),
            add.made_at.clone(),
        ];
        match self.call(&args, &serde_json::to_string(&add.input)?).await {
            Call::Done(reply) if reply.change_id.as_deref() == Some(add.change_id.as_str()) => {
                let item: Item = serde_json::from_value(reply.result)?;
                if let Err(e) = pending::forget(&self.sync, &add) {
                    // The homelab finds this change id applied and deletes it.
                    tracing::warn!(err = %format!("{e:#}"), "deleting the delivered add");
                }
                Ok(Added::Filed(item))
            }
            Call::Done(_) => Ok(Added::Kept(add, "the homelab did not confirm this change".into())),
            Call::Refused(message) => {
                pending::forget(&self.sync, &add)?;
                bail!(message)
            }
            Call::Unavailable(why) => Ok(Added::Kept(add, why)),
        }
    }

    /// Any write other than `add`: done on the homelab, or refused.
    pub async fn write(&self, args: &[String], stdin: &str) -> Result<Value> {
        match self.call(args, stdin).await {
            Call::Done(reply) => Ok(reply.result),
            Call::Refused(message) => bail!(message),
            Call::Unavailable(why) => Err(Offline(why).into()),
        }
    }
}
