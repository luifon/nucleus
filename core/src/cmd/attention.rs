use crate::attention;
use anyhow::{Context, Result};
use clap::{Parser, Subcommand};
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
