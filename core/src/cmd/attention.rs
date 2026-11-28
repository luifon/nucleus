use crate::attention;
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
    Edit { id: String },
    /// Read the original source record and the full event history.
    History { id: String },
    /// Import a complete source snapshot from JSON on stdin.
    Import,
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
            Self::Edit { id } => vec!["edit".into(), "--".into(), id.clone()],
            Self::History { id } => vec!["history".into(), "--".into(), id.clone()],
            Self::Import => vec!["import".into()],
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
            path
        }
        None => crate::config::Settings::load()?.workspace_root()?,
    };
    let args = cli.command.forward_args();
    if let Some(code) = crate::swarm::forward::at_start(
        &workspace, "needs-me", &args, Some(command_tree()),
    ).await.map_err(anyhow::Error::new)? {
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
        Command::Edit { id } => {
            let fields: Value = serde_json::from_reader(std::io::stdin().lock())?;
            serde_json::to_value(
                attention::edit(&db, &id, serde_json::from_value(fields.clone())?, &fields).await?,
            )?
        }
        Command::History { id } => serde_json::to_value(attention::history(&db, &id).await?)?,
        Command::Import => {
            attention::import(&db, serde_json::from_reader(std::io::stdin().lock())?).await?
        }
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
            (Command::Edit { id: "fixture".into() }, true),
            (Command::Import, true),
            (Command::CategoryAdd { name: "General".into() }, false),
        ] {
            let args = command.forward_args();
            let parsed = forward::parse(command_tree(), "needs-me", &args).unwrap();
            let Class::Forward(command) = forward::entry("needs-me", &parsed.path).unwrap().class else {
                panic!("a ledger write should be forwarded");
            };
            assert_eq!(forward::check(command, &parsed, &caller), Ok(stdin));
        }
        for command in [Command::List { history: true }, Command::History { id: "fixture".into() }] {
            let parsed = forward::parse(command_tree(), "needs-me", &command.forward_args()).unwrap();
            assert_eq!(forward::entry("needs-me", &parsed.path).unwrap().class, Class::Local);
        }
    }
}
