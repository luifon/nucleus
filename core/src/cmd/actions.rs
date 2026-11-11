//! `nucleus actions` — Nucleus's own actions from its stores (ADR-044).
//!
//!   nucleus actions list [--hours N] [--chat <jid>]
//!   nucleus actions check --turn-started <rfc3339> [--chat <jid>]   # reply on stdin
//!
//! `list` prints the code-built action list that the ADR-025 summary turn
//! and the WhatsApp DM session's start text receive. `check` prints, as
//! JSON, what the stores say about each statement of a done action in the
//! reply read from stdin. The WhatsApp bot runs both; they read the stores
//! read-only and print no message bodies.

use crate::checked_output::{self, actions, ListScope};
use anyhow::{Context, Result};
use clap::{Parser, Subcommand};
use std::io::Read;

#[derive(Parser)]
#[command(name = "actions", about = "Nucleus's own actions from its stores (ADR-044)")]
struct Cli {
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Print the action list.
    List {
        /// Hours back (default: [checked_output] list_hours).
        #[arg(long)]
        hours: Option<u32>,
        /// Only the messages queued to this WhatsApp chat (a group chat).
        #[arg(long)]
        chat: Option<String>,
    },
    /// Check the action statements of the reply on stdin; prints JSON.
    Check {
        /// When the turn that wrote the reply started (RFC 3339).
        #[arg(long)]
        turn_started: String,
        /// Only the messages queued to this WhatsApp chat (a group chat).
        #[arg(long)]
        chat: Option<String>,
    },
}

fn scope(chat: Option<String>) -> ListScope {
    match chat {
        Some(c) => ListScope::WhatsappChat(c),
        None => ListScope::Operator,
    }
}

pub async fn run(args: Vec<std::ffi::OsString>) -> Result<()> {
    let cli = Cli::parse_from(args);
    let settings = crate::config::Settings::load().context("loading settings")?;
    let root = settings.workspace_root()?;
    let mut cfg = settings.checked_output.clone();
    match cli.cmd {
        Cmd::List { hours, chat } => {
            if let Some(h) = hours {
                cfg.list_hours = h;
            }
            let text = checked_output::action_list(&root, &cfg, &scope(chat), chrono::Utc::now()).await?;
            println!("{text}");
        }
        Cmd::Check { turn_started, chat } => {
            let started = chrono::DateTime::parse_from_rfc3339(&turn_started)
                .context("--turn-started must be RFC 3339")?
                .with_timezone(&chrono::Utc);
            let mut reply = String::new();
            std::io::stdin().read_to_string(&mut reply).context("reading the reply from stdin")?;
            let stores = actions::ActionStores::in_workspace(&root);
            let findings =
                actions::check(&stores, &scope(chat), &reply, actions::CheckWindow::new(started, &cfg)).await?;
            println!("{}", serde_json::json!({ "findings": findings }));
        }
    }
    Ok(())
}
