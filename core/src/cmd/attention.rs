use crate::attention::remote::{Read, Remote};
use crate::attention::{self, holidays, series};
use anyhow::{Context, Result};
use clap::{CommandFactory, Parser, Subcommand};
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
#[derive(Subcommand)]
pub(crate) enum Command {
    List {
        /// Include completed, cancelled, and non-operator legacy records.
        #[arg(long)]
        history: bool,
    },
    /// Add an operator-approved category.
    CategoryAdd { name: String },
    /// File a task from a JSON object on stdin.
    Add {
        /// The change id of an add kept on another machine; the same id
        /// files one task however often it is applied.
        #[arg(long, hide = true)]
        change_id: Option<String>,
        /// When the add was requested (RFC 3339), for the repeat window.
        #[arg(long, hide = true)]
        requested_at: Option<String>,
    },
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
    /// Holiday calendars used for deadline notes.
    Holiday {
        #[command(subcommand)]
        command: HolidayCommand,
    },
}

#[derive(Subcommand)]
pub(crate) enum SeriesCommand {
    List,
    /// Add a series from a JSON object on stdin.
    Add,
    /// Update a series from a JSON object on stdin (include expected_updated_at).
    Edit {
        id: String,
    },
}

#[derive(Subcommand)]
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
            Command::Add { .. }
                | Command::Edit { .. }
                | Command::Import
                | Command::Series { command: SeriesCommand::Add | SeriesCommand::Edit { .. } }
        )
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

/// Run `command` on a ledger. `stdin` is the request body of the commands
/// that take one.
pub(crate) async fn execute(db: &sqlx::SqlitePool, command: Command, stdin: &str, zone: chrono_tz::Tz) -> Result<Value> {
    if let Some(read) = command.as_read() {
        return read.run(db).await;
    }
    Ok(match command {
        Command::CategoryAdd { name } => {
            attention::add_category(db, &name).await?;
            serde_json::json!({"category":name})
        }
        Command::Add { change_id, requested_at } => {
            let requested_at = match requested_at {
                Some(text) => chrono::DateTime::parse_from_rfc3339(&text)
                    .map_err(|e| attention::Refused(format!("--requested-at: {e}")))?
                    .to_utc(),
                None => chrono::Utc::now(),
            };
            serde_json::to_value(attention::add_with(db, parse(stdin)?, change_id.as_deref(), requested_at).await?)?
        }
        Command::Edit { from_dashboard, id } => {
            let fields: Value = parse(stdin)?;
            let actor = if from_dashboard { "dashboard" } else { "cli" };
            serde_json::to_value(attention::edit(db, &id, attention::Edit::parse(&fields)?, &fields, actor).await?)?
        }
        Command::Import => attention::import(db, parse(stdin)?).await?,
        Command::Series { command } => match command {
            SeriesCommand::Add => {
                serde_json::to_value(series::add(db, parse(stdin)?, chrono::Utc::now(), zone).await?)?
            }
            SeriesCommand::Edit { id } => {
                let fields: Value = parse(stdin)?;
                serde_json::to_value(
                    series::edit(db, &id, parse(stdin)?, &fields, chrono::Utc::now(), zone).await?,
                )?
            }
            SeriesCommand::List => unreachable!("a read"),
        },
        Command::Materialize => serde_json::to_value(series::materialize(db, chrono::Utc::now(), zone).await?)?,
        Command::ReminderFired { reminder, day } => {
            serde_json::to_value(series::reminder_fired(db, reminder, day).await?)?
        }
        Command::Holiday { command } => match command {
            HolidayCommand::Add { calendar, day, name } => {
                holidays::add(db, &calendar, day, &name).await?;
                serde_json::json!({"calendar": calendar, "day": day, "name": name})
            }
            HolidayCommand::Remove { calendar, day, name } => {
                serde_json::json!({"removed": holidays::remove(db, &calendar, day, &name).await?})
            }
            HolidayCommand::List { .. } => unreachable!("a read"),
        },
        Command::List { .. } | Command::History { .. } => unreachable!("a read"),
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
    if let Command::Add { change_id: None, requested_at: None } = command {
        let input = parse(&stdin_text()?)?;
        return Ok(remote.add(input).await?.into_output());
    }
    let stdin = if command.takes_stdin() { stdin_text()? } else { String::new() };
    remote.write(&args, &stdin).await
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
            execute(&db, cli.command, &stdin, crate::claude_session::nucleus_tz()).await?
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
