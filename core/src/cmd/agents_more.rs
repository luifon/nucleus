//! `nucleus agents` subcommands of ADR-042 §6 (automatic mode) and §8
//! (the track record).

use super::agents::{Env, require_operator};
use crate::caller;
use crate::skill_learner::{self, auto::{self, TargetKind}, auto_edit};
use anyhow::Result;
use clap::{Subcommand, ValueEnum};

#[derive(Subcommand)]
pub enum MoreCmd {
    /// Automatic mode per skill or knowledge file (ADR-042 §6).
    Auto {
        #[command(subcommand)]
        cmd: AutoCmd,
    },
}

#[derive(Subcommand)]
pub enum AutoCmd {
    /// Targets with their streak, the proposal and the mode; the latest
    /// automatic edits.
    List,
    /// Turn automatic mode on (only once code proposed it).
    On {
        #[arg(value_enum)]
        kind: KindArg,
        name: String,
    },
    Off {
        #[arg(value_enum)]
        kind: KindArg,
        name: String,
    },
    /// Try every pending suggestion of a target in automatic mode now.
    Run,
    /// Print the digest of automatic edits not reported yet (and mark them).
    Digest,
}

#[derive(Clone, Copy, ValueEnum)]
pub enum KindArg {
    Skill,
    Knowledge,
}

impl From<KindArg> for TargetKind {
    fn from(k: KindArg) -> Self {
        match k {
            KindArg::Skill => TargetKind::Skill,
            KindArg::Knowledge => TargetKind::Knowledge,
        }
    }
}

/// The production reviewers: Codex, and a Claude session as fallback.
pub fn reviewers(e: &Env) -> (auto_edit::CodexReviewer, auto_edit::ClaudeReviewer) {
    (
        auto_edit::CodexReviewer {
            bin: e.settings.agents.codex_bin.clone(),
            timeout: std::time::Duration::from_secs(e.settings.agents.reviewer_timeout_secs.max(30)),
        },
        auto_edit::ClaudeReviewer { workspace_root: e.ws.clone(), claude: e.settings.claude.clone() },
    )
}

pub(super) async fn run(e: &Env, cmd: MoreCmd) -> Result<()> {
    match cmd {
        MoreCmd::Auto { cmd } => auto_cmd(e, cmd).await,
    }
}

async fn auto_cmd(e: &Env, cmd: AutoCmd) -> Result<()> {
    let pool = skill_learner::open(&e.ws).await?;
    let n = e.settings.agents.auto_after_accepts;
    match cmd {
        AutoCmd::List => {
            for t in auto::targets(&pool, n).await? {
                println!(
                    "{:<9} {:<28} {:<4} streak {:<3}{}",
                    t.kind.as_str(),
                    t.name,
                    if t.on { "on" } else { "off" },
                    t.streak,
                    if t.proposed { "  proposed: nucleus agents auto on <kind> <name>" } else { "" }
                );
            }
            for ed in auto_edit::list_edits(&pool, 20).await? {
                println!(
                    "edit {:<4} {} {} `{}` (suggestion #{}, {}){}",
                    ed.id,
                    ed.applied_at,
                    ed.kind.as_str(),
                    ed.name,
                    ed.suggestion_id,
                    ed.reviewer,
                    ed.reverted_at.map(|r| format!(", reverted {r}")).unwrap_or_default()
                );
            }
            Ok(())
        }
        AutoCmd::On { kind, name } => {
            require_operator(&caller::detect(&e.ws).await?, "turn automatic mode on")?;
            auto::set_mode(&pool, kind.into(), &name, true, n).await?;
            println!("automatic mode is on for {} `{name}`", TargetKind::from(kind).as_str());
            Ok(())
        }
        AutoCmd::Off { kind, name } => {
            require_operator(&caller::detect(&e.ws).await?, "turn automatic mode off")?;
            auto::set_mode(&pool, kind.into(), &name, false, n).await?;
            println!("automatic mode is off for {} `{name}`", TargetKind::from(kind).as_str());
            Ok(())
        }
        AutoCmd::Run => {
            require_operator(&caller::detect(&e.ws).await?, "run automatic edits")?;
            let (codex, claude) = reviewers(e);
            let roots = crate::skills::LibraryRoots::for_workspace(&e.ws);
            let r = auto_edit::Reviewers { primary: &codex, fallback: &claude };
            for line in auto_edit::process_pending(&e.ws, &pool, &e.settings.agents, &e.registry.profiles, &roots, &r).await {
                println!("{line}");
            }
            Ok(())
        }
        AutoCmd::Digest => {
            match auto_edit::digest(&pool, true).await? {
                Some((text, _)) => println!("{text}"),
                None => println!("no automatic edits since the last digest"),
            }
            Ok(())
        }
    }
}
