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
use nucleus_core::proc_tree::{self, Origin, Snapshot};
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
    /// Once, on the machine that runs the control plane and never moved it:
    /// record it as the first control plane (the genesis record), so it
    /// reads `live` and may export (review M-A).
    Init {
        /// Required: this machine runs the control plane today, and no other does.
        #[arg(long)]
        first_control_plane: bool,
        #[arg(long)]
        dry_run: bool,
    },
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
        /// The bundle's move id, as the dry run prints it (confirms the bundle).
        /// The import installs the state in standby and prints a receipt for
        /// the source's `hand-over confirm`.
        #[arg(long)]
        move_id: Option<String>,
    },
    /// On the source: sign the go-live code for one target's receipt.
    HandOver {
        #[command(subcommand)]
        cmd: HandOverCmd,
    },
    /// Without --move-id: whether this machine holds the control plane, as
    /// every script reads it: exit 0 and `live`, exit 3 and `standby`
    /// (fenced, retired, in standby, or no import yet), anything else is
    /// unknown (the scripts change nothing). With --move-id (the target of a
    /// move, in a terminal): go live with the source's go-live code.
    Live {
        /// The move imported here in standby.
        #[arg(long)]
        move_id: Option<String>,
        /// The go-live code `hand-over confirm` printed on the source (asked
        /// on the terminal when not given).
        #[arg(long)]
        code: Option<String>,
        /// Enable and start the control plane's jobs once live.
        #[arg(long)]
        start: bool,
        #[arg(long)]
        dry_run: bool,
    },
    /// Clear an import in standby that never goes live here (the source
    /// reopened, or confirmed another target).
    Discard {
        #[arg(long)]
        move_id: String,
        #[arg(long)]
        dry_run: bool,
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
}

#[derive(Subcommand)]
enum HandOverCmd {
    /// In a terminal on the source, once the target's import printed its
    /// receipt: record the hand-over to that one target (from then on
    /// `reopen` is refused; the rollback is the reverse move), sign the
    /// go-live code and print it. The same receipt prints the same code again.
    Confirm {
        #[arg(long)]
        move_id: String,
        /// The receipt the import printed (asked on the terminal when not given).
        #[arg(long)]
        receipt: Option<String>,
    },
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
/// terminal only. `strict`: the caller is a terminal with no `claude`
/// process on it at all ([`strict_terminal`]).
fn authorize(origin: &Origin, strict: bool, cmd: &Cmd) -> Result<()> {
    let read_only = matches!(
        cmd,
        Cmd::Units { cmd: UnitsCmd::Check | UnitsCmd::List { .. } }
            | Cmd::Move {
                cmd: MoveCmd::Plan
                    | MoveCmd::Status
                    | MoveCmd::Live { move_id: None, .. }
                    | MoveCmd::Live { dry_run: true, .. }
                    | MoveCmd::Discard { dry_run: true, .. }
                    | MoveCmd::Export { dry_run: true, .. }
                    | MoveCmd::Import { dry_run: true, .. }
                    | MoveCmd::Reopen { dry_run: true, .. }
                    | MoveCmd::Retire { dry_run: true, .. }
                    | MoveCmd::Abort { dry_run: true, .. }
                    | MoveCmd::Init { dry_run: true, .. }
            }
    );
    // The hand-over decision is the operator's, typed in a terminal (it
    // fences the source for good). A detached process (setsid, ssh without a
    // terminal) is refused, and so is a process on a terminal where a
    // `claude` process runs (a session's command that forked away from it
    // keeps that terminal). The CLI then asks for a code shown on /dev/tty.
    // Nothing it handles is secret (review r4 M1): the go-live code makes
    // only the one target of the receipt live.
    if matches!(cmd, Cmd::Move { cmd: MoveCmd::HandOver { .. } }) {
        return match origin {
            Origin::Unknown(r) => bail!("nucleus deploy cannot identify its caller: {r}"),
            Origin::Terminal if strict => Ok(()),
            Origin::Terminal => bail!("a Claude session runs on this terminal; run the hand-over in a terminal of its own"),
            Origin::Detached => bail!("the hand-over is typed in a terminal on this machine (no terminal here: a detached process, or ssh without -t)"),
            _ => bail!("the hand-over is the operator's, in a terminal; not a Claude or Nucleus session"),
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

/// A terminal with no `claude` process on it and none above the caller
/// (review L-1): [`proc_tree::classify`] says Terminal, the caller has a
/// controlling terminal, and no `claude` process shares it.
fn strict_terminal(s: &Snapshot) -> bool {
    s.tty.is_some() && proc_tree::classify(s) == Origin::Terminal && !s.tty_peers.iter().any(|n| n.claude)
}

// ── the operator's terminal (/dev/tty) ─────────────────────────────────────

/// The controlling terminal, read and written directly: what a command
/// shows there never passes through its stdout or stdin.
struct Tty {
    r: std::io::BufReader<std::fs::File>,
    w: std::fs::File,
}

impl Tty {
    fn open() -> Result<Tty> {
        let f = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open("/dev/tty")
            .map_err(|e| anyhow::anyhow!("this needs a terminal (/dev/tty: {e})"))?;
        Ok(Tty { w: f.try_clone()?, r: std::io::BufReader::new(f) })
    }

    fn say(&mut self, text: &str) -> Result<()> {
        use std::io::Write;
        self.w.write_all(text.as_bytes())?;
        self.w.flush()?;
        Ok(())
    }

    /// One line typed on the terminal; without echo when `echo` is false.
    fn ask(&mut self, prompt: &str, echo: bool) -> Result<String> {
        use std::io::BufRead;
        use std::os::fd::AsRawFd;
        self.say(prompt)?;
        let fd = self.w.as_raw_fd();
        // SAFETY: termios is plain data; tcgetattr fills it for a valid fd.
        let mut old: libc::termios = unsafe { std::mem::zeroed() };
        let quiet = !echo && unsafe { libc::tcgetattr(fd, &mut old) } == 0;
        if quiet {
            let mut new = old;
            new.c_lflag &= !libc::ECHO;
            // SAFETY: a termios copied from tcgetattr, for the same fd.
            unsafe { libc::tcsetattr(fd, libc::TCSANOW, &new) };
        }
        let mut line = String::new();
        let r = self.r.read_line(&mut line);
        if quiet {
            // SAFETY: restores the attributes read above.
            unsafe { libc::tcsetattr(fd, libc::TCSANOW, &old) };
            let _ = self.say("\n");
        }
        r?;
        Ok(line.trim().to_string())
    }
}

/// A code to type back: 6 characters that are hard to confuse.
fn random_code() -> Result<String> {
    use std::io::Read;
    const ALPHABET: &[u8] = b"ACDEFHJKMNPRTUVWXY3479";
    let mut r = [0u8; 6];
    std::fs::File::open("/dev/urandom")?.read_exact(&mut r)?;
    Ok(r.iter().map(|b| ALPHABET[*b as usize % ALPHABET.len()] as char).collect())
}

/// Show a code on the terminal and require it typed back (review L-1).
fn require_typed_code(tty: &mut Tty, what: &str) -> Result<()> {
    let code = random_code()?;
    tty.say(&format!("{what}: type {code} to go on (anything else stops here)\n"))?;
    let typed = tty.ask("code: ", true)?;
    if !typed.eq_ignore_ascii_case(&code) {
        bail!("the code was not typed; nothing shown, nothing changed");
    }
    Ok(())
}

const WRITER_TIMEOUT: Duration = Duration::from_secs(30);
/// `deploy move live`: exit status for standby, and for a state that cannot
/// be decided (any other status, a missing binary included, is unknown too).
pub const LIVE_STANDBY_EXIT: i32 = 3;
pub const LIVE_UNKNOWN_EXIT: i32 = 4;

pub async fn run(args: Vec<OsString>) -> Result<()> {
    let cli = Cli::parse_from(args);
    let snap = proc_tree::snapshot();
    let origin = proc_tree::classify(&snap);
    authorize(&origin, strict_terminal(&snap), &cli.cmd)?;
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
        MoveCmd::Live { move_id: Some(id), code, start, dry_run } => {
            if dry_run {
                println!("live of move {id} would:");
                for c in moving::go_live_changes(&std::fs::canonicalize(root)?, &id) {
                    println!("  - {c}");
                }
                println!("dry run: nothing changed");
                return Ok(());
            }
            let code = match code {
                Some(c) => c,
                None => Tty::open()?.ask(&format!("go-live code of move {id} (from `hand-over confirm` on the source): "), true)?,
            };
            let out = moving::go_live(root, &id, &code, WRITER_TIMEOUT)?;
            println!("move {id} is live here; authorization epoch {}", out.epoch);
            for n in out.notes {
                println!("note: {n}");
            }
            if start {
                let m = units::Manifest::load(root)?;
                let jobs: Vec<String> = services::jobs_to_stop(&m).into_iter().map(|(n, _, _)| n).collect();
                services::for_this_machine(root, &m).start(&jobs)?;
                println!("enabled and started: {}", jobs.join(", "));
            } else {
                println!("next: enable and start the control plane's jobs (this command's --start, or the install script, which enables them now that this machine is live)");
            }
            Ok(())
        }
        MoveCmd::Discard { move_id, dry_run } => {
            let changes = moving::discard(root, &move_id, dry_run, WRITER_TIMEOUT)?;
            println!("{} the import of move {move_id}:", if dry_run { "discard would clear" } else { "discarded" });
            for c in changes {
                println!("  - {c}");
            }
            if dry_run {
                println!("dry run: nothing changed");
            }
            Ok(())
        }
        MoveCmd::Live { move_id: None, .. } => match moving::live_state(root) {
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
        MoveCmd::Init { first_control_plane, dry_run } => {
            let refusals = moving::init_refusals(root)?;
            if dry_run {
                println!("init would write {}/{}.json (this machine reads `live` from then on, and may export)", moving::MOVED_IN, moving::GENESIS);
                if !refusals.is_empty() {
                    println!("refused now:");
                    for r in &refusals {
                        println!("  - {r}");
                    }
                }
                println!("dry run: nothing changed");
                return Ok(());
            }
            if !first_control_plane {
                bail!("pass --first-control-plane: this machine runs the control plane today and no other machine does (run it once, here only)");
            }
            let p = moving::init_first_control_plane(root)?;
            println!("recorded {}: this machine holds the control plane (`nucleus deploy move live` says live)", p.display());
            Ok(())
        }
        MoveCmd::HandOver { cmd: HandOverCmd::Confirm { move_id, receipt } } => {
            let mut tty = Tty::open()?;
            let receipt = match receipt {
                Some(r) => r,
                None => tty.ask(&format!("receipt of the import of move {move_id} (paste or type it as the target printed it): "), true)?,
            };
            let r = moving::Receipt::parse(&receipt)?;
            // The decision is final: typed by the operator, on this terminal.
            require_typed_code(
                &mut tty,
                &format!("hand over move {move_id} to machine {} (from then on only the reverse move undoes it)", r.target_id),
            )?;
            let g = moving::hand_over_confirm(root, &move_id, &receipt)?;
            println!("go-live code of move {move_id} for machine {}{}:", g.target_id, if g.again { " (signed before)" } else { "" });
            println!("{}", g.code);
            println!(
                "move {move_id} is handed over: `reopen` is refused here from now on and no other target is confirmed; the rollback is the reverse move.\n\
                 on the target: ./target/release/nucleus deploy move live --move-id {move_id} --start (enter the code above)"
            );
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
                let svc = services::for_this_machine(root, &m);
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
                    if stop && plan.refusals.iter().any(|r| r.contains("stop the control plane's jobs first")) {
                        // Review L-6.
                        println!("note: the dry run stops nothing, so the jobs that run now are listed above; the export with --stop stops them first");
                    }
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
                         ./target/release/nucleus deploy move import --from <bundle> --dry-run\n  {cmd}\n\
                         the import installs the state in standby and prints a receipt; in a terminal here, \
                         `./target/release/nucleus deploy move hand-over confirm --move-id {id}` takes it and prints the go-live code for that target\n\
                         rollback before the confirm: ./target/release/nucleus deploy move reopen --move-id {id} --target-checked {target} --start",
                        cmd = moving::import_command(&manifest, Path::new("<bundle>")),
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
        MoveCmd::Import { from, dry_run, set_aside_existing, move_id } => {
            let opts = moving::ImportOptions { dry_run, set_aside_existing, writer_timeout: WRITER_TIMEOUT, move_id, hook: None };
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
                        println!(
                            "the import can run: {}\n  it installs in standby and prints a receipt; the source signs the go-live code for it",
                            moving::import_command(&manifest, &from)
                        );
                    } else {
                        println!("refused:");
                        for r in refusals {
                            println!("  - {r}");
                        }
                    }
                    println!("dry run: nothing changed");
                }
                moving::ImportOutcome::Standby { manifest, receipt, set_aside, notes, again } => {
                    if again {
                        println!("move {} is already imported here in standby; its receipt again:", manifest.move_id);
                    } else {
                        println!("imported move {} ({} entries) in standby: this machine stays fenced until it goes live", manifest.move_id, manifest.entries.len());
                    }
                    if let Some(a) = set_aside {
                        println!("this machine's earlier state is in {}", a.display());
                    }
                    for n in notes {
                        println!("note: {n}");
                    }
                    println!("receipt: {}", receipt.text());
                    println!(
                        "next, in a terminal on {} (not one a Claude session runs in):\n  {}\nit prints the go-live code; then here:\n  {}",
                        manifest.source_host,
                        moving::confirm_step(&manifest, &receipt),
                        moving::live_step(&manifest.move_id)
                    );
                }
            }
            Ok(())
        }
        MoveCmd::Retire { move_id, target_runs, dry_run } => {
            let m = units::Manifest::load(root)?;
            let control: Vec<String> = services::control_jobs(&m).into_iter().map(|(n, _, _)| n).collect();
            let checks = moving::RetireChecks {
                role: nucleus_core::config::machine_role(root),
                installed_control_jobs: services::for_this_machine(root, &m).installed(&control)?,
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
                 `hand-over confirm` with the target's receipt still prints its go-live code. A rollback is the reverse move, imported here with --set-aside-existing",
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
            println!("move {move_id} undone here: the WhatsApp login state is back, the move's private key is destroyed (no target of this move ever goes live) and the fence is lifted; delete the bundle, and `deploy move discard --move-id {move_id}` on a target that imported it");
            if start {
                let m = units::Manifest::load(root)?;
                let jobs: Vec<String> = services::jobs_to_stop(&m).into_iter().map(|(n, _, _)| n).collect();
                services::for_this_machine(root, &m).start(&jobs)?;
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
            node: None, forwarded: None });
        let op = Origin::OperatorSession { session_id: None };
        assert!(authorize(&nucleus, false, &cmd(&["units", "check"])).is_ok());
        assert!(authorize(&nucleus, false, &cmd(&["move", "status"])).is_ok());
        assert!(authorize(&nucleus, false, &cmd(&["move", "export", "--to", "/x", "--dry-run"])).is_ok());
        assert!(authorize(&nucleus, false, &cmd(&["move", "export", "--to", "/x"])).is_err());
        assert!(authorize(&nucleus, false, &cmd(&["units", "write"])).is_err());
        assert!(authorize(&op, false, &cmd(&["units", "write"])).is_ok());
        assert!(authorize(&op, false, &cmd(&["move", "import", "--from", "/x"])).is_err());
        assert!(authorize(&op, false, &cmd(&["move", "reopen", "--move-id", "a"])).is_err());
        assert!(authorize(&op, false, &cmd(&["move", "retire", "--move-id", "a"])).is_err());
        assert!(authorize(&op, false, &cmd(&["move", "retire", "--move-id", "a", "--dry-run"])).is_ok());
        assert!(authorize(&nucleus, false, &cmd(&["move", "live"])).is_ok());
        assert!(authorize(&nucleus, false, &cmd(&["move", "reopen", "--move-id", "a", "--target-checked", "h"])).is_err());
        assert!(authorize(&nucleus, false, &cmd(&["move", "retire", "--move-id", "a"])).is_err());
        assert!(authorize(&Origin::Terminal, false, &cmd(&["move", "import", "--from", "/x"])).is_ok());
        // Review r4 M1: the query stays open to everyone; going live and a
        // discard are the operator's terminal.
        assert!(authorize(&nucleus, false, &cmd(&["move", "live", "--dry-run", "--move-id", "a"])).is_ok());
        assert!(authorize(&op, false, &cmd(&["move", "live", "--move-id", "a", "--code", "c"])).is_err());
        assert!(authorize(&nucleus, false, &cmd(&["move", "live", "--move-id", "a"])).is_err());
        assert!(authorize(&Origin::Terminal, false, &cmd(&["move", "live", "--move-id", "a"])).is_ok());
        assert!(authorize(&op, false, &cmd(&["move", "discard", "--move-id", "a"])).is_err());
        assert!(authorize(&op, false, &cmd(&["move", "discard", "--move-id", "a", "--dry-run"])).is_ok());
        assert!(authorize(&Origin::Detached, false, &cmd(&["move", "export", "--to", "/x"])).is_err());
        assert!(authorize(&Origin::Unknown("x".into()), false, &cmd(&["units", "check"])).is_err());
        // Review L-1: the hand-over and its confirm only in a terminal with
        // no claude process on it; never detached (setsid, ssh without -t).
        for step in [&["move", "hand-over", "confirm", "--move-id", "a"][..], &["move", "hand-over", "confirm", "--move-id", "a", "--receipt", "r"][..]] {
            assert!(authorize(&Origin::Detached, false, &cmd(step)).is_err(), "{step:?}");
            assert!(authorize(&Origin::Detached, true, &cmd(step)).is_err(), "{step:?}");
            assert!(authorize(&Origin::Terminal, true, &cmd(step)).is_ok(), "{step:?}");
            assert!(authorize(&Origin::Terminal, false, &cmd(step)).is_err(), "{step:?}: a claude process on the terminal");
            assert!(authorize(&op, true, &cmd(step)).is_err(), "{step:?}");
            assert!(authorize(&nucleus, true, &cmd(step)).is_err(), "{step:?}");
        }
        assert!(authorize(&op, false, &cmd(&["move", "init", "--first-control-plane"])).is_err());
        assert!(authorize(&Origin::Terminal, false, &cmd(&["move", "init", "--first-control-plane"])).is_ok());
        assert!(authorize(&nucleus, false, &cmd(&["move", "init", "--dry-run"])).is_ok());
        assert!(authorize(&op, false, &cmd(&["move", "hand-over", "confirm", "--move-id", "a"])).is_err());
        assert!(authorize(&nucleus, false, &cmd(&["move", "hand-over", "confirm", "--move-id", "a"])).is_err());
        assert!(authorize(&Origin::Unknown("x".into()), false, &cmd(&["move", "hand-over", "confirm", "--move-id", "a"])).is_err());
        // The old token path is gone.
        assert!(Cli::try_parse_from(["deploy", "move", "confirm", "--move-id", "a", "--proof", "p"]).is_err());
        assert!(Cli::try_parse_from(["deploy", "move", "hand-over", "--move-id", "a"]).is_err());
        assert!(authorize(&op, false, &cmd(&["move", "abort", "--txn", "move-out-a"])).is_err());
        assert!(authorize(&op, false, &cmd(&["move", "abort", "--txn", "move-out-a", "--dry-run"])).is_ok());
    }

    fn node(pid: i32, claude: bool) -> proc_tree::Node {
        proc_tree::Node { pid, claude, env: Some(Default::default()), session_id: None }
    }

    /// Review L-1: what the hand-over accepts as the operator's terminal.
    #[test]
    fn a_strict_terminal_has_no_claude_on_it() {
        let snap = |tty: Option<&str>, ancestors: Vec<proc_tree::Node>, peers: Vec<proc_tree::Node>| Snapshot {
            tty: tty.map(str::to_string),
            ancestors,
            tty_peers: peers,
            complete: true,
        };
        // A shell in a terminal.
        assert!(strict_terminal(&snap(Some("/dev/pts/3"), vec![node(10, false)], vec![])));
        // setsid -f / nohup without a terminal: detached.
        assert!(!strict_terminal(&snap(None, vec![], vec![])));
        // A session's command that forked away (re-parented, same terminal):
        // the operator's claude still runs on that terminal.
        assert!(!strict_terminal(&snap(Some("/dev/pts/3"), vec![], vec![node(77, true)])));
        // Below a claude process.
        assert!(!strict_terminal(&snap(Some("/dev/pts/3"), vec![node(77, true)], vec![])));
        // An unreadable chain.
        assert!(!strict_terminal(&Snapshot { complete: false, ..snap(Some("/dev/pts/3"), vec![], vec![]) }));
    }
}
