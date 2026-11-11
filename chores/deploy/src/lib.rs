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
    },
    /// Undo an export on this machine (only when the target never imported it).
    Reopen {
        #[arg(long)]
        move_id: String,
        /// The target the export named, after `deploy move status` there
        /// shows no import of this move.
        #[arg(long, default_value = "")]
        target_checked: String,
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
    /// Exit 0 when this machine holds the live control plane by its move
    /// records (not fenced, last move an import); read by the install
    /// scripts before they enable control jobs.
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
            }
    );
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
        MoveCmd::Live => {
            if moving::live(root)? {
                println!("live: this machine holds the control plane");
                Ok(())
            } else {
                println!("not live: this machine is fenced, or its last move was not an import");
                std::process::exit(1);
            }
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
                         nucleus deploy move import --from <bundle> --dry-run\n  nucleus deploy move import --from <bundle> --move-id {id} --start\n\
                         rollback before {target} imported it: nucleus deploy move reopen --move-id {id} --target-checked {target} --start",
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
        MoveCmd::Import { from, dry_run, set_aside_existing, start, move_id } => {
            let opts = moving::ImportOptions { dry_run, set_aside_existing, writer_timeout: WRITER_TIMEOUT, move_id };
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
                        println!("the import can run: nucleus deploy move import --from {} --move-id {} [--start]", from.display(), manifest.move_id);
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
            if dry_run {
                println!("retire of move {move_id} would:");
                for c in moving::retire_changes(&std::fs::canonicalize(root)?, &move_id)? {
                    println!("  - {c}");
                }
                println!("dry run: nothing changed");
                return Ok(());
            }
            if !target_runs {
                bail!("retire sets this machine's copy of the control plane aside for good; pass --target-runs once the target runs it (tools/systemd/check.sh there)");
            }
            let m = units::Manifest::load(root)?;
            let control: Vec<String> = services::control_jobs(&m).into_iter().map(|(n, _, _)| n).collect();
            let checks = moving::RetireChecks {
                role: services::machine_role(root),
                installed_control_jobs: services::for_this_machine(&m).installed(&control)?,
            };
            let to = moving::retire(root, &move_id, &checks)?;
            println!(
                "move {move_id} retired here: the stale state is in {}, the stale login copy is deleted, the fence is lifted; this machine runs as a node now. \
                 A rollback is the reverse move, imported here with --set-aside-existing",
                to.display()
            );
            Ok(())
        }
        MoveCmd::Reopen { move_id, target_checked, dry_run, start } => {
            let changes = moving::reopen(root, &move_id, &target_checked, dry_run)?;
            if dry_run {
                println!("reopen of move {move_id} would:");
                for c in changes {
                    println!("  - {c}");
                }
                println!("dry run: nothing changed");
                return Ok(());
            }
            println!("move {move_id} undone here: the WhatsApp login state is back and the fence is lifted; delete the bundle and never import it");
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
    }
}
