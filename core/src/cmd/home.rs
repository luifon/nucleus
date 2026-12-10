use crate::{attention, claude_session::nucleus_tz, config::Settings, home};
use anyhow::Result;
use chrono::Utc;
use clap::{Parser, Subcommand};
use std::ffi::OsString;

// `nucleus home attention`. The calendar, study and vault feeds were
// removed in ADR-052's eleventh round (the dashboard's `/api/home` routes
// serve them); `attention` stays while an operator-local producer outside
// the repository may still read it.
#[derive(Parser)]
#[command(about = "Read the shared Home attention feed as JSON")]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Read the attention queue, date order, counts and history.
    Attention,
}

pub async fn run(args: Vec<OsString>) -> Result<()> {
    let cli = Cli::parse_from(args);
    let settings = Settings::load()?;
    let workspace = settings.workspace_root()?;
    let zone = nucleus_tz();
    let now = Utc::now();
    let output = match cli.command {
        Command::Attention => match attention::remote::Remote::for_workspace(&workspace)? {
            Some(remote) => {
                let (listing, origin, notes) = remote.listing(true).await?;
                serde_json::to_value(home::attention_home_from(listing, origin, notes, now, zone))?
            }
            None => {
                let db = attention::open(&workspace).await?;
                serde_json::to_value(home::attention_home(
                    attention::listing(&db, true).await?,
                    now,
                    zone,
                ))?
            }
        },
    };
    println!("{}", serde_json::to_string(&output)?);
    Ok(())
}
