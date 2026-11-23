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
pub mod protocol;
pub mod reconcile;
pub mod rollback;
pub mod schema;
pub mod selftest;
pub mod snapshot;
pub mod store;
pub mod supervisor;
pub mod txn;
pub mod window;

use anyhow::{Context, Result, bail};
use clap::{Parser, Subcommand};
use deps::{ChannelAlerter, DetachedLauncher, Deps, NoRestart, NoVerify};
use nucleus_core::config::GenerationsConfig;
use nucleus_core::migrate::Schema;
use std::ffi::OsString;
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
        /// build's check window: no window and no automatic rollback.
        #[arg(long)]
        without_window: bool,
        /// On the swarm's primary: go on although the window's supervisor
        /// does not renew the jobs beat (the role moves for the window).
        #[arg(long)]
        move_role: bool,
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
    let loaded = nucleus_core::config::load_generations(root);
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

/// `nucleus generations <sub>`.
pub async fn run(args: Vec<OsString>) -> Result<()> {
    let cli = Cli::parse_from(args);
    tokio::task::spawn_blocking(move || run_sync(cli)).await?
}

fn run_sync(cli: Cli) -> Result<()> {
    match cli.cmd {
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
        Cmd::Install { binary, root, built_at, source_rev, without_window, move_role } => {
            let root = resolve_root(root)?;
            let cfg = nucleus_core::config::load_generations(&root)?;
            let l = layout(&root, &cfg);
            let p = Production::new(&l, &cfg)?;
            let binary = std::fs::canonicalize(&binary).with_context(|| format!("{}", binary.display()))?;
            let r = install::install(
                &l,
                &cfg,
                &p.deps(),
                &install::Args { binary, built_at, source_rev, without_window, move_role, wait: None, handle_signals: true },
            )?;
            print_install(&l, &r);
            Ok(())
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
            let loader = || nucleus_core::config::load_generations(&root);
            let r = supervisor::supervise(&l, &loader, &p.deps());
            // ADR-049 S2: the self-check's evidence that this machine's own
            // jobs run. Review M2: written by an instance that found another
            // supervisor only while that one's progress mark is fresh.
            if r.as_ref().is_ok_and(|s| s.beat()) {
                nucleus_core::swarm::beat::record(&root, nucleus_core::swarm::beat::Beat::Generations);
            }
            r.map(|_| ())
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
    if let Err(e) = &r.supervisor {
        eprintln!("starting the window supervisor failed: {e}; {} starts it within a minute", deps::SUPERVISOR_JOB);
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
    }
    let cli = RollbackCli::parse_from(args);
    tokio::task::spawn_blocking(move || rollback_sync(cli.root, cli.dir)).await?
}

fn rollback_sync(root: Option<PathBuf>, dir: Option<PathBuf>) -> Result<()> {
    let root = resolve_root(root)?;
    // Review M3: the same location and settings fallback as the other
    // recovery commands, so a broken nucleus.toml does not stop it.
    let (l, cfg) = locate(&root, dir)?;
    let cfg = txn::load(&l).ok().flatten().map(|t| t.settings).unwrap_or(cfg);
    let p = Production::new(&l, &cfg)?;
    let report = {
        let _lock = store::FileLock::acquire(&l.lock_path())?;
        txn::recover(&l, &p.deps()).context("an earlier install or rollback is not finished, and completing it failed")?;
        if let Some(w) = store::load_window(&l)?.filter(|w| w.is_open()) {
            drop(_lock);
            supervisor::answer(&l, window::Decision::RollBackNow)?;
            println!(
                "generation {} is inside its check window: the window supervisor rolls it back to {} now (\"roll back now\")",
                w.candidate, w.target
            );
            return Ok(());
        }
        let state = store::load_state(&l)?;
        let installed = store::identify_installed(&l, &state)?
            .context("target/release/nucleus is not one of the kept generations; nothing to roll back to")?;
        let rec = store::load_record(&l, installed)?;
        let previous = rec.installed_over.context("the installed generation has no previous generation")?;
        if !l.gen_dir(previous).exists() {
            bail!("generation {previous}, installed before {installed}, is no longer kept");
        }
        let plan = rollback::plan(&l, previous, &[installed])?;
        let restore_allowed = if plan.actions.is_empty() {
            false
        } else {
            let lost = rollback::preview_lost(&l, &plan)?;
            println!(
                "generation {installed} changed the schema of {}. A rollback to generation {previous} restores their snapshots and loses these writes:\n{}",
                plan.dbs().join(", "),
                rollback::describe_lost(&lost)
            );
            // ADR-043 §5: the restore needs the operator's approval, an
            // ADR-040 request bound to exactly this rollback.
            let req = restore_request(&root, installed, previous, &plan);
            let handle = tokio::runtime::Handle::current();
            let outcome = handle.block_on(async {
                let ctx = nucleus_core::approvals::hook::CallerContext::detect(&root).await?;
                ask_restore(&root, &req, &ctx).await
            })?;
            match outcome {
                nucleus_core::approvals::Outcome::Granted { .. } => true,
                nucleus_core::approvals::Outcome::Pending { request, .. } => bail!(
                    "the restore needs the operator's approval: request #{request} (ADR-040). Allow it with `nucleus approvals allow {request}` in a terminal, on the dashboard or on WhatsApp, then run `nucleus rollback` again. Nothing was changed. {}",
                    nucleus_core::approvals::waiting_line(request)
                ),
                nucleus_core::approvals::Outcome::Refused { reason, .. } => {
                    bail!("the restore was not approved ({reason}); nothing was changed")
                }
            }
        };
        rollback::run(
            &l,
            &cfg,
            &p.deps(),
            &rollback::Request {
                target: previous,
                chain: vec![installed],
                reason: "nucleus rollback".into(),
                restore_allowed,
                window_id: None,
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
    }
    match &report.restarted {
        Ok(v) if !v.is_empty() => println!("restarted: {}", v.join(", ")),
        Ok(_) => {}
        Err(e) => eprintln!("restarting the services failed: {e}"),
    }
    Ok(())
}

/// The ADR-040 request for the restore of `nucleus rollback` (ADR-043 §5).
/// A restore loses the writes made since the snapshots, so it is asked as a
/// delete: the manifest names every database the rollback may restore or move
/// aside (the plan's considered actions: the plan under the writers lock may
/// need any of them), and the command names the generations. The store binds
/// the grant to these fields, so it allows exactly this rollback once.
pub fn restore_request(root: &Path, installed: u64, previous: u64, plan: &rollback::Plan) -> nucleus_core::approvals::DeleteRequest {
    let manifest = plan
        .considered
        .iter()
        .map(|a| match a {
            rollback::DbAction::Restore { db, snapshot, .. } => format!("restore {db} from {}", snapshot.display()),
            rollback::DbAction::Remove { db } => format!("move aside {db} (created after generation {previous})"),
        })
        .collect();
    nucleus_core::approvals::DeleteRequest {
        command: format!("nucleus rollback (generation {installed} to {previous}, restoring snapshots)"),
        cwd: root.display().to_string(),
        session_id: None,
        manifest,
        request: None,
        reasons: vec![format!(
            "generation {installed} changed the schema of {}; the rollback to generation {previous} restores their snapshots and loses the writes made since",
            plan.dbs().join(", ")
        )],
    }
}

/// Ask for (or use) the operator's approval of `req`, with the workspace's
/// `[approvals]` settings ([`nucleus_core::config::load_approvals`]: the
/// defaults when nucleus.toml cannot be read, the sealed values over them).
pub async fn ask_restore(
    root: &Path,
    req: &nucleus_core::approvals::DeleteRequest,
    ctx: &nucleus_core::approvals::hook::CallerContext,
) -> Result<nucleus_core::approvals::Outcome> {
    let cfg = nucleus_core::config::load_approvals(root);
    if !cfg.enabled {
        return Ok(nucleus_core::approvals::Outcome::Refused {
            request: None,
            reason: "approvals are disabled ([approvals] enabled = false), so a restore cannot be approved".into(),
        });
    }
    nucleus_core::approvals::request_delete(root, &cfg, req, ctx).await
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
