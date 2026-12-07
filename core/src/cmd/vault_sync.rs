//! Maintain the credential exclusions in the vault's sync ignore file.

use crate::config::Settings;
use crate::proc_tree::{self, Origin};
use crate::vault::stignore;
use anyhow::{bail, Result};
use clap::{Parser, Subcommand};

#[derive(Parser)]
#[command(name = "vault-sync", about = "Vault sync credential exclusions")]
struct Cli {
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Regenerate the credential block in .stignore.
    Stignore {
        /// Print the block instead of updating .stignore.
        #[arg(long)]
        print: bool,
    },
}

pub async fn run(args: Vec<std::ffi::OsString>) -> Result<()> {
    let Cmd::Stignore { print } = Cli::parse_from(args).cmd;
    let origin = tokio::task::spawn_blocking(proc_tree::origin).await?;
    if !matches!(origin, Origin::Terminal | Origin::OperatorSession { .. }) {
        bail!("run vault-sync stignore from the operator's terminal or session");
    }
    let settings = Settings::load()?;
    let vault = settings.obsidian.vault_dir();
    let regex = settings.vault_search.credential_content_regex;
    tokio::task::spawn_blocking(move || -> Result<()> {
        let excluded = stignore::collect(&vault, &regex)?;
        if print {
            print!("{}", stignore::block(&excluded));
        } else {
            let changed = stignore::write(&vault, &excluded)?;
            println!(
                ".stignore {}: {} name patterns, {} folded names, {} flagged notes",
                if changed { "updated" } else { "unchanged" },
                excluded.globs.len(),
                excluded.names.len(),
                excluded.notes.len()
            );
        }
        Ok(())
    }).await?
}
