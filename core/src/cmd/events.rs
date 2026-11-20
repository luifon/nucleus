//! `nucleus events` — the generic event recorder for scripts (ADR-036).
//!
//! A script that watches something (a homelab alert, a mailbox) reports it
//! as an event in the common record; the store deduplicates by
//! `(source, external id)`, so a script can report the same thing on every
//! run. An event becomes work only through intake's rules (ADR-049 C11,
//! ruling D11.2): an open event of kind `alert` naming a service
//! (`--service`) is assigned to the profile that owns the service; other
//! events are recorded only. (`--accept`, which made an event a pipeline
//! item, is gone; a run from the terminal is `nucleus work start`.)
//!
//!   nucleus events emit --source watcher --id disk-sda-2026-09-24 --kind alert \
//!     --service some-service --title "Disk sda above 90%" --body - <<'EOF'
//!   …details…
//!   EOF
//!   nucleus events list

use crate::caller::{self, Role};
use crate::work::event::NewEvent;
use crate::work::pipeline::{self, Ctx};
use crate::work::store;
use anyhow::{bail, Context, Result};
use clap::{Parser, Subcommand};
use std::io::Read;
use std::path::PathBuf;

#[derive(Parser)]
#[command(name = "events", about = "Report and list pipeline events (ADR-036)")]
struct Cli {
    #[arg(long, global = true)]
    workspace_root: Option<PathBuf>,
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Record one event (a second report with the same source and id
    /// updates it).
    Emit {
        /// Source name (letters, digits, - and _), e.g. homelab, mail.
        #[arg(long)]
        source: String,
        /// The event's id within its source.
        #[arg(long = "id")]
        external_id: String,
        #[arg(long)]
        title: String,
        /// Details; `-` reads stdin.
        #[arg(long, default_value = "")]
        body: String,
        /// The repo (`owner/name`) or project the event is about.
        #[arg(long, conflicts_with = "service")]
        project: Option<String>,
        /// The service an `alert` is about (a service id the registry lists
        /// under a profile's `services`).
        #[arg(long)]
        service: Option<String>,
        #[arg(long, default_value = "event")]
        kind: String,
        #[arg(long)]
        author: Option<String>,
        #[arg(long = "label")]
        labels: Vec<String>,
        #[arg(long)]
        url: Option<String>,
        /// open | closed.
        #[arg(long, default_value = "open")]
        state: String,
    },
    /// Recent events, newest first.
    List {
        #[arg(long, default_value_t = 30)]
        limit: i64,
        #[arg(long)]
        json: bool,
    },
}

/// Reviews C13-01, C13-03: the service watch's source is created only by
/// `nucleus services check` from its own failed checks; `events emit`
/// refuses it for every caller.
pub fn refuse_watch_source(source: &str) -> Result<()> {
    if source.trim() == crate::services::SOURCE {
        bail!("the source {:?} is the service watch's own; events emit cannot use it", crate::services::SOURCE);
    }
    Ok(())
}

pub async fn run(args: Vec<std::ffi::OsString>) -> Result<()> {
    let cli = Cli::parse_from(args);
    let settings = crate::config::Settings::load().context("loading settings")?;
    let ws = match cli.workspace_root {
        Some(p) => p,
        None => settings.workspace_root()?,
    };
    let caller = caller::detect(&ws).await?;
    match (&caller.role, &cli.cmd) {
        (Role::Operator, _) | (Role::Detached, _) => {}
        (role, _) => bail!("this caller ({role:?}) cannot report events"),
    }
    if caller.inbound_hop > 0 {
        bail!("this turn is reacting to a message from another agent; events need the operator");
    }
    let ctx = Ctx::open(&ws, &settings).await?;
    match cli.cmd {
        Cmd::Emit { source, external_id, title, body, project, service, kind, author, labels, url, state } => {
            refuse_watch_source(&source)?;
            if service.is_some() && kind != "alert" {
                bail!("--service names the service of an alert: use --kind alert");
            }
            let project = service.or(project);
            let body = if body == "-" {
                let mut s = String::new();
                std::io::stdin().read_to_string(&mut s)?;
                s
            } else {
                body
            };
            let raw = serde_json::json!({ "emitted_by": "nucleus events emit" });
            let e = NewEvent {
                source,
                external_id,
                project,
                kind,
                title,
                body,
                author,
                labels,
                url,
                state,
                created_at: Some(crate::timestamp::now()),
                updated_at: Some(crate::timestamp::now()),
                raw,
                accepted: false,
            };
            // Who may make an alert start work (review C11-02).
            let may_start = caller.may_start_alert();
            let ev = pipeline::record_event_from(&ctx, &e, may_start).await?;
            println!("event {} recorded ({} {})", ev.id, ev.source, ev.external_id);
            if ev.kind == "alert" && ev.state == "open" {
                if may_start {
                    println!("an arrival for intake: the next work tick gives it to the owner of {}", ev.project.as_deref().unwrap_or("?"));
                } else {
                    println!("{}", ctx.cfg.texts.intake_alert_not_allowed);
                }
            }
        }
        Cmd::List { limit, json } => {
            let events = store::list_events(&ctx.db, limit).await?;
            if json {
                println!("{}", serde_json::to_string_pretty(&events)?);
            } else {
                for e in events {
                    println!(
                        "{:<5} {:<10} {:<28} {:<6} {}{}{}",
                        e.id,
                        e.source,
                        e.external_id,
                        e.state,
                        e.title,
                        if e.accepted { " [accepted]" } else { "" },
                        e.gate_note.as_deref().map(|n| format!(" — no item: {n}")).unwrap_or_default()
                    );
                }
            }
        }
    }
    Ok(())
}

/// The command tree of this family (ADR-049 S4b: every subcommand is
/// forwarded, run on the replica, or refused on a worker; a test checks it).
pub fn command_tree() -> clap::Command {
    <Cli as clap::CommandFactory>::command()
}
