//! `nucleus areas` — area agents (ADR-042 §5): one agent per area of the
//! operator's life, defined in the private registry (`[[area]]`, with its
//! permission and its folder).
//!
//! Examples:
//!   nucleus areas list
//!   nucleus areas run <name> --request - <<'EOF'
//!   …what the operator asks the area agent…
//!   EOF
//!
//! `run` starts an ADR-033 task that runs as the area agent: the area's
//! agent label (usage, approvals and the track record count per agent), its
//! accepted knowledge in the worker's system prompt, its permission
//! (`read-only` or `code`) and its folder. From the WhatsApp DM session the
//! result goes back to the DM.

use crate::agents::{Registry, pipeline_repos, profiles};
use anyhow::{Context, Result, bail};
use clap::{Parser, Subcommand};

#[derive(Parser)]
#[command(name = "areas", about = "Area agents (ADR-042 §5)")]
struct Cli {
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// List the area agents.
    List {
        #[arg(long)]
        json: bool,
    },
    /// Start a session of an area agent as a background task.
    Run {
        /// The area agent's name.
        name: String,
        /// What the operator asks; `-` reads it from stdin.
        #[arg(long)]
        request: String,
        /// operator | model.
        #[arg(long, default_value = "operator")]
        requested_by: String,
    },
}

pub async fn run(args: Vec<std::ffi::OsString>) -> Result<()> {
    let cli = Cli::parse_from(args);
    let settings = crate::config::Settings::load().context("loading settings")?;
    let ws = settings.workspace_root()?;
    let registry = Registry::load_workspace(&ws, &pipeline_repos(&settings))?;
    let areas: Vec<&profiles::Profile> = registry.profiles.iter().filter(|p| p.kind == profiles::ProfileKind::Area).collect();
    match cli.cmd {
        Cmd::List { json } => {
            if json {
                println!("{}", serde_json::to_string_pretty(&areas)?);
                return Ok(());
            }
            if areas.is_empty() {
                println!("no area agents (add one as [[area]] in .nucleus/agents/registry.toml)");
            }
            for p in areas {
                println!(
                    "{:<24} {:<10} {}",
                    p.name,
                    match p.permission.unwrap_or_default() {
                        profiles::Permission::ReadOnly => "read-only",
                        profiles::Permission::Code => "code",
                    },
                    p.workdir.as_deref().unwrap_or("(workspace)")
                );
            }
            Ok(())
        }
        Cmd::Run { name, request, requested_by } => {
            let request = if request == "-" {
                use std::io::Read;
                let mut s = String::new();
                std::io::stdin().take(64 * 1024).read_to_string(&mut s)?;
                s
            } else {
                request
            };
            let pool = crate::skill_learner::open(&ws).await?;
            // The folder and the permission come from the registry bytes
            // whose hash was checked (review M1).
            let trusted = crate::agents::trust::trusted_profiles(
                &pool,
                &ws,
                &Registry::load_from(ws.join("agents.toml"))?,
                &pipeline_repos(&settings),
            )
            .await?;
            let Some(p) = trusted.iter().find(|p| p.kind == profiles::ProfileKind::Area && p.name == name) else {
                let names: Vec<&str> = areas.iter().map(|p| p.name.as_str()).collect();
                bail!("there is no area agent `{name}` (areas: {})", if names.is_empty() { "none".into() } else { names.join(", ") });
            };
            let t = crate::agents::profile_task::area_session(&ws, &pool, p, &request).await?;
            let task = crate::cmd::tasks::start_profile_task(&ws, &settings, t, &requested_by).await?;
            println!(
                "started the area agent {} (task {}). The result goes to {} when it is ready; check it with: nucleus tasks status {}",
                p.name,
                task.short_id(),
                task.origin,
                task.short_id()
            );
            Ok(())
        }
    }
}
