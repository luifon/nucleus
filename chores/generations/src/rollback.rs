//! Installing an earlier generation again, with or without its database
//! snapshots (ADR-043 §3 point 3, §4, §5).
//!
//! A rollback runs in three journalled phases. The caller holds
//! `generations.lock`, and no other transaction is open.
//!
//! **Before the journal** ([`run`]); a failure changes nothing and is
//! returned as [`NotStarted`]:
//!
//! 1. Plan ([`plan`]): for each database a generation of the chain changed,
//!    the snapshot taken before the FIRST such install, or, when the
//!    database did not exist before that install, its removal (review H6).
//!    A live database whose actual ledger holds only versions the target
//!    knows is left in place: its schema is compatible, and nothing is
//!    lost (review H4). Every snapshot's ledger, and the ledger of every
//!    database left in place, must hold only versions the target knows;
//!    otherwise the plan is refused, never a later snapshot used instead.
//! 2. Preflight: the target's file matches its hash and passes the
//!    signature check; every snapshot passes `quick_check`; every file
//!    system has the space the rollback writes there (review M2).
//! 3. The writer jobs that are loaded are listed, and the journal is
//!    written with that list (phase `preparing`) before any of them is
//!    stopped (review H2).
//!
//! **Preparing** (only when databases change); a failure undoes it
//! ([`abort_preparing`]: gate opened, copies removed, the listed jobs
//! started) and returns [`NotStarted`]. A crash here is undone the same way
//! by the next recovery:
//!
//! 1. the listed jobs are stopped; the restore gate is closed and the
//!    writers lock taken exclusively, so every process that has a database
//!    of the workspace open has exited, whatever started it; one admitted
//!    earlier exits at its next transaction (review H3);
//! 2. the space reserve is released and the space checked again;
//! 3. each live database to change is copied into the rolled-back
//!    generation's `replaced-dbs/`, and the writes the restore loses are
//!    listed from that copy;
//! 4. the reconciliation runs on a temporary copy of each snapshot against
//!    the saved copy (review H5), so a rule that cannot run on these
//!    layouts stops the rollback before anything changes;
//! 5. the target's binary becomes `supervisor/nucleus`.
//!
//! **Applying** ([`resume`]), each step recorded in the journal and repeated
//! by a recovery after a crash:
//!
//! 1. (recovery only) jobs loaded meanwhile (a reboot) are added to the
//!    journal, every listed job is stopped again, and the writers lock is
//!    taken again;
//! 2. a new authorization epoch (`nucleus_core::authz_epoch::bump`);
//! 3. the target binary is moved into the fixed path;
//! 4. each database is restored or moved aside;
//! 5. every confirmation still open in `work.db` is closed;
//! 6. the restored queues are reconciled with the saved live copies
//!    ([`crate::reconcile`]);
//! 7. `state.json`, the generation records and the window are updated, the
//!    space reserve is dropped, and generations beyond the limit removed;
//! 8. the gate is opened and the writers lock released.
//!
//! **Restarting**: the listed jobs are started and the resident services
//! restarted. The journal is removed only once every listed job is loaded
//! again; until then every recovery tries again (review H2).

use crate::deps::Deps;
use crate::reconcile::{self, TableReport};
use crate::snapshot::{self, DbDiff};
use crate::store::{self, Layout};
use crate::txn::{self, Op, Txn};
use crate::window::{Status, Window};
use anyhow::{Context, Result, anyhow, bail};
use nucleus_core::config::GenerationsConfig;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::PathBuf;

/// A rollback that failed before it changed anything; it can be tried again.
#[derive(Debug)]
pub struct NotStarted(pub String);
impl std::fmt::Display for NotStarted {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}
impl std::error::Error for NotStarted {}

fn not_started(e: anyhow::Error) -> anyhow::Error {
    anyhow::Error::new(NotStarted(format!("{e:#}")))
}

#[derive(Debug, Clone)]
pub struct Request {
    pub target: u64,
    /// The generations to undo, oldest first.
    pub chain: Vec<u64>,
    pub reason: String,
    /// Restore the snapshots. When false and the chain changed a schema,
    /// the rollback is refused (`nucleus rollback` without approval).
    pub restore_allowed: bool,
    /// The window this rollback ends, if any; it is closed as rolled back
    /// in the same journal.
    pub window_id: Option<String>,
}

/// What happens to one database.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(tag = "action", rename_all = "snake_case")]
pub enum DbAction {
    /// Copy the snapshot back.
    Restore { db: String, snapshot: PathBuf, ledger: Vec<i64> },
    /// The database did not exist before the chain: it is moved aside into
    /// `replaced-dbs/`, and the target creates it again.
    Remove { db: String },
}

impl DbAction {
    pub fn db(&self) -> &str {
        match self {
            DbAction::Restore { db, .. } | DbAction::Remove { db } => db,
        }
    }
}

#[derive(Debug, Clone)]
pub struct Plan {
    pub target: u64,
    pub chain: Vec<u64>,
    pub actions: Vec<DbAction>,
}

impl Plan {
    pub fn dbs(&self) -> Vec<String> {
        self.actions.iter().map(|a| a.db().to_string()).collect()
    }
}

/// One step of the journal.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Step {
    pub action: DbAction,
    /// The copy of the live database taken before the step, if it existed.
    pub saved: Option<PathBuf>,
    /// When `saved` was taken (RFC 3339).
    pub saved_at: Option<String>,
    pub done: bool,
}

/// The phase of a rollback journal.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Phase {
    /// Writers being stopped and live databases saved; nothing that matters
    /// has changed. A recovery undoes it.
    Preparing,
    /// The binary and databases are changing. A recovery completes it.
    Applying,
    /// Everything is changed; the listed jobs are being started again.
    Restarting,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RollbackTxn {
    pub target: u64,
    pub from: u64,
    pub chain: Vec<u64>,
    pub reason: String,
    pub window_id: Option<String>,
    pub phase: Phase,
    pub steps: Vec<Step>,
    pub replaced_dir: Option<PathBuf>,
    pub lost: Vec<DbDiff>,
    /// The writer jobs this rollback stops, written to the journal before
    /// the first is stopped and started again before the journal is
    /// removed (review H2).
    pub stopped: Vec<String>,
    pub epoch: Option<u64>,
    pub binary_done: bool,
    pub confirmations_invalidated: Option<u64>,
    pub reconciled: Option<Vec<TableReport>>,
    pub records_done: bool,
}

#[derive(Debug, Clone)]
pub struct Report {
    pub target: u64,
    pub from: u64,
    pub restored: Vec<String>,
    pub removed: Vec<String>,
    pub lost: Vec<DbDiff>,
    pub replaced_dir: Option<PathBuf>,
    pub epoch: Option<u64>,
    pub confirmations_invalidated: u64,
    pub reconciled: Vec<TableReport>,
    pub restarted: Result<Vec<String>, String>,
}

/// What a rollback to `target` undoing `chain` would do to the databases.
pub fn plan(l: &Layout, target: u64, chain: &[u64]) -> Result<Plan> {
    if chain.is_empty() {
        bail!("nothing to roll back: the chain is empty");
    }
    let target_rec = store::load_record(l, target)?;
    let known = target_rec.migrations.clone();
    // A live database whose ledger holds only versions the target knows
    // keeps its data (review H4). An unreadable ledger is not compatible.
    let compatible = |db: &str| -> bool {
        let Some(known) = &known else { return false };
        let Ok(ledger) = crate::schema::ledger_of(&l.root.join(db)) else { return false };
        let have = known.get(db).cloned().unwrap_or_default();
        ledger.iter().all(|v| have.contains(v))
    };
    let mut decided: Vec<String> = Vec::new();
    let mut actions: Vec<DbAction> = Vec::new();
    let mut registered: BTreeMap<String, ()> = BTreeMap::new();
    for &g in chain {
        let rec = store::load_record(l, g)?;
        for db in rec.migrations.iter().flat_map(|m| m.keys()) {
            registered.insert(db.clone(), ());
        }
        let mut candidates: Vec<DbAction> = Vec::new();
        if let Some(s) = &rec.snapshots {
            let dir = l.snapshot_dir(s.stored_with, g);
            let set = store::load_snapshot_set(&dir)
                .with_context(|| format!("the snapshots taken before generation {g} are missing"))?;
            for db in &set.databases {
                candidates.push(DbAction::Restore { db: db.db.clone(), snapshot: dir.join(&db.file), ledger: db.ledger.clone() });
            }
        }
        for db in &rec.absent_before {
            candidates.push(DbAction::Remove { db: db.clone() });
        }
        for a in candidates {
            if decided.iter().any(|d| d == a.db()) {
                continue;
            }
            decided.push(a.db().to_string());
            let live = l.root.join(a.db());
            match &a {
                // Nothing to move aside.
                DbAction::Remove { .. } if !live.exists() => {}
                _ if live.exists() && compatible(a.db()) => {}
                _ => actions.push(a),
            }
        }
    }
    // Every database after the rollback must have a schema the target knows.
    if let Some(known) = &known {
        let check = |db: &str, ledger: &[i64], what: &str| -> Result<()> {
            let have = known.get(db).cloned().unwrap_or_default();
            let unknown: Vec<i64> = ledger.iter().copied().filter(|v| !have.contains(v)).collect();
            if !unknown.is_empty() {
                bail!(
                    "{what} of {db} holds migrations {unknown:?} that generation {target} does not know; no snapshot with its schema exists, so the rollback is refused"
                );
            }
            Ok(())
        };
        for a in &actions {
            if let DbAction::Restore { db, ledger, .. } = a {
                check(db, ledger, "the snapshot")?;
            }
        }
        for db in registered.keys() {
            if actions.iter().any(|a| a.db() == db) {
                continue;
            }
            let live = l.root.join(db);
            if live.exists() {
                let ledger = crate::schema::ledger_of(&live).with_context(|| format!("reading the ledger of {db}"))?;
                check(db, &ledger, "the live database")?;
            }
        }
    }
    Ok(Plan { target, chain: chain.to_vec(), actions })
}

/// The writes a restore would lose, without changing anything. Each live
/// database is copied to a temporary file first, so the comparison reads
/// one consistent state.
pub fn preview_lost(l: &Layout, p: &Plan) -> Result<Vec<DbDiff>> {
    let tmp = tempfile::tempdir()?;
    let mut out = Vec::new();
    for a in &p.actions {
        let live = l.root.join(a.db());
        if !live.exists() {
            continue;
        }
        let copy = tmp.path().join(a.db());
        backup::sqlite::snapshot(&live, &copy)?;
        out.push(diff_for(a, &copy));
    }
    Ok(out)
}

fn diff_for(a: &DbAction, copy: &std::path::Path) -> DbDiff {
    match a {
        DbAction::Restore { db, snapshot, .. } => snapshot::diff_or_note(db, copy, Some(snapshot)),
        DbAction::Remove { db } => snapshot::diff_or_note(db, copy, None),
    }
}

/// Check the target generation's file before it is installed.
pub fn check_target(l: &Layout, deps: &Deps, target: u64) -> Result<()> {
    let rec = store::load_record(l, target)?;
    let bin = l.gen_bin(target);
    let sha = store::sha256_file(&bin).with_context(|| format!("generation {target}'s binary"))?;
    if sha != rec.sha256 {
        bail!("generation {target}'s binary no longer matches its recorded hash");
    }
    deps.verifier.verify(&bin)
}

/// The bytes a rollback writes, per file system (review M2): the
/// temporary copy of the binary beside the fixed path and beside
/// `supervisor/nucleus`; the saved copy of each live database (and, on
/// another file system, the copy that moves it aside); for each restore,
/// the snapshot's pages written into the live database's journal or WAL
/// plus its growth, and the temporary copy the reconciliation check uses.
pub fn budget(l: &Layout, target: u64, from: u64, actions: &[DbAction]) -> Result<store::SpaceBudget> {
    let mut b = store::SpaceBudget::default();
    let bin = std::fs::metadata(l.gen_bin(target))?.len();
    b.add(&l.installed_bin(), bin)?;
    b.add(&l.supervisor_bin(), bin)?;
    let replaced = l.gen_dir(from).join("replaced-dbs");
    for a in actions {
        let live = l.root.join(a.db());
        let live_b = store::db_bytes(&live);
        b.add(&replaced, live_b)?;
        match a {
            DbAction::Restore { snapshot, .. } => {
                let snap = std::fs::metadata(snapshot).map(|m| m.len()).unwrap_or(0);
                b.add(&live, snap + snap.saturating_sub(live_b))?;
                b.add(&l.dir, snap)?;
            }
            DbAction::Remove { .. } => {
                if store::device_of(&live)? != store::device_of(&replaced)? {
                    b.add(&replaced, live_b)?;
                }
            }
        }
    }
    Ok(b)
}

fn preflight(l: &Layout, deps: &Deps, p: &Plan, from: u64) -> Result<()> {
    check_target(l, deps, p.target)?;
    for a in &p.actions {
        if let DbAction::Restore { db, snapshot, .. } = a {
            snapshot::verify(snapshot).with_context(|| format!("the snapshot of {db}"))?;
        }
    }
    // The reserve allocated at the install is freed before the writes.
    budget(l, p.target, from, &p.actions)?
        .check("the rollback (copies of the live databases, the restores and the binary)", &store::reserve_credit(l))
}

/// Set `supervisor/nucleus` to the target's binary, unless it already is.
pub fn prepare_supervisor(l: &Layout, target: u64) -> Result<()> {
    let want = store::load_record(l, target)?.sha256;
    if store::sha256_file(&l.supervisor_bin()).ok().as_deref() == Some(want.as_str()) {
        return Ok(());
    }
    store::replace_by_rename(&l.gen_bin(target), &l.supervisor_bin(), |_| Ok(()))
        .with_context(|| format!("copying generation {target} to {}", l.supervisor_bin().display()))
}

/// Perform the rollback. The caller holds `generations.lock`. An error that
/// carries [`NotStarted`] changed nothing (the jobs it stopped run again);
/// any other error left the journal, and the next supervisor, install or
/// rollback completes it.
pub fn run(l: &Layout, cfg: &GenerationsConfig, deps: &Deps, req: &Request) -> Result<Report> {
    if txn::load(l).map_err(not_started)?.is_some() {
        return Err(not_started(anyhow!("an earlier install or rollback is not finished; it is completed first")));
    }
    let p = plan(l, req.target, &req.chain).map_err(not_started)?;
    if !p.actions.is_empty() && !req.restore_allowed {
        return Err(not_started(anyhow!(
            "generation {} changed the schema of {}; a rollback restores their snapshots and needs the operator's approval",
            req.chain.last().copied().unwrap_or_default(),
            p.dbs().join(", ")
        )));
    }
    let from = *req.chain.last().ok_or_else(|| anyhow!("empty chain"))?;
    preflight(l, deps, &p, from).map_err(not_started)?;
    let id = format!("r-{}-{}", req.target, chrono::Utc::now().format("%Y%m%dT%H%M%S%.3fZ"));
    let restores = !p.actions.is_empty();
    // The jobs to stop, in the journal before the first is stopped.
    let writers = if restores { deps.services.writers(&l.installed_bin()).map_err(not_started)? } else { Vec::new() };
    let mut r = RollbackTxn {
        target: req.target,
        from,
        chain: req.chain.clone(),
        reason: req.reason.clone(),
        window_id: req.window_id.clone(),
        phase: if restores { Phase::Preparing } else { Phase::Applying },
        steps: p.actions.iter().map(|a| Step { action: a.clone(), saved: None, saved_at: None, done: false }).collect(),
        replaced_dir: None,
        lost: Vec::new(),
        stopped: writers,
        epoch: None,
        binary_done: false,
        confirmations_invalidated: None,
        reconciled: None,
        records_done: false,
    };
    if !restores {
        prepare_supervisor(l, req.target).map_err(not_started)?;
    }
    let mut t = txn::new(l, id, cfg.clone(), Op::Rollback(Box::new(r.clone())));
    txn::save(l, &t).map_err(not_started)?;
    if restores {
        if let Err(e) = prepare(l, cfg, deps, &mut t, &mut r) {
            return match abort_preparing(l, deps, &r) {
                Ok(()) => Err(not_started(e)),
                Err(undo) => Err(e.context(format!(
                    "undoing the preparation failed ({undo:#}); the journal keeps the jobs to start, and the next recovery starts them"
                ))),
            };
        }
    }
    resume(l, deps, &mut t, &mut r, true)
}

/// The preparing phase: writers stopped, gate closed, writers lock held,
/// live databases saved, reconciliation checked on copies.
fn prepare(l: &Layout, cfg: &GenerationsConfig, deps: &Deps, t: &mut Txn, r: &mut RollbackTxn) -> Result<()> {
    deps.services.stop_writers(&r.stopped).context("stopping the writer jobs")?;
    let gate = nucleus_core::restore_gate::Gate { txn: t.id.clone(), since: t.started_at.clone(), reason: r.reason.clone() };
    nucleus_core::restore_gate::acquire_exclusive(&l.root, &gate, cfg.writer_stop()?)?;
    store::release_reserve(l)?;
    let actions: Vec<DbAction> = r.steps.iter().map(|s| s.action.clone()).collect();
    budget(l, r.target, r.from, &actions)?.check("the rollback, with the writers stopped", &BTreeMap::new())?;

    let dir = l.gen_dir(r.from).join("replaced-dbs").join(chrono::Utc::now().format("%Y%m%dT%H%M%S%.3fZ").to_string());
    r.replaced_dir = Some(dir.clone());
    save(l, t, r)?;
    for s in r.steps.iter_mut() {
        let live = l.root.join(s.action.db());
        if live.exists() {
            let to = dir.join(s.action.db());
            let at = store::now();
            backup::sqlite::snapshot(&live, &to).with_context(|| format!("saving the live {} before the restore", s.action.db()))?;
            r.lost.push(diff_for(&s.action, &to));
            s.saved = Some(to);
            s.saved_at = Some(at);
        }
    }
    save(l, t, r)?;
    check_reconciliation(l, r)?;
    prepare_supervisor(l, r.target)?;
    r.phase = Phase::Applying;
    save(l, t, r)
}

/// Run the reconciliation of every restore on a temporary copy of its
/// snapshot against the saved copy (review H5). Nothing live changes.
fn check_reconciliation(l: &Layout, r: &RollbackTxn) -> Result<()> {
    let tmp = tempfile::Builder::new().prefix(".reconcile-check-").tempdir_in(&l.dir)?;
    for s in &r.steps {
        let (DbAction::Restore { db, snapshot, .. }, Some(saved), Some(at)) = (&s.action, &s.saved, &s.saved_at) else { continue };
        if !reconcile::RULES.iter().any(|x| x.db == db) {
            continue;
        }
        let copy = tmp.path().join(db);
        if let Some(p) = copy.parent() {
            std::fs::create_dir_all(p)?;
        }
        snapshot::restore(snapshot, &copy).with_context(|| format!("copying the snapshot of {db} for the reconciliation check"))?;
        reconcile::reconcile_db(db, &copy, saved, at)
            .with_context(|| format!("the reconciliation of {db} fails on a copy, so the rollback does not start"))?;
    }
    Ok(())
}

/// Undo a preparing phase (a failure, or a crash found by recovery):
/// open the gate, release the writers lock, remove the saved copies,
/// allocate the reserve again, start the listed jobs, remove the journal.
/// The journal stays when a job cannot be started.
pub fn abort_preparing(l: &Layout, deps: &Deps, r: &RollbackTxn) -> Result<()> {
    nucleus_core::restore_gate::open(&l.root)?;
    nucleus_core::restore_gate::release_exclusive(&l.root);
    if let Some(d) = &r.replaced_dir {
        let _ = std::fs::remove_dir_all(d);
    }
    if let Err(e) = store::reinstate_reserve(l) {
        eprintln!("allocating the space reserve again failed: {e:#}");
    }
    deps.services.start_writers(&r.stopped).context("starting the stopped jobs again")?;
    txn::finish(l)
}

fn save(l: &Layout, t: &mut Txn, r: &RollbackTxn) -> Result<()> {
    t.op = Op::Rollback(Box::new(r.clone()));
    txn::save(l, t)
}

/// The applying and restarting phases of a rollback whose journal is
/// written. `in_process`: [`run`] prepared it in this process; otherwise
/// (recovery) the writers are stopped and the lock taken again first.
pub fn resume(l: &Layout, deps: &Deps, t: &mut Txn, r: &mut RollbackTxn, in_process: bool) -> Result<Report> {
    let changes_dbs = !r.steps.is_empty();
    if r.phase == Phase::Applying {
        if changes_dbs {
            if !in_process {
                // Jobs launchd loaded meanwhile (a reboot) join the list
                // before they are stopped.
                let now = deps.services.writers(&l.installed_bin()).context("listing the writer jobs to resume the restore")?;
                let mut changed = false;
                for s in now {
                    if !r.stopped.contains(&s) {
                        r.stopped.push(s);
                        changed = true;
                    }
                }
                if changed {
                    save(l, t, r)?;
                }
                deps.services.stop_writers(&r.stopped).context("stopping the writers to resume the restore")?;
            }
            let gate = nucleus_core::restore_gate::Gate { txn: t.id.clone(), since: t.started_at.clone(), reason: r.reason.clone() };
            nucleus_core::restore_gate::acquire_exclusive(&l.root, &gate, t.settings.writer_stop()?)?;
            if r.epoch.is_none() {
                let e = nucleus_core::authz_epoch::bump(
                    &l.root,
                    &format!("restore of the snapshots taken before generation {} (rollback to {})", r.chain[0], r.target),
                )
                .context("starting a new authorization epoch")?;
                r.epoch = Some(e);
                save(l, t, r)?;
            }
        } else if let Err(e) = store::release_reserve(l) {
            eprintln!("releasing the space reserve failed: {e:#}");
        }

        // The binary.
        if !r.binary_done {
            let want = store::load_record(l, r.target)?.sha256;
            if store::sha256_file(&l.installed_bin()).ok().as_deref() != Some(want.as_str()) {
                let moved = store::replace_by_rename(&l.gen_bin(r.target), &l.installed_bin(), |tmp| deps.verifier.verify(tmp));
                if let Err(e) = moved {
                    if store::sha256_file(&l.installed_bin()).ok().as_deref() != Some(want.as_str()) {
                        return Err(e.context("moving the rollback target into place"));
                    }
                }
            }
            r.binary_done = true;
            save(l, t, r)?;
        }

        // The databases.
        for i in 0..r.steps.len() {
            if r.steps[i].done {
                continue;
            }
            let live = l.root.join(r.steps[i].action.db());
            match &r.steps[i].action {
                DbAction::Restore { db, snapshot, .. } => {
                    snapshot::restore(snapshot, &live).with_context(|| format!("restoring {db}"))?;
                }
                DbAction::Remove { db } => {
                    let dir = r.replaced_dir.clone().unwrap_or_else(|| l.gen_dir(r.from).join("replaced-dbs/removed")).join("removed");
                    snapshot::move_aside(&live, &dir).with_context(|| format!("moving {db} aside"))?;
                }
            }
            r.steps[i].done = true;
            save(l, t, r)?;
        }

        if changes_dbs {
            // Every confirmation still open, whichever database it came from.
            if r.confirmations_invalidated.is_none() {
                r.confirmations_invalidated = Some(invalidate_confirmations(l).context("closing the open confirmations after the restore")?);
                save(l, t, r)?;
            }
            if r.reconciled.is_none() {
                let mut reports = Vec::new();
                for s in &r.steps {
                    if let (DbAction::Restore { db, .. }, Some(saved)) = (&s.action, &s.saved) {
                        let at = s.saved_at.clone().unwrap_or_else(|| t.started_at.clone());
                        reports.extend(reconcile::reconcile_db(db, &l.root.join(db), saved, &at).with_context(|| format!("reconciling {db}"))?);
                    }
                }
                r.reconciled = Some(reports);
                save(l, t, r)?;
            }
        }

        if !r.records_done {
            let mut state = store::load_state(l)?;
            state.installed = Some(r.target);
            state.known_good = Some(r.target);
            store::write_json(&l.state_path(), &state)?;
            let now = store::now();
            for &g in &r.chain {
                let mut rec = store::load_record(l, g)?;
                if rec.rolled_back_at.is_none() {
                    rec.rolled_back_at = Some(now.clone());
                    store::write_json(&l.gen_record(g), &rec)?;
                }
            }
            if let Some(id) = &r.window_id {
                if let Some(mut w) = store::read_json::<Window>(&l.window_path())? {
                    if &w.id == id && w.is_open() {
                        w.close(Status::RolledBack, chrono::Utc::now().timestamp(), r.reason.clone());
                        store::write_json(&l.window_path(), &w)?;
                        store::append_line(&l.windows_log(), &serde_json::to_string(&w)?)?;
                    }
                }
            }
            store::drop_reserve(l)?;
            r.records_done = true;
            save(l, t, r)?;
        }
        // Generations beyond the limit, now that no window protects the chain.
        let state = store::load_state(l)?;
        let window = store::read_json::<Window>(&l.window_path())?;
        let _ = crate::install::rotate(l, &state, window.as_ref());

        if changes_dbs {
            nucleus_core::restore_gate::open(&l.root)?;
            nucleus_core::restore_gate::release_exclusive(&l.root);
        }
        r.phase = Phase::Restarting;
        save(l, t, r)?;
    }

    // Restarting: the journal goes only once every stopped job is loaded.
    let started = deps.services.start_writers(&r.stopped).map_err(|e| format!("{e:#}"));
    if started.is_ok() {
        txn::finish(l)?;
    }
    let restarted = deps.services.restart(&l.installed_bin()).map_err(|e| format!("{e:#}"));
    let restarted = match (started, restarted) {
        (Ok(mut a), Ok(b)) => {
            a.extend(b.into_iter().filter(|x| !r.stopped.contains(x)));
            Ok(a)
        }
        (Err(e), _) => Err(format!("{e}; the stopped jobs are started again by the next recovery")),
        (_, Err(e)) => Err(e),
    };
    let restored = r.steps.iter().filter(|s| matches!(s.action, DbAction::Restore { .. })).map(|s| s.action.db().to_string()).collect();
    let removed = r.steps.iter().filter(|s| matches!(s.action, DbAction::Remove { .. })).map(|s| s.action.db().to_string()).collect();
    Ok(Report {
        target: r.target,
        from: r.from,
        restored,
        removed,
        lost: r.lost.clone(),
        replaced_dir: r.replaced_dir.clone(),
        epoch: r.epoch,
        confirmations_invalidated: r.confirmations_invalidated.unwrap_or(0),
        reconciled: r.reconciled.clone().unwrap_or_default(),
        restarted,
    })
}

/// Close every confirmation still open in `work.db` (ADR-043 §4). A
/// `work.db` without the confirmations table has none.
fn invalidate_confirmations(l: &Layout) -> Result<u64> {
    let path = l.root.join(nucleus_core::work::WORK_DB_PATH);
    if !path.exists() {
        return Ok(0);
    }
    let has_table: bool = crate::schema::open_existing(&path)?.query_row(
        "SELECT EXISTS (SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'confirmations')",
        [],
        |r| r.get(0),
    )?;
    if !has_table {
        return Ok(0);
    }
    crate::deps::run_async(async move {
        let pool = nucleus_core::db::open(&path).await?;
        let n = nucleus_core::work::store::invalidate_open_confirmations(&pool).await;
        pool.close().await;
        n
    })
}

/// The lost writes as text lines, one per table.
pub fn describe_lost(lost: &[DbDiff]) -> String {
    let mut lines = Vec::new();
    for d in lost {
        if let Some(n) = &d.note {
            lines.push(format!("{}: {n}", d.db));
            continue;
        }
        if d.is_empty() {
            lines.push(format!("{}: no writes since the snapshot", d.db));
            continue;
        }
        for t in &d.tables {
            let mut line = format!("{} {}: {} added, {} changed, {} removed", d.db, t.table, t.added, t.changed, t.removed);
            if t.dropped_values > 0 {
                line.push_str(&format!(
                    ", {} rows with values in columns added since the snapshot ({})",
                    t.dropped_values,
                    t.dropped_columns.join(", ")
                ));
            }
            if let Some(n) = &t.note {
                line.push_str(&format!(" ({n})"));
            }
            lines.push(line);
        }
    }
    lines.join("\n")
}
