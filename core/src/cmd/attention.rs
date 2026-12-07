use crate::attention::remote::{Read, Remote};
use crate::attention::{self, holidays, ops, series};
use anyhow::{bail, Context, Result};
use chrono::{DateTime, Utc};
use clap::{CommandFactory, Parser, Subcommand};
use serde::Serialize;
use serde_json::Value;
use std::{ffi::OsString, path::PathBuf};

mod standalone;
pub use standalone::run_standalone;

#[derive(Parser)]
#[command(about = "Track actions that need the operator; JSON output")]
struct Cli {
    /// Absolute Nucleus workspace path. Defaults to the configured workspace.
    #[arg(long, global = true)]
    workspace: Option<PathBuf>,
    #[command(subcommand)]
    command: Command,
}

/// The commands of `nucleus needs-me` and of the homelab program.
///
/// `Serialize` gives the content of an operation for its digest (`ops`):
/// the command with its arguments, next to the request body.
#[derive(Subcommand, Serialize, Debug)]
#[serde(rename_all = "kebab-case")]
pub(crate) enum Command {
    List {
        /// Include completed, cancelled, and non-operator legacy records.
        #[arg(long)]
        history: bool,
    },
    /// Add an operator-approved category.
    CategoryAdd { name: String },
    /// File a task from a JSON object on stdin.
    Add,
    /// Update an item from a JSON object on stdin.
    ///
    /// Include expected_updated_at and any of title, description, source_url,
    /// planned_at, deferred_until, due_at, status and urgent. Use null to
    /// clear the description, source URL or a date. For a recurring task,
    /// this edits only that occurrence.
    Edit {
        #[arg(long, hide = true)]
        from_dashboard: bool,
        id: String,
    },
    /// Read the original source record and the full event history.
    History { id: String },
    /// Import a complete source snapshot from JSON on stdin.
    Import,
    /// Recurring series that file tasks ahead of their deadlines.
    Series {
        #[command(subcommand)]
        command: SeriesCommand,
    },
    /// File every scheduled occurrence that is due now. The homelab job runs
    /// this every minute (the reminders tick in local mode).
    Materialize,
    /// File the tasks of the series of a reminder whose fire reached the
    /// operator (the reminders tick).
    #[command(hide = true)]
    ReminderFired { reminder: i64, day: chrono::NaiveDate },
    /// File the tasks of several reminder fires, from a JSON array of
    /// `{"reminder": <id>, "day": "<YYYY-MM-DD>"}` on stdin (the reminders
    /// tick, one call for all fires). Each fire is filed on its own; a
    /// repeat of a fire files nothing new.
    #[command(hide = true)]
    ReminderFiredBatch,
    /// Holiday calendars used for deadline notes.
    Holiday {
        #[command(subcommand)]
        command: HolidayCommand,
    },
    /// File again an add that is in `pending/failed/` (remote mode on the
    /// Mac): the kept input with the fields of an optional JSON object on
    /// stdin replaced (for example `{"category": "Home"}`). The failed
    /// file and its reason are deleted once the new add is on the list or
    /// kept.
    Refile { file: String },
}

#[derive(Subcommand, Serialize, Debug)]
#[serde(rename_all = "kebab-case")]
pub(crate) enum SeriesCommand {
    List,
    /// Add a series from a JSON object on stdin.
    Add,
    /// Update a series from a JSON object on stdin (include expected_updated_at).
    Edit {
        id: String,
    },
}

#[derive(Subcommand, Serialize, Debug)]
#[serde(rename_all = "kebab-case")]
pub(crate) enum HolidayCommand {
    /// Holidays of the given calendars in a date range.
    List {
        #[arg(long, value_delimiter = ',', default_value = "BR,US")]
        calendars: Vec<String>,
        #[arg(long)]
        from: chrono::NaiveDate,
        #[arg(long)]
        to: chrono::NaiveDate,
    },
    /// Add a holiday to a calendar (built-in or new, e.g. BR-SP).
    Add {
        calendar: String,
        day: chrono::NaiveDate,
        name: String,
    },
    /// Remove a holiday the operator added.
    Remove {
        calendar: String,
        day: chrono::NaiveDate,
        name: String,
    },
}

pub fn command_tree() -> clap::Command {
    Cli::command()
}

impl Command {
    /// The read this command is, if it only reads.
    pub(crate) fn as_read(&self) -> Option<Read> {
        Some(match self {
            Command::List { history } => Read::List { history: *history },
            Command::History { id } => Read::History { id: id.clone() },
            Command::Series { command: SeriesCommand::List } => Read::SeriesList,
            Command::Holiday { command: HolidayCommand::List { calendars, from, to } } => {
                Read::HolidayList { calendars: calendars.clone(), from: *from, to: *to }
            }
            _ => return None,
        })
    }

    /// Whether the command reads a JSON object from standard input.
    fn takes_stdin(&self) -> bool {
        matches!(
            self,
            Command::Add
                | Command::Edit { .. }
                | Command::Import
                | Command::ReminderFiredBatch
                | Command::Refile { .. }
                | Command::Series { command: SeriesCommand::Add | SeriesCommand::Edit { .. } }
        )
    }

    /// Commands whose repeat changes nothing by their own keys (a series
    /// occurrence is filed once per day and part). They take no operation
    /// id; a caller that did not get an answer repeats them.
    pub(crate) fn repeat_safe(&self) -> bool {
        matches!(self, Command::Materialize | Command::ReminderFired { .. } | Command::ReminderFiredBatch)
    }

    /// The command's name, for the operation record.
    fn name(&self) -> &'static str {
        match self {
            Command::List { .. } => "list",
            Command::CategoryAdd { .. } => "category-add",
            Command::Add => "add",
            Command::Edit { .. } => "edit",
            Command::History { .. } => "history",
            Command::Import => "import",
            Command::Series { command: SeriesCommand::List } => "series list",
            Command::Series { command: SeriesCommand::Add } => "series add",
            Command::Series { command: SeriesCommand::Edit { .. } } => "series edit",
            Command::Materialize => "materialize",
            Command::ReminderFired { .. } => "reminder-fired",
            Command::ReminderFiredBatch => "reminder-fired-batch",
            Command::Holiday { command: HolidayCommand::List { .. } } => "holiday list",
            Command::Holiday { command: HolidayCommand::Add { .. } } => "holiday add",
            Command::Holiday { command: HolidayCommand::Remove { .. } } => "holiday remove",
            Command::Refile { .. } => "refile",
        }
    }
}

pub(crate) fn stdin_text() -> Result<String> {
    let mut text = String::new();
    std::io::Read::read_to_string(&mut std::io::stdin().lock(), &mut text).context("reading standard input")?;
    Ok(text)
}

/// Parse a request body; a body that is not the expected JSON is a refusal
/// of the input.
fn parse<T: serde::de::DeserializeOwned>(text: &str) -> Result<T> {
    serde_json::from_str(text).map_err(|e| attention::Refused(format!("the JSON input: {e}")).into())
}

/// The operation a change belongs to (the Mac's `--op-id`).
#[derive(Clone, Debug)]
pub(crate) struct OpRequest {
    pub id: String,
    pub requested_at: DateTime<Utc>,
}

/// How [`execute`] runs a command.
pub(crate) struct Env {
    pub zone: chrono_tz::Tz,
    /// Join an add repeated by hand ([`attention::REPEAT_WINDOW`]); on the
    /// homelab only.
    pub join_repeats: bool,
    pub op: Option<OpRequest>,
}

/// One fire for `reminder-fired-batch`.
#[derive(serde::Deserialize, Serialize, Debug, Clone, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Fire {
    pub reminder: i64,
    pub day: chrono::NaiveDate,
}

/// Run `command` on a ledger. `stdin` is the request body of the commands
/// that take one. A change runs in one transaction; with `env.op`, the
/// operation is recorded in that transaction (`ops`).
pub(crate) async fn execute(db: &sqlx::SqlitePool, command: Command, stdin: &str, env: &Env) -> Result<Value> {
    if let Some(read) = command.as_read() {
        return read.run(db).await;
    }
    if command.repeat_safe() && env.op.is_some() {
        return Err(attention::Refused(format!(
            "{} is repeat-safe and takes no operation id; send it again instead",
            command.name()
        ))
        .into());
    }
    let zone = env.zone;
    match command {
        Command::Add => {
            let input = parse(stdin)?;
            let requested_at = env.op.as_ref().map_or_else(Utc::now, |op| op.requested_at);
            let item = if env.join_repeats {
                attention::add_with(db, input, env.op.as_ref().map(|op| op.id.as_str()), requested_at).await?
            } else {
                anyhow::ensure!(env.op.is_none(), "an operation id is only used on the homelab");
                attention::add(db, input).await?
            };
            return Ok(serde_json::to_value(item)?);
        }
        Command::Materialize => return Ok(serde_json::to_value(series::materialize(db, Utc::now(), zone).await?)?),
        Command::ReminderFiredBatch => {
            let fires: Vec<Fire> = parse(stdin)?;
            let mut out = Vec::new();
            for fire in fires {
                out.push(match series::reminder_fired(db, fire.reminder, fire.day).await {
                    Ok(filed) => serde_json::json!({"reminder": fire.reminder, "day": fire.day, "filed": filed.len()}),
                    Err(e) => serde_json::json!({"reminder": fire.reminder, "day": fire.day, "error": format!("{e:#}")}),
                });
            }
            return Ok(Value::Array(out));
        }
        Command::Refile { .. } => bail!("refile works on the Mac with the list on the homelab"),
        _ => {}
    }
    let body: Value = if stdin.trim().is_empty() { Value::Null } else { serde_json::from_str(stdin).unwrap_or(Value::String(stdin.into())) };
    let payload = serde_json::json!({"command": &command, "body": body});
    let name = command.name();
    let op = env.op.as_ref().map(|op| ops::Op { id: &op.id, command: name, payload: &payload, requested_at: op.requested_at });
    ops::run(db, op, async |conn| change(conn, command, stdin, zone).await).await
}

/// A change other than an add, inside the caller's transaction.
async fn change(conn: &mut sqlx::SqliteConnection, command: Command, stdin: &str, zone: chrono_tz::Tz) -> Result<Value> {
    Ok(match command {
        Command::CategoryAdd { name } => {
            attention::add_category_in(conn, &name).await?;
            serde_json::json!({"category":name})
        }
        Command::Edit { from_dashboard, id } => {
            let fields: Value = parse(stdin)?;
            let actor = if from_dashboard { "dashboard" } else { "cli" };
            serde_json::to_value(attention::edit_in(conn, &id, attention::Edit::parse(&fields)?, &fields, actor).await?)?
        }
        Command::Import => attention::import_in(conn, parse(stdin)?).await?,
        Command::Series { command } => match command {
            SeriesCommand::Add => serde_json::to_value(series::add_in(conn, parse(stdin)?, Utc::now(), zone).await?)?,
            SeriesCommand::Edit { id } => {
                let fields: Value = parse(stdin)?;
                serde_json::to_value(series::edit_in(conn, &id, parse(stdin)?, &fields, Utc::now(), zone).await?)?
            }
            SeriesCommand::List => unreachable!("a read"),
        },
        Command::ReminderFired { reminder, day } => {
            serde_json::to_value(series::reminder_fired_in(conn, reminder, day).await?)?
        }
        Command::Holiday { command } => match command {
            HolidayCommand::Add { calendar, day, name } => {
                holidays::add_in(conn, &calendar, day, &name).await?;
                serde_json::json!({"calendar": calendar, "day": day, "name": name})
            }
            HolidayCommand::Remove { calendar, day, name } => {
                serde_json::json!({"removed": holidays::remove_in(conn, &calendar, day, &name).await?})
            }
            HolidayCommand::List { .. } => unreachable!("a read"),
        },
        Command::List { .. }
        | Command::History { .. }
        | Command::Add
        | Command::Materialize
        | Command::ReminderFiredBatch
        | Command::Refile { .. } => unreachable!("handled by execute"),
    })
}

/// The arguments to send to the homelab program: everything after the
/// subcommand name `needs-me`, without `--workspace`.
fn forwarded(args: &[OsString]) -> Result<Vec<String>> {
    let mut out = Vec::new();
    let mut rest = args.iter().skip(1);
    while let Some(arg) = rest.next() {
        let arg = arg.to_str().context("arguments must be UTF-8")?;
        if arg == "--workspace" {
            rest.next();
        } else if !arg.starts_with("--workspace=") {
            out.push(arg.to_owned());
        }
    }
    Ok(out)
}

/// `nucleus needs-me` with the list on the homelab.
async fn run_remote(remote: &Remote, command: Command, args: Vec<String>) -> Result<Value> {
    if let Some(read) = command.as_read() {
        return Ok(remote.read(&read).await?.into_output());
    }
    match command {
        Command::Add => {
            let input = parse(&stdin_text()?)?;
            Ok(remote.add(input).await?.into_output())
        }
        Command::Refile { file } => {
            let text = stdin_text()?;
            let overrides: Value = if text.trim().is_empty() { Value::Null } else { parse(&text)? };
            Ok(remote.refile(&file, &overrides).await?.into_output())
        }
        Command::Materialize => bail!(
            "the homelab job files due recurring tasks every minute; there is nothing to run on the Mac"
        ),
        command if command.repeat_safe() => {
            let stdin = if command.takes_stdin() { stdin_text()? } else { String::new() };
            remote.write_repeatable(&args, &stdin).await
        }
        command => {
            let stdin = if command.takes_stdin() { stdin_text()? } else { String::new() };
            remote.write(&args, &stdin).await
        }
    }
}

pub async fn run(args: Vec<OsString>) -> Result<()> {
    let cli = Cli::parse_from(args.clone());
    let workspace = match cli.workspace {
        Some(path) => {
            anyhow::ensure!(
                path.is_absolute() && path.join("nucleus.toml.example").is_file(),
                "--workspace must name the absolute path to a Nucleus checkout"
            );
            // The default branch loads `.env` through Settings::load; load
            // the named workspace's `.env` so NUCLEUS_TZ resolves the same
            // way. Variables already set keep their values.
            let _ = dotenvy::from_path(path.join(".env"));
            path
        }
        None => crate::config::Settings::load()?.workspace_root()?,
    };
    let output = match Remote::for_workspace(&workspace)? {
        Some(remote) => run_remote(&remote, cli.command, forwarded(&args)?).await?,
        None => {
            let db = attention::open(&workspace).await.context("opening operator task store")?;
            let stdin = if cli.command.takes_stdin() { stdin_text()? } else { String::new() };
            let env = Env { zone: crate::claude_session::nucleus_tz(), join_repeats: false, op: None };
            execute(&db, cli.command, &stdin, &env).await?
        }
    };
    println!("{}", serde_json::to_string(&output)?);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_workspace_option_is_not_forwarded() {
        let args: Vec<OsString> = ["needs-me", "--workspace", "/w", "edit", "x", "--workspace=/v", "--from-dashboard"]
            .into_iter()
            .map(OsString::from)
            .collect();
        assert_eq!(forwarded(&args).unwrap(), ["edit", "x", "--from-dashboard"]);
    }
}
