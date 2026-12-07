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
//!    These are the plan's `considered` actions. A live database proved
//!    unchanged for the target (ledger, unfinished Rust steps and schema,
//!    reviews r2 H4, r3 H3) is left in place. Every snapshot's ledger, and
//!    the ledger of every database left in place, must hold only versions
//!    the target knows; otherwise the plan is refused, never a later
//!    snapshot used instead.
//! 2. Preflight: the target's file matches its hash and passes the
//!    signature check; every snapshot passes `quick_check`; every file
//!    system has the space the rollback writes there (review M2).
//! 3. When the plan has any considered action, the rollback is quiesced
//!    (review r3 H2): the writer jobs that are loaded are listed, and the
//!    journal is written with that list (phase `preparing`) before any of
//!    them is stopped (review H2). A chain with no snapshot and no created
//!    database goes straight to applying (binary only).
//!
//! **Preparing**; a failure undoes it ([`abort_preparing`]: gate opened,
//! copies removed, the listed jobs started) and returns [`NotStarted`]. A
//! crash here is undone the same way by the next recovery:
//!
//! 1. the listed jobs are stopped; the restore gate is closed and the
//!    writers lock taken exclusively, so every process that has a database
//!    of the workspace open has exited, whatever started it; one admitted
//!    earlier exits at its next transaction (review H3); one that stays
//!    idle or hangs is stopped with SIGTERM, then SIGKILL, and named in the
//!    alert (review r3 M2);
//! 2. the plan is made again, with nothing running (review r3 H2);
//! 3. the space reserve is released and the space checked again;
//! 4. each live database to change is copied into the rolled-back
//!    generation's `replaced-dbs/`, and the writes the restore loses are
//!    listed from that copy;
//! 5. the reconciliation runs on a temporary copy of each snapshot against
//!    the saved copy (review H5), so a rule that cannot run on these
//!    layouts stops the rollback before anything changes;
//! 6. the target's binary becomes `supervisor/nucleus`.
//!
//! **Applying** ([`resume`]), each step recorded in the journal and repeated
//! by a recovery after a crash:
//!
//! 1. (recovery only) jobs loaded meanwhile (a reboot) are added to the
//!    journal, every listed job is stopped again, and the writers lock is
//!    taken again;
//! 2. while nothing has changed yet, the plan is made again and compared
//!    with the journal's steps, immediately before the binary moves; a
//!    difference undoes the preparation (review r3 H2);
//! 3. a new authorization epoch (`nucleus_core::authz_epoch::bump`), when
//!    a database changes;
//! 4. the target binary is moved into the fixed path;
//! 5. each database is restored or moved aside;
//! 6. every confirmation still open in `work.db` is closed;
//! 7. the restored queues are reconciled with the saved live copies
//!    ([`crate::reconcile`]);
//! 8. `state.json`, the generation records and the window are updated, the
//!    space reserve is dropped, and generations beyond the limit removed;
//! 9. the gate is opened and the writers lock released.
//!
//! **Restarting**: the listed jobs are started and the resident services
//! restarted. The journal is removed only once every listed job is loaded
//! again; until then every recovery tries again (review H2).

use crate::deps::Deps;
use crate::reconcile::{self, TableReport};
use crate::snapshot::{self, DbDiff};
use crate::store::{self, Layout};
use crate::txn::{self, Op, Txn};
use crate::window::Status;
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
#[serde(deny_unknown_fields)]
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
    /// What the rollback does now.
    pub actions: Vec<DbAction>,
    /// Every action the chain's records allow (the earliest snapshot or the
    /// removal of each database a generation of the chain changed or
    /// created), before the databases proved unchanged are left out. While
    /// a writer can still run, any of them can become needed (review r3
    /// H2): a rollback with any of them stops the writers and plans again
    /// under the writers lock, and the reserve covers all of them (M1).
    pub considered: Vec<DbAction>,
}

impl Plan {
    pub fn dbs(&self) -> Vec<String> {
        self.actions.iter().map(|a| a.db().to_string()).collect()
    }
}

/// One step of the journal.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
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
#[serde(deny_unknown_fields)]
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
    /// The rollback stops the writers and holds the gate and the writers
    /// lock until its records are written: the chain allows a database
    /// action, so a writer could change what is needed (review r3 H2).
    pub quiesced: bool,
    /// Writers that kept a database open past the wait and were stopped
    /// with a signal (review r3 M2), for the alert.
    pub terminated: Vec<String>,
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
    pub terminated: Vec<String>,
    pub restarted: Result<Vec<String>, String>,
}

/// What a rollback to `target` undoing `chain` would do to the databases.
///
/// A database is left in place only when it is proved unchanged for the
/// target (reviews r2 H4, r3 H3): its ledger holds only versions the target
/// knows; no Rust migration step of a version the target does not know
/// started on it without being recorded (`schema_migration_attempts`); and,
/// when its ledger is still the snapshot's, its schema is the snapshot's
/// ([`crate::schema::fingerprint`]), so a structure change without its
/// ledger row is seen even without an attempt row. The answer holds only while no writer
/// runs; [`run`] plans again under the writers lock.
pub fn plan(l: &Layout, target: u64, chain: &[u64]) -> Result<Plan> {
    if chain.is_empty() {
        bail!("nothing to roll back: the chain is empty");
    }
    let target_rec = store::load_record(l, target)?;
    let known = target_rec.migrations.clone();
    let unchanged = |a: &DbAction| -> bool {
        let Some(known) = &known else { return false };
        let live = l.root.join(a.db());
        let have = known.get(a.db()).cloned().unwrap_or_default();
        let Ok(ledger) = crate::schema::ledger_of(&live) else { return false };
        if !ledger.iter().all(|v| have.contains(v)) {
            return false;
        }
        let Ok(attempts) = crate::schema::attempts_of(&live) else { return false };
        if attempts.iter().any(|v| !have.contains(v)) {
            return false;
        }
        match a {
            // The ledger did not move since the snapshot, so the structure
            // must not have either: a step that changed it without its
            // ledger row (an interrupted Rust migration) shows here. When
            // the ledger moved, it moved only by versions the target knows
            // (checked above), and an unknown Rust step leaves its attempt
            // row.
            DbAction::Restore { snapshot, ledger: then, .. } if *then == ledger => {
                match (crate::schema::fingerprint_of(&live), crate::schema::fingerprint_of(snapshot)) {
                    (Ok(now), Ok(was)) => now == was,
                    _ => false,
                }
            }
            DbAction::Restore { .. } | DbAction::Remove { .. } => true,
        }
    };
    let mut decided: Vec<String> = Vec::new();
    let mut actions: Vec<DbAction> = Vec::new();
    let mut considered: Vec<DbAction> = Vec::new();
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
            considered.push(a.clone());
            let live = l.root.join(a.db());
            match &a {
                // Nothing to move aside.
                DbAction::Remove { .. } if !live.exists() => {}
                _ if live.exists() && unchanged(&a) => {}
                _ => actions.push(a),
            }
        }
    }
    // Every database after the rollback must have a schema the target knows.
    if let Some(known) = &known {
        let check = |db: &str, versions: &[i64], what: &str| -> Result<()> {
            let have = known.get(db).cloned().unwrap_or_default();
            let unknown: Vec<i64> = versions.iter().copied().filter(|v| !have.contains(v)).collect();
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
                let attempts = crate::schema::attempts_of(&live).with_context(|| format!("reading the migration attempts of {db}"))?;
                check(db, &attempts, "the unfinished migration steps")?;
            }
        }
    }
    Ok(Plan { target, chain: chain.to_vec(), actions, considered })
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

/// One database in a space budget: a restore with the snapshot's size, or
/// a removal.
#[derive(Debug, Clone)]
pub struct BudgetItem {
    pub db: String,
    pub restore_bytes: Option<u64>,
}

impl BudgetItem {
    pub fn of(a: &DbAction) -> Self {
        match a {
            DbAction::Restore { db, snapshot, .. } => {
                BudgetItem { db: db.clone(), restore_bytes: Some(std::fs::metadata(snapshot).map(|m| m.len()).unwrap_or(0)) }
            }
            DbAction::Remove { db } => BudgetItem { db: db.clone(), restore_bytes: None },
        }
    }
}

/// The bytes a rollback writes, per file system (review M2): the
/// temporary copy of the binary beside the fixed path and beside
/// `supervisor/nucleus`; the saved copy of each live database (and, on
/// another file system, the copy that moves it aside); for each restore,
/// the snapshot's pages written into the live database's journal or WAL
/// plus its growth, and the temporary copy the reconciliation check uses.
pub fn budget(l: &Layout, target: u64, from: u64, actions: &[DbAction]) -> Result<store::SpaceBudget> {
    let bin = std::fs::metadata(l.gen_bin(target))?.len();
    budget_items(l, bin, from, &actions.iter().map(BudgetItem::of).collect::<Vec<_>>())
}

/// [`budget`] from sizes: also for an install that computes the reserve
/// before its own snapshots exist (review r3 M1).
pub fn budget_items(l: &Layout, target_bin_bytes: u64, from: u64, items: &[BudgetItem]) -> Result<store::SpaceBudget> {
    let mut b = store::SpaceBudget::default();
    b.add(&l.installed_bin(), target_bin_bytes)?;
    b.add(&l.supervisor_bin(), target_bin_bytes)?;
    let replaced = l.gen_dir(from).join("replaced-dbs");
    for it in items {
        let live = l.root.join(&it.db);
        let live_b = store::db_bytes(&live);
        b.add(&replaced, live_b)?;
        match it.restore_bytes {
            Some(snap) => {
                b.add(&live, snap + snap.saturating_sub(live_b))?;
                b.add(&l.dir, snap)?;
            }
            None => {
                if store::device_of(&live)? != store::device_of(&replaced)? {
                    b.add(&replaced, live_b)?;
                }
            }
        }
    }
    Ok(b)
}

/// The reserve an open window needs: a rollback of the whole chain with
/// every action its records allow, at the sizes of the snapshots (review r3
/// M1: the earliest snapshot of a database that shrank since is the one
/// restored).
pub fn reserve_for(l: &Layout, target: u64, chain: &[u64]) -> Result<store::SpaceBudget> {
    let p = plan(l, target, chain)?;
    budget(l, target, *chain.last().ok_or_else(|| anyhow!("empty chain"))?, &p.considered)
}

fn preflight(l: &Layout, deps: &Deps, actions: &[DbAction], target: u64, from: u64) -> Result<()> {
    check_target(l, deps, target)?;
    verify_snapshots(actions)?;
    // The reserve allocated at the install is freed before the writes.
    budget(l, target, from, actions)?
        .check("the rollback (copies of the live databases, the restores and the binary)", &store::reserve_credit(l))
}

fn verify_snapshots(actions: &[DbAction]) -> Result<()> {
    for a in actions {
        if let DbAction::Restore { db, snapshot, .. } = a {
            snapshot::verify(snapshot).with_context(|| format!("the snapshot of {db}"))?;
        }
    }
    Ok(())
}

/// The supervisor protocol generation `g`'s binary speaks (`generations
/// protocol`); `None` for a build from before ADR-043 or one that does not
/// answer.
pub fn protocol_of(l: &Layout, g: u64) -> Option<u32> {
    crate::deps::run_with_timeout(&l.gen_bin(g), &["generations".into(), "protocol".into()], &l.root, std::time::Duration::from_secs(10))
        .ok()
        .filter(|o| o.ok)
        .and_then(|o| o.stdout.trim().parse().ok())
}

/// The protocol a rollback to `target` writes its journal and the window
/// under (fix round H5): this build's, or the target's previous protocol,
/// whose rollback journal and window have the same format, so that the
/// target, which completes an interrupted rollback, reads them.
pub fn journal_protocol(l: &Layout, target: u64) -> u32 {
    match protocol_of(l, target) {
        Some(p) if [store::PREVIOUS_PROTOCOL, store::AUTOMATIC_ROLLBACK_PROTOCOL].contains(&p) => p,
        _ => store::PROTOCOL,
    }
}

/// The binary that completes an interrupted rollback (`supervisor/nucleus`):
/// the target's, when it reads the journal (its protocol is this build's or
/// the journal was written under its protocol); otherwise (a target from
/// before ADR-043, which reads no journal) the binary of generation `from`,
/// which wrote the journal, until the journal is removed.
fn completing_generation(l: &Layout, t_protocol: u32, r: &RollbackTxn) -> u64 {
    match protocol_of(l, r.target) {
        Some(p) if p == store::PROTOCOL || p == t_protocol => r.target,
        _ => r.from,
    }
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
    refuse_unapproved(req, &p.actions).map_err(not_started)?;
    let from = *req.chain.last().ok_or_else(|| anyhow!("empty chain"))?;
    preflight(l, deps, &p.actions, req.target, from).map_err(not_started)?;
    let id = format!("r-{}-{}", req.target, chrono::Utc::now().format("%Y%m%dT%H%M%S%.3fZ"));
    // Review r3 H2: when the chain allows any database action, the plan
    // above may change until no writer runs. The rollback then stops the
    // writers, closes the gate, takes the writers lock and plans again,
    // and keeps all three until its records are written. Only a chain
    // with no snapshot and no created database is binary-only from here.
    let quiesced = !p.considered.is_empty();
    // The jobs to stop, in the journal before the first is stopped.
    let writers = if quiesced { deps.services.writers(&l.installed_bin()).map_err(not_started)? } else { Vec::new() };
    let mut r = RollbackTxn {
        target: req.target,
        from,
        chain: req.chain.clone(),
        reason: req.reason.clone(),
        window_id: req.window_id.clone(),
        phase: if quiesced { Phase::Preparing } else { Phase::Applying },
        steps: steps_of(&p.actions),
        replaced_dir: None,
        lost: Vec::new(),
        stopped: writers,
        quiesced,
        terminated: Vec::new(),
        epoch: None,
        binary_done: false,
        confirmations_invalidated: None,
        reconciled: None,
        records_done: false,
    };
    let mut t = txn::new(l, id, cfg.clone(), Op::Rollback(Box::new(r.clone())));
    t.protocol = journal_protocol(l, req.target);
    if t.protocol != store::PROTOCOL {
        // The older supervisor may resume this journal before the rollback
        // updates window.json. Give it a readable closed window first.
        if let Some(mut w) = store::load_window(l).map_err(not_started)?.filter(|w| w.protocol != t.protocol) {
            if w.is_open() {
                return Err(not_started(anyhow!("an older supervisor cannot take over this open check window")));
            }
            w.protocol = t.protocol;
            store::write_json(&l.window_path(), &w).map_err(not_started)?;
        }
    }
    if !quiesced {
        prepare_supervisor(l, completing_generation(l, t.protocol, &r)).map_err(not_started)?;
    }
    txn::save(l, &t).map_err(not_started)?;
    if quiesced {
        if let Err(e) = prepare(l, cfg, deps, req, &p.actions, &mut t, &mut r) {
            return match abort_preparing(l, deps, &t.id, &r) {
                Ok(()) => Err(not_started(e)),
                Err(undo) => Err(e.context(format!(
                    "undoing the preparation failed ({undo:#}); the journal keeps the jobs to start, and the next recovery starts them"
                ))),
            };
        }
    }
    resume(l, deps, &mut t, &mut r, true)
}

fn steps_of(actions: &[DbAction]) -> Vec<Step> {
    actions.iter().map(|a| Step { action: a.clone(), saved: None, saved_at: None, done: false }).collect()
}

/// `nucleus rollback` without approval may not restore snapshots.
fn refuse_unapproved(req: &Request, actions: &[DbAction]) -> Result<()> {
    if !actions.is_empty() && !req.restore_allowed {
        bail!(
            "generation {} changed the schema of {}; a rollback restores their snapshots and needs the operator's approval",
            req.chain.last().copied().unwrap_or_default(),
            actions.iter().map(|a| a.db()).collect::<Vec<_>>().join(", ")
        );
    }
    Ok(())
}

/// Stop the listed jobs, close the gate and take the writers lock, waiting
/// for every other writer (and stopping one that stays, review r3 M2).
fn quiesce(l: &Layout, deps: &Deps, t: &Txn, r: &mut RollbackTxn, timeout: std::time::Duration) -> Result<()> {
    deps.services.stop_writers(&r.stopped).context("stopping the writer jobs")?;
    let gate = nucleus_core::restore_gate::Gate { kind: None, exempt: Vec::new(), txn: t.id.clone(), since: t.started_at.clone(), reason: r.reason.clone() };
    let got = nucleus_core::restore_gate::acquire_exclusive(&l.root, &gate, timeout)?;
    for w in got.terminated {
        let w = w.to_string();
        if !r.terminated.contains(&w) {
            r.terminated.push(w);
        }
    }
    Ok(())
}

/// The preparing phase: writers stopped, gate closed, writers lock held,
/// the plan made again with nothing running (review r3 H2), live databases
/// saved, reconciliation checked on copies.
fn prepare(l: &Layout, cfg: &GenerationsConfig, deps: &Deps, req: &Request, provisional: &[DbAction], t: &mut Txn, r: &mut RollbackTxn) -> Result<()> {
    quiesce(l, deps, t, r, cfg.writer_stop()?)?;
    save(l, t, r)?;
    let p = plan(l, r.target, &r.chain).context("planning the rollback again with the writers stopped")?;
    refuse_unapproved(req, &p.actions)?;
    let added: Vec<DbAction> = p.actions.iter().filter(|a| !provisional.contains(a)).cloned().collect();
    verify_snapshots(&added)?;
    r.steps = steps_of(&p.actions);
    save(l, t, r)?;
    store::release_reserve(l)?;
    let actions: Vec<DbAction> = r.steps.iter().map(|s| s.action.clone()).collect();
    budget(l, r.target, r.from, &actions)?.check("the rollback, with the writers stopped", &BTreeMap::new())?;

    if !r.steps.is_empty() {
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
    }
    prepare_supervisor(l, completing_generation(l, t.protocol, r))?;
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
pub fn abort_preparing(l: &Layout, deps: &Deps, txn: &str, r: &RollbackTxn) -> Result<()> {
    // Only this rollback's gate: a gate of another transaction, and the
    // ADR-047 move fence, stay (review H1).
    nucleus_core::restore_gate::open_if_own(&l.root, txn)?;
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
        if r.quiesced {
            if !in_process {
                // Jobs launchd loaded meanwhile (a reboot) join the list
                // before they are stopped.
                let now = deps.services.writers(&l.installed_bin()).context("listing the writer jobs to resume the rollback")?;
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
            }
            let timeout = t.settings.writer_stop()?;
            if in_process {
                let gate = nucleus_core::restore_gate::Gate { kind: None, exempt: Vec::new(), txn: t.id.clone(), since: t.started_at.clone(), reason: r.reason.clone() };
                nucleus_core::restore_gate::acquire_exclusive(&l.root, &gate, timeout)?;
            } else {
                quiesce(l, deps, t, r, timeout).context("stopping the writers to resume the rollback")?;
                save(l, t, r)?;
            }
            // Review r3 H2: the plan is checked again under the lock,
            // immediately before the binary moves, while nothing has
            // changed yet. A difference (a process that wrote without the
            // writers lock) undoes the preparation instead of installing
            // the target over a schema it does not know.
            let untouched = r.epoch.is_none() && !r.binary_done && r.steps.iter().all(|s| !s.done);
            if untouched {
                let now = plan(l, r.target, &r.chain).map(|p| p.actions);
                let planned: Vec<DbAction> = r.steps.iter().map(|s| s.action.clone()).collect();
                let why = match now {
                    Ok(a) if a == planned => None,
                    Ok(a) => Some(format!(
                        "the databases changed while the writers lock was held (planned {:?}, now {:?})",
                        planned.iter().map(|x| x.db()).collect::<Vec<_>>(),
                        a.iter().map(|x| x.db()).collect::<Vec<_>>()
                    )),
                    Err(e) => Some(format!("planning again before the binary moves failed: {e:#}")),
                };
                if let Some(why) = why {
                    abort_preparing(l, deps, &t.id, r).with_context(|| format!("{why}; undoing the preparation failed"))?;
                    return Err(not_started(anyhow!("{why}; nothing was changed")));
                }
            }
            if changes_dbs && r.epoch.is_none() {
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
            // ADR-049 S5 fix round M4: on a node that may not write the
            // shared databases, a rollback restores only per-machine stores;
            // the shared ones come from the primary's next clone.
            if left_to_clone(&l.root, &live) {
                tracing::info!(db = %r.steps[i].action.db(), "rollback: a shared database is left to the clone on this worker");
                r.steps[i].done = true;
                save(l, t, r)?;
                continue;
            }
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
                // Keep unmatched rows in the existing loss report so the
                // older rollback supervisor can still read this journal.
                r.lost.extend(reports.iter().filter_map(|report| {
                    report.unmatched_note().map(|note| DbDiff {
                        db: report.db.clone(),
                        tables: Vec::new(),
                        note: Some(note),
                    })
                }));
                for report in &mut reports {
                    report.unmatched.clear();
                }
                reports.retain(|report| !report.is_empty());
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
                if let Some(mut w) = store::load_window(l)? {
                    if &w.id == id && (w.is_open() || w.checks_failed()) {
                        w.close(Status::RolledBack, chrono::Utc::now().timestamp(), r.reason.clone());
                        w.protocol = t.protocol;
                        store::write_json(&l.window_path(), &w)?;
                        store::append_line(&l.windows_log(), &serde_json::to_string(&w)?)?;
                    }
                }
            }
            // Fix round H4: the window file in the form the target reads
            // (a closed window of an install without one included).
            if let Some(mut w) = store::load_window(l)? {
                if w.protocol != t.protocol {
                    w.protocol = t.protocol;
                    store::write_json(&l.window_path(), &w)?;
                }
            }
            store::drop_reserve(l)?;
            r.records_done = true;
            save(l, t, r)?;
        }
        // Generations beyond the limit, now that no window protects the chain.
        let state = store::load_state(l)?;
        let window = store::load_window(l)?;
        let _ = crate::install::rotate(l, &state, window.as_ref());

        if r.quiesced {
            nucleus_core::restore_gate::open(&l.root, &t.id)?;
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
        terminated: r.terminated.clone(),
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

/// ADR-049 S5 fix round M4: whether a rollback leaves the database at
/// `live` to the clone: a shared database on a node that may not write the
/// shared databases.
pub fn left_to_clone(root: &std::path::Path, live: &std::path::Path) -> bool {
    nucleus_core::swarm::shared::is_shared(live) && nucleus_core::swarm::role::shared_writes(root).is_err()
}

#[cfg(test)]
mod left_to_clone_tests {
    /// On a worker a shared database is left to the clone and a per-machine
    /// one is restored; with the swarm off everything is restored.
    #[test]
    fn a_worker_restores_only_per_machine_stores() {
        let d = tempfile::tempdir().unwrap();
        let root = d.path();
        std::fs::create_dir_all(root.join("memory")).unwrap();
        std::fs::write(root.join("nucleus.toml"), "[swarm]\nenabled = false\n").unwrap();
        assert!(!super::left_to_clone(root, &root.join("memory/tasks.db")));
        let d = tempfile::tempdir().unwrap();
        let root = d.path();
        std::fs::create_dir_all(root.join("memory")).unwrap();
        // The swarm on with no stored answer: not the writer.
        std::fs::write(root.join("nucleus.toml"), "[swarm]\nenabled = true\ndecider_key = \"\"\n[nodes]\nname = \"node-w\"\n").unwrap();
        assert!(super::left_to_clone(root, &root.join("memory/tasks.db")));
        assert!(!super::left_to_clone(root, &root.join("memory/backup_offsite.db")));
    }
}
