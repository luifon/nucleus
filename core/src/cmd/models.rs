//! Display the model provider settings. The model list check and the
//! monthly comparison were removed (ADR-052, third round).

use crate::models::ModelsConfig;
use anyhow::Result;
use clap::{Parser, Subcommand};

#[derive(Parser)]
#[command(name = "models", about = "Model provider settings and recent work sessions (ADR-049)")]
struct Cli {
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Print providers and the Claude Code fallback.
    Show,
    /// The Claude Code fallback model of the table in the current folder's
    /// nucleus.toml, as JSON `{"fallback": …, "refused": …}`: the model only
    /// when the table passes every rule (review C2-02). The WhatsApp bot
    /// runs this in its workspace root.
    Fallback,
}

pub async fn run(args: Vec<std::ffi::OsString>) -> Result<()> {
    let cli = Cli::parse_from(args);
    match cli.cmd {
        Cmd::Fallback => {
            let root = std::env::current_dir()?;
            println!("{}", serde_json::to_string(&crate::models::fallback_report(&root))?);
            Ok(())
        }
        Cmd::Show => {
            let settings = crate::config::Settings::load()?;
            print!("{}", render(&settings.models));
            Ok(())
        }
    }
}

/// The table and the latest choices as text.
pub fn render(t: &ModelsConfig) -> String {
    let mut s = String::new();
    s.push_str(&format!(
        "Claude Code fallback model: {}\n",
        t.claude_code_fallback.as_deref().unwrap_or("none (no fallback retry)")
    ));
    if t.providers.is_empty() {
        s.push_str("\nProviders: none\n");
    } else {
        s.push_str("\nProviders:\n");
        for p in &t.providers {
            let terms = p.no_training.as_ref().map(|n| format!("checked {} ({})", n.checked_on, n.source)).unwrap_or_else(|| "not checked".into());
            s.push_str(&format!(
                "  {} — runner {}, {}, sessions {}, no training: {}\n    allowed: {}\n",
                p.name,
                p.runner,
                if p.main_vendor { "main vendor" } else { "not a main vendor" },
                if p.max_sessions == 0 { "no limit".to_string() } else { p.max_sessions.to_string() },
                terms,
                if p.allowed.is_empty() { "none".to_string() } else { p.allowed.join(", ") },
            ));
        }
    }
    s.push_str("\nNew sessions use the configured Claude Code account’s default model.\n");
    s
}

/// The command tree of this family (ADR-049 S4b: every subcommand is
/// forwarded, run on the replica, or refused on a worker; a test checks it).
pub fn command_tree() -> clap::Command {
    <Cli as clap::CommandFactory>::command()
}
