//! Update generations, database snapshots and rollback (ADR-043).
//!
//! Commands (dispatched by the `nucleus` binary):
//!
//! - `nucleus generations install --binary <signed build>` — run by
//!   `tools/build.sh`; see [`install`].
//! - `nucleus generations supervise` — the window supervisor; see
//!   [`supervisor`]. Started by the install from the rollback target's
//!   binary, and every minute by the `generations-supervisor` launchd job.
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
pub mod install;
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
use deps::{ChannelAlerter, Codesign, DetachedLauncher, Deps, LaunchdServices, NoRestart, NoVerify};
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

/// The layout and settings of a recovery command (supervise, status, keep,
/// rollback-now). They work when `nucleus.toml` cannot be read (review
/// M4): the directory comes from `--dir`, else the settings, else
/// `memory/generations-location`; the settings come from `nucleus.toml`,
/// else the last valid copy in `<dir>/settings.json`, else the defaults.
fn locate(root: &Path, dir: Option<PathBuf>) -> Result<(Layout, GenerationsConfig)> {
    let loaded = nucleus_core::config::load_generations(root);
    let dir = match (dir, &loaded) {
        (Some(d), _) => nucleus_core::config::physical_path(&d),
        (None, Ok(cfg)) => cfg.dir_path(root),
        (None, Err(e)) => store::recorded_location(root)?
            .with_context(|| format!("[generations] cannot be read ({e:#}) and no generations directory is recorded; pass --dir"))?,
    };
    let l = Layout::new(root, &dir);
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
            verifier: if cfg.verify_signature { Box::new(Codesign::from_env(l)) } else { Box::new(NoVerify) },
            services: if cfg.restart_services { Box::new(LaunchdServices::from_env(&l.root)?) } else { Box::new(NoRestart) },
            alerter: ChannelAlerter { root: l.root.clone(), log: l.alerts_log(), channels: cfg.alert_channels.clone() },
            launcher: DetachedLauncher,
        })
    }
    fn deps(&self) -> Deps<'_> {
        Deps { verifier: self.verifier.as_ref(), services: self.services.as_ref(), alerter: &self.alerter, launcher: &self.launcher }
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
        Cmd::Install { binary, root, built_at, source_rev } => {
            let root = resolve_root(root)?;
            let cfg = nucleus_core::config::load_generations(&root)?;
            let l = layout(&root, &cfg);
            let p = Production::new(&l, &cfg)?;
            let binary = std::fs::canonicalize(&binary).with_context(|| format!("{}", binary.display()))?;
            let r = install::install(&l, &cfg, &p.deps(), &install::Args { binary, built_at, source_rev })?;
            print_install(&l, &r);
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
            supervisor::supervise(&l, &loader, &p.deps())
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
    // so the answer is applied now instead of at the next launchd start.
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
    match &r.restarted {
        Ok(v) if !v.is_empty() => println!("restarted: {}", v.join(", ")),
        Ok(_) => {}
        Err(e) => eprintln!("restarting the services failed: {e}"),
    }
    if let Err(e) = &r.supervisor {
        eprintln!("starting the window supervisor failed: {e}; the generations-supervisor launchd job starts it within a minute");
    }
}

fn status(l: &Layout, json: bool) -> Result<()> {
    let state = store::load_state(l)?;
    let window = store::read_json::<window::Window>(&l.window_path())?;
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
    }
    let cli = RollbackCli::parse_from(args);
    tokio::task::spawn_blocking(move || rollback_sync(cli.root)).await?
}

fn rollback_sync(root: Option<PathBuf>) -> Result<()> {
    let root = resolve_root(root)?;
    let cfg = nucleus_core::config::load_generations(&root)?;
    let l = layout(&root, &cfg);
    let p = Production::new(&l, &cfg)?;
    let report = {
        let _lock = store::FileLock::acquire(&l.lock_path())?;
        txn::recover(&l, &p.deps()).context("an earlier install or rollback is not finished, and completing it failed")?;
        if let Some(w) = store::read_json::<window::Window>(&l.window_path())?.filter(|w| w.is_open()) {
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
        if !plan.actions.is_empty() {
            let lost = rollback::preview_lost(&l, &plan)?;
            println!(
                "generation {installed} changed the schema of {}. A rollback to generation {previous} restores their snapshots and loses these writes:\n{}",
                plan.dbs().join(", "),
                rollback::describe_lost(&lost)
            );
            bail!(
                "a rollback that restores snapshots needs the operator's approval (ADR-043 §5), and approvals (ADR-040) are not built yet: nothing was changed"
            );
        }
        rollback::run(
            &l,
            &cfg,
            &p.deps(),
            &rollback::Request {
                target: previous,
                chain: vec![installed],
                reason: "nucleus rollback".into(),
                restore_allowed: false,
                window_id: None,
            },
        )?
    };
    println!("rolled back from generation {} to {}; binary only, no data lost", report.from, report.target);
    match &report.restarted {
        Ok(v) if !v.is_empty() => println!("restarted: {}", v.join(", ")),
        Ok(_) => {}
        Err(e) => eprintln!("restarting the services failed: {e}"),
    }
    Ok(())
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
