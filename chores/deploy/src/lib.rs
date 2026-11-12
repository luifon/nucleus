//! `nucleus deploy` — the ADR-047 final-state deployment tools.
//!
//! - `units`: the background jobs' launchd plists and systemd units,
//!   generated from `tools/jobs.toml` (`units.rs`).
//! - `move`: moving the databases and the WhatsApp login state from one
//!   machine to another, with a dry run and a rollback (`moving.rs`).

pub mod holders;
pub mod moving;
pub mod services;
pub mod units;

use anyhow::{Result, bail};
use clap::{Parser, Subcommand};
use nucleus_core::proc_tree::{self, Origin};
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::time::Duration;

#[derive(Parser)]
#[command(name = "deploy", about = "ADR-047 deployment: job templates and the control-plane move")]
struct Cli {
    /// The workspace root (default: NUCLEUS_WORKSPACE_ROOT, then the
    /// checkout of this binary, then the current directory).
    #[arg(long, global = true)]
    root: Option<PathBuf>,
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// The launchd and systemd templates generated from tools/jobs.toml.
    Units {
        #[command(subcommand)]
        cmd: UnitsCmd,
    },
    /// Move the control plane's state (databases, WhatsApp login) between machines.
    Move {
        #[command(subcommand)]
        cmd: MoveCmd,
    },
}

#[derive(Subcommand)]
enum UnitsCmd {
    /// Exit 1 when a committed template differs from tools/jobs.toml.
    Check,
    /// Regenerate the templates.
    Write,
    /// The jobs of a role (control or node), one name per line.
    List {
        #[arg(long)]
        role: Option<String>,
        /// Print systemd unit names instead of job names.
        #[arg(long)]
        units: bool,
    },
}

#[derive(Subcommand)]
enum MoveCmd {
    /// What an export would copy, and what stops it now. Changes nothing.
    Plan,
    /// Copy the state into a bundle and fence this machine.
    Export {
        /// The bundle directory to create (outside the workspace).
        #[arg(long)]
        to: PathBuf,
        /// Only check and print the plan.
        #[arg(long)]
        dry_run: bool,
        /// Stop and disable the control plane's jobs (and the update window
        /// supervisor) on this machine first, and end the bots' tmux sessions.
        #[arg(long)]
        stop: bool,
        /// The machine the bundle is for (its host name); `reopen` asks for it.
        #[arg(long, default_value = "")]
        target: String,
    },
    /// Install a bundle on this machine.
    Import {
        #[arg(long)]
        from: PathBuf,
        #[arg(long)]
        dry_run: bool,
        /// Move this machine's own databases and login state aside instead of refusing.
        #[arg(long)]
        set_aside_existing: bool,
        /// Enable and start the control plane's jobs after the import.
        #[arg(long)]
        start: bool,
        /// The bundle's move id, as the dry run prints it (confirms the bundle).
        #[arg(long)]
        move_id: Option<String>,
        /// Read the hand-over token from stdin, piped from the source's
        /// `deploy move hand-over` (the import refuses without it).
        #[arg(long)]
        hand_over_stdin: bool,
    },
    /// On the source, at import time: record that the move was handed over
    /// and print its token for the target's import (pipe it, never show it).
    /// Refused after a reopen; after it, `reopen` is refused.
    HandOver {
        #[arg(long)]
        move_id: String,
    },
    /// Clear the gate of a move whose export or import was killed half-way.
    Abort {
        /// The gate's transaction, as `deploy move status` names it.
        #[arg(long)]
        txn: String,
        #[arg(long)]
        dry_run: bool,
    },
    /// Undo an export on this machine (only when the target never imported it).
    Reopen {
        #[arg(long)]
        move_id: String,
        /// The target the export named, after `deploy move status` there
        /// shows no import of this move.
        #[arg(long, default_value = "")]
        target_checked: String,
        /// Reopen although the move was handed over: only when the target's
        /// import never started (its `deploy move status` shows no import).
        #[arg(long)]
        after_hand_over: bool,
        #[arg(long)]
        dry_run: bool,
        /// Enable and start the control plane's jobs again.
        #[arg(long)]
        start: bool,
    },
    /// After the target runs: set the stale state aside here and lift the
    /// fence, so this machine can run as a node.
    Retire {
        #[arg(long)]
        move_id: String,
        /// Confirms that the target runs the control plane now.
        #[arg(long)]
        target_runs: bool,
        #[arg(long)]
        dry_run: bool,
    },
    /// Whether this machine is fenced, and the moves it took part in.
    Status,
    /// Whether this machine holds the control plane, as every script reads
    /// it: exit 0 and `live`, exit 3 and `standby` (fenced, retired, or no
    /// import yet), anything else is unknown (the scripts change nothing).
    Live,
}

fn workspace_root(given: Option<PathBuf>) -> PathBuf {
    if let Some(r) = given {
        return r;
    }
    if let Ok(r) = std::env::var("NUCLEUS_WORKSPACE_ROOT") {
        if !r.is_empty() {
            return PathBuf::from(r);
        }
    }
    nucleus_core::restore_gate::roots_of_this_process()
        .into_iter()
        .next()
        .unwrap_or_else(|| std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")))
}

/// Who may run what. Reading is open to the operator's terminal and
/// sessions and to Nucleus sessions; writing templates is the operator's;
/// a move (which fences or replaces the control plane) is the operator's
/// terminal only.
fn authorize(origin: &Origin, cmd: &Cmd) -> Result<()> {
    let read_only = matches!(
        cmd,
        Cmd::Units { cmd: UnitsCmd::Check | UnitsCmd::List { .. } }
            | Cmd::Move {
                cmd: MoveCmd::Plan
                    | MoveCmd::Status
                    | MoveCmd::Live
                    | MoveCmd::Export { dry_run: true, .. }
                    | MoveCmd::Import { dry_run: true, .. }
                    | MoveCmd::Reopen { dry_run: true, .. }
                    | MoveCmd::Retire { dry_run: true, .. }
                    | MoveCmd::Abort { dry_run: true, .. }
            }
    );
    // The hand-over runs on the source over ssh from the target's terminal
    // (no controlling terminal there): the operator's terminal or a detached
    // process, never a Claude or Nucleus session (review N-H1).
    if matches!(cmd, Cmd::Move { cmd: MoveCmd::HandOver { .. } }) {
        return match origin {
            Origin::Terminal | Origin::Detached => Ok(()),
            Origin::Unknown(r) => bail!("nucleus deploy cannot identify its caller: {r}"),
            _ => bail!("the hand-over is run by the target's import (ssh from its terminal), not by a Claude or Nucleus session"),
        };
    }
    match origin {
        Origin::Unknown(r) => bail!("nucleus deploy cannot identify its caller: {r}"),
        _ if read_only => Ok(()),
        Origin::Terminal => Ok(()),
        Origin::OperatorSession { .. } if matches!(cmd, Cmd::Units { .. }) => Ok(()),
        Origin::OperatorSession { .. } => bail!("a move fences or replaces the control plane: run it from your terminal, not a Claude session"),
        Origin::Nucleus(_) => bail!("a Nucleus session may only read (`deploy units check|list`, `deploy move plan|status`)"),
        Origin::Detached => bail!("run this from a terminal"),
    }
}

const WRITER_TIMEOUT: Duration = Duration::from_secs(30);
/// `deploy move live`: exit status for standby, and for a state that cannot
/// be decided (any other status, a missing binary included, is unknown too).
pub const LIVE_STANDBY_EXIT: i32 = 3;
pub const LIVE_UNKNOWN_EXIT: i32 = 4;

pub async fn run(args: Vec<OsString>) -> Result<()> {
    let cli = Cli::parse_from(args);
    let origin = proc_tree::origin();
    authorize(&origin, &cli.cmd)?;
    let root = workspace_root(cli.root);
    match cli.cmd {
        Cmd::Units { cmd } => run_units(&root, cmd),
        Cmd::Move { cmd } => run_move(&root, cmd),
    }
}

fn run_units(root: &Path, cmd: UnitsCmd) -> Result<()> {
    let m = units::Manifest::load(root)?;
    match cmd {
        UnitsCmd::Check => {
            let drift = units::check(root, &m)?;
            if drift.is_empty() {
                println!("the templates match tools/jobs.toml ({} jobs)", m.job.len());
                return Ok(());
            }
            for d in &drift {
                println!("{d}");
            }
            bail!("{} template(s) drifted; run `nucleus deploy units write`", drift.len());
        }
        UnitsCmd::Write => {
            let changed = units::write(root, &m)?;
            if changed.is_empty() {
                println!("the templates already match tools/jobs.toml");
            }
            for c in changed {
                println!("{c}");
            }
            Ok(())
        }
        UnitsCmd::List { role, units: as_units } => {
            if let Some(r) = &role {
                if !units::ROLES.contains(&r.as_str()) {
                    bail!("role must be one of {:?}", units::ROLES);
                }
            }
            for j in &m.job {
                if role.as_ref().is_none_or(|r| j.roles.contains(r)) {
                    println!("{}", if as_units { j.unit() } else { j.name.clone() });
                }
            }
            Ok(())
        }
    }
}

fn run_move(root: &Path, cmd: MoveCmd) -> Result<()> {
    match cmd {
        MoveCmd::Plan => {
            let root = std::fs::canonicalize(root)?;
            let mut plan = moving::scan(&root)?;
            plan.refusals = moving::export_refusals(&root, &plan)?;
            print!("{}", plan.describe());
            Ok(())
        }
        MoveCmd::Status => {
            print!("{}", moving::status(root)?);
            Ok(())
        }
        MoveCmd::Live => match moving::live_state(root) {
            moving::LiveState::Live(w) => {
                println!("live: {w}");
                Ok(())
            }
            moving::LiveState::Standby(w) => {
                println!("standby: {w}");
                std::process::exit(LIVE_STANDBY_EXIT);
            }
            moving::LiveState::Unknown(w) => {
                println!("unknown: {w}");
                std::process::exit(LIVE_UNKNOWN_EXIT);
            }
        },
        MoveCmd::HandOver { move_id } => {
            // SAFETY: isatty on a standard descriptor.
            if unsafe { libc::isatty(1) } == 1 {
                bail!("the hand-over token is not shown on a terminal: pipe it into the target's import (`ssh <this machine> 'nucleus deploy move hand-over …' | nucleus deploy move import … --hand-over-stdin`)");
            }
            let token = moving::hand_over(root, &move_id)?;
            println!("{token}");
            eprintln!("move {move_id} handed over: `reopen` is refused here from now on; the rollback is the reverse move");
            Ok(())
        }
        MoveCmd::Abort { txn, dry_run } => {
            let changes = moving::abort(root, &txn, dry_run, Duration::from_secs(5))?;
            println!("{} {txn}:", if dry_run { "abort would clear" } else { "aborted" });
            for c in changes {
                println!("  - {c}");
            }
            if dry_run {
                println!("dry run: nothing changed");
            }
            Ok(())
        }
        MoveCmd::Export { to, dry_run, stop, target } => {
            if stop {
                let m = units::Manifest::load(root)?;
                let jobs: Vec<String> = services::jobs_to_stop(&m).into_iter().map(|(n, _, _)| n).collect();
                let svc = services::for_this_machine(&m);
                if dry_run {
                    for c in svc.stop_commands(&jobs) {
                        println!("would run: {}", c.join(" "));
                    }
                } else {
                    println!("stopping and disabling the control plane's jobs: {}", jobs.join(", "));
                    svc.stop(&jobs)?;
                    // A stopped job's process may take a moment to exit.
                    std::thread::sleep(Duration::from_secs(3));
                }
            }
            let opts = moving::ExportOptions { dry_run, writer_timeout: WRITER_TIMEOUT, target: target.clone(), hook: None };
            match moving::export(root, &to, &opts)? {
                moving::ExportOutcome::DryRun(plan) => {
                    print!("{}", plan.describe());
                    println!("an export would:");
                    for c in moving::export_changes(root, &to) {
                        println!("  - {c}");
                    }
                    println!("dry run: nothing changed");
                }
                moving::ExportOutcome::Done { manifest, bundle } => {
                    println!(
                        "exported move {id} (sequence {seq}, {n} entries) for {target} to {b}\n\
                         this machine is fenced ({fence}): Nucleus commands refuse to run here, and the WhatsApp login state is in {out}/{id}/whatsapp-auth\n\
                         next: copy the bundle to {target} (e.g. rsync -a over the tailnet), then there:\n  \
                         nucleus deploy move import --from <bundle> --dry-run\n  {cmd} --start\n\
                         the bundle alone cannot be imported: the import asks this machine for the hand-over (ssh), which is refused after a reopen\n\
                         rollback before the hand-over: nucleus deploy move reopen --move-id {id} --target-checked {target} --start",
                        cmd = moving::hand_over_command(&manifest, Path::new("<bundle>")),
                        id = manifest.move_id,
                        seq = manifest.seq,
                        n = manifest.entries.len(),
                        target = manifest.target,
                        b = bundle.display(),
                        fence = nucleus_core::restore_gate::FENCE_PATH,
                        out = moving::MOVED_OUT,
                    );
                }
            }
            Ok(())
        }
        MoveCmd::Import { from, dry_run, set_aside_existing, start, move_id, hand_over_stdin } => {
            let hand_over = if hand_over_stdin && !dry_run {
                use std::io::Read;
                let mut t = String::new();
                std::io::stdin().take(4096).read_to_string(&mut t)?;
                if t.trim().is_empty() {
                    bail!("no hand-over token on stdin: the source refused the hand-over or could not be reached (see its message above)");
                }
                Some(t)
            } else {
                None
            };
            let opts = moving::ImportOptions { dry_run, set_aside_existing, writer_timeout: WRITER_TIMEOUT, move_id, hand_over, hook: None };
            match moving::import(root, &from, &opts)? {
                moving::ImportOutcome::DryRun { manifest, existing, refusals, changes } => {
                    println!(
                        "bundle: move {} (sequence {}, follows {}) from {} for {}, created {}; {} entries, verified",
                        manifest.move_id,
                        manifest.seq,
                        manifest.parent.as_deref().unwrap_or("no earlier move"),
                        manifest.source_host,
                        manifest.target,
                        manifest.created_at,
                        manifest.entries.len()
                    );
                    if !existing.is_empty() {
                        println!("this machine's own state that would be set aside: {}", existing.join(", "));
                    }
                    println!("an import would:");
                    for c in changes {
                        println!("  - {c}");
                    }
                    if refusals.is_empty() {
                        println!("the import can run, with the source's live hand-over:\n  {} [--start]", moving::hand_over_command(&manifest, &from));
                    } else {
                        println!("refused:");
                        for r in refusals {
                            println!("  - {r}");
                        }
                    }
                    println!("dry run: nothing changed");
                }
                moving::ImportOutcome::Done { manifest, set_aside, epoch, notes } => {
                    println!("imported move {} ({} entries); authorization epoch {epoch}", manifest.move_id, manifest.entries.len());
                    if let Some(a) = set_aside {
                        println!("this machine's earlier state is in {}", a.display());
                    }
                    for n in notes {
                        println!("note: {n}");
                    }
                    if start {
                        let m = units::Manifest::load(root)?;
                        let jobs: Vec<String> = services::jobs_to_stop(&m).into_iter().map(|(n, _, _)| n).collect();
                        services::for_this_machine(&m).start(&jobs)?;
                        println!("enabled and started: {}", jobs.join(", "));
                    } else {
                        println!("next: enable and start the control plane's jobs (this import's --start, or the install script, which enables them now that the import is recorded)");
                    }
                }
            }
            Ok(())
        }
        MoveCmd::Retire { move_id, target_runs, dry_run } => {
            let m = units::Manifest::load(root)?;
            let control: Vec<String> = services::control_jobs(&m).into_iter().map(|(n, _, _)| n).collect();
            let checks = moving::RetireChecks {
                role: services::machine_role(root),
                installed_control_jobs: services::for_this_machine(&m).installed(&control)?,
            };
            if dry_run {
                println!("retire of move {move_id} would:");
                for c in moving::retire_changes(&std::fs::canonicalize(root)?, &move_id)? {
                    println!("  - {c}");
                }
                let refusals = moving::retire_refusals(root, &move_id, &checks)?;
                if !refusals.is_empty() {
                    println!("refused now:");
                    for r in refusals {
                        println!("  - {r}");
                    }
                }
                println!("dry run: nothing changed");
                return Ok(());
            }
            if !target_runs {
                bail!("retire sets this machine's copy of the control plane aside for good; pass --target-runs once the target runs it (tools/systemd/check.sh there)");
            }
            let to = moving::retire(root, &move_id, &checks)?;
            println!(
                "move {move_id} retired here: the stale state is in {}, the stale login copy is deleted, the fence is lifted; this machine runs as a node now. \
                 A rollback is the reverse move, imported here with --set-aside-existing",
                to.display()
            );
            Ok(())
        }
        MoveCmd::Reopen { move_id, target_checked, after_hand_over, dry_run, start } => {
            let changes = moving::reopen(root, &move_id, &target_checked, after_hand_over, dry_run)?;
            if dry_run {
                println!("reopen of move {move_id} would:");
                for c in changes {
                    println!("  - {c}");
                }
                println!("dry run: nothing changed");
                return Ok(());
            }
            println!("move {move_id} undone here: the WhatsApp login state is back, the hand-over token is destroyed (the bundle can never be imported) and the fence is lifted; delete the bundle");
            if start {
                let m = units::Manifest::load(root)?;
                let jobs: Vec<String> = services::jobs_to_stop(&m).into_iter().map(|(n, _, _)| n).collect();
                services::for_this_machine(&m).start(&jobs)?;
                println!("enabled and started: {}", jobs.join(", "));
            } else {
                println!("next: start the control plane's jobs again (this command's --start)");
            }
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use nucleus_core::proc_tree::NucleusSession;

    fn cmd(args: &[&str]) -> Cmd {
        let mut v = vec!["deploy"];
        v.extend_from_slice(args);
        Cli::parse_from(v).cmd
    }

    #[test]
    fn who_may_run_what() {
        let nucleus = Origin::Nucleus(NucleusSession {
            pid: 5,
            kind: "chat".into(),
            agent: None,
            scope: None,
            worker: None,
            session_id: None,
            automation: None,
            node: None,
        });
        let op = Origin::OperatorSession { session_id: None };
        assert!(authorize(&nucleus, &cmd(&["units", "check"])).is_ok());
        assert!(authorize(&nucleus, &cmd(&["move", "status"])).is_ok());
        assert!(authorize(&nucleus, &cmd(&["move", "export", "--to", "/x", "--dry-run"])).is_ok());
        assert!(authorize(&nucleus, &cmd(&["move", "export", "--to", "/x"])).is_err());
        assert!(authorize(&nucleus, &cmd(&["units", "write"])).is_err());
        assert!(authorize(&op, &cmd(&["units", "write"])).is_ok());
        assert!(authorize(&op, &cmd(&["move", "import", "--from", "/x"])).is_err());
        assert!(authorize(&op, &cmd(&["move", "reopen", "--move-id", "a"])).is_err());
        assert!(authorize(&op, &cmd(&["move", "retire", "--move-id", "a"])).is_err());
        assert!(authorize(&op, &cmd(&["move", "retire", "--move-id", "a", "--dry-run"])).is_ok());
        assert!(authorize(&nucleus, &cmd(&["move", "live"])).is_ok());
        assert!(authorize(&nucleus, &cmd(&["move", "reopen", "--move-id", "a", "--target-checked", "h"])).is_err());
        assert!(authorize(&nucleus, &cmd(&["move", "retire", "--move-id", "a"])).is_err());
        assert!(authorize(&Origin::Terminal, &cmd(&["move", "import", "--from", "/x"])).is_ok());
        assert!(authorize(&Origin::Detached, &cmd(&["move", "export", "--to", "/x"])).is_err());
        assert!(authorize(&Origin::Unknown("x".into()), &cmd(&["units", "check"])).is_err());
        // Review N-H1: the hand-over runs over ssh (detached) or in a terminal.
        assert!(authorize(&Origin::Detached, &cmd(&["move", "hand-over", "--move-id", "a"])).is_ok());
        assert!(authorize(&Origin::Terminal, &cmd(&["move", "hand-over", "--move-id", "a"])).is_ok());
        assert!(authorize(&op, &cmd(&["move", "hand-over", "--move-id", "a"])).is_err());
        assert!(authorize(&nucleus, &cmd(&["move", "hand-over", "--move-id", "a"])).is_err());
        assert!(authorize(&Origin::Unknown("x".into()), &cmd(&["move", "hand-over", "--move-id", "a"])).is_err());
        assert!(authorize(&op, &cmd(&["move", "abort", "--txn", "move-out-a"])).is_err());
        assert!(authorize(&op, &cmd(&["move", "abort", "--txn", "move-out-a", "--dry-run"])).is_ok());
    }
}
