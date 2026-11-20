//! `nucleus vault-sync` — the vault on every node (ADR-047 §5).
//!
//!   nucleus vault-sync run               the sync gate and monitor (a service, or a terminal)
//!   nucleus vault-sync gate              run the sync gate once and print the outcome
//!   nucleus vault-sync status [--json]   this machine's sync state and what a vault read reports
//!   nucleus vault-sync resolve [--json]  primary: one conflict-resolver pass
//!   nucleus vault-sync conflicts [--json] the conflicts left for the operator
//!   nucleus vault-sync stignore [--print] write (or print) the credential block of .stignore
//!   nucleus vault-sync commit            primary: commit the vault's git history now
//!   nucleus vault-sync history-purge [--path <rel>]...
//!                                        primary: remove credential content from the history
//!
//! Everything but `status` refuses to run unless `[vault_sync] enabled` and
//! `[nodes] enabled` are both true. Nucleus never installs, configures or
//! starts Syncthing: it reads its REST API on loopback with
//! `NUCLEUS_SYNCTHING_API_KEY`.
//!
//! `run` writes `syncing` and runs the gate at start, then every
//! `poll_secs` asks Syncthing again: a node that loses every peer works from
//! its local copy, and one that gets a peer back runs the gate again. At
//! start and at every poll it refreshes the `.stignore` block (reading only
//! the notes that changed); on the primary it also runs the conflict
//! resolver every `resolve_every_secs` and commits the vault's git history
//! at every `history_cron` match.
//!
//! Who may run what is decided from the process tree (CLAUDE.md Rule 13):
//! `run` only from a terminal or detached (a service manager); the commands
//! that write to the vault or its history only by the operator; `status`
//! and `conflicts` by anyone.

use crate::config::Settings;
use crate::proc_tree::{self, Origin};
use crate::vault::exclude::Exclusions;
use crate::vault::sync::{conflict, gate, history, state, stignore, syncthing};
use anyhow::{bail, Context, Result};
use clap::{Parser, Subcommand};
use std::path::Path;
use std::time::Duration;

const HISTORY_WATERMARK: &str = "vault-sync.history";

#[derive(Parser)]
#[command(name = "vault-sync", about = "The vault on every node: sync gate, conflicts, .stignore, history (ADR-047)")]
struct Cli {
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Run the sync gate, then monitor the sync (and, on the primary,
    /// resolve conflicts and keep the history).
    Run,
    /// Run the sync gate once and exit.
    Gate,
    /// This machine's sync state.
    Status {
        #[arg(long)]
        json: bool,
    },
    /// Primary: one conflict-resolver pass.
    Resolve {
        #[arg(long)]
        json: bool,
    },
    /// The conflicts the resolver left for the operator.
    Conflicts {
        #[arg(long)]
        json: bool,
    },
    /// Write the credential block into the vault's .stignore.
    Stignore {
        /// Print the block instead of writing it.
        #[arg(long)]
        print: bool,
    },
    /// Primary: commit the vault's git history now.
    Commit,
    /// Primary: remove credential content from the vault's git history:
    /// rewrite every commit without the notes that are credential notes now
    /// (and the paths given), then drop every unreachable object.
    HistoryPurge {
        /// A vault-relative file or folder to remove from every commit too.
        #[arg(long = "path")]
        paths: Vec<String>,
        #[arg(long)]
        json: bool,
    },
}

/// Who may run `cmd`, from the caller's origin. Pure.
fn authorize(origin: &Origin, cmd: &Cmd) -> Result<()> {
    match (origin, cmd) {
        (Origin::Unknown(reason), _) => bail!("nucleus vault-sync cannot identify its caller: {reason}"),
        (_, Cmd::Status { .. } | Cmd::Conflicts { .. }) => Ok(()),
        (Origin::Nucleus(n), _) => bail!(
            "a Nucleus session ({}) cannot run this `nucleus vault-sync` command: it is the operator's",
            n.kind
        ),
        (Origin::Terminal | Origin::Detached, Cmd::Run) => Ok(()),
        (Origin::OperatorSession { .. }, Cmd::Run) => {
            bail!("start the sync monitor from a terminal or its service, not inside a Claude Code session")
        }
        (Origin::Terminal | Origin::OperatorSession { .. }, _) => Ok(()),
        (Origin::Detached, _) => bail!("run this from a terminal"),
    }
}

pub async fn run(args: Vec<std::ffi::OsString>) -> Result<()> {
    crate::init_tracing();
    let cli = Cli::parse_from(args);
    let origin = tokio::task::spawn_blocking(proc_tree::origin).await?;
    authorize(&origin, &cli.cmd)?;
    let settings = Settings::load().context("loading settings")?;
    let ws = settings.workspace_root()?;
    let cfg = settings.vault_sync.clone();
    let active = cfg.active(&settings.nodes);
    let vault = settings.obsidian.vault_dir();

    if let Cmd::Status { json } = cli.cmd {
        let st = state::StateFile::of(&ws).read()?;
        let readiness = state::assess(active, st.as_ref(), chrono::Utc::now(), cfg.state_stale_secs);
        if json {
            let r = match &readiness {
                state::Readiness::Off => serde_json::json!({"active": false}),
                state::Readiness::Fresh => serde_json::json!({"active": true, "read": "synced"}),
                state::Readiness::Notice(n) => serde_json::json!({"active": true, "read": "notice", "notice": n}),
                state::Readiness::Wait(w) => serde_json::json!({"active": true, "read": "wait", "notice": w}),
            };
            println!("{}", serde_json::to_string_pretty(&serde_json::json!({"readiness": r, "state": st}))?);
        } else {
            match readiness {
                state::Readiness::Off => println!("vault sync is off ([vault_sync] enabled and [nodes] enabled)"),
                state::Readiness::Fresh => println!(
                    "vault sync: in sync{}",
                    st.and_then(|s| s.peer).map(|p| format!(" with {p}")).unwrap_or_default()
                ),
                state::Readiness::Notice(n) | state::Readiness::Wait(n) => println!("{n}"),
            }
        }
        return Ok(());
    }

    if !active {
        bail!("vault sync is off: set [vault_sync] enabled and [nodes] enabled in nucleus.toml (ADR-047)");
    }
    cfg.validate()?;

    match cli.cmd {
        Cmd::Status { .. } => unreachable!(),
        Cmd::Conflicts { json } => {
            let pool = conflict::open(&ws).await?;
            let open = conflict::list_open(&pool).await?;
            if json {
                println!("{}", serde_json::to_string_pretty(&open)?);
            } else if open.is_empty() {
                println!("no vault conflicts wait for you");
            } else {
                for c in open {
                    println!("#{} {} — {}\n    copy: {}", c.id, c.note_path, c.reason, c.conflict_path);
                }
            }
            Ok(())
        }
        Cmd::Stignore { print } => {
            let content_regex = settings.vault_search.credential_content_regex.clone();
            let v = vault.clone();
            let ex = tokio::task::spawn_blocking(move || stignore::collect(&v, &content_regex)).await??;
            if print {
                print!("{}", stignore::block(&ex));
            } else {
                let changed = stignore::write(&vault, &ex)?;
                println!(
                    ".stignore {}: {} name patterns, {} folded names, {} flagged notes",
                    if changed { "updated" } else { "unchanged" },
                    ex.globs.len(),
                    ex.names.len(),
                    ex.notes.len()
                );
            }
            Ok(())
        }
        Cmd::Commit => {
            require_primary(&cfg)?;
            let out = commit_history(&settings, &ws, &vault).await?;
            println!("{}", describe_commit(&out));
            crate::chore_state::set_watermark(&ws, HISTORY_WATERMARK, &chrono::Utc::now().to_rfc3339()).await?;
            Ok(())
        }
        Cmd::HistoryPurge { paths, json } => {
            require_primary(&cfg)?;
            let h = history::History::new(&cfg.git_bin, &ws, &cfg.history_git_dir, &vault)?;
            let content_regex = settings.vault_search.credential_content_regex.clone();
            let rules = Exclusions::new(&[], &content_regex)?;
            let v = vault.clone();
            let ex = tokio::task::spawn_blocking(move || stignore::collect(&v, &content_regex)).await??;
            let r = h.purge(&ex, &rules, &paths).await?;
            if json {
                println!("{}", serde_json::to_string_pretty(&r)?);
            } else if r.rewritten {
                println!(
                    "vault history: removed {} file versions from {} commits; unreachable objects dropped",
                    r.removed, r.commits
                );
            } else {
                println!("vault history: no credential content in {} commits; unreachable objects dropped", r.commits);
            }
            Ok(())
        }
        Cmd::Resolve { json } => {
            require_primary(&cfg)?;
            let r = resolve_pass(&settings, &ws, &vault).await?;
            if json {
                println!("{}", serde_json::to_string_pretty(&r)?);
            } else {
                print_resolve(&r);
            }
            Ok(())
        }
        Cmd::Gate => {
            let api = syncthing::Http::from_env(&cfg.syncthing_url)?;
            let out = gate::run_gate(&api, &cfg, &gate::GateParams::from_config(&cfg), &state::StateFile::of(&ws)).await?;
            match out {
                gate::GateOutcome::Synced { peer } => println!("synced with {peer}"),
                gate::GateOutcome::Local { reason } => println!("working from the local copy: {reason}"),
            }
            Ok(())
        }
        Cmd::Run => run_monitor(&settings, &ws, &vault).await,
    }
}

fn require_primary(cfg: &crate::config::VaultSyncConfig) -> Result<()> {
    if !cfg.primary {
        bail!("only the primary ([vault_sync] primary = true) resolves conflicts and keeps the vault history");
    }
    Ok(())
}

async fn commit_history(settings: &Settings, ws: &Path, vault: &Path) -> Result<history::CommitOutcome> {
    let cfg = &settings.vault_sync;
    if !cfg.history {
        bail!("[vault_sync] history is false");
    }
    let h = history::History::new(&cfg.git_bin, ws, &cfg.history_git_dir, vault)?;
    let content_regex = settings.vault_search.credential_content_regex.clone();
    let v = vault.to_path_buf();
    let ex = tokio::task::spawn_blocking(move || stignore::collect(&v, &content_regex)).await??;
    h.commit(&ex, "vault history").await
}

fn describe_commit(out: &history::CommitOutcome) -> String {
    match out {
        history::CommitOutcome::Unchanged => "vault history: no change since the last commit".into(),
        history::CommitOutcome::Committed { commit, files } => {
            format!("vault history: committed {files} changed files as {}", &commit[..commit.len().min(12)])
        }
    }
}

async fn resolve_pass(settings: &Settings, ws: &Path, vault: &Path) -> Result<conflict::ResolveReport> {
    let cfg = &settings.vault_sync;
    // The floor and the content rules only: a conflict copy under a
    // `[vault_search] exclude` folder syncs and is resolved like any other.
    let ex = Exclusions::new(&[], &settings.vault_search.credential_content_regex)?;
    let h = if cfg.history { Some(history::History::new(&cfg.git_bin, ws, &cfg.history_git_dir, vault)?) } else { None };
    let pool = conflict::open(ws).await?;
    let r = conflict::resolve(vault, ws, &ex, h.as_ref(), &pool).await;
    pool.close().await;
    r
}

fn print_resolve(r: &conflict::ResolveReport) {
    if r.not_primary {
        println!("vault conflicts: not resolved here: this node is not the primary (the primary's resolver handles them)");
        return;
    }
    println!(
        "vault conflicts: {} merged, {} contained, {} left for you, {} closed, {} retried later, {} failed",
        r.merged.len(),
        r.contained.len(),
        r.reported.len(),
        r.closed,
        r.retry,
        r.failed
    );
    for p in &r.merged {
        println!("  merged: {p}");
    }
    for p in &r.reported {
        println!("  left:   {p}");
    }
}

/// Refresh the `.stignore` block. The collector keeps what it read, so a
/// refresh at every poll reads only the notes that changed.
async fn refresh_stignore(collector: &mut Option<stignore::Collector>, settings: &Settings, vault: &Path) {
    let mut c = match collector.take() {
        Some(c) => c,
        None => match stignore::Collector::new(&settings.vault_search.credential_content_regex) {
            Ok(c) => c,
            Err(e) => {
                tracing::error!("vault sync: .stignore refresh failed: {e:#}");
                return;
            }
        },
    };
    let v = vault.to_path_buf();
    let r = tokio::task::spawn_blocking(move || {
        let r = c.collect(&v).and_then(|ex| stignore::write(&v, &ex));
        (c, r)
    })
    .await;
    match r {
        Ok((c, r)) => {
            *collector = Some(c);
            match r {
                Ok(true) => tracing::info!("vault sync: .stignore block updated"),
                Ok(false) => {}
                Err(e) => tracing::error!("vault sync: .stignore refresh failed: {e:#}"),
            }
        }
        Err(e) => tracing::error!("vault sync: .stignore refresh failed: {e}"),
    }
}

async fn history_due(ws: &Path, cron: &str) -> Result<bool> {
    let last = crate::chore_state::watermark(ws, HISTORY_WATERMARK)
        .await?
        .and_then(|s| chrono::DateTime::parse_from_rfc3339(&s).ok())
        .map(|t| t.with_timezone(&chrono::Utc));
    history::due(cron, last, chrono::Utc::now())
}

async fn run_monitor(settings: &Settings, ws: &Path, vault: &Path) -> Result<()> {
    let cfg = &settings.vault_sync;
    history::next_match(&cfg.history_cron, chrono::Utc::now())?;
    let api = syncthing::Http::from_env(&cfg.syncthing_url)?;
    let file = state::StateFile::of(ws);
    let params = gate::GateParams::from_config(cfg);
    let poll = Duration::from_secs(cfg.poll_secs.max(1));
    let resolve_every = Duration::from_secs(cfg.resolve_every_secs.max(1));
    // Credential notes leave the sync before anything else happens.
    let mut collector: Option<stignore::Collector> = None;
    refresh_stignore(&mut collector, settings, vault).await;
    let mut shutdown = std::pin::pin!(shutdown_signal());
    loop {
        tokio::select! {
            r = gate::run_gate(&api, cfg, &params, &file) => { r?; }
            _ = &mut shutdown => return Ok(()),
        }
        let mut last_resolve: Option<tokio::time::Instant> = None;
        loop {
            if cfg.primary {
                if last_resolve.is_none_or(|t| t.elapsed() >= resolve_every) {
                    last_resolve = Some(tokio::time::Instant::now());
                    match resolve_pass(settings, ws, vault).await {
                        Ok(r) if r.merged.len() + r.reported.len() + r.contained.len() > 0 => print_resolve(&r),
                        Ok(_) => {}
                        Err(e) => tracing::error!("vault sync: conflict resolver failed: {e:#}"),
                    }
                }
            }
            // A renamed credential note, or a new note a credential was
            // pasted into, leaves the sync within one poll.
            refresh_stignore(&mut collector, settings, vault).await;
            match history_due(ws, &cfg.history_cron).await {
                Ok(true) => {
                    if cfg.primary && cfg.history {
                        match commit_history(settings, ws, vault).await {
                            Ok(out) => tracing::info!("{}", describe_commit(&out)),
                            Err(e) => tracing::error!("vault sync: history commit failed: {e:#}"),
                        }
                    }
                    crate::chore_state::set_watermark(ws, HISTORY_WATERMARK, &chrono::Utc::now().to_rfc3339()).await?;
                }
                Ok(false) => {}
                Err(e) => tracing::error!("vault sync: history schedule: {e:#}"),
            }
            tokio::select! {
                _ = tokio::time::sleep(poll) => {}
                _ = &mut shutdown => return Ok(()),
            }
            match gate::monitor_step(&api, cfg, &params, &file).await {
                Ok(gate::MonitorEvent::Reconnected) => {
                    tracing::info!("vault sync: a peer is reachable again; running the sync gate");
                    break;
                }
                Ok(gate::MonitorEvent::WentLocal) => {}
                Ok(gate::MonitorEvent::Steady) => {}
                Err(e) => tracing::error!("vault sync: monitor: {e:#}"),
            }
        }
    }
}

async fn shutdown_signal() {
    use tokio::signal::unix::{signal, SignalKind};
    let mut term = match signal(SignalKind::terminate()) {
        Ok(s) => s,
        Err(_) => {
            let _ = tokio::signal::ctrl_c().await;
            return;
        }
    };
    tokio::select! {
        _ = tokio::signal::ctrl_c() => {}
        _ = term.recv() => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::proc_tree::NucleusSession;

    #[test]
    fn who_may_run_vault_sync_commands() {
        let worker = Origin::Nucleus(NucleusSession {
            pid: 5,
            kind: "worker".into(),
            agent: None,
            scope: None,
            worker: Some("ab".into()),
            session_id: None,
            automation: None,
            node: None, forwarded: None });
        let op = Origin::OperatorSession { session_id: None };
        assert!(authorize(&Origin::Terminal, &Cmd::Run).is_ok());
        assert!(authorize(&Origin::Detached, &Cmd::Run).is_ok());
        assert!(authorize(&op, &Cmd::Run).is_err());
        assert!(authorize(&worker, &Cmd::Run).is_err());
        assert!(authorize(&worker, &Cmd::Status { json: false }).is_ok());
        assert!(authorize(&worker, &Cmd::Conflicts { json: true }).is_ok());
        for c in [
            Cmd::Resolve { json: false },
            Cmd::Commit,
            Cmd::Stignore { print: false },
            Cmd::Gate,
            Cmd::HistoryPurge { paths: vec![], json: false },
        ] {
            assert!(authorize(&worker, &c).is_err());
            assert!(authorize(&op, &c).is_ok());
            assert!(authorize(&Origin::Terminal, &c).is_ok());
            assert!(authorize(&Origin::Detached, &c).is_err());
        }
        assert!(authorize(&Origin::Unknown("x".into()), &Cmd::Status { json: false }).is_err());
    }
}
