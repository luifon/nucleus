//! `nucleus swarm status|report|keygen|pubkey` (ADR-049 package S2).

use anyhow::{Context, Result};
use clap::{Parser, Subcommand};
use std::path::Path;
use std::time::Duration;

use crate::swarm::gate::{self, Action, ActionKind};
use crate::swarm::report;
use crate::swarm::role::{self, Local, Role};

#[derive(Parser)]
#[command(name = "swarm", about = "The takeover half on this node: status, the reporter, its key (ADR-049 S2)")]
struct Cli {
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand, Debug)]
pub enum Cmd {
    /// This node's role, term, the answer's remaining validity and why a
    /// permit would be refused.
    Status,
    /// The resident reporter (the `swarm-report` job). Does nothing while
    /// `[swarm] enabled = false`.
    Report,
    /// Create the reporter key (`[swarm] key_file`, mode 0600) and print its
    /// public key for the decider's `[[node]]` entry.
    Keygen,
    /// Print the reporter key's public key.
    Pubkey,
}

pub async fn run(args: Vec<std::ffi::OsString>) -> Result<()> {
    let cli = Cli::parse_from(args);
    let settings = crate::config::Settings::load().context("loading settings")?;
    let ws = settings.workspace_root()?;
    run_cmd(&ws, cli.cmd).await
}

pub async fn run_cmd(ws: &Path, cmd: Cmd) -> Result<()> {
    match cmd {
        Cmd::Status => {
            print!("{}", status_text(ws, &swarm_proto::clock::SystemClock));
            Ok(())
        }
        Cmd::Report => report::run(ws).await,
        Cmd::Keygen => {
            let local = Local::load(ws)?;
            let public = swarm_proto::keys::SigningKey::create_file(&crate::config::expand_home(&local.cfg.key_file)).map_err(anyhow::Error::msg)?;
            println!("{public}");
            Ok(())
        }
        Cmd::Pubkey => {
            let local = Local::load(ws)?;
            let k = swarm_proto::keys::SigningKey::load(&crate::config::expand_home(&local.cfg.key_file)).map_err(anyhow::Error::msg)?;
            println!("{}", k.public_key_b64());
            Ok(())
        }
    }
}

fn ago(now_wall: i64, at: i64) -> String {
    format!("{} s ago", (now_wall - at).max(0) / 1000)
}

/// The status lines (code-owned text).
pub fn status_text(ws: &Path, clock: &dyn swarm_proto::clock::Clock) -> String {
    let mut out = String::new();
    let local = match Local::load(ws) {
        Ok(l) => l,
        Err(e) => return format!("swarm: the settings cannot be read ({e:#})\n"),
    };
    if !local.cfg.enabled {
        return "swarm: off ([swarm] enabled = false); this node acts as primary, as before the takeover half\n".into();
    }
    out.push_str(&format!("node: {} ({} instance)\n", local.node, local.instance.label()));
    let stored = role::load(ws).ok().flatten();
    match gate::role_with(ws, &local, clock) {
        Role::Primary { term, remaining } => {
            out.push_str(&format!("role: primary\nterm: {term}\nvalidity: {:.1} s remain\n", remaining.as_secs_f64()));
        }
        Role::NotPrimary { primary, term, why } => {
            let who = primary.map(|p| format!("primary {p}")).unwrap_or_else(|| "no usable primary".into());
            out.push_str(&format!("role: not primary ({who})\nterm: {term}\nvalidity: none ({})\n", why.text()));
        }
        Role::Off => {}
    }
    if let Some(s) = &stored {
        out.push_str(&format!("highest term seen: {}\nanswer: received {}\n", s.highest_term, ago(clock.wall_ms(), s.received_at_wall)));
    } else {
        out.push_str("answer: none stored\n");
    }
    let rs = report::load_state(ws);
    match (rs.last_attempt_wall, &rs.last_error) {
        (None, _) => out.push_str("last report: none\n"),
        (Some(at), None) => out.push_str(&format!("last report: {}, answered\n", ago(clock.wall_ms(), at))),
        (Some(at), Some(w)) => out.push_str(&format!("last report: {}, failed ({w})\n", ago(clock.wall_ms(), at))),
    }
    let probe = Action { kind: ActionKind::StatusProbe, max: Duration::ZERO };
    match gate::permit_with(ws, &local, clock, &probe) {
        Ok(_) => out.push_str("permit: yes\n"),
        Err(r) => out.push_str(&format!("permit: no ({})\n", r.text())),
    }
    out
}
