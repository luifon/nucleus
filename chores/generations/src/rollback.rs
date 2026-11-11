//! Installing an earlier generation again, with or without its database
//! snapshots (ADR-043 §3 point 3, §4, §5).
//!
//! Order of a rollback, with `generations.lock` held by the caller:
//!
//! 1. Plan: the target generation's file must match its recorded hash and
//!    pass the signature check; for each database that a generation of the
//!    chain changed, the snapshot taken before the FIRST such install is
//!    used (it holds the schema the target knows).
//! 2. Each live database to restore is first copied into the rolled-back
//!    generation's `replaced-dbs/`, and the writes it would lose are listed
//!    by comparing that copy with the snapshot.
//! 3. When anything is restored, a new authorization epoch starts
//!    (`nucleus_core::authz_epoch::bump`) before any database is written.
//! 4. The target binary is moved into the fixed path.
//! 5. The databases are restored, then every confirmation still open in
//!    `work.db` is invalidated (the restore brought back rows of the old
//!    epoch).
//! 6. `state.json` records the target as installed and known good; each
//!    rolled-back generation is marked.
//! 7. The services that keep a process of the binary are restarted.
//!
//! A crash between 4 and 6 leaves the target binary installed with the
//! state still naming the candidate; the next install or rollback
//! identifies the installed file by its hash, not by the state.

use crate::deps::Deps;
use crate::snapshot::{self, DbDiff};
use crate::store::{self, Layout};
use anyhow::{Context, Result, anyhow, bail};
use std::path::PathBuf;

#[derive(Debug, Clone)]
pub struct Request {
    pub target: u64,
    /// The generations to undo, oldest first.
    pub chain: Vec<u64>,
    pub reason: String,
    /// Restore the snapshots. When false and the chain changed a schema,
    /// the rollback is refused (`nucleus rollback` without approval).
    pub restore_allowed: bool,
}

#[derive(Debug, Clone)]
pub struct Plan {
    pub target: u64,
    pub chain: Vec<u64>,
    /// (database, snapshot file), one per database.
    pub restores: Vec<(String, PathBuf)>,
}

#[derive(Debug, Clone)]
pub struct Report {
    pub target: u64,
    pub from: u64,
    pub restored: Vec<String>,
    pub lost: Vec<DbDiff>,
    pub replaced_dir: Option<PathBuf>,
    pub epoch: Option<u64>,
    pub confirmations_invalidated: u64,
    pub restarted: Result<Vec<String>, String>,
}

/// What a rollback to `target` undoing `chain` would restore.
pub fn plan(l: &Layout, target: u64, chain: &[u64]) -> Result<Plan> {
    if chain.is_empty() {
        bail!("nothing to roll back: the chain is empty");
    }
    let mut restores: Vec<(String, PathBuf)> = Vec::new();
    for &g in chain {
        let rec = store::load_record(l, g)?;
        if let Some(s) = &rec.snapshots {
            let dir = l.snapshot_dir(s.stored_with, g);
            let set = store::load_snapshot_set(&dir)
                .with_context(|| format!("the snapshots taken before generation {g} are missing"))?;
            for db in &set.databases {
                if !restores.iter().any(|(d, _)| d == &db.db) {
                    restores.push((db.db.clone(), dir.join(&db.file)));
                }
            }
        }
    }
    for (db, file) in &restores {
        if !file.exists() {
            bail!("the snapshot of {db} is missing: {}", file.display());
        }
    }
    Ok(Plan { target, chain: chain.to_vec(), restores })
}

/// The writes a restore would lose, without changing anything. Each live
/// database is copied to a temporary file first, so the comparison reads
/// one consistent state.
pub fn preview_lost(l: &Layout, p: &Plan) -> Result<Vec<DbDiff>> {
    let tmp = tempfile::tempdir()?;
    let mut out = Vec::new();
    for (db, snap) in &p.restores {
        let live = l.root.join(db);
        if !live.exists() {
            continue;
        }
        let copy = tmp.path().join(db);
        backup::sqlite::snapshot(&live, &copy)?;
        out.push(snapshot::diff(db, &copy, snap)?);
    }
    Ok(out)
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

/// Perform the rollback. The caller holds `generations.lock`.
pub fn run(l: &Layout, deps: &Deps, req: &Request) -> Result<Report> {
    let p = plan(l, req.target, &req.chain)?;
    if !p.restores.is_empty() && !req.restore_allowed {
        bail!(
            "generation {} changed the schema of {}; a rollback restores their snapshots and needs the operator's approval",
            req.chain.last().copied().unwrap_or_default(),
            p.restores.iter().map(|(d, _)| d.as_str()).collect::<Vec<_>>().join(", ")
        );
    }
    check_target(l, deps, req.target)?;
    let from = *req.chain.last().ok_or_else(|| anyhow!("empty chain"))?;

    // 2. Save the live databases and list the lost writes.
    let mut lost = Vec::new();
    let mut replaced_dir = None;
    if !p.restores.is_empty() {
        let dir = l.gen_dir(from).join("replaced-dbs").join(chrono::Utc::now().format("%Y%m%dT%H%M%SZ").to_string());
        for (db, snap) in &p.restores {
            let live = l.root.join(db);
            if !live.exists() {
                continue;
            }
            let saved = dir.join(db);
            backup::sqlite::snapshot(&live, &saved).with_context(|| format!("saving the live {db} before the restore"))?;
            lost.push(snapshot::diff(db, &saved, snap)?);
        }
        replaced_dir = Some(dir);
    }

    // 3. New authorization epoch before any database is written.
    let epoch = if p.restores.is_empty() {
        None
    } else {
        Some(
            nucleus_core::authz_epoch::bump(
                &l.root,
                &format!("restore of the snapshots taken before generation {} (rollback to {})", req.chain[0], req.target),
            )
            .context("starting a new authorization epoch")?,
        )
    };

    // 4. The binary.
    store::replace_by_rename(&l.gen_bin(req.target), &l.installed_bin(), |tmp| deps.verifier.verify(tmp))?;

    // 5. The databases, then the confirmations they brought back.
    let mut restored = Vec::new();
    for (db, snap) in &p.restores {
        snapshot::restore(snap, &l.root.join(db)).with_context(|| format!("restoring {db}"))?;
        restored.push(db.clone());
    }
    let mut confirmations_invalidated = 0;
    if epoch.is_some() {
        let work_db = l.root.join(nucleus_core::work::WORK_DB_PATH);
        if work_db.exists() {
            let root = l.root.clone();
            confirmations_invalidated = crate::deps::run_async(async move {
                let pool = nucleus_core::db::open(&root.join(nucleus_core::work::WORK_DB_PATH)).await?;
                let n = nucleus_core::work::store::invalidate_open_confirmations(&pool).await?;
                pool.close().await;
                Ok(n)
            })
            .context("invalidating open confirmations after the restore")?;
        }
    }

    // 6. Records.
    let mut state = store::load_state(l)?;
    state.installed = Some(req.target);
    state.known_good = Some(req.target);
    store::write_json(&l.state_path(), &state)?;
    let now = store::now();
    for &g in &req.chain {
        let mut rec = store::load_record(l, g)?;
        rec.rolled_back_at = Some(now.clone());
        store::write_json(&l.gen_record(g), &rec)?;
    }

    // 7. Services.
    let restarted = deps.services.restart(&l.installed_bin()).map_err(|e| format!("{e:#}"));

    Ok(Report {
        target: req.target,
        from,
        restored,
        lost,
        replaced_dir,
        epoch,
        confirmations_invalidated,
        restarted,
    })
}

/// The lost writes as text lines, one per table.
pub fn describe_lost(lost: &[DbDiff]) -> String {
    let mut lines = Vec::new();
    for d in lost {
        if d.is_empty() {
            lines.push(format!("{}: no writes since the snapshot", d.db));
            continue;
        }
        for t in &d.tables {
            lines.push(format!("{} {}: {} added, {} changed, {} removed", d.db, t.table, t.added, t.changed, t.removed));
        }
    }
    lines.join("\n")
}
