use crate::{attention, claude_session::nucleus_tz, config::Settings, home};
use anyhow::Result;
use chrono::{NaiveDate, Utc};
use clap::{Parser, Subcommand};
use std::ffi::OsString;

#[derive(Parser)]
#[command(about = "Read the shared Home widget feeds as JSON")]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Read the attention queue, date order, counts and history.
    Attention,
    /// Read calendar events and their day assignments for the selected period.
    Calendar {
        date: NaiveDate,
        #[arg(long, value_enum, default_value = "week")]
        period: home::CalendarPeriod,
    },
    /// Read the configured study progress snapshot.
    Study,
    /// Read the configured vault widgets and links.
    Vault,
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
                let (listing, origin, pending) = remote.listing(true).await?;
                serde_json::to_value(home::attention_home_from(listing, origin, pending, now, zone))?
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
        Command::Calendar { date, period } => serde_json::to_value(
            home::calendar(&home::Sources::from_env(), date, period, zone).await?,
        )?,
        Command::Study => serde_json::to_value(home::study(&home::Sources::from_env()).await?)?,
        Command::Vault => serde_json::to_value(
            home::vault_home(
                &settings.obsidian.vault_dir(),
                &workspace,
                &home::Sources::from_env(),
                &settings.home,
                now,
                now.with_timezone(&zone).date_naive(),
            )
            .await?,
        )?,
    };
    println!("{}", serde_json::to_string(&output)?);
    Ok(())
}
