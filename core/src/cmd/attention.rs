use crate::attention::{self, holidays, series};
use anyhow::{Context, Result};
use clap::{CommandFactory, Parser, Subcommand};
use serde_json::Value;
use std::{ffi::OsString, path::PathBuf};

#[derive(Parser)]
#[command(about = "Track actions that need the operator; JSON output")]
struct Cli {
    /// Absolute Nucleus workspace path. Defaults to the configured workspace.
    #[arg(long, global = true)]
    workspace: Option<PathBuf>,
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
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
    /// File every scheduled occurrence that is due now. The reminders tick
    /// runs this every minute.
    Materialize,
    /// Holiday calendars used for deadline notes.
    Holiday {
        #[command(subcommand)]
        command: HolidayCommand,
    },
}

#[derive(Subcommand)]
enum SeriesCommand {
    List,
    /// Add a series from a JSON object on stdin.
    Add,
    /// Update a series from a JSON object on stdin (include expected_updated_at).
    Edit {
        id: String,
    },
}

#[derive(Subcommand)]
enum HolidayCommand {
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
    fn forward_args(&self) -> Vec<String> {
        match self {
            Self::List { history: true } => vec!["list".into(), "--history".into()],
            Self::List { history: false } => vec!["list".into()],
            Self::CategoryAdd { name } => vec!["category-add".into(), "--".into(), name.clone()],
            Self::Add => vec!["add".into()],
            Self::Edit { from_dashboard, id } => {
                let mut args = vec!["edit".into()];
                if *from_dashboard {
                    args.push("--from-dashboard".into());
                }
                args.extend(["--".into(), id.clone()]);
                args
            }
            Self::History { id } => vec!["history".into(), "--".into(), id.clone()],
            Self::Import => vec!["import".into()],
            Self::Series { command } => match command {
                SeriesCommand::List => vec!["series".into(), "list".into()],
                SeriesCommand::Add => vec!["series".into(), "add".into()],
                SeriesCommand::Edit { id } => {
                    vec!["series".into(), "edit".into(), "--".into(), id.clone()]
                }
            },
            Self::Materialize => vec!["materialize".into()],
            Self::Holiday { command } => match command {
                HolidayCommand::List {
                    calendars,
                    from,
                    to,
                } => vec![
                    "holiday".into(),
                    "list".into(),
                    "--calendars".into(),
                    calendars.join(","),
                    "--from".into(),
                    from.to_string(),
                    "--to".into(),
                    to.to_string(),
                ],
                HolidayCommand::Add {
                    calendar,
                    day,
                    name,
                }
                | HolidayCommand::Remove {
                    calendar,
                    day,
                    name,
                } => vec![
                    "holiday".into(),
                    if matches!(command, HolidayCommand::Add { .. }) {
                        "add"
                    } else {
                        "remove"
                    }
                    .into(),
                    "--".into(),
                    calendar.clone(),
                    day.to_string(),
                    name.clone(),
                ],
            },
        }
    }
}

pub async fn run(args: Vec<OsString>) -> Result<()> {
    let cli = Cli::parse_from(args);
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
    let args = cli.command.forward_args();
    if let Some(code) =
        crate::swarm::forward::at_start(&workspace, "needs-me", &args, Some(command_tree()))
            .await
            .map_err(anyhow::Error::new)?
    {
        std::process::exit(code);
    }
    let db = attention::open(&workspace)
        .await
        .context("opening operator task store")?;
    let output = match cli.command {
        Command::List { history } => serde_json::to_value(attention::listing(&db, history).await?)?,
        Command::CategoryAdd { name } => {
            attention::add_category(&db, &name).await?;
            serde_json::json!({"category":name})
        }
        Command::Add => serde_json::to_value(
            attention::add(&db, serde_json::from_reader(std::io::stdin().lock())?).await?,
        )?,
        Command::Edit { from_dashboard, id } => {
            let fields: Value = serde_json::from_reader(std::io::stdin().lock())?;
            let actor = if from_dashboard { "dashboard" } else { "cli" };
            serde_json::to_value(
                attention::edit(&db, &id, attention::Edit::parse(&fields)?, &fields, actor).await?,
            )?
        }
        Command::History { id } => serde_json::to_value(attention::history(&db, &id).await?)?,
        Command::Import => {
            attention::import(&db, serde_json::from_reader(std::io::stdin().lock())?).await?
        }
        Command::Series { command } => {
            let zone = crate::claude_session::nucleus_tz();
            match command {
                SeriesCommand::List => serde_json::to_value(series::list(&db).await?)?,
                SeriesCommand::Add => serde_json::to_value(
                    series::add(
                        &db,
                        serde_json::from_reader(std::io::stdin().lock())?,
                        chrono::Utc::now(),
                        zone,
                    )
                    .await?,
                )?,
                SeriesCommand::Edit { id } => {
                    let fields: Value = serde_json::from_reader(std::io::stdin().lock())?;
                    serde_json::to_value(
                        series::edit(
                            &db,
                            &id,
                            serde_json::from_value(fields.clone())?,
                            &fields,
                            chrono::Utc::now(),
                            zone,
                        )
                        .await?,
                    )?
                }
            }
        }
        Command::Materialize => serde_json::to_value(
            series::materialize(&db, chrono::Utc::now(), crate::claude_session::nucleus_tz())
                .await?,
        )?,
        Command::Holiday { command } => match command {
            HolidayCommand::List {
                calendars,
                from,
                to,
            } => serde_json::to_value(holidays::between(&db, &calendars, from, to).await?)?,
            HolidayCommand::Add {
                calendar,
                day,
                name,
            } => {
                holidays::add(&db, &calendar, day, &name).await?;
                serde_json::json!({"calendar": calendar, "day": day, "name": name})
            }
            HolidayCommand::Remove {
                calendar,
                day,
                name,
            } => {
                serde_json::json!({"removed": holidays::remove(&db, &calendar, day, &name).await?})
            }
        },
    };
    println!("{}", serde_json::to_string(&output)?);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::caller::{ForwardedCaller, StatedRole};
    use crate::swarm::forward::{self, Class};

    #[test]
    fn attention_commands_forward_their_json_input_and_read_locally() {
        let caller = ForwardedCaller {
            node: "node-a".into(),
            role: StatedRole::Operator,
            in_session: false,
            inbound_hop: 0,
            agent: None,
        };
        for (command, stdin) in [
            (Command::Add, true),
            (
                Command::Edit {
                    from_dashboard: false,
                    id: "fixture".into(),
                },
                true,
            ),
            (
                Command::Edit {
                    from_dashboard: true,
                    id: "fixture".into(),
                },
                true,
            ),
            (Command::Import, true),
            (
                Command::CategoryAdd {
                    name: "General".into(),
                },
                false,
            ),
        ] {
            let args = command.forward_args();
            let parsed = forward::parse(command_tree(), "needs-me", &args).unwrap();
            let Class::Forward(command) = forward::entry("needs-me", &parsed.path).unwrap().class
            else {
                panic!("a ledger write should be forwarded");
            };
            assert_eq!(forward::check(command, &parsed, &caller), Ok(stdin));
        }
        for command in [
            Command::List { history: true },
            Command::History {
                id: "fixture".into(),
            },
        ] {
            let parsed =
                forward::parse(command_tree(), "needs-me", &command.forward_args()).unwrap();
            assert_eq!(
                forward::entry("needs-me", &parsed.path).unwrap().class,
                Class::Local
            );
        }
    }
}
