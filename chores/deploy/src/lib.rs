//! Job templates generated from the manifest for one installation.
pub mod units;

use anyhow::{bail, Result};
use clap::{Parser, Subcommand};
use nucleus_core::proc_tree::{self, Origin};
use std::ffi::OsString;
use std::path::{Path, PathBuf};
#[derive(Parser)]
#[command(name = "deploy", about = "Deployment job templates")]
struct Cli {
    #[arg(long, global = true)]
    root: Option<PathBuf>,
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    Units {
        #[command(subcommand)]
        cmd: UnitsCmd,
    },
}

#[derive(Subcommand)]
enum UnitsCmd {
    Check,
    Write,
    List {
        #[arg(long)]
        units: bool,
    },
}

fn workspace_root(given: Option<PathBuf>) -> PathBuf {
    if let Some(r) = given {
        return r;
    }
    if let Ok(r) = std::env::var("NUCLEUS_WORKSPACE_ROOT") {
        if !r.is_empty() {
            return PathBuf::from(r);
        }
    }
    nucleus_core::restore_gate::roots_of_this_process()
        .into_iter()
        .next()
        .unwrap_or_else(|| std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")))
}

fn authorize(origin: &Origin, cmd: &Cmd) -> Result<()> {
    let read = matches!(
        cmd,
        Cmd::Units { cmd: UnitsCmd::Check | UnitsCmd::List { .. } }
    );
    match origin {
        Origin::Unknown(r) => bail!("nucleus deploy cannot identify its caller: {r}"),
        _ if read => Ok(()),
        Origin::Terminal | Origin::OperatorSession { .. } => Ok(()),
        Origin::Nucleus(_) => bail!("a Nucleus session may only read (`deploy units check|list`)"),
        Origin::Detached => bail!("run this from a terminal"),
    }
}
pub async fn run(args: Vec<OsString>) -> Result<()> {
    let cli = Cli::parse_from(args);
    authorize(&proc_tree::classify(&proc_tree::snapshot()), &cli.cmd)?;
    let root = workspace_root(cli.root);
    nucleus_core::restore_gate::check("deploy", std::slice::from_ref(&root))?;
    match cli.cmd {
        Cmd::Units { cmd } => run_units(&root, cmd),
    }
}

fn run_units(root: &Path, cmd: UnitsCmd) -> Result<()> {
    let m = units::Manifest::load(root)?;
    match cmd {
        UnitsCmd::Check => {
            let drift = units::check(root, &m)?;
            if drift.is_empty() {
                println!("the templates match tools/jobs.toml ({} jobs)", m.job.len());
                return Ok(());
            }
            for d in &drift {
                println!("{d}");
            }
            bail!("{} template(s) drifted; run `nucleus deploy units write`", drift.len());
        }
        UnitsCmd::Write => {
            let changed = units::write(root, &m)?;
            if changed.is_empty() {
                println!("the templates already match tools/jobs.toml");
            }
            for c in changed {
                println!("{c}");
            }
            Ok(())
        }
        UnitsCmd::List { units: as_units } => {
            for j in &m.job {
                    println!("{}", if as_units { j.unit() } else { j.name.clone() });
                }
            Ok(())
        }
    }
}
