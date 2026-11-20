//! `nucleus intake` (ADR-049 C11, C12): work in the operator's own words.
//!
//!   nucleus intake --words - <<'EOF'      # the operator's terminal
//!   …what he wants…
//!   EOF
//!   nucleus intake latest                 # the WhatsApp DM chat session, or his terminal
//!   nucleus intake show [--limit 30] [--json]
//!
//! - `--words` and `show`: only the operator at his own terminal (no Claude
//!   session in the process tree, no agent message read).
//! - `latest` takes no text: it reads the stored operator DM rows (see
//!   `intake::surfaces::latest`). The DM chat session (a chat session with
//!   a valid task scope for the operator's DM) reads the rows its current
//!   turn covers; the operator's terminal reads the newest of the last 15
//!   minutes. Every other caller is refused.
//!
//! The model reads only those words; code accepts its reading only for a
//! profile that exists and a kind in its allowed list. A run it starts
//! begins in planning and waits for the operator's approval of its plan.

use crate::caller::{self, Role};
use crate::intake::{self, store, surfaces};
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
    /// Read the operator's stored DM messages (no text argument): the DM
    /// chat session's current turn, or from his terminal the newest one.
    Latest,
}

/// Only the operator at his own terminal gives work in words or reads the
/// stored arrivals (they hold his words; review C11-11, C11-12).
pub fn check_operator(c: &caller::Caller) -> Result<()> {
    if !c.is_human_terminal() || c.inbound_hop > 0 {
        bail!("only the operator at his own terminal may use nucleus intake (caller: {:?})", c.role);
    }
    Ok(())
}

/// Who may run `intake latest` (ADR-049 C12): the DM chat session (its chat
/// id), or the operator at his own terminal (`None`). A turn that read an
/// agent message, a worker, any other session and a detached process are
/// refused. As ADR-033 says, these checks are not isolation.
pub fn latest_caller(c: &caller::Caller) -> Result<Option<String>> {
    if c.inbound_hop > 0 {
        bail!("this turn read a message from another agent; intake latest needs the operator's own message");
    }
    match &c.role {
        Role::Chat { origin, chat } if origin == "whatsapp-dm" => Ok(Some(chat.clone())),
        _ if c.is_human_terminal() => Ok(None),
        role => bail!("only the WhatsApp DM chat session and the operator's terminal may run intake latest (caller: {role:?})"),
    }
}

pub async fn run(args: Vec<std::ffi::OsString>) -> Result<()> {
    let cli = Cli::parse_from(args);
    let settings = crate::config::Settings::load().context("loading settings")?;
    let ws = settings.workspace_root()?;
    let c = caller::detect(&ws).await?;
    match (cli.cmd, cli.words) {
        (Some(Cmd::Latest), _) => {
            let chat = latest_caller(&c)?;
            let work = crate::work::pipeline::Ctx::open(&ws, &settings).await?;
            let lock = intake::lock(&ws, std::time::Duration::from_secs(120)).await?.context("intake is busy; try again")?;
            let ictx = intake::IntakeCtx::open(&work).await?.with_session_interpreter(&settings);
            let rows = surfaces::latest(&ictx, &lock, chat.as_deref()).await?;
            let taken = rows.iter().filter(|r| matches!(r, surfaces::LatestRow::Taken(_))).count();
            for (i, r) in rows.iter().enumerate() {
                match r {
                    surfaces::LatestRow::NotTaken => println!("message {}: not taken (the issue pipeline handled it, or intake before)", i + 1),
                    surfaces::LatestRow::Taken(o) => println!("message {}: {}", i + 1, surfaces::outcome_text(o)),
                }
            }
            if rows.is_empty() {
                println!("no stored operator message waits");
            } else if taken == rows.len() {
                // The operator got intake's answers: the session sends no reply.
                println!("{}", settings.work.texts.intake_handled);
            }
            Ok(())
        }
        (Some(Cmd::Show { limit, json }), _) => {
            check_operator(&c)?;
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
            check_operator(&c)?;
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
            let (_, o) = surfaces::from_words(&ictx, &lock, "terminal", &external, words, "text").await?;
            println!("{}", surfaces::outcome_text(&o));
            Ok(())
        }
        (None, None) => bail!("give --words <text> (or - for stdin), or a subcommand (show, latest)"),
    }
}

/// The command tree of this family (ADR-049 S4b: every subcommand is
/// forwarded, run on the replica, or refused on a worker; a test checks it).
pub fn command_tree() -> clap::Command {
    <Cli as clap::CommandFactory>::command()
}
