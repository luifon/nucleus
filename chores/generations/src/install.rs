//! Install of a signed build as a new generation (ADR-043 §1–§3).
//!
//! `tools/build.sh` signs and verifies a copy of the build, then runs
//! `<copy> generations install --binary <copy> --root <root>`. With
//! `generations.lock` held, this:
//!
//! 1. checks that the generations directory belongs to this root, before
//!    anything else (review H1), then completes a transaction a crash left
//!    in the journal ([`crate::txn`]);
//! 2. checks that the directory is the one recorded while a window or a
//!    transaction is open (M3);
//! 3. identifies the installed generation by the hash of
//!    `target/release/nucleus`; an installed file that matches no
//!    generation is adopted as one;
//! 4. reads the candidate's `--version` and `schema-versions`; a candidate
//!    that cannot answer is not installed;
//! 5. refuses an install beyond `chain_max_generations` inside one window,
//!    and one without free space, on each file system, for its copies plus
//!    a later rollback (M7, M2);
//! 6. stores the candidate as generation N, with the registered databases
//!    that do not exist yet (`absent_before`, H6);
//! 6a. (ADR-049 C1) writes the journal in its preparing phase with the list
//!    of loaded writer jobs, stops them, and waits until no process of the
//!    installed binary runs except itself and the detached task workers
//!    ([`wait_for_binary`], at most `[generations] install_wait_timeout`).
//!    A failure up to the rename starts the jobs again and changes nothing;
//! 7. snapshots every database whose ledger lacks a version of the
//!    candidate, into the previous generation's directory;
//! 8. has the rollback target read the exact window, journal, settings and
//!    records this install writes (`generations accepts-state`, review r3
//!    H1); a target of another supervisor protocol, or one that cannot
//!    read them, gets no window and the install is refused unless the
//!    operator asked for `--without-window`; then copies the target's
//!    binary to `supervisor/nucleus`, and records the services' state as
//!    the window's baseline before anything is restarted (review M1);
//! 9. moves the journal to its migrating phase, then [`resume`]: moves
//!    a copy of generation N over `target/release/nucleus` by one rename of
//!    a verified copy, writes `state.json` and the window, removes
//!    generations beyond [`store::KEEP`], migrates the stores, starts the stopped jobs (phase
//!    restarting) and removes the journal once every one is loaded.
//!
//! Any failure before the rename leaves `target/release/nucleus` unchanged,
//! removes what the install created and starts the stopped jobs. A failure after the rename leaves
//! the journal. While migrations are pending, this build retries them on
//! the next install. Once migrations are complete, the window supervisor
//! can resume the restart. Once the journal is removed, the space a
//! rollback of the whole chain needs (every action its records allow, at
//! the snapshots' sizes, review r3 M1) is allocated as reserve files,
//! resized in place so a failure never leaves less than before (review
//! M2).
//! After the lock is released the install starts the window supervisor.
//! It restarts no job: every loaded writer job was stopped and started.

use crate::deps::{Deps, run_with_timeout};
use crate::schema::{self, SchemaVersions};
use crate::store::{self, GenerationRecord, Layout, State};
use crate::txn::{self, Op, Txn};
use crate::window::{Status, Window};
use anyhow::{Context, Result, bail};
use nucleus_core::config::GenerationsConfig;
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::time::Duration;

const PROBE_TIMEOUT: Duration = Duration::from_secs(60);

#[derive(Debug, Clone, Default)]
pub struct Args {
    pub binary: PathBuf,
    pub built_at: Option<String>,
    pub source_rev: Option<String>,
    /// Install even when the rollback target cannot supervise this build's
    /// check window (another supervisor protocol, or a binary from before
    /// ADR-043). The operator's explicit
    /// choice (`--without-window`; `tools/build.sh` with
    /// `NUCLEUS_INSTALL_WITHOUT_WINDOW=1`). Without it such an install is
    /// refused (review r3 H1).
    pub without_window: bool,
    /// Full return checkpoint for a standalone Mac cutover.
    pub manual_checkpoint: Option<crate::checkpoint::Request>,
    /// F-L: on the swarm's primary, go on although the rollback target's
    /// supervisor does not renew the jobs beat, so the role moves to another
    /// node for the window (`--move-role`).
    pub move_role: bool,
    /// The longest wait for the other processes of the installed binary;
    /// `None`: `[install] wait_timeout` of the workspace's `nucleus.toml`.
    pub wait: Option<Duration>,
    /// Handle SIGINT, SIGTERM and SIGHUP while the install prepares (the
    /// command does; tests in one process do not).
    pub handle_signals: bool,
}

/// The rollback target cannot supervise this build's window; nothing was
/// installed (review r3 H1).
#[derive(Debug)]
pub struct NoSupervisor(pub String);
impl std::fmt::Display for NoSupervisor {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}
impl std::error::Error for NoSupervisor {}

#[derive(Debug, Clone)]
pub struct Report {
    /// True when the build is identical to the installed generation: nothing
    /// was installed, no window opened.
    pub unchanged: bool,
    pub generation: u64,
    pub version: String,
    pub previous: Option<u64>,
    pub adopted: Option<u64>,
    pub snapshots: Vec<String>,
    pub window: Option<Window>,
    /// Why no window runs, when none does.
    pub no_window: Option<String>,
    pub removed: Vec<u64>,
    /// The writer jobs stopped for the install (ADR-049 C1).
    pub stopped: Vec<String>,
    /// The stopped jobs started again; an error leaves the journal, and the
    /// window supervisor or the next install starts them.
    pub started: Result<Vec<String>, String>,
    /// Task workers of the previous build that were running during the
    /// install (`task <id>: pid <n> (<command>)`); they kept running.
    pub task_workers: Vec<String>,
    pub supervisor: Result<(), String>,
    /// The space reserve for a rollback of the window: Ok when it holds
    /// the whole rollback (review r3 M1).
    pub reserve: Result<(), String>,
}

/// The journal of an install.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct InstallTxn {
    pub generation: u64,
    pub previous: Option<u64>,
    /// `state.json` after the install.
    pub state_after: State,
    /// The window the install opens (or records as abandoned).
    pub window: Option<Window>,
    /// The id of the open window this install supersedes.
    pub supersedes: Option<String>,
    /// Where the install is (ADR-049 C1); decides what a recovery does.
    pub phase: InstallPhase,
    /// The writer jobs the install stops (`Services::writers`), written
    /// before the first is stopped and started again before the journal is
    /// removed.
    pub stopped: Vec<String>,
    /// The processes the install gate lets through (fix round H3): the
    /// installer and the task workers that ran when it started, by pid and
    /// start time.
    pub exempt: Vec<nucleus_core::restore_gate::GateProc>,
}

/// The phase of an install journal (supervisor protocol 4).
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum InstallPhase {
    /// The writer jobs are being stopped, the install waits for the other
    /// processes of the binary, the snapshots are taken. The binary has not
    /// moved: a recovery undoes the install and starts the jobs.
    Preparing,
    /// Legacy journal: the binary moves and the records are written.
    Applying,
    /// The binary moves, the records are written and its store migrations
    /// must succeed. Older supervisors refuse this phase so they cannot
    /// start the jobs before the candidate finishes migrating.
    Migrating,
    /// Everything is written; the stopped jobs are being started. The
    /// journal goes once every one is loaded again.
    Restarting,
}

/// The candidate's binary was not moved into place: the install can be
/// undone without touching the installed binary.
#[derive(Debug)]
pub struct NotMoved(pub String);
impl std::fmt::Display for NotMoved {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}
impl std::error::Error for NotMoved {}

#[derive(Debug)]
struct MigrationPending(&'static str);
impl std::fmt::Display for MigrationPending {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}; the jobs remain stopped. Rerun generations install with this build to retry", self.0)
    }
}
impl std::error::Error for MigrationPending {}

/// Check that `l.dir` is this root's generations directory and record it,
/// and that no window or transaction is open in another directory recorded
/// for this root (review M3).
pub fn claim_directory(l: &Layout) -> Result<()> {
    store::claim_owner(l)?;
    if let Some(old) = store::recorded_location(&l.root)? {
        if nucleus_core::config::physical_path(&old) != nucleus_core::config::physical_path(&l.dir) {
            let other = Layout::new(&l.root, &old);
            let open_window = store::load_window(&other).map(|w| w.is_some_and(|w| w.is_open())).unwrap_or(true);
            if open_window || other.txn_path().exists() {
                bail!(
                    "[generations] dir changed to {} while a check window or a transaction is open in {}; end it there first (`{} generations status --dir {}`)",
                    l.dir.display(),
                    old.display(),
                    other.supervisor_bin().display(),
                    old.display()
                );
            }
        }
    }
    store::write_atomic(&l.location_file(), format!("{}\n", l.dir.display()).as_bytes())
}

pub fn install(l: &Layout, cfg: &GenerationsConfig, deps: &Deps, args: &Args) -> Result<Report> {
    std::fs::create_dir_all(&l.dir)?;
    let lock = store::FileLock::acquire(&l.lock_path())?;
    store::check_owner(l).context("nothing was installed")?;
    match txn::recover(l, deps).context("an earlier install or rollback is not finished, and completing it failed; nothing was installed")? {
        txn::Recovered::Nothing => {}
        other => eprintln!("completed an interrupted transaction first: {other:?}"),
    }
    if let Some(request) = &args.manual_checkpoint {
        if args.handle_signals {
            crate::checkpoint::preflight(l, request, &args.binary)
                .context("checkpoint preflight failed; no jobs were stopped")?;
        }
    }
    let prior_generations = args.manual_checkpoint.as_ref()
        .map(|request| crate::checkpoint::previous_generation_state(l, &request.path))
        .transpose()?;
    claim_directory(l)?;
    let mut state = store::load_state(l)?;
    let window = store::load_window(l)?;

    // The installed generation.
    let mut adopted = None;
    let previous = match store::identify_installed(l, &state)? {
        Some(n) => Some(n),
        None if l.installed_bin().exists() => {
            let n = adopt(l, &mut state)?;
            adopted = Some(n);
            Some(n)
        }
        None => None,
    };

    // The candidate answers.
    let version = probe(&args.binary, &["--version"], &l.root)?.trim().to_string();
    let schemas = SchemaVersions::parse(&probe(&args.binary, &["schema-versions"], &l.root)?)?;
    let sha = store::sha256_file(&args.binary)?;
    if let Some(p) = previous {
        if store::load_record(l, p)?.sha256 == sha {
            // F-A2: nothing is installed, but the node still gets a working
            // window supervisor (the first install of an adopted binary).
            let supervisor = ensure_supervisor(l).map_err(|e| format!("{e:#}"));
            return Ok(Report {
                unchanged: true,
                generation: p,
                version,
                previous,
                adopted,
                snapshots: Vec::new(),
                window: None,
                no_window: Some(format!("the build is identical to the installed generation {p}; nothing was installed")),
                removed: Vec::new(),
                stopped: Vec::new(),
                started: Ok(Vec::new()),
                task_workers: Vec::new(),
                supervisor,
                reserve: Ok(()),
            });
        }
    }

    let n = state.last_number.max(l.generations()?.last().copied().unwrap_or(0)) + 1;
    let pending = window.as_ref().filter(|w| {
        Some(w.candidate) == previous && (w.is_open() || w.checks_failed())
    });
    let (target, chain) = match (pending, previous) {
        // A fix keeps the known-good rollback target and supervisor, even
        // when the failed candidate cannot start to supervise another build.
        (Some(w), _) => (Some(w.target), w.chain.iter().copied().chain([n]).collect::<Vec<_>>()),
        (None, Some(p)) => (Some(p), vec![n]),
        (None, None) => (None, vec![n]),
    };
    // M1 (review after the acceptance): the window this install opens is
    // supervised by the binary it makes the supervisor (the target's, when
    // it speaks this build's protocol; otherwise the copy already there). A
    // binary that refuses the settings file would leave the window
    // unsupervised, so the install refuses to start, names the cause, and
    // records it: the node's needs-you line then becomes a notice.
    if !args.without_window {
        if let Some(t) = target {
            let prospective = if speaks_protocol(l, t) { l.gen_bin(t) } else { l.supervisor_bin() };
            use nucleus_core::swarm::supervisor_check as sc;
            if let sc::Outcome::Cause(cause @ sc::SupervisorCause::SettingsRefused { .. }) = sc::run_bin(&prospective, &l.root, sc::TIMEOUT) {
                sc::record_install_refusal(&l.root, &cause, chrono::Utc::now().timestamp_millis());
                bail!(
                    "the window supervisor this install would use ({}, generation {t}) {}; a check window would not be supervised, so nothing was installed. Remove the key from nucleus.toml while generation {t} supervises, then install again.",
                    prospective.display(),
                    cause.text()
                );
            }
        }
    }
    // The rare cases, rule A (operator decision of 2026-11-23): an install
    // after which no node of the swarm could be named primary (this node
    // has no confirmed copy and nothing to migrate from, and no other node
    // is known to have one and work) would stop the service: refused, with
    // genesis named as the fix.
    if let Some(refusal) = nucleus_core::swarm::copy::install_guard(&l.root) {
        bail!("{refusal}");
    }
    // F-L: what this install does to the swarm's role, decided before
    // anything changes and said before it starts.
    if let Some((term, eligible)) = swarm_primary(&l.root) {
        // F-L: the jobs beat stays fresh through a window when the installed
        // supervisor job starts the supervisor in the background (each
        // minute's run then finds it and writes the beat, whatever binary
        // supervises), or when the target's supervisor renews it itself.
        let unit = match deps.services.supervisor_job_text() {
            Some(t) if job_is_detached(&t) => SupervisorUnit::Background,
            Some(_) => SupervisorUnit::OwnProcess,
            None => SupervisorUnit::Unread,
        };
        let detached = unit == SupervisorUnit::Background;
        let renews = if args.without_window { None } else { target.map(|t| detached || target_renews_beat(l, t)) };
        if let Some(note) = primary_decision(term, renews, &eligible, args.move_role, unit)? {
            println!("{note}");
        }
    }
    if pending.is_some() && chain.len() > cfg.chain_max_generations {
        bail!(
            "the check window already chains {} installs ([generations] chain_max_generations = {}); roll back before installing a new build or raise the limit: nothing was installed",
            chain.len() - 1,
            cfg.chain_max_generations
        );
    }
    let changes = schema::changes(&l.root, &schemas).context("reading the database ledgers")?;
    let absent_before: Vec<String> =
        schemas.databases.iter().filter(|d| !l.root.join(&d.db).exists()).map(|d| d.db.clone()).collect();
    // Space, per file system (review M2): the generation's copy, the
    // supervisor copy and the snapshots in the generations directory; the
    // temporary file of the rename beside the fixed path; and the reserve a
    // rollback of the whole chain writes later (review r3 M1): every
    // database the chain's records allow it to restore, at the size of the
    // snapshot it would restore (the earliest one, which a database that
    // shrank since no longer shows), plus this install's own snapshots at
    // the live size they are about to be copied at.
    let bin_bytes = std::fs::metadata(&args.binary)?.len();
    let snapshot_bytes: u64 = changes.iter().map(|c| store::db_bytes(&l.root.join(&c.db))).sum();
    let mut needs = store::SpaceBudget::default();
    needs.add(&l.dir, 2 * bin_bytes + snapshot_bytes)?;
    needs.add(&l.installed_bin(), bin_bytes)?;
    let reserve = match target {
        Some(t) => {
            let mut items: Vec<crate::rollback::BudgetItem> = Vec::new();
            if let Some(w) = pending {
                let p = crate::rollback::plan(l, w.target, &w.chain)
                    .context("planning the check window's rollback to size its reserve; nothing was installed")?;
                items.extend(p.considered.iter().map(crate::rollback::BudgetItem::of));
            }
            for c in &changes {
                if !items.iter().any(|i| i.db == c.db) {
                    items.push(crate::rollback::BudgetItem { db: c.db.clone(), restore_bytes: Some(store::db_bytes(&l.root.join(&c.db))) });
                }
            }
            for d in &absent_before {
                if !items.iter().any(|i| &i.db == d) {
                    items.push(crate::rollback::BudgetItem { db: d.clone(), restore_bytes: None });
                }
            }
            let target_bin = std::fs::metadata(l.gen_bin(t)).map(|m| m.len()).unwrap_or(bin_bytes);
            crate::rollback::budget_items(l, target_bin, n, &items)?
        }
        None => store::SpaceBudget::default(),
    };
    let mut total = needs.clone();
    total.merge(&reserve);
    total.check("the install and a later rollback", &store::reserve_credit(l)).context("nothing was installed")?;

    let mut record = GenerationRecord {
        format: store::FORMAT,
        number: n,
        version: version.clone(),
        built_at: args.built_at.clone(),
        source_rev: args.source_rev.clone(),
        created_at: store::now(),
        sha256: sha,
        migrations: Some(schemas.as_map()),
        adopted: false,
        installed_over: previous,
        snapshots: None,
        rolled_back_at: None,
        absent_before,
    };
    let staging = l.dir.join(format!(".staging-gen-{n:06}"));
    let _ = std::fs::remove_dir_all(&staging);
    let created = (|| -> Result<()> {
        store::copy_executable(&args.binary, &staging.join("nucleus"))?;
        if store::sha256_file(&staging.join("nucleus"))? != record.sha256 {
            bail!("the copy of the build does not match the build");
        }
        store::write_json(&staging.join("generation.json"), &record)?;
        std::fs::rename(&staging, l.gen_dir(n))?;
        store::sync_dir(&l.dir)
    })();
    if let Err(e) = created {
        let _ = std::fs::remove_dir_all(&staging);
        return Err(e.context(format!("storing generation {n}")));
    }
    // Removes what this install created. The snapshot directory is removed
    // only once this install has made it (`take` refuses an existing one).
    let snapshots_made = std::cell::Cell::new(false);
    let undo = |l: &Layout| {
        if let (Some(p), true) = (previous, snapshots_made.get()) {
            let _ = std::fs::remove_dir_all(l.snapshot_dir(p, n));
        }
        let _ = std::fs::remove_dir_all(l.gen_dir(n));
    };

    let mut state_after = state.clone();
    state_after.last_number = n;
    state_after.installed = Some(n);
    if state_after.known_good.is_none() && target.is_none() {
        // The very first generation has nothing to be checked against.
        state_after.known_good = Some(n);
    }

    // ADR-049 C1: every writer job stops, and every other process of the
    // installed binary ends (the recorded task workers excepted), before the
    // snapshots, the binary and the migrations. The list goes into the
    // journal before the first job is stopped, so a crash at any later
    // point starts them again.
    let writer_jobs = if args.manual_checkpoint.is_some() {
        deps.services.checkpoint_jobs(&l.installed_bin())
    } else {
        deps.services.writers(&l.installed_bin())
    };
    let stopped = match writer_jobs {
        Ok(v) => v,
        Err(e) => {
            undo(l);
            return Err(e.context("listing the writer jobs to stop; the installed binary is unchanged"));
        }
    };
    // The supervisor that would complete this journal after a crash runs
    // `supervisor/nucleus`: the rollback target's binary, when it speaks
    // this build's supervisor protocol. When it does not (the first install
    // of this build, or of any build), the install's guard undoes an
    // interrupted preparation (fix round H1), and otherwise the next
    // `generations` command of this build completes the journal.
    let recovery_generation = target.filter(|&t| speaks_protocol(l, t)).or_else(|| {
        // A protocol-4 supervisor cannot recover a protocol-5 install. A
        // windowless upgrade can stage the new executable for recovery only.
        (args.without_window && target.is_some_and(|t| crate::rollback::protocol_of(l, t) == Some(store::AUTOMATIC_ROLLBACK_PROTOCOL)))
            .then_some(n)
    });
    if let Some(g) = recovery_generation {
        if let Err(e) = crate::rollback::prepare_supervisor(l, g) {
            undo(l);
            return Err(e.context("preparing the window supervisor; the installed binary is unchanged"));
        }
    }
    let wait_limit = match args.wait.map(Ok).unwrap_or_else(|| nucleus_core::config::load_install(&l.root).and_then(|c| c.wait())) {
        Ok(w) => w,
        Err(e) => {
            undo(l);
            return Err(e.context("the installed binary is unchanged"));
        }
    };
    // The processes the install lets through, by pid and start time (fix
    // round H3): the installer, and the task workers that run now (tasks.db
    // records their pid, and their command is that task's worker command).
    let installer = nucleus_core::restore_gate::GateProc::this();
    let workers = match task_workers_now(l, deps) {
        Ok(w) => w,
        Err(e) => {
            undo(l);
            return Err(e.context("reading the task workers; the installed binary is unchanged"));
        }
    };
    if args.manual_checkpoint.is_some() && !workers.is_empty() {
        undo(l);
        bail!("first-install checkpoint requires all task workers to finish before installation");
    }
    let task_workers: Vec<String> = workers.iter().map(|(id, p)| format!("task {id}: {p}")).collect();
    let mut exempt = vec![installer.clone()];
    exempt.extend(workers.iter().map(|(_, p)| p.gate_proc()));
    let txn_id = format!("i-{n}");
    let it = InstallTxn {
        generation: n,
        previous,
        state_after: state_after.clone(),
        window: None,
        supersedes: pending.filter(|w| w.is_open()).map(|w| w.id.clone()),
        phase: InstallPhase::Preparing,
        stopped: stopped.clone(),
        exempt: exempt.clone(),
    };
    let mut t = txn::new(l, txn_id.clone(), cfg.clone(), Op::Install(Box::new(it.clone())));
    if let Err(e) = txn::save(l, &t) {
        undo(l);
        let _ = txn::finish(l);
        return Err(e.context("writing the install journal; the installed binary is unchanged"));
    }
    let fail = |e: anyhow::Error, it: &InstallTxn| fail_preparing(l, deps, &txn_id, it, &undo, e);
    // Fix round H1: a signal (Ctrl-C, a closed terminal, a stop) while the
    // install prepares undoes it; an install ended without that chance is
    // undone by its guard, a detached process started before any job stops.
    if args.handle_signals {
        interrupt::arm();
    }
    if let Err(e) = deps.launcher.start_guard(l, &txn_id, &installer) {
        return Err(fail(e.context("starting the install guard"), &it));
    }
    // Fix round H3: the gate refuses every other process of a build that
    // knows it (no database opens, no command starts) until the jobs are
    // started again; the processes above are let through.
    let gate = nucleus_core::restore_gate::Gate::install(&txn_id, &format!("install of generation {n}"), exempt.clone());
    if let Err(e) = nucleus_core::restore_gate::close(&l.root, &gate) {
        return Err(fail(e.context("closing the install gate"), &it));
    }
    if let Err(e) = interrupt::check() {
        return Err(fail(e, &it));
    }
    if let Err(e) = deps.services.stop_writers(&stopped) {
        return Err(fail(e.context("stopping the writer jobs"), &it));
    }
    if let Err(e) = interrupt::check().and_then(|()| wait_for_binary(l, deps, wait_limit, &exempt)) {
        return Err(fail(e, &it));
    }
    if let Err(e) = no_new_process(l, deps, &exempt, "before the snapshot") {
        return Err(fail(e, &it));
    }

    // Snapshots, stored with the generation installed before.
    let mut snapshot_dbs = Vec::new();
    if !changes.is_empty() {
        match previous {
            Some(p) => match crate::snapshot::take(l, p, n, &changes) {
                Ok(r) => {
                    snapshots_made.set(true);
                    snapshot_dbs = r.databases.clone();
                    record.snapshots = Some(r);
                    if let Err(e) = store::write_json(&l.gen_record(n), &record) {
                        return Err(fail(e, &it));
                    }
                }
                Err(e) => {
                    return Err(fail(e.context("snapshot before the install failed"), &it));
                }
            },
            None => eprintln!(
                "no earlier generation to roll back to: the databases this build changes ({}) are not copied",
                changes.iter().map(|c| c.db.as_str()).collect::<Vec<_>>().join(", ")
            ),
        }
    }

    // The window, and the supervisor copy it needs, before the rename.
    let mut no_window = None;
    let mut new_window = None;
    let mut window_rec = None;
    if let Some(tg) = target {
        let mut w = Window::new(n, tg, chain.clone(), chrono::Utc::now().timestamp(), cfg.window()?.as_secs(), cfg.interval()?.as_secs());
        w.settings = Some(cfg.clone());
        // The services' state before the install starts anything again: a
        // job that fails between the start and the supervisor's first look
        // counts (review M1). The writer jobs are stopped at this point.
        if let (Ok(states), Ok(boot)) = (deps.services.health(&l.installed_bin()), deps.services.boot_id()) {
            w.service_baseline = Some(states);
            w.service_boot = Some(boot);
        }
        // Review r3 H1: the target must read the exact files this install
        // writes (the window, the journal, the settings, the records) and
        // speak this build's supervisor protocol.
        let mut probe_it = it.clone();
        probe_it.window = Some(w.clone());
        // This is the first phase a rollback target may resume after
        // the candidate has completed its store migrations.
        probe_it.phase = InstallPhase::Restarting;
        let probe_journal = txn::new(l, format!("i-{n}"), cfg.clone(), Op::Install(Box::new(probe_it)));
        let accepted = crate::protocol::install_probe(cfg, &w, &probe_journal, &state_after, &record, &l.root)
            .map_err(|e| format!("{e:#}"))
            .and_then(|files| crate::protocol::target_accepts(l, tg, &files));
        match accepted {
            _ if args.manual_checkpoint.is_some() => {
                let why = "manual first-install checkpoint selected; old jobs remain stopped until the selected jobs are installed";
                w.close(Status::Abandoned, w.started_at, why);
                no_window = Some(why.into());
            }
            Ok(()) => {
                if let Err(e) = crate::rollback::prepare_supervisor(l, tg) {
                    return Err(fail(e.context("preparing the window supervisor"), &it));
                }
                new_window = Some(w.clone());
            }
            Err(why) if args.without_window => {
                w.close(Status::Abandoned, w.started_at, format!("no window: {why}"));
                no_window = Some(format!("{why}; installed without a window as asked (--without-window)"));
            }
            Err(why) => {
                return Err(fail(
                    anyhow::Error::new(NoSupervisor(format!(
                        "{why}, so no supervisor could check this build: nothing was installed. To install it without a check window, run the install again with --without-window (tools/build.sh: NUCLEUS_INSTALL_WITHOUT_WINDOW=1)"
                    ))),
                    &it,
                ));
            }
        }
        window_rec = Some(w);
    } else {
        no_window = Some("this is the first generation; there is nothing to roll back to".to_string());
    }

    let _checkpoint_supervisor_lock = if args.manual_checkpoint.is_some() {
        match store::FileLock::try_acquire(&l.supervisor_lock()) {
            Ok(Some(lock)) => Some(lock),
            Ok(None) => return Err(fail(anyhow::anyhow!("a supervisor is still running; nothing was installed"), &it)),
            Err(e) => return Err(fail(e, &it)),
        }
    } else {
        None
    };
    if let (Some(checkpoint), Some(prior)) = (&args.manual_checkpoint, &prior_generations) {
        let verify_unloaded = || -> Result<()> {
            let loaded = deps.services.checkpoint_jobs(&l.installed_bin())?;
            if !loaded.is_empty() {
                bail!("writer jobs appeared after bootout: {}", loaded.join(", "));
            }
            Ok(())
        };
        if let Err(e) = verify_unloaded() {
            return Err(fail(e, &it));
        }
        if let Err(e) = crate::checkpoint::capture(l, checkpoint, &stopped, prior.path(), args.handle_signals.then_some(args.binary.as_path())) {
            return Err(fail(e.context("verified first-install checkpoint could not be created"), &it));
        }
        if args.handle_signals {
            if let Err(e) = verify_unloaded().and_then(|()| crate::checkpoint::recheck(l, checkpoint)) {
                return Err(fail(e.context("a writer appeared before the executable switch"), &it));
            }
        }
    }

    // Fix round H3: the process table again, immediately before the
    // journal moves to migrating and the binary moves.
    if let Err(e) = interrupt::check().and_then(|()| no_new_process(l, deps, &exempt, "before the binary moves")) {
        return Err(fail(e, &it));
    }

    // The journal moves to its migrating phase, then the steps.
    let mut applying = it.clone();
    applying.window = window_rec;
    applying.phase = InstallPhase::Migrating;
    if args.manual_checkpoint.is_some() {
        // The cutover changes runtime assets and authorizes reminders before
        // the selected new jobs are bootstrapped. The old loaded set is in
        // the verified checkpoint and is used only by return or preparation failure.
        applying.stopped.clear();
    }
    t.op = Op::Install(Box::new(applying.clone()));
    if let Err(e) = txn::save(l, &t) {
        return Err(fail(e.context("writing the install journal"), &it));
    }
    let resumed = match resume(l, deps, &t, &applying) {
        Ok(r) => r,
        Err(e) => {
            if e.downcast_ref::<NotMoved>().is_some() {
                let undone = abandon(l, deps, &t.id, &it);
                return Err(match undone {
                    Ok(()) => e.context("the installed binary is unchanged and the stopped jobs run again"),
                    Err(u) => e.context(format!("the installed binary is unchanged; starting the stopped jobs again failed ({u:#}), and the next recovery starts them")),
                });
            }
            if e.downcast_ref::<MigrationPending>().is_some() {
                return Err(e);
            }
            drop(lock);
            let started = new_window.as_ref().map(|_| deps.launcher.start_supervisor(&l.supervisor_bin(), l));
            return Err(e.context(format!(
                "generation {n} is installed but the install did not finish; the window supervisor completes it from the journal and starts the stopped jobs ({}){}",
                stopped.join(", "),
                match started {
                    Some(Err(se)) => format!(" (starting it failed: {se:#}; {} starts it within a minute)", crate::deps::SUPERVISOR_JOB),
                    _ => String::new(),
                }
            )));
        }
    };
    // The space a rollback of the window needs, allocated now (review M2):
    // the whole chain's rollback at the sizes of its snapshots (review r3
    // M1). An existing reserve is resized in place and is never smaller
    // than it was when the new size cannot be allocated.
    let reserved = match &new_window {
        Some(w) => crate::rollback::reserve_for(l, w.target, &w.chain)
            .or_else(|e| {
                eprintln!("sizing the reserve from the chain's plan failed ({e:#}); using the estimate made before the install");
                Ok::<_, anyhow::Error>(reserve.clone())
            })
            .and_then(|b| store::set_reserve(l, &b)),
        None => store::drop_reserve(l),
    };
    let reserve_result = reserved.map_err(|e| format!("{e:#}"));
    // The validated settings, for a command that cannot read nucleus.toml;
    // written once the install is complete (fix round L4), in the shape
    // every supervisor protocol since 3 reads.
    if let Err(e) = store::write_json(&l.settings_path(), cfg) {
        eprintln!("writing {} failed: {e:#}", l.settings_path().display());
    }
    // F-A2: an install without a window (the first one) leaves a working
    // supervisor too; one with a window prepared it above.
    let supervisor_ready = ensure_supervisor(l).map_err(|e| format!("preparing the supervisor: {e:#}"));
    if let (Err(e), Some(w)) = (&reserve_result, &new_window) {
        deps.alerter.alert(
            &format!("{}:reserve", w.id),
            &format!(
                "⚠️ The space reserve for a rollback of generation {n} could not be allocated in full: {e}. A rollback checks the free space again before it starts and does not start without it; free space on that file system."
            ),
        );
    }
    drop(lock);

    // The resident jobs are not restarted here: every loaded writer job was
    // stopped and started again from the journal, so each runs the new file
    // once (a second start would count twice in the window's service check).
    let supervisor = supervisor_ready.and_then(|()| match &new_window {
        Some(_) => deps.launcher.start_supervisor(&l.supervisor_bin(), l).map_err(|e| format!("{e:#}")),
        None => Ok(()),
    });
    Ok(Report {
        unchanged: false,
        generation: n,
        version,
        previous,
        adopted,
        snapshots: snapshot_dbs,
        window: new_window,
        no_window,
        removed: resumed.removed,
        stopped,
        started: resumed.started,
        task_workers,
        supervisor,
        reserve: reserve_result,
    })
}

/// What [`resume`] did.
#[derive(Debug)]
pub struct Resumed {
    /// Generations removed by the rotation.
    pub removed: Vec<u64>,
    /// The stopped jobs started again; an error leaves the journal, and the
    /// next recovery starts them.
    pub started: Result<Vec<String>, String>,
}

/// The steps of an install whose journal is in its applying or restarting
/// phase. Every step can be repeated. A [`NotMoved`] error means the
/// candidate is not in place and the install can be undone ([`abandon`]).
/// The journal is removed only once every stopped job is loaded again.
pub fn resume(l: &Layout, deps: &Deps, t: &Txn, it: &InstallTxn) -> Result<Resumed> {
    let mut removed = Vec::new();
    match it.phase {
        InstallPhase::Preparing => bail!("the install of generation {} was interrupted before its binary moved; it is undone, not resumed", it.generation),
        InstallPhase::Applying | InstallPhase::Migrating => {
            removed = apply(l, deps, it).map_err(|error| {
                if it.phase == InstallPhase::Migrating && error.downcast_ref::<NotMoved>().is_none() {
                    error.context(MigrationPending("the binary switched and store migration is pending"))
                } else {
                    error
                }
            })?;
            if it.phase == InstallPhase::Migrating {
                nucleus_core::restore_gate::open_if_own(&l.root, &t.id).context(MigrationPending("opening the install gate failed"))?;
                migrate_stores(l).context(MigrationPending("store migration failed"))?;
            }
            let mut next = it.clone();
            next.phase = InstallPhase::Restarting;
            let mut t = t.clone();
            t.op = Op::Install(Box::new(next));
            txn::save(l, &t).context(MigrationPending("recording the restart phase failed"))?;
        }
        InstallPhase::Restarting => {}
    }
    // The new binary is in place: the install gate opens before the jobs
    // start, so a job of the new build is not refused by it (a refused
    // start would count as a failed run in the window's service check).
    nucleus_core::restore_gate::open_if_own(&l.root, &t.id).context("opening the install gate")?;
    let started = deps.services.start_writers(&it.stopped).map_err(|e| format!("{e:#}"));
    if started.is_ok() {
        txn::finish(l)?;
    }
    Ok(Resumed { removed, started })
}

fn migrate_stores(l: &Layout) -> Result<()> {
    let args = ["stores".into(), "migrate".into(), "--root".into(), l.root.to_string_lossy().into_owned()];
    let output = run_with_timeout(&l.installed_bin(), &args, &l.root, Duration::from_secs(300))?;
    print!("{}", output.stdout);
    anyhow::ensure!(output.ok, "stores migrate: {}", output.tail);
    Ok(())
}

/// The binary, the records and the rotation of an install (its applying
/// phase).
fn apply(l: &Layout, deps: &Deps, it: &InstallTxn) -> Result<Vec<u64>> {
    let n = it.generation;
    let want = store::load_record(l, n).map_err(|e| anyhow::Error::new(NotMoved(format!("{e:#}"))))?.sha256;
    let installed = store::sha256_file(&l.installed_bin()).ok();
    if installed.as_deref() != Some(want.as_str()) {
        // Fix round L3: nothing has moved yet, so an unreadable record of
        // the previous generation leaves the install to be undone.
        let previous_sha = match it.previous {
            Some(p) => Some(store::load_record(l, p).map_err(|e| anyhow::Error::new(NotMoved(format!("reading generation {p}'s record: {e:#}"))))?.sha256),
            None => None,
        };
        if installed.is_some() && installed != previous_sha {
            return Err(anyhow::Error::new(NotMoved(
                "target/release/nucleus was replaced outside the generations while the install was interrupted".into(),
            )));
        }
        // One rename of a verified copy (ADR-030).
        if let Err(e) = store::replace_by_rename(&l.gen_bin(n), &l.installed_bin(), |tmp| deps.verifier.verify(tmp)) {
            if store::sha256_file(&l.installed_bin()).ok().as_deref() != Some(want.as_str()) {
                return Err(anyhow::Error::new(NotMoved(format!("moving the build into place: {e:#}"))));
            }
            // The rename happened; only a later step (the directory sync)
            // failed. The install continues.
        }
    }
    store::write_json(&l.state_path(), &it.state_after)?;
    let current = store::load_window(l)?;
    if let (Some(id), Some(mut old)) = (&it.supersedes, current.clone()) {
        if &old.id == id && old.is_open() {
            old.close(Status::Superseded, chrono::Utc::now().timestamp(), format!("generation {n} installed inside the window"));
            store::append_line(&l.windows_log(), &serde_json::to_string(&old)?)?;
        }
    }
    if let Some(w) = &it.window {
        let already = current.as_ref().is_some_and(|c| c.id == w.id);
        if !already {
            store::write_json(&l.window_path(), w)?;
            if !w.is_open() {
                store::append_line(&l.windows_log(), &serde_json::to_string(w)?)?;
            }
        }
    }
    let w = store::load_window(l)?;
    rotate(l, &it.state_after, w.as_ref())
}

/// A failure while the install prepares (jobs stopped, nothing moved):
/// remove what it created, start the stopped jobs, remove the journal. When
/// a job cannot be started the journal stays, and the next recovery starts
/// it ([`abort_preparing`]).
fn fail_preparing(l: &Layout, deps: &Deps, txn: &str, it: &InstallTxn, undo: &dyn Fn(&Layout), e: anyhow::Error) -> anyhow::Error {
    undo(l);
    if let Err(g) = nucleus_core::restore_gate::open_if_own(&l.root, txn) {
        return e.context(format!(
            "the installed binary is unchanged; opening the install gate failed ({g:#}): the journal keeps the stopped jobs, and the next recovery opens it and starts them"
        ));
    }
    match deps.services.start_writers(&it.stopped) {
        Ok(_) => match txn::finish(l) {
            Ok(()) => e.context("the installed binary is unchanged; the stopped jobs run again"),
            Err(f) => e.context(format!("the installed binary is unchanged; the stopped jobs run again; removing the journal failed ({f:#}), the next recovery removes it")),
        },
        Err(se) => e.context(format!(
            "the installed binary is unchanged; starting the stopped jobs again failed ({se:#}): the journal keeps them, and the next install, rollback or window supervisor starts them"
        )),
    }
}

/// Recovery of an install interrupted while it prepared (ADR-049 C1): the
/// binary never moved, so the install is undone and the jobs it stopped are
/// started again. The journal stays when a job cannot be started.
pub fn abort_preparing(l: &Layout, deps: &Deps, txn: &str, it: &InstallTxn) -> Result<()> {
    abandon(l, deps, txn, it)
}

/// The rollback target answers `generations protocol` with this build's
/// supervisor protocol.
/// The capability words of this build's window supervisor (`nucleus
/// generations capabilities`). F-L: `supervisor-jobs-beat`, the supervisor
/// renews the swarm's jobs beat while it supervises a window.
pub const CAPABILITIES: &[&str] = &["supervisor-jobs-beat"];

/// F-L: whether generation `target`'s binary, which supervises the window
/// as the rollback target, renews the jobs beat: asked of that binary
/// itself (a build without the command answers nothing: no).
pub fn target_renews_beat(l: &Layout, target: u64) -> bool {
    run_with_timeout(&l.gen_bin(target), &["generations".into(), "capabilities".into()], &l.root, Duration::from_secs(10))
        .is_ok_and(|o| o.ok && o.stdout.lines().any(|w| w.trim() == "supervisor-jobs-beat"))
}

/// This node's swarm role when it is the primary: its term and the other
/// nodes the decider's last answer observed as working and allowed to be
/// primary. None when the swarm is off or this node is not the primary.
pub fn swarm_primary(root: &Path) -> Option<(u64, Vec<String>)> {
    let nucleus_core::swarm::switch::NodeRole::Primary { term } = nucleus_core::swarm::switch::role_now(root) else { return None };
    let local = nucleus_core::swarm::role::Local::load(root).ok()?;
    let stored = nucleus_core::swarm::role::load(root).ok().flatten();
    let eligible = stored
        .and_then(|s| nucleus_core::swarm::role::verified(&local, &s).ok())
        .map(|a| {
            a.observations
                .iter()
                .filter(|o| o.report.node != local.node && o.report.state.working && o.report.state.may_be_primary)
                .map(|o| o.report.node.clone())
                .collect()
        })
        .unwrap_or_default();
    Some((term, eligible))
}

/// F-L, review L8: whether an installed generations-supervisor job (unit
/// or plist text) starts the supervisor in the background: the exact
/// command token `: supervisor-detached;`, never the word in the job's
/// comment block.
pub fn job_is_detached(text: &str) -> bool {
    text.contains(": supervisor-detached;")
}

/// What the installed generations-supervisor job of this node is (read
/// from its unit or plist).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SupervisorUnit {
    /// It starts the window supervisor in the background (this build's).
    Background,
    /// It runs the supervisor in its own process (an older build's unit).
    OwnProcess,
    /// It could not be read.
    Unread,
}

/// The command that reinstalls this node's generations-supervisor job from
/// this checkout's generated templates.
pub const UNITS_REINSTALL: &str = if cfg!(target_os = "macos") {
    "./tools/launchd/install.sh generations-supervisor"
} else {
    "./tools/systemd/install.sh generations-supervisor"
};

/// F-L: what an install on the swarm's primary (term `term`) does to the
/// role. `renews`: whether the jobs beat stays fresh through the window
/// (the installed job starts the supervisor in the background, or the
/// rollback target's supervisor renews the beat itself); None: no window. The note to print, or the refusal.
/// - no window, or a supervisor that renews the beat: the node keeps the
///   role (the writer jobs stop only while the install runs);
/// - otherwise the node reads "jobs not running" for the window and the
///   role moves: refused without another eligible node (the service would
///   stop), and without the operator's `--move-role` otherwise.
pub fn primary_decision(
    term: u64,
    renews: Option<bool>,
    eligible: &[String],
    move_role: bool,
    unit: SupervisorUnit,
) -> Result<Option<String>> {
    // Finding 3 after the acceptance on the final build: when this node's
    // own installed supervisor job runs the supervisor in its own process,
    // that is the cause, and reinstalling this node's units removes it; the
    // worker's build has nothing to do with it.
    if renews == Some(false) && unit == SupervisorUnit::OwnProcess && !(move_role && !eligible.is_empty()) {
        bail!(
            "this node is the swarm's primary (term {term}) and this node's generations-supervisor unit is from an older build: it runs the \
             window supervisor in its own process, so nothing renews the jobs beat during the check window and the node would read \
             \"jobs not running\" for the whole window{}. Nothing was installed. Reinstall this node's units with '{}', then run the \
             install again{}",
            if eligible.is_empty() { " and no other node can take over: the service would stop" } else { " and the role would move to another node" },
            UNITS_REINSTALL,
            if eligible.is_empty() { "" } else { " (or pass --move-role to let the role move for the window)" }
        );
    }
    match renews {
        None | Some(true) => Ok(Some(format!(
            "this node is the swarm's primary (term {term}): it keeps the role through this install{} (the writer jobs stop only while the install runs)",
            if renews.is_some() { " and its check window (the jobs beat stays fresh while the window supervisor runs)" } else { "" }
        ))),
        Some(false) if eligible.is_empty() => bail!(
            "this node is the swarm's primary (term {term}) and nothing renews the jobs beat during the window (the installed supervisor job \
             runs in its own process and the rollback target's supervisor does not renew it), so the node would read \"jobs not running\" for the whole check window and no other node can take over: the service would stop. \
             Nothing was installed. Upgrade a worker first, or install without a window (--without-window)"
        ),
        Some(false) if !move_role => bail!(
            "this node is the swarm's primary (term {term}) and nothing renews the jobs beat during the window (reinstall this \
             node's units from tools/jobs.toml, whose supervisor job starts it in the background): the role will move to another node ({}) for the window. Nothing was installed. Upgrade the worker first, \
             or pass --move-role to go on",
            eligible.join(", ")
        ),
        Some(false) => Ok(Some(format!(
            "this node is the swarm's primary (term {term}): the role moves to another node ({}) for this install's check window \
             (its supervisor does not renew the jobs beat; --move-role)",
            eligible.join(", ")
        ))),
    }
}

/// Keep a protocol-compatible supervisor, preferring the known-good
/// generation when a replacement is needed.
pub fn ensure_supervisor(l: &Layout) -> Result<()> {
    if binary_speaks_protocol(l, &l.supervisor_bin()) {
        return Ok(());
    }
    let state = store::load_state(l)?;
    let Some(g) = [state.known_good, state.installed.filter(|g| Some(*g) != state.known_good)]
        .into_iter().flatten().find(|&g| speaks_protocol(l, g)) else {
        bail!("no generation provides supervisor protocol {}", store::PROTOCOL);
    };
    if let Some(dir) = l.supervisor_bin().parent() {
        std::fs::create_dir_all(dir)?;
    }
    crate::rollback::prepare_supervisor(l, g)?;
    anyhow::ensure!(binary_speaks_protocol(l, &l.supervisor_bin()), "the installed supervisor does not answer protocol {}", store::PROTOCOL);
    Ok(())
}

pub(crate) fn speaks_protocol(l: &Layout, target: u64) -> bool {
    binary_speaks_protocol(l, &l.gen_bin(target))
}

fn binary_speaks_protocol(l: &Layout, path: &Path) -> bool {
    run_with_timeout(path, &["generations".into(), "protocol".into()], &l.root, Duration::from_secs(10))
        .is_ok_and(|o| o.ok && o.stdout.trim() == store::PROTOCOL.to_string())
}

#[cfg(test)]
mod supervisor_readiness_tests {
    use super::*;

    #[test]
    fn an_existing_supervisor_without_the_protocol_is_not_ready() {
        let dir = tempfile::tempdir().unwrap();
        let l = Layout::new(dir.path(), dir.path());
        let path = l.supervisor_bin();
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, "stale supervisor").unwrap();
        assert!(ensure_supervisor(&l).unwrap_err().to_string().contains("supervisor protocol"));
    }
}

/// Processes of the installed binary were still running when the install's
/// wait ended (ADR-049 C1). Nothing was ended.
#[derive(Debug)]
pub struct StillRunning(pub String);
impl std::fmt::Display for StillRunning {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}
impl std::error::Error for StillRunning {}

/// How often the wait reads the process table.
const WAIT_STEP: Duration = Duration::from_millis(250);

/// How often the wait says what it waits for (fix round H1).
const WAIT_REPORT: Duration = Duration::from_secs(5);

/// The processes of the installed binary that the install does not let
/// through: every process at that path but the ones in `exempt` (same pid
/// and start time) and this one.
fn others(l: &Layout, deps: &Deps, exempt: &[nucleus_core::restore_gate::GateProc]) -> Result<Vec<crate::deps::Proc>> {
    let own = std::process::id() as i64;
    let procs = deps.processes.of_binary(&l.installed_bin()).context("reading the process table")?;
    Ok(procs.into_iter().filter(|p| p.pid != own && !exempt.contains(&p.gate_proc())).collect())
}

/// Wait until no process of the installed binary runs but this one and the
/// processes in `exempt` (the task workers the journal names, by pid and
/// start time), at most `limit`. Every [`WAIT_REPORT`] it writes to stderr
/// which processes it waits for and how to stop the install safely.
pub fn wait_for_binary(l: &Layout, deps: &Deps, limit: Duration, exempt: &[nucleus_core::restore_gate::GateProc]) -> Result<()> {
    use std::io::Write;
    let started = std::time::Instant::now();
    let mut reported: Option<std::time::Instant> = None;
    loop {
        let others = others(l, deps, exempt)?;
        if others.is_empty() {
            return Ok(());
        }
        let list = others.iter().map(|p| p.to_string()).collect::<Vec<_>>().join("; ");
        if started.elapsed() >= limit {
            return Err(anyhow::Error::new(StillRunning(format!(
                "after {}s ([install] wait_timeout) these processes of {} were still running: {list}. The install ends no process; let them finish (or stop them yourself) and install again",
                limit.as_secs(),
                l.installed_bin().display(),
            ))));
        }
        if reported.is_none_or(|r| r.elapsed() >= WAIT_REPORT) {
            let unreadable = deps.processes.unreadable();
            let extra = if unreadable.is_empty() {
                String::new()
            } else {
                format!(" (processes of this user whose program could not be read, not waited for: {unreadable:?})")
            };
            // A closed terminal makes this write fail; the install goes on.
            let _ = writeln!(
                std::io::stderr(),
                "install: the writer jobs are stopped; waiting up to {}s more for {} process(es) of {} to end: {list}{extra}. Ctrl-C stops the install safely: the jobs start again and nothing is installed.",
                limit.saturating_sub(started.elapsed()).as_secs(),
                others.len(),
                l.installed_bin().display(),
            );
            reported = Some(std::time::Instant::now());
        }
        interrupt::check()?;
        std::thread::sleep(WAIT_STEP);
    }
}

/// A process of the installed binary appeared after the wait (fix round
/// H3): a process that started before the gate closed, or a binary that
/// does not know the gate. The install is undone.
#[derive(Debug)]
pub struct NewProcess(pub String);
impl std::fmt::Display for NewProcess {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}
impl std::error::Error for NewProcess {}

/// The process table read again `when` (before the snapshot, before the
/// binary moves): any process of the installed binary that is not let
/// through undoes the install.
fn no_new_process(l: &Layout, deps: &Deps, exempt: &[nucleus_core::restore_gate::GateProc], when: &str) -> Result<()> {
    let others = others(l, deps, exempt)?;
    if others.is_empty() {
        return Ok(());
    }
    Err(anyhow::Error::new(NewProcess(format!(
        "{} process(es) of {} started after the wait ({when}): {}",
        others.len(),
        l.installed_bin().display(),
        others.iter().map(|p| p.to_string()).collect::<Vec<_>>().join("; ")
    ))))
}

/// The task workers that run now: processes of the installed binary whose
/// pid is the `runner_pid` tasks.db records for a queued or running task
/// and whose command line is that task's worker command.
fn task_workers_now(l: &Layout, deps: &Deps) -> Result<Vec<(String, crate::deps::Proc)>> {
    let procs = deps.processes.of_binary(&l.installed_bin()).context("reading the process table")?;
    let workers = recorded_workers(&l.root)?;
    Ok(procs
        .into_iter()
        .filter_map(|p| workers.iter().find(|(id, pid)| is_task_worker(&p, id, *pid)).map(|(id, _)| (id.clone(), p)))
        .collect())
}

/// The install was interrupted by a signal while it prepared (fix round
/// H1): it was undone.
#[derive(Debug)]
pub struct Interrupted(pub i32);
impl std::fmt::Display for Interrupted {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let name = match self.0 {
            libc::SIGINT => "SIGINT (Ctrl-C)",
            libc::SIGTERM => "SIGTERM",
            libc::SIGHUP => "SIGHUP (the terminal closed)",
            _ => "a signal",
        };
        write!(f, "the install was interrupted by {name} while it prepared")
    }
}
impl std::error::Error for Interrupted {}

/// The signals that interrupt an install while it prepares (fix round H1).
/// The handler only records the signal; the install checks it between its
/// steps and in the wait, and undoes itself. Once the journal is applying
/// the signal is not checked any more: the install completes.
pub mod interrupt {
    use std::sync::atomic::{AtomicI32, Ordering};

    static SIGNAL: AtomicI32 = AtomicI32::new(0);

    extern "C" fn record(sig: libc::c_int) {
        SIGNAL.store(sig, Ordering::SeqCst);
    }

    /// Handle SIGINT, SIGTERM and SIGHUP in this process from now on.
    pub fn arm() {
        SIGNAL.store(0, Ordering::SeqCst);
        for sig in [libc::SIGINT, libc::SIGTERM, libc::SIGHUP] {
            // SAFETY: the handler only stores an integer.
            unsafe {
                let mut act: libc::sigaction = std::mem::zeroed();
                act.sa_sigaction = record as extern "C" fn(libc::c_int) as usize;
                libc::sigemptyset(&mut act.sa_mask);
                libc::sigaction(sig, &act, std::ptr::null_mut());
            }
        }
    }

    /// An error when a signal arrived.
    pub fn check() -> anyhow::Result<()> {
        match SIGNAL.load(Ordering::SeqCst) {
            0 => Ok(()),
            s => Err(anyhow::Error::new(super::Interrupted(s))),
        }
    }
}

/// The task worker rule (see [`wait_for_binary`]).
pub fn is_task_worker(p: &crate::deps::Proc, task_id: &str, runner_pid: i64) -> bool {
    p.pid == runner_pid && p.command.contains("tasks run") && p.command.contains(task_id)
}

/// The workers tasks.db records: `(task id, runner_pid)` of every queued or
/// running task. Read without writing; no tasks.db means none.
fn recorded_workers(root: &Path) -> Result<Vec<(String, i64)>> {
    use rusqlite::{Connection, OpenFlags};
    let path = root.join(nucleus_core::tasks::TASKS_DB_PATH);
    if !path.exists() {
        return Ok(Vec::new());
    }
    let c = Connection::open_with_flags(&path, OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX)
        .with_context(|| format!("opening {} to read its task workers", path.display()))?;
    c.busy_timeout(Duration::from_secs(5))?;
    // A layout without the table or the column records no worker.
    let has: bool = c.query_row("SELECT count(*) FROM pragma_table_info('tasks') WHERE name IN ('id', 'status', 'runner_pid')", [], |r| r.get::<_, i64>(0))? == 3;
    if !has {
        return Ok(Vec::new());
    }
    let mut st = c.prepare("SELECT id, runner_pid FROM tasks WHERE status IN ('queued','running') AND runner_pid IS NOT NULL")?;
    let rows = st.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)))?.collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(rows)
}

/// Undo an install whose candidate was never moved into place: remove its
/// generation and its snapshots, start the writer jobs it stopped, and
/// remove the journal. The window file is unchanged. When a job cannot be
/// started the journal stays, and every recovery tries again.
pub fn abandon(l: &Layout, deps: &Deps, txn: &str, it: &InstallTxn) -> Result<()> {
    if let Some(p) = it.previous {
        let _ = std::fs::remove_dir_all(l.snapshot_dir(p, it.generation));
    }
    let _ = std::fs::remove_dir_all(l.gen_dir(it.generation));
    nucleus_core::restore_gate::open_if_own(&l.root, txn).context("opening the install gate")?;
    deps.services.start_writers(&it.stopped).context("starting the jobs the install stopped")?;
    txn::finish(l)
}

/// Run the candidate with `args` and return its stdout; any failure stops
/// the install.
fn probe(bin: &Path, args: &[&str], root: &Path) -> Result<String> {
    let a: Vec<String> = args.iter().map(|s| s.to_string()).collect();
    let out = run_with_timeout(bin, &a, root, PROBE_TIMEOUT)?;
    if !out.ok {
        bail!("`{} {}` failed: {}", bin.display(), args.join(" "), out.tail);
    }
    if out.stdout_truncated {
        bail!("`{} {}` printed more than {} bytes", bin.display(), args.join(" "), crate::deps::OUTPUT_CAP);
    }
    Ok(out.stdout)
}

/// Keep the installed file as a generation of its own.
fn adopt(l: &Layout, state: &mut State) -> Result<u64> {
    let n = state.last_number.max(l.generations()?.last().copied().unwrap_or(0)) + 1;
    let bin = l.installed_bin();
    let version = run_with_timeout(&bin, &["--version".to_string()], &l.root, Duration::from_secs(10))
        .ok()
        .filter(|o| o.ok)
        .map(|o| o.stdout.trim().to_string())
        .unwrap_or_else(|| "unknown (adopted)".to_string());
    let migrations = run_with_timeout(&bin, &["schema-versions".to_string()], &l.root, Duration::from_secs(10))
        .ok()
        .filter(|o| o.ok)
        .and_then(|o| SchemaVersions::parse(&o.stdout).ok())
        .map(|s| s.as_map());
    let staging = l.dir.join(format!(".staging-gen-{n:06}"));
    let _ = std::fs::remove_dir_all(&staging);
    store::copy_executable(&bin, &staging.join("nucleus"))?;
    let rec = GenerationRecord {
        format: store::FORMAT,
        number: n,
        version,
        built_at: None,
        source_rev: None,
        created_at: store::now(),
        sha256: store::sha256_file(&staging.join("nucleus"))?,
        migrations,
        adopted: true,
        installed_over: None,
        snapshots: None,
        rolled_back_at: None,
        absent_before: Vec::new(),
    };
    store::write_json(&staging.join("generation.json"), &rec)?;
    std::fs::rename(&staging, l.gen_dir(n))?;
    state.last_number = n;
    state.installed = Some(n);
    state.known_good = Some(n);
    store::write_json(&l.state_path(), state)?;
    Ok(n)
}

/// Remove the oldest generations beyond [`store::KEEP`]. Never removed: the
/// installed generation, the known-good one, and every generation of the
/// open window (its target and chain hold the snapshots a rollback needs).
pub fn rotate(l: &Layout, state: &State, window: Option<&Window>) -> Result<Vec<u64>> {
    let mut all = l.generations()?;
    let mut protected: Vec<u64> = state.installed.into_iter().chain(state.known_good).collect();
    if let Some(w) = window.filter(|w| w.is_open() || w.checks_failed()) {
        protected.push(w.target);
        protected.extend(&w.chain);
    }
    let mut removed = Vec::new();
    while all.len() > store::KEEP {
        let Some(pos) = all.iter().position(|g| !protected.contains(g)) else { break };
        let g = all.remove(pos);
        std::fs::remove_dir_all(l.gen_dir(g)).with_context(|| format!("removing generation {g}"))?;
        removed.push(g);
    }
    Ok(removed)
}
