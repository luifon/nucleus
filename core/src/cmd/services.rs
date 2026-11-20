//! `nucleus services` (ADR-049 C13): the service watch.
//!
//!   nucleus services check     # one pass: the control job `services-check`
//!   nucleus services show      # each service's state and the latest outages
//!
//! `check` runs as the job (a detached process) or from the operator's own
//! terminal. It runs the checks itself and records each outage's alert
//! through the library (review C13-01): an alert of source `watch` exists
//! only for a check this process ran and that failed. `show` is for the
//! operator's terminal.

use crate::caller::{self, Role};
use crate::services::{self, store};
use anyhow::{bail, Context, Result};
use clap::{Parser, Subcommand};

#[derive(Parser)]
#[command(name = "services", about = "The service watch (ADR-049 §3.7)")]
struct Cli {
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// One pass: the due checks, alerts for new outages, notices.
    Check,
    /// Each service's state and the latest outages.
    Show,
}

pub async fn run(args: Vec<std::ffi::OsString>) -> Result<()> {
    let cli = Cli::parse_from(args);
    let settings = crate::config::Settings::load().context("loading settings")?;
    let ws = settings.workspace_root()?;
    let c = caller::detect(&ws).await?;
    match cli.cmd {
        Cmd::Check => {
            if !c.is_human_terminal() && !matches!(c.role, Role::Detached) {
                bail!("services check runs as the services-check job or from the operator's terminal (caller: {:?})", c.role);
            }
            let work = crate::work::pipeline::Ctx::open(&ws, &settings).await?;
            let r = services::run_once(&work).await?;
            tracing::info!(checked = r.checked.len(), opened = ?r.opened, ended = ?r.ended, notices = ?r.notices, "services: pass");
            Ok(())
        }
        Cmd::Show => {
            if !c.is_human_terminal() {
                bail!("services show is for the operator's terminal");
            }
            let work = crate::work::pipeline::Ctx::open(&ws, &settings).await?;
            let list = services::list(&work).await?;
            let db = store::open(&ws).await?;
            if list.is_empty() {
                println!("no [[service]] in the private registry");
            }
            for s in &list {
                let st = store::state(&db, &s.name).await?;
                let (state, last) = match &st {
                    Some(t) if t.outage_id.is_some() => ("down", t.last_check.clone().unwrap_or_default()),
                    Some(t) => ("up", t.last_check.clone().unwrap_or_default()),
                    None => ("not checked yet", String::new()),
                };
                println!("{:<24} {:<16} owner {:<16} {last}", s.name, state, s.owner);
            }
            for o in store::outages(&db, 10).await? {
                println!(
                    "outage #{} {} from {} to {}{}",
                    o.id,
                    o.name,
                    o.started_at,
                    o.ended_at.as_deref().unwrap_or("now"),
                    o.after_task.as_deref().map(|t| format!(" (after its task: {t})")).unwrap_or_default()
                );
            }
            Ok(())
        }
    }
}

/// The command tree of this family (ADR-049 S4b: every subcommand is
/// forwarded, run on the replica, or refused on a worker; a test checks it).
pub fn command_tree() -> clap::Command {
    <Cli as clap::CommandFactory>::command()
}
