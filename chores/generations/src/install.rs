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
//! 7. snapshots every database whose ledger lacks a version of the
//!    candidate, into the previous generation's directory;
//! 8. has the rollback target read the exact window, journal, settings and
//!    records this install writes (`generations accepts-state`, review r3
//!    H1); a target of another supervisor protocol, or one that cannot
//!    read them, gets no window and the install is refused unless the
//!    operator asked for `--without-window`; then copies the target's
//!    binary to `supervisor/nucleus`, and records the services' state as
//!    the window's baseline before anything is restarted (review M1);
//! 9. writes the journal (H1), then [`resume`]: moves a copy of generation
//!    N over `target/release/nucleus` by one rename of a verified copy,
//!    writes `state.json` and the window, removes generations beyond
//!    [`store::KEEP`], and removes the journal.
//!
//! Any failure before the rename leaves `target/release/nucleus` unchanged
//! and removes what the install created. A failure after the rename leaves
//! the journal; the window supervisor (started from the target's binary)
//! completes the remaining steps. Once the journal is removed, the space a
//! rollback of the whole chain needs (every action its records allow, at
//! the snapshots' sizes, review r3 M1) is allocated as reserve files,
//! resized in place so a failure never leaves less than before (review
//! M2).
//! After the lock is released the install restarts the services and starts
//! the window supervisor.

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
    /// ADR-043): no window, no automatic rollback. The operator's explicit
    /// choice (`--without-window`; `tools/build.sh` with
    /// `NUCLEUS_INSTALL_WITHOUT_WINDOW=1`). Without it such an install is
    /// refused (review r3 H1).
    pub without_window: bool,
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
    pub restarted: Result<Vec<String>, String>,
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
    claim_directory(l)?;
    store::write_json(&l.settings_path(), cfg)?;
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
                restarted: Ok(Vec::new()),
                supervisor: Ok(()),
                reserve: Ok(()),
            });
        }
    }

    let n = state.last_number.max(l.generations()?.last().copied().unwrap_or(0)) + 1;
    let open = window.as_ref().filter(|w| w.is_open());
    let (target, chain) = match (open, previous) {
        // A fix inside the window: the rollback target stays the known-good
        // generation, and this install joins the chain.
        (Some(w), _) => (Some(w.target), w.chain.iter().copied().chain([n]).collect::<Vec<_>>()),
        (None, Some(p)) => (Some(p), vec![n]),
        (None, None) => (None, vec![n]),
    };
    if open.is_some() && chain.len() > cfg.chain_max_generations {
        bail!(
            "the open check window already chains {} installs ([generations] chain_max_generations = {}); keep the build or roll it back first: nothing was installed",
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
            if let Some(w) = open {
                let p = crate::rollback::plan(l, w.target, &w.chain)
                    .context("planning the rollback of the open window to size its reserve; nothing was installed")?;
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
                        undo(l);
                        return Err(e);
                    }
                }
                Err(e) => {
                    undo(l);
                    return Err(e.context("snapshot before the install failed; the installed binary is unchanged"));
                }
            },
            None => eprintln!(
                "no earlier generation to roll back to: the databases this build changes ({}) are not copied",
                changes.iter().map(|c| c.db.as_str()).collect::<Vec<_>>().join(", ")
            ),
        }
    }

    // The window, and the supervisor copy it needs, before the rename.
    let mut state_after = state.clone();
    state_after.last_number = n;
    state_after.installed = Some(n);
    if state_after.known_good.is_none() && target.is_none() {
        // The very first generation has nothing to be checked against.
        state_after.known_good = Some(n);
    }
    let mut no_window = None;
    let mut new_window = None;
    let mut window_rec = None;
    if let Some(t) = target {
        let mut w = Window::new(n, t, chain.clone(), chrono::Utc::now().timestamp(), cfg.window()?.as_secs(), cfg.interval()?.as_secs());
        w.settings = Some(cfg.clone());
        // The services' state before the install restarts anything: a job
        // that fails between the restart and the supervisor's first look
        // counts (review M1).
        if let (Ok(states), Ok(boot)) = (deps.services.health(&l.installed_bin()), deps.services.boot_id()) {
            w.service_baseline = Some(states);
            w.service_boot = Some(boot);
        }
        // Review r3 H1: the target must read the exact files this install
        // writes (the window, the journal, the settings, the records) and
        // speak this build's supervisor protocol.
        let probe_journal = txn::new(
            l,
            format!("i-{n}"),
            cfg.clone(),
            Op::Install(Box::new(InstallTxn {
                generation: n,
                previous,
                state_after: state_after.clone(),
                window: Some(w.clone()),
                supersedes: open.map(|o| o.id.clone()),
            })),
        );
        let accepted = crate::protocol::install_probe(cfg, &w, &probe_journal, &state_after, &record, &l.root)
            .map_err(|e| format!("{e:#}"))
            .and_then(|files| crate::protocol::target_accepts(l, t, &files));
        match accepted {
            Ok(()) => {
                if let Err(e) = crate::rollback::prepare_supervisor(l, t) {
                    undo(l);
                    return Err(e.context("preparing the window supervisor; the installed binary is unchanged"));
                }
                new_window = Some(w.clone());
            }
            Err(why) if args.without_window => {
                w.close(Status::Abandoned, w.started_at, format!("no window: {why}"));
                no_window = Some(format!("{why}; installed without a window as asked (--without-window)"));
            }
            Err(why) => {
                undo(l);
                return Err(anyhow::Error::new(NoSupervisor(format!(
                    "{why}, so no check window could roll this build back: nothing was installed. To install it without a window and without automatic rollback, run the install again with --without-window (tools/build.sh: NUCLEUS_INSTALL_WITHOUT_WINDOW=1)"
                ))));
            }
        }
        window_rec = Some(w);
    } else {
        no_window = Some("this is the first generation; there is nothing to roll back to".to_string());
    }

    // The journal, then the steps.
    let it = InstallTxn {
        generation: n,
        previous,
        state_after,
        window: window_rec,
        supersedes: open.map(|w| w.id.clone()),
    };
    let t = txn::new(l, format!("i-{n}"), cfg.clone(), Op::Install(Box::new(it.clone())));
    if let Err(e) = txn::save(l, &t) {
        undo(l);
        let _ = txn::finish(l);
        return Err(e.context("writing the install journal; the installed binary is unchanged"));
    }
    let removed = match resume(l, deps, &t, &it) {
        Ok(removed) => removed,
        Err(e) => {
        if e.downcast_ref::<NotMoved>().is_some() {
            abandon(l, &it)?;
            return Err(e.context("the installed binary is unchanged"));
        }
        drop(lock);
        let started = new_window.as_ref().map(|_| deps.launcher.start_supervisor(&l.supervisor_bin(), l));
        return Err(e.context(format!(
            "generation {n} is installed but the install did not finish; the window supervisor completes it from the journal{}",
            match started {
                Some(Err(se)) => format!(" (starting it failed: {se:#}; the generations-supervisor launchd job starts it within a minute)"),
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
    if let (Err(e), Some(w)) = (&reserve_result, &new_window) {
        deps.alerter.alert(
            &format!("{}:reserve", w.id),
            &format!(
                "⚠️ The space reserve for a rollback of generation {n} could not be allocated in full: {e}. A rollback checks the free space again before it starts and does not start without it; free space on that file system."
            ),
        );
    }
    drop(lock);

    let restarted = deps.services.restart(&l.installed_bin()).map_err(|e| format!("{e:#}"));
    let supervisor = match &new_window {
        Some(_) => deps.launcher.start_supervisor(&l.supervisor_bin(), l).map_err(|e| format!("{e:#}")),
        None => Ok(()),
    };
    Ok(Report {
        unchanged: false,
        generation: n,
        version,
        previous,
        adopted,
        snapshots: snapshot_dbs,
        window: new_window,
        no_window,
        removed,
        restarted,
        supervisor,
        reserve: reserve_result,
    })
}

/// The steps of an install whose journal is written. Every step can be
/// repeated. A [`NotMoved`] error means the candidate is not in place and
/// the install can be undone ([`abandon`]).
pub fn resume(l: &Layout, deps: &Deps, _t: &Txn, it: &InstallTxn) -> Result<Vec<u64>> {
    let n = it.generation;
    let want = store::load_record(l, n).map_err(|e| anyhow::Error::new(NotMoved(format!("{e:#}"))))?.sha256;
    let installed = store::sha256_file(&l.installed_bin()).ok();
    if installed.as_deref() != Some(want.as_str()) {
        let previous_sha = match it.previous {
            Some(p) => Some(store::load_record(l, p)?.sha256),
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
    let removed = rotate(l, &it.state_after, w.as_ref())?;
    txn::finish(l)?;
    Ok(removed)
}

/// Undo an install whose candidate was never moved into place: remove its
/// generation, its snapshots and the journal. The window file is unchanged.
pub fn abandon(l: &Layout, it: &InstallTxn) -> Result<()> {
    if let Some(p) = it.previous {
        let _ = std::fs::remove_dir_all(l.snapshot_dir(p, it.generation));
    }
    let _ = std::fs::remove_dir_all(l.gen_dir(it.generation));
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
    if let Some(w) = window.filter(|w| w.is_open()) {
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
