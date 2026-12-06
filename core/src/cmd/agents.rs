//! Operator commands for learned skill edits and reviewer trust.

use crate::caller::{Caller, Role};
use anyhow::{Result, bail};
use clap::Parser;
use std::path::PathBuf;

#[derive(Parser)]
#[command(name = "agents", about = "Learned skill edits and reviewer trust")]
struct Cli {
    #[command(subcommand)]
    cmd: super::agents_more::MoreCmd,
}

pub(super) struct Env {
    pub ws: PathBuf,
    pub settings: crate::config::Settings,
}

pub(super) fn require_operator(caller: &Caller, what: &str) -> Result<()> {
    if caller.role != Role::Operator {
        bail!("only the operator may {what} (caller: {:?})", caller.role);
    }
    if caller.inbound_hop > 0 {
        bail!("this turn is reacting to an agent message; {what} from a turn of your own");
    }
    Ok(())
}

/// The operator at a terminal, with no Claude session in the process tree.
pub(super) fn require_human(caller: &Caller, what: &str) -> Result<()> {
    require_operator(caller, what)?;
    if !caller.is_human_terminal() {
        bail!(
            "only the operator at a terminal may {what}: a Claude session (also one the operator started) may file \
             suggestions but not decide them. Run the command in a terminal"
        );
    }
    Ok(())
}

pub async fn run(args: Vec<std::ffi::OsString>) -> Result<()> {
    let cli = Cli::parse_from(args);
    let settings = crate::config::Settings::load()?;
    let ws = settings.workspace_root()?;
    super::agents_more::run(&Env { ws, settings }, cli.cmd).await
}

pub fn command_tree() -> clap::Command {
    <Cli as clap::CommandFactory>::command()
}
