//! Installing an earlier generation again, with or without its database
//! snapshots (ADR-043 §3 point 3, §4, §5).
//!
//! A rollback runs in two parts. The caller holds `generations.lock`.
//!
//! **Before anything changes** ([`run`]); a failure here changes nothing
//! and is returned as [`NotStarted`]:
//!
//! 1. Plan ([`plan`]): for each database a generation of the chain changed,
//!    the snapshot taken before the FIRST such install, or, when the
//!    database did not exist before that install, its removal (review H6).
//!    Every snapshot's ledger, and the ledger of every database left in
//!    place, must hold only versions the target knows; otherwise the plan
//!    is refused, never a later snapshot used instead.
//! 2. Preflight: the target's file matches its hash and passes the
//!    signature check; every snapshot passes `quick_check`; the free space
//!    holds the copies of the live databases and the binary (review M7).
//! 3. When databases change: every writer is stopped
//!    ([`crate::deps::Services::stop_writers`]; refused when one cannot be),
//!    and the restore gate is closed (`nucleus_core::restore_gate`), so no
//!    `nucleus` command writes until the end (review H3).
//! 4. Each live database to change is copied into the rolled-back
//!    generation's `replaced-dbs/`, and the writes the restore loses are
//!    listed from that copy.
//! 5. The rollback target's binary becomes `supervisor/nucleus`, so a
//!    recovery runs the target's code.
//! 6. The journal (`txn.json`) is written.
//!
//! **The steps** ([`resume`]), each recorded in the journal and repeated by
//! a recovery after a crash (review H2):
//!
//! 1. (recovery only) the writers are stopped again;
//! 2. a new authorization epoch (`nucleus_core::authz_epoch::bump`);
//! 3. the target binary is moved into the fixed path;
//! 4. each database is restored or moved aside;
//! 5. every confirmation still open in `work.db` is closed (review H4);
//! 6. the restored queues are reconciled with the saved live copies
//!    ([`crate::reconcile`], review H5);
//! 7. `state.json`, the generation records and the window are updated, and
//!    generations beyond the limit are removed;
//! 8. the gate is opened, the journal removed, the writers started again
//!    and the resident services restarted.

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
    pub done: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RollbackTxn {
    pub target: u64,
    pub from: u64,
    pub chain: Vec<u64>,
    pub reason: String,
    pub window_id: Option<String>,
    pub steps: Vec<Step>,
    pub replaced_dir: Option<PathBuf>,
    pub lost: Vec<DbDiff>,
    /// The jobs stopped for the restore, started again at the end.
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
    let mut actions: Vec<DbAction> = Vec::new();
    let mut registered: BTreeMap<String, ()> = BTreeMap::new();
    for &g in chain {
        let rec = store::load_record(l, g)?;
        for db in rec.migrations.iter().flat_map(|m| m.keys()) {
            registered.insert(db.clone(), ());
        }
        if let Some(s) = &rec.snapshots {
            let dir = l.snapshot_dir(s.stored_with, g);
            let set = store::load_snapshot_set(&dir)
                .with_context(|| format!("the snapshots taken before generation {g} are missing"))?;
            for db in &set.databases {
                if !actions.iter().any(|a| a.db() == db.db) {
                    actions.push(DbAction::Restore { db: db.db.clone(), snapshot: dir.join(&db.file), ledger: db.ledger.clone() });
                }
            }
        }
        for db in &rec.absent_before {
            if !actions.iter().any(|a| a.db() == db) {
                actions.push(DbAction::Remove { db: db.clone() });
            }
        }
    }
    // Every database after the rollback must have a schema the target knows.
    let target_rec = store::load_record(l, target)?;
    if let Some(known) = &target_rec.migrations {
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

fn preflight(l: &Layout, deps: &Deps, p: &Plan) -> Result<()> {
    check_target(l, deps, p.target)?;
    let mut needed = 2 * std::fs::metadata(l.gen_bin(p.target))?.len();
    for a in &p.actions {
        if let DbAction::Restore { db, snapshot, .. } = a {
            snapshot::verify(snapshot).with_context(|| format!("the snapshot of {db}"))?;
        }
        needed += store::db_bytes(&l.root.join(a.db()));
    }
    store::require_space(&l.dir, needed, "the rollback (copies of the live databases and the binary)")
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
/// carries [`NotStarted`] changed nothing; any other error left the journal,
/// and the next supervisor, install or rollback completes it.
pub fn run(l: &Layout, cfg: &GenerationsConfig, deps: &Deps, req: &Request) -> Result<Report> {
    let p = plan(l, req.target, &req.chain).map_err(not_started)?;
    if !p.actions.is_empty() && !req.restore_allowed {
        return Err(not_started(anyhow!(
            "generation {} changed the schema of {}; a rollback restores their snapshots and needs the operator's approval",
            req.chain.last().copied().unwrap_or_default(),
            p.dbs().join(", ")
        )));
    }
    preflight(l, deps, &p).map_err(not_started)?;
    let from = *req.chain.last().ok_or_else(|| anyhow!("empty chain"))?;
    let id = format!("r-{}-{}", req.target, chrono::Utc::now().format("%Y%m%dT%H%M%S%.3fZ"));

    // Stop the writers and close the gate.
    let mut stopped = Vec::new();
    if !p.actions.is_empty() {
        stopped = deps.services.stop_writers(&l.installed_bin()).map_err(not_started)?;
        let gate = nucleus_core::restore_gate::Gate { txn: id.clone(), since: store::now(), reason: req.reason.clone() };
        if let Err(e) = nucleus_core::restore_gate::close(&l.root, &gate) {
            let _ = deps.services.start_writers(&stopped);
            return Err(not_started(e));
        }
    }
    let undo = |dir: Option<&PathBuf>| {
        if let Some(d) = dir {
            let _ = std::fs::remove_dir_all(d);
        }
        if !p.actions.is_empty() {
            let _ = nucleus_core::restore_gate::open(&l.root);
            let _ = deps.services.start_writers(&stopped);
        }
    };

    // Save the live databases and list the lost writes.
    let mut steps = Vec::new();
    let mut lost = Vec::new();
    let mut replaced_dir = None;
    if !p.actions.is_empty() {
        let dir = l.gen_dir(from).join("replaced-dbs").join(chrono::Utc::now().format("%Y%m%dT%H%M%S%.3fZ").to_string());
        let saved = (|| -> Result<()> {
            for a in &p.actions {
                let live = l.root.join(a.db());
                let saved = if live.exists() {
                    let to = dir.join(a.db());
                    backup::sqlite::snapshot(&live, &to).with_context(|| format!("saving the live {} before the restore", a.db()))?;
                    lost.push(diff_for(a, &to));
                    Some(to)
                } else {
                    None
                };
                steps.push(Step { action: a.clone(), saved, done: false });
            }
            Ok(())
        })();
        if let Err(e) = saved {
            undo(Some(&dir));
            return Err(not_started(e));
        }
        replaced_dir = Some(dir);
    }
    if let Err(e) = prepare_supervisor(l, req.target) {
        undo(replaced_dir.as_ref());
        return Err(not_started(e));
    }
    let mut r = RollbackTxn {
        target: req.target,
        from,
        chain: req.chain.clone(),
        reason: req.reason.clone(),
        window_id: req.window_id.clone(),
        steps,
        replaced_dir,
        lost,
        stopped: stopped.clone(),
        epoch: None,
        binary_done: false,
        confirmations_invalidated: None,
        reconciled: None,
        records_done: false,
    };
    let mut t = Txn { format: store::FORMAT, id, started_at: store::now(), settings: cfg.clone(), op: Op::Rollback(Box::new(r.clone())) };
    if let Err(e) = txn::save(l, &t) {
        undo(r.replaced_dir.as_ref());
        let _ = txn::finish(l);
        return Err(not_started(e));
    }
    resume(l, deps, &mut t, &mut r, true)
}

fn save(l: &Layout, t: &mut Txn, r: &RollbackTxn) -> Result<()> {
    t.op = Op::Rollback(Box::new(r.clone()));
    txn::save(l, t)
}

/// The steps of a rollback whose journal is written. `writers_stopped`: the
/// caller stopped them in this process; otherwise (recovery) they are
/// stopped first.
pub fn resume(l: &Layout, deps: &Deps, t: &mut Txn, r: &mut RollbackTxn, writers_stopped: bool) -> Result<Report> {
    let changes_dbs = !r.steps.is_empty();
    if changes_dbs {
        if !writers_stopped {
            let again = deps.services.stop_writers(&l.installed_bin()).context("stopping the writers to resume the restore")?;
            for s in again {
                if !r.stopped.contains(&s) {
                    r.stopped.push(s);
                }
            }
            save(l, t, r)?;
        }
        let gate = nucleus_core::restore_gate::Gate { txn: t.id.clone(), since: t.started_at.clone(), reason: r.reason.clone() };
        nucleus_core::restore_gate::close(&l.root, &gate)?;
        if r.epoch.is_none() {
            let e = nucleus_core::authz_epoch::bump(
                &l.root,
                &format!("restore of the snapshots taken before generation {} (rollback to {})", r.chain[0], r.target),
            )
            .context("starting a new authorization epoch")?;
            r.epoch = Some(e);
            save(l, t, r)?;
        }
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
                    reports.extend(reconcile::reconcile_db(db, &l.root.join(db), saved).with_context(|| format!("reconciling {db}"))?);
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
        r.records_done = true;
        save(l, t, r)?;
    }
    // Generations beyond the limit, now that no window protects the chain.
    let state = store::load_state(l)?;
    let window = store::read_json::<Window>(&l.window_path())?;
    let _ = crate::install::rotate(l, &state, window.as_ref());

    if changes_dbs {
        nucleus_core::restore_gate::open(&l.root)?;
    }
    txn::finish(l)?;

    let started = deps.services.start_writers(&r.stopped).map_err(|e| format!("{e:#}"));
    let restarted = deps.services.restart(&l.installed_bin()).map_err(|e| format!("{e:#}"));
    let restarted = match (started, restarted) {
        (Ok(mut a), Ok(b)) => {
            a.extend(b.into_iter().filter(|x| !r.stopped.contains(x)));
            Ok(a)
        }
        (Err(e), _) | (_, Err(e)) => Err(e),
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
