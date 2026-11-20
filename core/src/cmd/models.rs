//! `nucleus models show` — the one table of models (ADR-049 §4.2, package
//! C2: `[models]` in `nucleus.toml`, `crate::models`) and the latest choice
//! made at dispatch per level (`level_choices` in work.db). Read-only.
//!
//! Package C6 (`crate::models::check`): `check` (the daily read of each
//! provider's model list into `memory/models.db`), `record` (per model, from
//! work.db read only), `due` (exit 0 when the monthly comparison is due:
//! the condition of its reminder), `recommendation dismiss`. None of them
//! edits `nucleus.toml`.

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
    /// The daily read of each provider's model list (the `models-check`
    /// job): stores the ids in memory/models.db and names new models.
    Check {
        #[arg(long)]
        json: bool,
    },
    /// Per model: items built, items joined without a resolve, runs whose
    /// review of the integration commit had no high finding (work.db, read
    /// only).
    Record {
        #[arg(long)]
        json: bool,
        /// The monthly comparison's input: the stored lists (ids inside a
        /// data fence) and the record. Records nothing: the comparison is
        /// recorded when its reply is delivered.
        #[arg(long)]
        for_comparison: bool,
    },
    /// Exit 0 when the monthly comparison is due (none this month, or a
    /// provider added a model since the last one); 1 otherwise.
    Due,
    /// The comparison's open recommendation.
    Recommendation {
        #[command(subcommand)]
        cmd: RecommendationCmd,
    },
}

#[derive(Subcommand)]
enum RecommendationCmd {
    /// Print it (plain text).
    Show,
    /// Close it (the operator's terminal).
    Dismiss,
}

pub async fn run(args: Vec<std::ffi::OsString>) -> Result<()> {
    let cli = Cli::parse_from(args);
    match cli.cmd {
        Cmd::Check { json } => {
            let settings = crate::config::Settings::load()?;
            let ws = settings.workspace_root()?;
            let reads = crate::models::check::check(&ws, &settings.models, settings.instance.test, chrono::Utc::now()).await?;
            if json {
                println!("{}", serde_json::to_string_pretty(&reads)?);
                return Ok(());
            }
            for r in &reads {
                match r.status.as_str() {
                    "ok" => println!("{}: {} model(s){}", r.provider, r.models, if r.new_models.is_empty() { String::new() } else { format!("; new: {}", r.new_models.join(", ")) }),
                    "not-available" => println!("{}: not available ({})", r.provider, r.detail),
                    _ => println!("{}: the read failed ({})", r.provider, r.detail),
                }
            }
            if reads.is_empty() {
                println!("no provider in [models]");
            }
            Ok(())
        }
        Cmd::Record { json, for_comparison } => {
            let settings = crate::config::Settings::load()?;
            let ws = settings.workspace_root()?;
            // work.db read only, through the read-only open (C1's fence).
            let record = if ws.join(crate::work::WORK_DB_PATH).exists() {
                let pool = crate::work::store::open_read_only(&ws).await?;
                let r = if crate::work::store::schema_ready(&pool).await { crate::models::check::record(&pool).await? } else { Vec::new() };
                pool.close().await;
                r
            } else {
                Vec::new()
            };
            let lists = match crate::models::check::open_read_only(&ws).await? {
                Some(pool) => {
                    let l = crate::models::check::lists(&pool).await;
                    pool.close().await;
                    l?
                }
                None => Default::default(),
            };
            if for_comparison {
                // Review C6R-4: printing the input records nothing; the
                // fire's delivery records the comparison.
                print!("{}", crate::models::check::comparison_input(&lists, &record));
                return Ok(());
            }
            if json {
                println!("{}", serde_json::to_string_pretty(&record)?);
                return Ok(());
            }
            println!("{:<16} {:<32} {:>6} {:>13} {:>9} {:>13}", "provider", "model", "built", "joined clean", "reviewed", "review clean");
            for r in &record {
                println!(
                    "{:<16} {:<32} {:>6} {:>13} {:>9} {:>13}",
                    r.provider, r.model, r.items_built, r.items_joined_clean, r.runs_reviewed, r.runs_review_clean
                );
            }
            Ok(())
        }
        Cmd::Due => {
            let settings = crate::config::Settings::load()?;
            let ws = settings.workspace_root()?;
            let pool = crate::models::check::open(&ws).await?;
            let due = crate::models::check::due(&pool, chrono::Utc::now(), crate::claude_session::nucleus_tz()).await;
            pool.close().await;
            std::process::exit(if due? { 0 } else { 1 });
        }
        Cmd::Recommendation { cmd } => {
            let settings = crate::config::Settings::load()?;
            let ws = settings.workspace_root()?;
            match cmd {
                RecommendationCmd::Show => {
                    let Some(pool) = crate::models::check::open_read_only(&ws).await? else {
                        println!("no recommendation");
                        return Ok(());
                    };
                    match crate::models::check::open_recommendation(&pool).await? {
                        Some((id, text, at)) => println!("recommendation #{id} (filed {at}; model text, not applied):\n{text}"),
                        None => println!("no recommendation"),
                    }
                    pool.close().await;
                }
                RecommendationCmd::Dismiss => {
                    super::agents::require_human(&crate::caller::detect(&ws).await?, "dismiss a model recommendation")?;
                    let pool = crate::models::check::open(&ws).await?;
                    let done = crate::models::check::dismiss_recommendation(&pool).await?;
                    pool.close().await;
                    println!("{}", if done { "dismissed" } else { "no recommendation was open" });
                }
            }
            Ok(())
        }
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

/// The command tree of this family (ADR-049 S4b: every subcommand is
/// forwarded, run on the replica, or refused on a worker; a test checks it).
pub fn command_tree() -> clap::Command {
    <Cli as clap::CommandFactory>::command()
}
