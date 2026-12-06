//! `nucleus agents` subcommands of ADR-042 §6 (learned changes, as changed
//! by ADR-049 C10) and §8 (the track record).

use super::agents::{Env, require_human, require_operator};
use crate::caller;
use crate::skill_learner::{self, auto_edit};
use anyhow::Result;
use clap::Subcommand;

#[derive(Subcommand)]
pub enum MoreCmd {
    /// Learned changes applied without the operator (ADR-049 C10).
    Auto {
        #[command(subcommand)]
        cmd: AutoCmd,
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
    /// The Codex binary of `[agents] codex_bin` as it is now.
    Reviewer,
    /// Show the records.
    List,
}

#[derive(Subcommand)]
pub enum AutoCmd {
    /// The latest learned changes, applied or reverted.
    List,
    /// Decide every undecided pending suggestion now (the nightly pass).
    Run,
    /// Print the digest of learned changes and reverts not reported yet
    /// (and mark them).
    Digest,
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
                TrustCmd::Reviewer => {
                    let (path, sha) = trust::record_reviewer(&pool, &e.settings.agents.codex_bin).await?;
                    println!("recorded {} ({sha})", path.display());
                }
                TrustCmd::List => {
                    let rows: Vec<(String, String, String, String)> =
                        sqlx::query_as("SELECT path, sha256, recorded_by, recorded_at FROM trusted_files WHERE path LIKE 'reviewer:%' ORDER BY path")
                            .fetch_all(&pool)
                            .await?;
                    for (k, sha, by, at) in rows {
                        println!("{k:<48} {} {by:<8} {at}", &sha[..12.min(sha.len())]);
                    }
                }
            }
            Ok(())
        }

    }
}

async fn auto_cmd(e: &Env, cmd: AutoCmd) -> Result<()> {
    let pool = skill_learner::open(&e.ws).await?;
    match cmd {
        AutoCmd::List => {
            for ed in auto_edit::list_edits(&pool, 20).await? {
                println!(
                    "change {:<4} {} {} `{}` (suggestion #{}, {}){}",
                    ed.id,
                    ed.applied_at,
                    ed.kind.as_str(),
                    ed.name,
                    ed.suggestion_id,
                    ed.reviewer,
                    match (&ed.reverted_at, ed.revert_reason.as_deref()) {
                        (Some(r), Some("failure")) => format!(", reverted {r} after a failed item"),
                        (Some(r), _) => format!(", reverted {r}"),
                        _ => String::new(),
                    }
                );
            }
            Ok(())
        }
        AutoCmd::Run => {
            require_operator(&caller::detect(&e.ws).await?, "run the learned changes")?;
            let roots = crate::skills::LibraryRoots::for_workspace(&e.ws);
            let found = reviewers(e, &pool).await;
            let r = found.as_ref().ok().map(|(codex, claude)| auto_edit::Reviewers::new(codex, claude));
            if let Err(err) = &found {
                println!("no trusted second reviewer ({err:#}); skill changes are not decided");
            }
            for line in skill_learner::apply::run(&e.ws, &pool, &e.settings.agents, &roots, r.as_ref()).await {
                println!("{line}");
            }
            Ok(())
        }
        AutoCmd::Digest => {
            match auto_edit::digest(&pool, true).await? {
                Some((text, _)) => println!("{text}"),
                None => println!("no learned changes since the last digest"),
            }
            Ok(())
        }
    }
}
