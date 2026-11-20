//! `nucleus agents` subcommands of ADR-042 §6 (automatic mode) and §8
//! (the track record).

use super::agents::{Env, require_human, require_operator};
use crate::caller;
use crate::agents::{pipeline_repos, track_record};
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
    /// Each agent's track record, counted from the stores (ADR-042 §8).
    TrackRecord {
        #[arg(long)]
        json: bool,
    },
    /// The monthly keep/split/merge/retire review.
    Review {
        #[command(subcommand)]
        cmd: ReviewCmd,
    },
    /// Record a file as checked by the operator, after a change made
    /// outside Nucleus (a hand edit, a reviewer upgrade). Knowledge that
    /// differs from its record is not loaded into sessions, and the
    /// automatic edits do not run with an unrecorded registry or reviewer.
    Trust {
        #[command(subcommand)]
        cmd: TrustCmd,
    },
}

#[derive(Subcommand)]
pub enum TrustCmd {
    /// A profile's knowledge file as it is now.
    Knowledge { profile: String },
    /// `.nucleus/agents/registry.toml` as it is now.
    Registry,
    /// The Codex binary of `[agents] codex_bin` as it is now.
    Reviewer,
    /// Show the records.
    List,
}

#[derive(Subcommand)]
pub enum ReviewCmd {
    /// File this month's items (one per agent; a month that has them is
    /// left as it is).
    Run,
    /// List the items (pending by default).
    List {
        #[arg(long)]
        all: bool,
    },
    /// Decide an item. `retire` archives the profile; nothing is deleted.
    Decide {
        id: i64,
        #[arg(value_enum)]
        decision: DecisionArg,
    },
}

#[derive(Clone, Copy, ValueEnum)]
pub enum DecisionArg {
    Keep,
    Split,
    Merge,
    Retire,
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

/// The production reviewers, chosen by code: Codex (the binary the
/// operator recorded with `nucleus agents trust reviewer`), and a Claude
/// session as fallback. An unrecorded or changed Codex binary is an error:
/// the automatic edits do not run.
pub async fn reviewers(e: &Env, pool: &sqlx::SqlitePool) -> Result<(auto_edit::CodexReviewer, auto_edit::ClaudeReviewer)> {
    Ok((
        auto_edit::CodexReviewer::trusted(
            pool,
            &e.ws,
            &e.settings.agents,
            std::time::Duration::from_secs(e.settings.agents.reviewer_timeout_secs.max(30)),
        )
        .await?,
        auto_edit::ClaudeReviewer { workspace_root: e.ws.clone(), claude: e.settings.claude.clone() },
    ))
}

pub(super) async fn run(e: &Env, cmd: MoreCmd) -> Result<()> {
    match cmd {
        MoreCmd::Auto { cmd } => auto_cmd(e, cmd).await,
        MoreCmd::Trust { cmd } => {
            use crate::agents::trust;
            let pool = skill_learner::open(&e.ws).await?;
            if !matches!(cmd, TrustCmd::List) {
                require_human(&caller::detect(&e.ws).await?, "record a file as checked")?;
            }
            match cmd {
                TrustCmd::Knowledge { profile } => {
                    let p = super::agents::profile(e, &profile)?;
                    crate::agents::profiles::check_identity(&e.ws, p, false)?;
                    let sha = trust::record_knowledge(&pool, &e.ws, &p.name, trust::BY_OPERATOR).await?;
                    println!("recorded the knowledge of `{}` ({sha})", p.name);
                }
                TrustCmd::Registry => {
                    trust::record_registry(&pool, &e.ws, trust::BY_OPERATOR).await?;
                    println!("recorded {}", crate::agents::profiles::registry_path(&e.ws).display());
                }
                TrustCmd::Reviewer => {
                    let (path, sha) = trust::record_reviewer(&pool, &e.settings.agents.codex_bin).await?;
                    println!("recorded {} ({sha})", path.display());
                }
                TrustCmd::List => {
                    let rows: Vec<(String, String, String, String)> =
                        sqlx::query_as("SELECT path, sha256, recorded_by, recorded_at FROM trusted_files ORDER BY path")
                            .fetch_all(&pool)
                            .await?;
                    for (k, sha, by, at) in rows {
                        println!("{k:<48} {} {by:<8} {at}", &sha[..12.min(sha.len())]);
                    }
                }
            }
            Ok(())
        }
        MoreCmd::TrackRecord { json } => {
            let src = track_record::Sources::open(&e.ws).await;
            let mut all = Vec::new();
            for p in &e.registry.profiles {
                all.push(track_record::compute(&e.ws, &src, &e.settings.agents, p).await);
            }
            if json {
                println!("{}", serde_json::to_string_pretty(&all)?);
                return Ok(());
            }
            let n = |v: Option<i64>| v.map(|x| x.to_string()).unwrap_or_else(|| "-".into());
            for t in &all {
                println!(
                    "{:<22} {:<9} sessions30d {:<4} cost30d ${:<8.2} last {:<10} items {:<4} merged {:<4} not_merged {:<4} turns {:<5} failed_turns {}",
                    t.name,
                    t.kind.map(|k| k.as_str()).unwrap_or("-"),
                    n(t.sessions_30d),
                    t.cost_30d_usd.unwrap_or(0.0),
                    t.last_use.as_deref().unwrap_or("-"),
                    n(t.items),
                    n(t.merged),
                    n(t.not_merged),
                    n(t.turns),
                    n(t.failed_turns),
                );
            }
            Ok(())
        }
        MoreCmd::Review { cmd } => {
            let pool = skill_learner::open(&e.ws).await?;
            match cmd {
                ReviewCmd::Run => {
                    let ids = track_record::monthly_review(&e.ws, &pool, &e.settings.agents, &e.registry.profiles, &track_record::this_month()).await?;
                    println!("filed {} review item(s)", ids.len());
                }
                ReviewCmd::List { all } => {
                    for i in track_record::items(&pool, !all).await? {
                        println!("{:<4} {} {:<22} {:<8} {:<7} {}", i.id, i.month, i.profile, i.status, i.recommendation.as_str(), i.reasons.join("; "));
                    }
                }
                ReviewCmd::Decide { id, decision } => {
                    require_human(&caller::detect(&e.ws).await?, "decide a review item")?;
                    let d = match decision {
                        DecisionArg::Keep => track_record::Recommendation::Keep,
                        DecisionArg::Split => track_record::Recommendation::Split,
                        DecisionArg::Merge => track_record::Recommendation::Merge,
                        DecisionArg::Retire => track_record::Recommendation::Retire,
                    };
                    println!("{}", track_record::decide(&e.ws, &pool, &e.registry, &pipeline_repos(&e.settings), id, d).await?);
                }
            }
            Ok(())
        }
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
            require_human(&caller::detect(&e.ws).await?, "turn automatic mode on")?;
            auto::set_mode(&pool, &e.ws, kind.into(), &name, true, n).await?;
            println!("automatic mode is on for {} `{name}`", TargetKind::from(kind).as_str());
            Ok(())
        }
        AutoCmd::Off { kind, name } => {
            // Turning it off only restricts: any operator caller may.
            require_operator(&caller::detect(&e.ws).await?, "turn automatic mode off")?;
            auto::set_mode(&pool, &e.ws, kind.into(), &name, false, n).await?;
            println!("automatic mode is off for {} `{name}`", TargetKind::from(kind).as_str());
            Ok(())
        }
        AutoCmd::Run => {
            require_operator(&caller::detect(&e.ws).await?, "run automatic edits")?;
            let (codex, claude) = reviewers(e, &pool).await?;
            let roots = crate::skills::LibraryRoots::for_workspace(&e.ws);
            let r = auto_edit::Reviewers::new(&codex, &claude);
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
