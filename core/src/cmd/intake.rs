//! `nucleus intake` (ADR-049 C11): the operator's own words from his
//! terminal, and what intake recorded.
//!
//!   nucleus intake --words - <<'EOF'
//!   …what he wants…
//!   EOF
//!   nucleus intake show [--limit 30] [--json]
//!
//! The words become an arrival (origin `words`, source `terminal`); intake
//! runs at once: the model reads only those words, and code accepts its
//! reading only for a profile that exists and a kind in its allowed list.
//! A run it starts begins in planning; the plan's approval stays his.

use crate::caller;
use crate::intake::{self, store};
use anyhow::{bail, Context, Result};
use clap::{Parser, Subcommand};
use std::io::Read;

#[derive(Parser)]
#[command(name = "intake", about = "Give work in your own words, and show what intake recorded (ADR-049)")]
struct Cli {
    /// Your request; `-` reads stdin.
    #[arg(long)]
    words: Option<String>,
    #[command(subcommand)]
    cmd: Option<Cmd>,
}

#[derive(Subcommand)]
enum Cmd {
    /// The latest arrivals with their assignment.
    Show {
        #[arg(long, default_value_t = 30)]
        limit: i64,
        #[arg(long)]
        json: bool,
    },
}

/// Only the operator at his own terminal gives work in words or reads the
/// stored arrivals (they hold his words; review C11-11, C11-12).
pub fn check_operator(c: &caller::Caller) -> Result<()> {
    if !c.is_human_terminal() || c.inbound_hop > 0 {
        bail!("only the operator at his own terminal may use nucleus intake (caller: {:?})", c.role);
    }
    Ok(())
}

pub async fn run(args: Vec<std::ffi::OsString>) -> Result<()> {
    let cli = Cli::parse_from(args);
    let settings = crate::config::Settings::load().context("loading settings")?;
    let ws = settings.workspace_root()?;
    check_operator(&caller::detect(&ws).await?)?;
    match (cli.cmd, cli.words) {
        (Some(Cmd::Show { limit, json }), _) => {
            if !settings.work.enabled && !json {
                println!("{}", settings.work.texts.intake_pipeline_off);
            }
            let db = store::open(&ws).await?;
            let rows = store::recent(&db, limit).await?;
            if json {
                println!("{}", serde_json::to_string_pretty(&rows)?);
                return Ok(());
            }
            if rows.is_empty() {
                println!("no arrivals");
            }
            for (a, s) in rows {
                let assigned = match &s {
                    Some(s) => format!(
                        "{} {} {} by {}{}",
                        s.kind,
                        s.profile,
                        s.level,
                        s.decided_by,
                        s.started_ref.as_deref().map(|r| format!(" → {r}")).unwrap_or_default()
                    ),
                    None => a.note.clone().unwrap_or_default(),
                };
                println!("#{:<4} {:<10} {:<10} {:<10} {}", a.id, a.origin, a.source, a.state, assigned);
            }
            Ok(())
        }
        (None, Some(words)) => {
            let words = if words == "-" {
                let mut s = String::new();
                std::io::stdin().take(64 * 1024).read_to_string(&mut s)?;
                s
            } else {
                words
            };
            let words = words.trim();
            if words.is_empty() {
                bail!("the words are empty");
            }
            let work = crate::work::pipeline::Ctx::open(&ws, &settings).await?;
            // Every caller of run_once holds intake's lock (review C11-01).
            let lock = intake::lock(&ws, std::time::Duration::from_secs(120)).await?.context("intake is busy; try again")?;
            let ictx = intake::IntakeCtx::open(&work).await?.with_session_interpreter(&settings);
            let external = format!("words:{}", uuid::Uuid::new_v4().simple());
            let (id, _) = store::arrive(
                &ictx.db,
                &store::NewArrival {
                    source: "terminal",
                    external_id: &external,
                    origin: store::Origin::Words,
                    words: Some(words),
                    event_id: None,
                    repo: None,
                    service: None,
                    agent: None,
                    may_start: true,
                },
            )
            .await?;
            // Only this call's words are read (review C11-05).
            for o in intake::run_once(&ictx, &lock, Some(id)).await? {
                let (arrival, text) = match o {
                    intake::Outcome::Started { arrival, text }
                    | intake::Outcome::Unassigned { arrival, text }
                    | intake::Outcome::Unclear { arrival, text }
                    | intake::Outcome::Failed { arrival, text } => (arrival, text),
                };
                if arrival == id {
                    println!("{text}");
                }
            }
            Ok(())
        }
        (None, None) => bail!("give --words <text> (or - for stdin), or a subcommand (show)"),
    }
}
