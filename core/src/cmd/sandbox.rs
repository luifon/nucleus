//! Diagnose the work pipeline command sandbox.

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
            // Linux: repositories whose commands have the network reach the
            // host's abstract unix sockets.
            // The settings of the workspace the doctor runs for, not of the
            // folder the process started in.
            let work = match crate::sandbox::command::workspace_work_settings(&ws) {
                Ok(w) => w,
                Err(e) => {
                    checks.push(doctor::Check {
                        name: "command-sandbox-settings".into(),
                        status: doctor::Status::Warn,
                        detail: format!("{e:#}"),
                        fix: None,
                    });
                    None
                }
            };
            if work.is_none() {
                checks.push(doctor::Check {
                    name: "command-sandbox-settings".into(),
                    status: doctor::Status::Info,
                    detail: format!("no [work] repositories checked: {} has no readable nucleus.toml", ws.display()),
                    fix: None,
                });
            }
            if let Some(work) = work {
                checks.push(doctor::Check {
                    name: "command-sandbox-settings".into(),
                    status: doctor::Status::Info,
                    detail: format!("{} repositories from {}", work.repos.len(), ws.join("nucleus.toml").display()),
                    fix: None,
                });
                let open: Vec<String> = work.repos.iter().filter(|r| r.sandbox_network).map(|r| r.repo.clone()).collect();
                if let Some(w) = crate::sandbox::command::network_warning(&open) {
                    checks.push(doctor::Check { name: "command-sandbox-network".into(), status: doctor::Status::Warn, detail: w, fix: None });
                }
                // Review S-09: one repository's unsandboxed commands stop
                // merges for every repository.
                if let Some(w) = work.merge_blocked_by_unsandboxed() {
                    checks.push(doctor::Check { name: "command-sandbox-unsandboxed".into(), status: doctor::Status::Warn, detail: w, fix: None });
                }
                // Review S-03: whether each repository's programs start
                // inside the sandbox, and which paths to add when not.
                for line in crate::sandbox::command::program_probes(&work, &ws).await {
                    checks.push(line);
                }
            }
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
