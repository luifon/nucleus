//! Update generations, database snapshots and rollback (ADR-043).
//!
//! Commands (dispatched by the `nucleus` binary):
//!
//! - `nucleus generations install --binary <signed build>` — run by
//!   `tools/build.sh`; see [`install`].
//! - `nucleus generations supervise` — the window supervisor; see
//!   [`supervisor`]. Started by the install from the rollback target's
//!   binary, and every minute by the `generations-supervisor` launchd job
//!   (macOS) or the `nucleus-generations-supervisor` systemd timer (Linux).
//! - `nucleus generations status` — generations, snapshots, the window.
//! - `nucleus generations keep` / `rollback-now` — the operator's answers to
//!   a window alert.
//! - `nucleus generations protocol` — the supervisor protocol this build
//!   speaks.
//! - `nucleus rollback` — after the window: installs the previous
//!   generation (§5).
//! - `nucleus self-test`, `nucleus schema-versions` — what the window and
//!   the install read from a build ([`selftest`], [`schema`]).

pub mod deps;
pub mod guard;
pub mod install;
mod checkpoint;
pub mod protocol;
pub mod reconcile;
pub mod rollback;
pub mod schema;
pub mod selftest;
pub mod snapshot;
pub mod store;

/// Unit tests only: wait until a file the test just wrote can be executed.
/// A child that a concurrent test forks while the file is open for writing
/// holds a copy of that descriptor until it execs, and an exec meanwhile
/// fails with ETXTBSY ("text file busy"): the suite then fails by chance
/// when it runs in parallel. A read lease is granted only while no
/// descriptor anywhere has the file open for writing, so it is the check
/// without running the file; once granted no such copy is left (no new one
/// can arise after the test closed its own).
#[cfg(test)]
pub(crate) fn settle_written(p: &std::path::Path) {
    #[cfg(target_os = "linux")]
    {
        use std::os::fd::AsRawFd;
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        let f = std::fs::File::open(p).unwrap();
        loop {
            // SAFETY: fcntl on a descriptor owned by `f`.
            if unsafe { libc::fcntl(f.as_raw_fd(), libc::F_SETLEASE, libc::F_RDLCK) } == 0 {
                // SAFETY: as above.
                unsafe { libc::fcntl(f.as_raw_fd(), libc::F_SETLEASE, libc::F_UNLCK) };
                return;
            }
            assert!(std::time::Instant::now() < deadline, "{} stays open for writing", p.display());
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
    }
    #[cfg(not(target_os = "linux"))]
    let _ = p;
}
pub mod supervisor;
pub mod txn;
pub mod window;

use anyhow::{Context, Result, bail};
use clap::{Parser, Subcommand};
use deps::{ChannelAlerter, DetachedLauncher, Deps, NoRestart, NoVerify};
use nucleus_core::config::GenerationsConfig;
use nucleus_core::migrate::Schema;
use std::ffi::OsString;
use std::io::{self, BufRead, IsTerminal, Write};
use std::path::{Path, PathBuf};
use store::Layout;

#[derive(Parser)]
#[command(about = "Update generations, database snapshots and the check window (ADR-043)")]
struct Cli {
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Show the generation restore epoch or invalidate outstanding confirmations.
    Epoch {
        #[arg(long)]
        root: Option<PathBuf>,
        #[arg(long)]
        bump: bool,
    },
    /// Install a signed build as a new generation and open its check window
    /// (run by tools/build.sh).
    Install {
        /// The signed, verified build.
        #[arg(long)]
        binary: PathBuf,
        #[arg(long)]
        root: Option<PathBuf>,
        /// When the build was made (epoch seconds or text), for the record.
        #[arg(long)]
        built_at: Option<String>,
        /// The source revision of the build, for the record.
        #[arg(long)]
        source_rev: Option<String>,
        /// Install even when the rollback target cannot supervise this
        /// build's check window.
        #[arg(long)]
        without_window: bool,
        /// Private checkpoint folder outside the workspace, created by this install.
        #[arg(long, requires = "without_window")]
        return_checkpoint: Option<PathBuf>,
        /// A writable store outside the workspace to include in the checkpoint. Repeat as needed.
        #[arg(long, requires = "return_checkpoint")]
        return_store: Vec<PathBuf>,
        /// Stop Nucleus-hosted tmux sessions before capturing the checkpoint.
        #[arg(long, requires = "return_checkpoint")]
        stop_return_tmux: bool,
        /// On the swarm's primary: go on although the window's supervisor
        /// does not renew the jobs beat (the role moves for the window).
        #[arg(long)]
        move_role: bool,
    },
    /// Stop the candidate and return to a verified standalone Mac checkpoint.
    ReturnPrevious {
        #[arg(long)]
        root: Option<PathBuf>,
        #[arg(long)]
        checkpoint: PathBuf,
        /// Confirm that everything written since the install will be discarded.
        #[arg(long)]
        discard_post_install_writes: bool,
        /// Reconcile receipts and start the old jobs after reading the report.
        #[arg(long, conflicts_with = "discard_post_install_writes")]
        confirm_deliveries: bool,
        /// Stop Nucleus-hosted tmux sessions before returning.
        #[arg(long)]
        stop_return_tmux: bool,
    },
    /// The guard of an install (started by the install itself): undo the
    /// install when its installer ends while the journal is preparing.
    Guard {
        #[arg(long)]
        root: PathBuf,
        #[arg(long)]
        dir: PathBuf,
        #[arg(long)]
        txn: String,
        #[arg(long)]
        pid: i32,
        /// The installer's start time; empty when it could not be read.
        #[arg(long, default_value = "")]
        start: String,
    },
    /// Run the window supervisor until no window and no transaction is open.
    Supervise {
        #[arg(long)]
        root: Option<PathBuf>,
        /// The generations directory; without it, `nucleus.toml`, then
        /// `memory/generations-location`.
        #[arg(long)]
        dir: Option<PathBuf>,
    },
    /// Show the generations, their snapshots, the check window and any
    /// unfinished transaction.
    Status {
        #[arg(long)]
        root: Option<PathBuf>,
        #[arg(long)]
        dir: Option<PathBuf>,
        #[arg(long)]
        json: bool,
    },
    /// Keep the build under check installed and end the window ("keep it").
    Keep {
        #[arg(long)]
        root: Option<PathBuf>,
        #[arg(long)]
        dir: Option<PathBuf>,
    },
    /// Roll the build under check back now ("roll back now").
    RollbackNow {
        #[arg(long)]
        root: Option<PathBuf>,
        #[arg(long)]
        dir: Option<PathBuf>,
    },
    /// F-S (after the third upgrade), run by the generations-supervisor job
    /// with the installed build after the supervisor binary failed: outside
    /// a check window, when the supervisor refuses the settings or is
    /// missing (the bounded check of `swarm::supervisor_check`), write the
    /// jobs beat: the scheduler ran the job. Exits non-zero, writing
    /// nothing, inside a window or a transaction and for any other failure.
    /// M2: the directory is the recorded one (`memory/generations-location`,
    /// the one the job and the check use); a `--dir` that names another is
    /// refused.
    BeatWithoutSupervisor {
        #[arg(long)]
        root: PathBuf,
        #[arg(long)]
        dir: Option<PathBuf>,
    },
    /// F-S: make the installed generation the window supervisor
    /// (`supervisor/nucleus`). Only outside a check window and a
    /// transaction, and only when the installed generation is the known
    /// good one; during a window the supervisor must stay the rollback
    /// target.
    SupervisorFromCurrent {
        #[arg(long)]
        root: Option<PathBuf>,
        #[arg(long)]
        dir: Option<PathBuf>,
    },
    /// Print the window supervisor protocol of this build.
    Protocol,
    /// Print the capability words of this build's window supervisor.
    Capabilities,
    /// Read the files of a protocol probe written by a newer build's
    /// install; prints `ok <protocol>` when this build can supervise them
    /// (review r3 H1).
    AcceptsState {
        #[arg(long)]
        dir: PathBuf,
    },
}

/// The workspace root: `--root`, else `NUCLEUS_WORKSPACE_ROOT` (from the
/// environment or the current directory's `.env`). It must be absolute and
/// hold `memory/`. The root's `.env` is then loaded without overriding the
/// environment (launchd prefix, ntfy, signing identity).
fn resolve_root(arg: Option<PathBuf>) -> Result<PathBuf> {
    let configured = match arg {
        Some(r) => r,
        None => {
            let _ = dotenvy::dotenv();
            PathBuf::from(std::env::var("NUCLEUS_WORKSPACE_ROOT").context("pass --root or set NUCLEUS_WORKSPACE_ROOT")?)
        }
    };
    let root = nucleus_core::config::resolve_workspace_root(&configured, None)?;
    let _ = dotenvy::from_path(root.join(".env"));
    Ok(root)
}

fn layout(root: &Path, cfg: &GenerationsConfig) -> Layout {
    Layout::new(root, &cfg.dir_path(root))
}

/// F-S: whether a window or a transaction is open in `l`, read without the
/// protocol check (the window may be of the rollback target's protocol). A
/// window file that cannot be read counts as open.
pub fn window_or_txn_open(l: &Layout) -> bool {
    if l.txn_path().exists() {
        return true;
    }
    match std::fs::read_to_string(l.window_path()) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => false,
        Err(_) => true,
        Ok(text) => match serde_json::from_str::<serde_json::Value>(&text) {
            // `window::Status` in snake case; no status word: open.
            Ok(v) => v.get("status").and_then(|s| s.as_str()).is_none_or(|s| s == "open"),
            Err(_) => true,
        },
    }
}

/// F-S, the meaning of the jobs beat outside a window: the scheduler ran
/// this node's generations-supervisor job. When the supervisor binary then
/// refuses the settings or is missing, it still ran; outside a window and a
/// transaction (nothing to supervise) the installed build writes the beat.
/// Inside one, or for any other failure, nothing is written: the window is
/// not supervised, or the failure says nothing about the scheduler.
///
/// M2 (review after the acceptance): it holds the generations lock (the one
/// an install, a rollback and a supervisor pass take) from the window check
/// through the beat, so an install cannot open a window between the check
/// and the write; when the lock is held, this run writes nothing.
pub fn beat_without_supervisor(l: &Layout, check: &dyn Fn() -> nucleus_core::swarm::supervisor_check::Outcome) -> Result<String> {
    use nucleus_core::swarm::supervisor_check::Outcome;
    let Some(_lock) = store::FileLock::try_acquire(&l.lock_path())? else {
        bail!("generations-supervisor: an install, a rollback or a supervisor pass holds the generations lock, so this run writes no jobs beat");
    };
    if window_or_txn_open(l) {
        bail!("generations-supervisor: a check window or a transaction is open, so the window is not supervised; the jobs beat goes stale");
    }
    match check() {
        Outcome::Cause(c) if c.found_by_check() => {
            if window_or_txn_open(l) {
                bail!("generations-supervisor: a check window or a transaction is open, so the window is not supervised; the jobs beat goes stale");
            }
            nucleus_core::swarm::beat::record(&l.root, nucleus_core::swarm::beat::Beat::Generations);
            Ok(format!(
                "generations-supervisor: the window supervisor {}; no check window is open, so the installed build wrote the jobs beat",
                c.text()
            ))
        }
        Outcome::Cause(c) => bail!("generations-supervisor: the window supervisor {}; the jobs beat goes stale", c.text()),
        Outcome::Ok => bail!("generations-supervisor: the supervisor's own settings check passes, so its failure is of another kind; the jobs beat goes stale"),
        Outcome::NoGeneration => bail!("generations-supervisor: no generation is recorded; the jobs beat goes stale"),
    }
}

/// M2: the layout `beat-without-supervisor` works in, derived from the
/// workspace root as the job and the check derive it: the recorded
/// generations directory, owned by this root. A `--dir` is accepted only
/// when it names that same directory (the units of the previous round pass
/// it); any other is refused, so no caller can point the window check
/// elsewhere.
pub fn beat_layout(root: &Path, dir: Option<&Path>) -> Result<Layout> {
    let Some(recorded) = store::recorded_location(root)? else {
        bail!("generations-supervisor: no generations directory is recorded; the jobs beat goes stale");
    };
    let recorded = nucleus_core::config::physical_path(&recorded);
    if let Some(d) = dir {
        if nucleus_core::config::physical_path(d) != recorded {
            bail!(
                "generations-supervisor: --dir {} is not the recorded generations directory {}: refused, nothing was written",
                d.display(),
                recorded.display()
            );
        }
    }
    let l = Layout::new(root, &recorded);
    store::check_owner(&l)?;
    Ok(l)
}

/// F-S: `generations supervisor-from-current`. Returns the generation.
pub fn supervisor_from_current(l: &Layout) -> Result<u64> {
    let Some(_lock) = store::FileLock::try_acquire(&l.lock_path())? else {
        bail!("an install, a rollback or a supervisor pass holds the generations lock; try again when it has ended");
    };
    if window_or_txn_open(l) {
        bail!(
            "a check window or a transaction is open: during a window the supervisor is the rollback target's binary,              which a candidate cannot be for itself; remove the refused key until the window ends instead"
        );
    }
    let state = store::load_state(l)?;
    let Some(n) = state.installed else { bail!("no generation is installed") };
    if state.known_good != Some(n) {
        bail!("the installed generation {n} is not the known good one ({:?}): only a generation that passed its window (or was kept) supervises", state.known_good);
    }
    if !install::speaks_protocol(l, n) {
        bail!("generation {n} does not answer with this build's supervisor protocol {}", store::PROTOCOL);
    }
    if let Some(dir) = l.supervisor_bin().parent() {
        std::fs::create_dir_all(dir)?;
    }
    rollback::prepare_supervisor(l, n)?;
    Ok(n)
}

/// True when `dir` holds an open window or an unfinished transaction.
fn active(root: &Path, dir: &Path) -> bool {
    let l = Layout::new(root, dir);
    l.txn_path().exists() || store::load_window(&l).map(|w| w.is_some_and(|w| w.is_open())).unwrap_or(true)
}

/// The layout and settings of a recovery command (supervise, status, keep,
/// rollback-now, rollback). They work when `nucleus.toml` cannot be read
/// (review M4, M3):
///
/// - the directory is `--dir`; else the one recorded in
///   `memory/generations-location` when a window or a transaction is open
///   there and the configured one differs (a `dir` edit during a window
///   must not send the answer to an empty directory); else the configured
///   one; else the recorded one;
/// - the settings come from `nucleus.toml`, else the last valid copy in
///   `<dir>/settings.json`, else the defaults.
///
/// The directory must belong to this root, also with `--dir` (review H1).
fn locate(root: &Path, dir: Option<PathBuf>) -> Result<(Layout, GenerationsConfig)> {
    // F-S: a key of a newer build in [generations] does not stop a
    // supervisor or a recovery command.
    let loaded = nucleus_core::config::load_generations_lenient(root);
    let recorded = store::recorded_location(root)?.map(|r| nucleus_core::config::physical_path(&r));
    let dir = match dir {
        Some(d) => nucleus_core::config::physical_path(&d),
        None => match (loaded.as_ref().ok().map(|c| c.dir_path(root)), recorded) {
            (Some(configured), Some(rec)) if configured != rec && active(root, &rec) => {
                eprintln!(
                    "[generations] dir names {}, but a check window or a transaction is open in {}: using {}",
                    configured.display(),
                    rec.display(),
                    rec.display()
                );
                rec
            }
            (Some(configured), _) => configured,
            (None, Some(rec)) => rec,
            (None, None) => {
                let e = loaded.as_ref().err().map(|e| format!("{e:#}")).unwrap_or_default();
                bail!("[generations] cannot be read ({e}) and no generations directory is recorded; pass --dir")
            }
        },
    };
    let l = Layout::new(root, &dir);
    store::check_owner(&l)?;
    let cfg = match loaded {
        Ok(c) => c,
        Err(e) => {
            eprintln!("[generations] cannot be read ({e:#}); using the last valid settings");
            store::read_json::<GenerationsConfig>(&l.settings_path())?.unwrap_or_default()
        }
    };
    Ok((l, cfg))
}

struct Production {
    verifier: Box<dyn deps::Verifier>,
    services: Box<dyn deps::Services>,
    alerter: ChannelAlerter,
    launcher: DetachedLauncher,
}

impl Production {
    fn new(l: &Layout, cfg: &GenerationsConfig) -> Result<Self> {
        Ok(Self {
            verifier: if cfg.verify_signature { deps::signature_verifier(l) } else { Box::new(NoVerify) },
            services: if cfg.restart_services { deps::job_services(&l.root, cfg.writer_stop()?)? } else { Box::new(NoRestart) },
            alerter: ChannelAlerter { root: l.root.clone(), log: l.alerts_log(), channels: cfg.alert_channels.clone() },
            launcher: DetachedLauncher,
        })
    }
    fn deps(&self) -> Deps<'_> {
        Deps {
            verifier: self.verifier.as_ref(),
            services: self.services.as_ref(),
            alerter: &self.alerter,
            launcher: &self.launcher,
            processes: &deps::ProcessTable,
        }
    }
}

fn checkpoint_request(root: &Path, cfg: &GenerationsConfig, path: PathBuf, stores: &[PathBuf], stop_tmux: bool) -> Result<checkpoint::Request> {
    #[cfg(target_os = "macos")]
    {
        let (swarm, _, _) = nucleus_core::config::load_swarm(root)?;
        let (nodes, _) = nucleus_core::config::load_vault_sync(root)?;
        anyhow::ensure!(!swarm.enabled && !nodes.enabled && cfg.restart_services,
            "the first-install checkpoint requires standalone operation and launchd writer control");
        let launchd = deps::macos::LaunchdServices::from_env(root, cfg.writer_stop()?)?;
        let agents = launchd.agents_dir.canonicalize().context("resolving LaunchAgents")?;
        let path = checkpoint::location(root, &path)?;
        let external_stores = checkpoint::external_stores(root, &path, &agents, stores)?;
        let user_files = checkpoint::user_files(root)?;
        Ok(checkpoint::Request { path, agents, prefix: launchd.prefix, external_stores, stop_tmux, user_files })
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = (root, cfg, path, stores, stop_tmux);
        bail!("the standalone first-install checkpoint uses the Mac's launchd job manager");
    }
}

/// `nucleus generations <sub>`.
pub async fn run(args: Vec<OsString>) -> Result<()> {
    let cli = Cli::parse_from(args);
    tokio::task::spawn_blocking(move || run_sync(cli)).await?
}

fn run_sync(cli: Cli) -> Result<()> {
    match cli.cmd {
        Cmd::Epoch { root, bump } => {
            let root = resolve_root(root)?;
            let epoch = if bump {
                anyhow::ensure!(matches!(nucleus_core::proc_tree::origin(), nucleus_core::proc_tree::Origin::Terminal),
                    "bump the authorization epoch from the operator's terminal");
                nucleus_core::authz_epoch::bump(&root, "operator recovery")?
            } else {
                nucleus_core::authz_epoch::current(&root)?
            };
            println!("authorization epoch {epoch}");
            Ok(())
        }
        Cmd::Protocol => {
            println!("{}", store::PROTOCOL);
            Ok(())
        }
        Cmd::Capabilities => {
            for w in install::CAPABILITIES {
                println!("{w}");
            }
            Ok(())
        }
        Cmd::AcceptsState { dir } => {
            protocol::read_probe(&dir)?;
            println!("ok {}", store::PROTOCOL);
            Ok(())
        }
        Cmd::Install { binary, root, built_at, source_rev, without_window, move_role, return_checkpoint, return_store, stop_return_tmux } => {
            let root = resolve_root(root)?;
            let cfg = nucleus_core::config::load_generations(&root)?;
            let l = layout(&root, &cfg);
            // The operator can state that the way back is his own verified backup
            // (NUCLEUS_EXTERNAL_RETURN_BACKUP=1): the checkpoint is then not required.
            let external_backup = std::env::var("NUCLEUS_EXTERNAL_RETURN_BACKUP").is_ok_and(|v| v == "1");
            if cfg!(target_os = "macos") && without_window && l.installed_bin().exists() && return_checkpoint.is_none() && !external_backup {
                bail!("a Mac cutover without a check window requires --return-checkpoint outside the workspace, or NUCLEUS_EXTERNAL_RETURN_BACKUP=1 with the operator's own verified backup");
            }
            let manual_checkpoint = return_checkpoint.map(|path| checkpoint_request(&root, &cfg, path, &return_store, stop_return_tmux)).transpose()?;
            let p = Production::new(&l, &cfg)?;
            let binary = std::fs::canonicalize(&binary).with_context(|| format!("{}", binary.display()))?;
            let r = install::install(
                &l,
                &cfg,
                &p.deps(),
                &install::Args { binary, built_at, source_rev, without_window, manual_checkpoint, move_role, wait: None, handle_signals: true },
            )?;
            print_install(&l, &r);
            if let Err(e) = &r.supervisor {
                bail!("generation {} is installed, but the supervisor is not ready: {e}", r.generation);
            }
            Ok(())
        }
        Cmd::ReturnPrevious { root, checkpoint: path, discard_post_install_writes, confirm_deliveries, stop_return_tmux } => {
            anyhow::ensure!(discard_post_install_writes || confirm_deliveries,
                "pass --discard-post-install-writes to restore the checkpoint or --confirm-deliveries after reading the return report");
            checkpoint::run_offline(root.as_deref(), &path, confirm_deliveries, stop_return_tmux)
        }
        Cmd::Guard { root, dir, txn, pid, start } => {
            let l = Layout::new(&root, &dir);
            // The settings the install started with, from its journal.
            let cfg = match txn::load(&l) {
                Ok(Some(t)) => t.settings,
                _ => return Ok(()),
            };
            let p = Production::new(&l, &cfg)?;
            let installer = nucleus_core::restore_gate::GateProc { pid, start: start.parse().ok() };
            let outcome = guard::run(&l, &p.deps(), &txn, &installer, std::time::Duration::from_millis(500))?;
            println!("{} guard of {txn}: {outcome:?}", store::now());
            Ok(())
        }
        Cmd::Supervise { root, dir } => {
            let root = resolve_root(root)?;
            let (l, cfg) = locate(&root, dir)?;
            // An unfinished transaction is completed with the settings it
            // started with.
            let cfg = txn::load(&l).ok().flatten().map(|t| t.settings).unwrap_or(cfg);
            let p = Production::new(&l, &cfg)?;
            let loader = || nucleus_core::config::load_generations_lenient(&root);
            let r = supervisor::supervise(&l, &loader, &p.deps());
            // ADR-049 S2: the self-check's evidence that this machine's own
            // jobs run. Review M2: written by an instance that found another
            // supervisor only while that one's progress mark is fresh.
            if r.as_ref().is_ok_and(|s| s.beat()) {
                nucleus_core::swarm::beat::record(&root, nucleus_core::swarm::beat::Beat::Generations);
            }
            r.map(|_| ())
        }
        Cmd::BeatWithoutSupervisor { root, dir } => {
            let root = resolve_root(Some(root))?;
            let l = beat_layout(&root, dir.as_deref())?;
            let line = beat_without_supervisor(&l, &|| nucleus_core::swarm::supervisor_check::run(&root))?;
            eprintln!("{line}");
            Ok(())
        }
        Cmd::SupervisorFromCurrent { root, dir } => {
            let root = resolve_root(root)?;
            let (l, _) = locate(&root, dir)?;
            let n = supervisor_from_current(&l)?;
            println!("generation {n} (the installed, known good build) is now the window supervisor ({})", l.supervisor_bin().display());
            Ok(())
        }
        Cmd::Status { root, dir, json } => {
            let root = resolve_root(root)?;
            let (l, _) = locate(&root, dir)?;
            status(&l, json)
        }
        Cmd::Keep { root, dir } => answer(root, dir, window::Decision::Keep),
        Cmd::RollbackNow { root, dir } => answer(root, dir, window::Decision::RollBackNow),
    }
}

fn answer(root: Option<PathBuf>, dir: Option<PathBuf>, d: window::Decision) -> Result<()> {
    let root = resolve_root(root)?;
    let (l, _) = locate(&root, dir)?;
    let w = supervisor::answer(&l, d)?;
    // No supervisor holds its lock: start one from the rollback target's copy,
    // so the answer is applied now instead of at the job's next start.
    if store::FileLock::try_acquire(&l.supervisor_lock())?.is_some() {
        deps::Launcher::start_supervisor(&DetachedLauncher, &l.supervisor_bin(), &l)?;
    }
    match d {
        window::Decision::Keep => println!("generation {} will stay installed; the window supervisor ends the window", w.candidate),
        window::Decision::RollBackNow => println!("generation {} will be rolled back to {} by the window supervisor now", w.candidate, w.target),
    }
    Ok(())
}

fn print_install(l: &Layout, r: &install::Report) {
    if let Some(a) = r.adopted {
        println!("the installed binary was kept as generation {a}");
    }
    if r.unchanged {
        println!("{}", r.no_window.as_deref().unwrap_or("nothing was installed"));
        if r.supervisor.is_ok() { println!("window supervisor ready"); }
        return;
    }
    println!("installed generation {} ({})", r.generation, r.version);
    if !r.snapshots.is_empty() {
        println!("snapshots taken before the install: {}", r.snapshots.join(", "));
    }
    match (&r.window, &r.no_window) {
        (Some(w), _) => println!(
            "check window until {} (rollback target: generation {}); supervisor log: {}",
            supervisor::texts::local(w.ends_at),
            w.target,
            l.supervisor_log().display()
        ),
        (None, Some(why)) => println!("no check window: {why}"),
        (None, None) => {}
    }
    if !r.removed.is_empty() {
        println!("removed generations: {:?}", r.removed);
    }
    if !r.stopped.is_empty() {
        println!("stopped for the install: {}", r.stopped.join(", "));
    }
    match &r.started {
        Ok(v) if !v.is_empty() => println!("started again: {}", v.join(", ")),
        Ok(_) => {}
        Err(e) => eprintln!("starting the stopped jobs again failed: {e}; the window supervisor or the next install starts them"),
    }
    if !r.task_workers.is_empty() {
        println!(
            "task workers of the previous build that kept running (a state change they make in a database this build migrated is refused): {}",
            r.task_workers.join("; ")
        );
    }
    if let Err(e) = &r.reserve {
        eprintln!("the space reserve for a rollback is incomplete: {e}");
    }
    if r.supervisor.is_ok() {
        println!("window supervisor ready");
    }
}

fn status(l: &Layout, json: bool) -> Result<()> {
    let state = store::load_state(l)?;
    let window = store::load_window(&l)?;
    let journal = txn::load(l)?;
    let mut gens = Vec::new();
    for n in l.generations()? {
        gens.push(store::load_record(l, n)?);
    }
    if json {
        println!("{}", serde_json::json!({ "state": state, "generations": gens, "window": window, "transaction": journal }));
        return Ok(());
    }
    if let Some(t) = &journal {
        println!("unfinished transaction {} (started {}): the window supervisor completes it", t.id, t.started_at);
    }
    for g in &gens {
        let mut marks = Vec::new();
        if state.installed == Some(g.number) {
            marks.push("installed");
        }
        if state.known_good == Some(g.number) {
            marks.push("known good");
        }
        if g.rolled_back_at.is_some() {
            marks.push("rolled back");
        }
        if g.adopted {
            marks.push("adopted");
        }
        let snaps = g.snapshots.as_ref().map(|s| format!(" snapshots before install: {}", s.databases.join(", "))).unwrap_or_default();
        println!("generation {} {} [{}]{}", g.number, g.version, marks.join(", "), snaps);
    }
    match window {
        Some(w) if w.is_open() => println!(
            "check window for generation {} open until {} (target {}, chain {:?}, failing: {})",
            w.candidate,
            supervisor::texts::local(w.ends_at),
            w.target,
            w.chain,
            w.failing
        ),
        Some(w) => println!("last window: generation {} {:?} ({})", w.candidate, w.status, w.outcome.unwrap_or_default()),
        None => println!("no window yet"),
    }
    Ok(())
}

/// `nucleus rollback` (ADR-043 §5).
pub async fn run_rollback(args: Vec<OsString>) -> Result<()> {
    #[derive(Parser)]
    #[command(about = "Install the previous generation again (ADR-043 §5)")]
    struct RollbackCli {
        #[arg(long)]
        root: Option<PathBuf>,
        /// The generations directory; without it, as `generations status`
        /// finds it (works with a broken nucleus.toml).
        #[arg(long)]
        dir: Option<PathBuf>,
        /// Confirm the rollback without prompting, from the operator's terminal.
        #[arg(long)]
        yes: bool,
    }
    let cli = RollbackCli::parse_from(args);
    require_rollback_terminal(nucleus_core::proc_tree::origin())?;
    tokio::task::spawn_blocking(move || rollback_sync(cli.root, cli.dir, || {
        if cli.yes {
            return Ok(());
        }
        let stdin = io::stdin();
        anyhow::ensure!(stdin.is_terminal(), "type the rollback confirmation at your terminal or pass --yes there");
        confirm_rollback(stdin.lock(), io::stdout().lock())
    })).await?
}

fn require_rollback_terminal(origin: nucleus_core::proc_tree::Origin) -> Result<()> {
    anyhow::ensure!(matches!(origin, nucleus_core::proc_tree::Origin::Terminal),
        "run nucleus rollback from the operator's own terminal; sessions and background jobs cannot use this command");
    Ok(())
}

fn confirm_rollback(mut input: impl BufRead, mut output: impl Write) -> Result<()> {
    write!(output, "Type rollback to continue: ")?;
    output.flush()?;
    let mut answer = String::new();
    input.read_line(&mut answer)?;
    anyhow::ensure!(answer.trim() == "rollback", "rollback cancelled");
    Ok(())
}

fn rollback_sync(root: Option<PathBuf>, dir: Option<PathBuf>, confirm: impl FnOnce() -> Result<()>) -> Result<()> {
    let root = resolve_root(root)?;
    // Review M3: the same location and settings fallback as the other
    // recovery commands, so a broken nucleus.toml does not stop it.
    let (l, cfg) = locate(&root, dir)?;
    let cfg = txn::load(&l).ok().flatten().map(|t| t.settings).unwrap_or(cfg);
    let p = Production::new(&l, &cfg)?;
    let report = {
        let _lock = store::FileLock::acquire(&l.lock_path())?;
        txn::recover(&l, &p.deps()).context("an earlier install or rollback is not finished, and completing it failed")?;
        let window = store::load_window(&l)?;
        let open = window.as_ref().filter(|w| w.is_open());
        let state = store::load_state(&l)?;
        let installed = store::identify_installed(&l, &state)?
            .context("target/release/nucleus is not one of the kept generations; nothing to roll back to")?;
        let rec = store::load_record(&l, installed)?;
        let (previous, chain, window_id) = match window.as_ref().filter(|w| w.is_open() || (w.candidate == installed && w.checks_failed())) {
            Some(w) => (w.target, w.chain.clone(), Some(w.id.clone())),
            None => (rec.installed_over.context("the installed generation has no previous generation")?, vec![installed], None),
        };
        if !l.gen_dir(previous).exists() {
            bail!("generation {previous}, installed before {installed}, is no longer kept");
        }
        let plan = rollback::plan(&l, previous, &chain)?;
        println!("Rollback from generation {installed} to {previous}.");
        if plan.considered.is_empty() {
            println!("Only the binary will change.");
        } else {
            let databases: Vec<_> = plan.considered.iter().map(|action| action.db()).collect();
            println!("The rollback may discard writes in {}. The preview reflects the current database contents.", databases.join(", "));
            let lost = rollback::preview_lost(&l, &plan)?;
            if !lost.is_empty() {
                println!("{}", rollback::describe_lost(&lost));
            }
        }
        confirm()?;
        if open.is_some() {
            supervisor::answer_locked(&l, window::Decision::RollBackNow)?;
            println!("The window supervisor will roll back to generation {previous}.");
            return Ok(());
        }
        rollback::run(
            &l,
            &cfg,
            &p.deps(),
            &rollback::Request {
                target: previous,
                chain,
                reason: "nucleus rollback".into(),
                restore_allowed: true,
                window_id,
            },
        )?
    };
    if report.restored.is_empty() && report.removed.is_empty() {
        println!("rolled back from generation {} to {}; binary only, no data lost", report.from, report.target);
    } else {
        println!(
            "rolled back from generation {} to {}; restored {}{}; authorization epoch {}",
            report.from,
            report.target,
            report.restored.join(", "),
            if report.removed.is_empty() { String::new() } else { format!(", moved aside {}", report.removed.join(", ")) },
            report.epoch.map(|e| e.to_string()).unwrap_or_else(|| "unchanged".into())
        );
        println!("{}", rollback::describe_lost(&report.lost));
    }
    match &report.restarted {
        Ok(v) if !v.is_empty() => println!("restarted: {}", v.join(", ")),
        Ok(_) => {}
        Err(e) => eprintln!("restarting the services failed: {e}"),
    }
    Ok(())
}

#[cfg(test)]
mod manual_rollback_tests {
    use super::*;
    use std::fs;
    use std::io::Cursor;

    #[test]
    fn manual_rollback_requires_the_operators_terminal() {
        use nucleus_core::proc_tree::Origin;
        assert!(require_rollback_terminal(Origin::Terminal).is_ok());
        for origin in [Origin::Detached, Origin::OperatorSession { session_id: None }, Origin::Unknown("test".into())] {
            let err = require_rollback_terminal(origin).unwrap_err();
            assert!(err.to_string().contains("operator's own terminal"));
        }
    }

    #[test]
    fn only_the_typed_confirmation_continues() {
        for answer in ["", "no\n", "yes\n"] {
            assert!(confirm_rollback(Cursor::new(answer), Vec::new()).is_err());
        }
        let mut prompt = Vec::new();
        confirm_rollback(Cursor::new("rollback\n"), &mut prompt).unwrap();
        assert_eq!(prompt, b"Type rollback to continue: ");
    }

    #[test]
    fn declined_rollback_keeps_writes_and_confirmed_rollback_restores_them() {
        nucleus_core::authz_epoch::use_key_for_tests(b"manual rollback test key");
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        fs::write(root.join("nucleus.toml"), "[generations]\nverify_signature = false\nrestart_services = false\n").unwrap();
        let l = Layout::new(root, &root.join("generations"));
        store::claim_owner(&l).unwrap();
        let db = "memory/fixture.db";
        let snapshots = l.snapshot_dir(1, 2);
        fs::create_dir_all(&snapshots).unwrap();
        fs::create_dir_all(root.join("memory")).unwrap();
        {
            let live = rusqlite::Connection::open(root.join(db)).unwrap();
            live.execute_batch("CREATE TABLE items (value TEXT); INSERT INTO items VALUES ('before');").unwrap();
            backup::sqlite::snapshot(&root.join(db), &snapshots.join("fixture.db")).unwrap();
            live.execute_batch("ALTER TABLE items ADD COLUMN added TEXT; INSERT INTO items VALUES ('after', 'new');").unwrap();
        }
        store::write_json(&snapshots.join("snapshot.json"), &store::SnapshotSet {
            format: store::FORMAT, taken_at: store::now(), stored_with: 1, for_generation: 2,
            databases: vec![store::SnapshotDb { db: db.into(), file: "fixture.db".into(), ledger: vec![], pending: vec![], bytes: 0 }],
        }).unwrap();
        for number in [1, 2] {
            fs::create_dir_all(l.gen_dir(number)).unwrap();
            fs::write(l.gen_bin(number), format!("generation {number}")).unwrap();
            store::write_json(&l.gen_record(number), &store::GenerationRecord {
                format: store::FORMAT, number, version: number.to_string(), built_at: None, source_rev: None,
                created_at: store::now(), sha256: store::sha256_file(&l.gen_bin(number)).unwrap(), migrations: None,
                adopted: false, installed_over: (number == 2).then_some(1), rolled_back_at: None, absent_before: vec![],
                snapshots: (number == 2).then(|| store::SnapshotRef { stored_with: 1, databases: vec![db.into()] }),
            }).unwrap();
        }
        fs::create_dir_all(l.installed_bin().parent().unwrap()).unwrap();
        fs::copy(l.gen_bin(2), l.installed_bin()).unwrap();
        store::write_json(&l.state_path(), &store::State {
            format: store::FORMAT, last_number: 2, installed: Some(2), known_good: Some(2),
        }).unwrap();

        let run = |answer| rollback_sync(Some(root.to_path_buf()), Some(l.dir.clone()), || {
            confirm_rollback(Cursor::new(answer), Vec::new())
        });
        let rows = || rusqlite::Connection::open(root.join(db)).unwrap()
            .query_row("SELECT COUNT(*) FROM items", [], |row| row.get::<_, i64>(0)).unwrap();
        assert!(run("no\n").unwrap_err().to_string().contains("cancelled"));
        assert_eq!(rows(), 2);
        assert!(!l.txn_path().exists());
        assert_eq!(store::load_state(&l).unwrap().installed, Some(2));
        run("rollback\n").unwrap();
        assert_eq!(rows(), 1);
        assert_eq!(store::load_state(&l).unwrap().installed, Some(1));
    }
}

/// `nucleus self-test`.
pub async fn run_self_test(args: Vec<OsString>, schemas: &[&Schema]) -> Result<()> {
    #[derive(Parser)]
    #[command(about = "Check this build without writing to the databases or sending anything (ADR-043)")]
    struct SelfTestCli {
        #[arg(long)]
        root: Option<PathBuf>,
    }
    let cli = SelfTestCli::parse_from(args);
    let root = resolve_root(cli.root)?;
    for line in selftest::run(&root, schemas, true).await? {
        println!("{line}");
    }
    Ok(())
}

/// `nucleus schema-versions`.
pub fn print_schema_versions(schemas: &[&Schema]) -> Result<()> {
    println!("{}", serde_json::to_string(&schema::SchemaVersions::from_schemas(schemas)?)?);
    Ok(())
}

#[cfg(test)]
mod fs_tests {
    //! F-S after the third upgrade, the coordinator's ruling on the jobs
    //! beat: the four cases (outside or inside a window, a refused settings
    //! file or another failure).
    use super::*;
    use nucleus_core::swarm::supervisor_check::{Outcome, SupervisorCause};
    use std::os::unix::fs::PermissionsExt;

    fn setup() -> (tempfile::TempDir, Layout) {
        let t = tempfile::tempdir().unwrap();
        let root = t.path().join("root");
        std::fs::create_dir_all(root.join("memory/swarm/beats")).unwrap();
        let dir = t.path().join("gens");
        std::fs::create_dir_all(&dir).unwrap();
        let l = Layout::new(&root, &dir);
        (t, l)
    }
    fn beat(l: &Layout) -> bool {
        l.root.join("memory/swarm/beats/generations").exists()
    }
    fn refused() -> Outcome {
        Outcome::Cause(SupervisorCause::SettingsRefused { key: "clone_failing_after".into() })
    }

    #[test]
    fn fs_outside_a_window_a_refused_settings_file_still_writes_the_beat() {
        let (_t, l) = setup();
        let line = beat_without_supervisor(&l, &refused).unwrap();
        assert!(beat(&l), "the scheduler ran the job: the beat is written");
        assert!(line.contains("`clone_failing_after`") && line.contains("installed build wrote the jobs beat"), "{line}");
        // A window that ended (accepted) is not open.
        std::fs::remove_file(l.root.join("memory/swarm/beats/generations")).unwrap();
        std::fs::write(l.window_path(), r#"{"protocol":4,"status":"accepted"}"#).unwrap();
        beat_without_supervisor(&l, &|| Outcome::Cause(SupervisorCause::SupervisorMissing)).unwrap();
        assert!(beat(&l), "a missing supervisor binary outside a window: the beat is written");
    }

    /// M2 (review after the acceptance): the directory comes from the
    /// workspace root, never from a caller; the generations lock is held
    /// through the check and the write, so an install cannot open a window
    /// in between; a held lock writes nothing.
    #[test]
    fn m2_the_beat_reads_the_recorded_directory_and_holds_the_install_lock() {
        let (t, l) = setup();
        std::fs::write(l.root.join("memory/generations-location"), format!("{}\n", l.dir.display())).unwrap();
        // A --dir that names another directory is refused.
        let empty = t.path().join("empty");
        std::fs::create_dir_all(&empty).unwrap();
        let e = beat_layout(&l.root, Some(&empty)).unwrap_err();
        assert!(format!("{e:#}").contains("is not the recorded generations directory"), "{e:#}");
        // The recorded one, given or not.
        assert_eq!(beat_layout(&l.root, Some(&l.dir)).unwrap().dir, nucleus_core::config::physical_path(&l.dir));
        let derived = beat_layout(&l.root, None).unwrap();
        assert_eq!(derived.dir, nucleus_core::config::physical_path(&l.dir));
        // An open window in the recorded directory is seen, whatever --dir.
        std::fs::write(l.window_path(), r#"{"protocol":4,"status":"open"}"#).unwrap();
        assert!(beat_without_supervisor(&derived, &refused).is_err() && !beat(&l));
        std::fs::remove_file(l.window_path()).unwrap();
        // The install's lock is held while the check runs.
        let lock = l.lock_path();
        let during = || {
            assert!(store::FileLock::try_acquire(&lock).unwrap().is_none(), "an install cannot start during the check");
            refused()
        };
        beat_without_supervisor(&derived, &during).unwrap();
        assert!(beat(&l));
        std::fs::remove_file(l.root.join("memory/swarm/beats/generations")).unwrap();
        // A held lock (an install runs): nothing is written.
        let held = store::FileLock::try_acquire(&lock).unwrap().unwrap();
        let e = beat_without_supervisor(&derived, &refused).unwrap_err();
        assert!(format!("{e:#}").contains("holds the generations lock"), "{e:#}");
        assert!(!beat(&l));
        drop(held);
    }

    #[test]
    fn fs_outside_a_window_another_failure_keeps_the_beat_stale() {
        let (_t, l) = setup();
        for other in [Outcome::Cause(SupervisorCause::StartFailed { status: Some(3) }), Outcome::Cause(SupervisorCause::StartFailed { status: None }), Outcome::Ok, Outcome::NoGeneration] {
            let e = beat_without_supervisor(&l, &|| other.clone()).unwrap_err();
            assert!(format!("{e:#}").contains("jobs beat goes stale"), "{e:#}");
            assert!(!beat(&l), "{other:?}: no beat");
        }
    }

    #[test]
    fn fs_inside_a_window_a_refused_settings_file_keeps_the_beat_stale() {
        let (_t, l) = setup();
        std::fs::write(l.window_path(), r#"{"protocol":4,"status":"open"}"#).unwrap();
        let e = beat_without_supervisor(&l, &refused).unwrap_err();
        assert!(format!("{e:#}").contains("window is not supervised"), "{e:#}");
        assert!(!beat(&l));
        // A window file this build cannot read counts as open; so does a
        // transaction.
        std::fs::write(l.window_path(), "not json").unwrap();
        assert!(beat_without_supervisor(&l, &refused).is_err() && !beat(&l));
        std::fs::remove_file(l.window_path()).unwrap();
        std::fs::write(l.txn_path(), "{}").unwrap();
        assert!(beat_without_supervisor(&l, &refused).is_err() && !beat(&l));
    }

    #[test]
    fn fs_inside_a_window_another_failure_keeps_the_beat_stale() {
        let (_t, l) = setup();
        std::fs::write(l.window_path(), r#"{"protocol":4,"status":"open"}"#).unwrap();
        assert!(beat_without_supervisor(&l, &|| Outcome::Cause(SupervisorCause::StartFailed { status: Some(126) })).is_err());
        assert!(!beat(&l));
    }

    #[test]
    fn fs_the_current_generation_becomes_the_supervisor_only_outside_a_window_and_when_known_good() {
        let (_t, l) = setup();
        let gen_bin = l.gen_bin(7);
        std::fs::create_dir_all(gen_bin.parent().unwrap()).unwrap();
        std::fs::write(&gen_bin, format!("#!/bin/sh\n[ \"$1 $2\" = \"generations protocol\" ] && echo {}\n", store::PROTOCOL)).unwrap();
        std::fs::set_permissions(&gen_bin, std::fs::Permissions::from_mode(0o755)).unwrap();
        crate::settle_written(&gen_bin);
        let rec = store::GenerationRecord {
            format: store::FORMAT,
            number: 7,
            version: "nucleus 0.1.0".into(),
            built_at: None,
            source_rev: None,
            created_at: "now".into(),
            sha256: store::sha256_file(&gen_bin).unwrap(),
            migrations: None,
            adopted: false,
            installed_over: Some(6),
            snapshots: None,
            rolled_back_at: None,
            absent_before: vec![],
        };
        store::write_json(&l.gen_record(7), &rec).unwrap();
        let state = |installed, known_good| {
            store::write_json(&l.state_path(), &store::State { format: store::FORMAT, last_number: 7, installed: Some(installed), known_good: Some(known_good) }).unwrap()
        };
        // The installed generation is still under check (not known good).
        state(7, 6);
        assert!(format!("{:#}", supervisor_from_current(&l).unwrap_err()).contains("not the known good one"));
        // A window is open: the supervisor stays the rollback target.
        state(7, 7);
        std::fs::write(l.window_path(), r#"{"protocol":4,"status":"open"}"#).unwrap();
        assert!(format!("{:#}", supervisor_from_current(&l).unwrap_err()).contains("rollback target"));
        assert!(!l.supervisor_bin().exists());
        // Outside a window, known good: done.
        std::fs::write(l.window_path(), r#"{"protocol":4,"status":"accepted"}"#).unwrap();
        assert_eq!(supervisor_from_current(&l).unwrap(), 7);
        assert_eq!(store::sha256_file(&l.supervisor_bin()).unwrap(), rec.sha256);
    }
}
