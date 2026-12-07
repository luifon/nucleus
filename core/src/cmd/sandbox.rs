//! Diagnose the command sandbox.

use anyhow::{Result, bail};
use clap::{Parser, Subcommand};
use std::path::PathBuf;
use crate::sandbox::doctor;

#[derive(Parser)]
#[command(name = "sandbox")]
struct Cli {
    #[arg(long, global = true)]
    workspace: Option<PathBuf>,
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    Doctor {
        #[arg(long)]
        json: bool,
    },
}

pub async fn run(args: Vec<std::ffi::OsString>) -> Result<()> {
    let cli = Cli::parse_from(args);
    let ws = crate::config::resolve_workspace_root(&std::env::current_dir()?, cli.workspace.as_deref())?;
    if !ws.is_absolute() {
        bail!("the workspace must be an absolute path: {}", ws.display());
    }
    match cli.cmd {
        Cmd::Doctor { json } => {
            let mut checks = Vec::new();
            // Repository commands (package "sandboxed commands"): whether a
            // command sandbox can be set up and applies on this machine.
            let (ok, detail, fix) = crate::sandbox::command::doctor_line().await;
            checks.push(doctor::Check {
                name: "command-sandbox".into(),
                status: if ok { doctor::Status::Ok } else { doctor::Status::Missing },
                detail,
                fix,
            });
            if json {
                println!("{}", serde_json::to_string_pretty(&checks)?);
            } else {
                for c in &checks {
                    let tag = match c.status {
                        doctor::Status::Ok => "ok     ",
                        doctor::Status::Missing => "MISSING",
                        doctor::Status::Warn => "warn   ",
                        doctor::Status::Info => "info   ",
                    };
                    println!("{tag} {}: {}", c.name, c.detail);
                    if let Some(f) = &c.fix {
                        if c.status != doctor::Status::Ok {
                            println!("        fix (not run): {f}");
                        }
                    }
                }
            }
            if !doctor::passed(&checks) {
                std::process::exit(1);
            }
        }
    }
    Ok(())
}
