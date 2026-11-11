//! `nucleus agents` subcommands of ADR-042 §6 and §8 (filled by later
//! parts).

use anyhow::Result;
use clap::Subcommand;

#[derive(Subcommand)]
pub enum MoreCmd {}

pub(super) async fn run(_e: &super::agents::Env, cmd: MoreCmd) -> Result<()> {
    match cmd {}
}
