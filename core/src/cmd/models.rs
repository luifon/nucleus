//! `nucleus models show` — the one table of models (ADR-049 §4.2, package
//! C2: `[models]` in `nucleus.toml`, `crate::models`) and the latest choice
//! made at dispatch per level (`level_choices` in work.db). Read-only.

use crate::models::{ModelsConfig, LEVELS};
use anyhow::Result;
use clap::{Parser, Subcommand};

#[derive(Parser)]
#[command(name = "models", about = "The table of models per level and the latest choice per level (ADR-049)")]
struct Cli {
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Print the table (providers, levels with their entries, the Claude
    /// Code fallback) and the latest choice per level.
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
            let ws = settings.workspace_root()?;
            let (latest, unlisted) = if ws.join(crate::work::WORK_DB_PATH).exists() {
                match crate::work::store::open_read_only(&ws).await {
                    Ok(pool) if crate::work::store::schema_ready(&pool).await => (
                        crate::work::store::latest_choices(&pool).await.unwrap_or_default(),
                        crate::work::store::unlisted_models(&pool).await.unwrap_or_default(),
                    ),
                    _ => (Vec::new(), Vec::new()),
                }
            } else {
                (Vec::new(), Vec::new())
            };
            print!("{}", render(&settings.models, &latest));
            if !unlisted.is_empty() {
                println!("\nModels outside their provider's allowed list that answered (review C2-05):");
                for m in unlisted {
                    println!("  #{} {} (provider {}, task {}, {})", m.id, m.model, m.provider, m.task_id.chars().take(8).collect::<String>(), m.seen_at);
                }
            }
            Ok(())
        }
    }
}

/// The table and the latest choices as text.
pub fn render(t: &ModelsConfig, latest: &[crate::work::store::LevelChoice]) -> String {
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
    s.push_str("\nLevels:\n");
    for level in LEVELS {
        match t.levels.iter().find(|l| l.level == level) {
            None => s.push_str(&format!("  {level}: claude-code, the program's default model (no [[models.level]] table)\n")),
            Some(l) => {
                s.push_str(&format!("  {level}:\n"));
                for (i, u) in l.entries.iter().enumerate() {
                    let what = if i == 0 { "first".to_string() } else { format!("fallback {i}") };
                    let pin = match (&u.model, &u.reason, &u.review_on) {
                        (Some(m), r, d) => format!("{m} — {}, review on {}", r.as_deref().unwrap_or("?"), d.as_deref().unwrap_or("?")),
                        (None, ..) => "the program's default model".into(),
                    };
                    s.push_str(&format!("    {what}: {} — {pin}\n", u.provider));
                }
            }
        }
    }
    s.push_str("\nLatest choice per level:\n");
    if latest.is_empty() {
        s.push_str("  none yet\n");
    }
    for c in latest {
        s.push_str(&format!(
            "  {}: {} {} ({}) for run #{} {} at {} — {}\n",
            c.level,
            c.runner,
            c.model,
            c.provider.as_deref().unwrap_or("default table"),
            c.run_id,
            c.role,
            c.chosen_at,
            c.why
        ));
    }
    s
}
