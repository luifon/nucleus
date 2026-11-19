//! The journal of the install or rollback in progress (`<dir>/txn.json`,
//! reviews H1 and H2).
//!
//! An install or a rollback changes several things that no single rename
//! covers: the fixed binary path, the databases, `state.json`,
//! `window.json`, the authorization epoch. Before the first of them changes,
//! the step list is written to `txn.json` and synced. Every step is
//! repeatable, and each completed step is recorded in the journal. If the
//! process stops in the middle (a crash, a reboot, a full disk), the next
//! window supervisor, install or rollback finds the journal and completes
//! it ([`recover`]) before it does anything else. The journal is removed as
//! the last step.
//!
//! The supervisor that resumes a journal runs from `supervisor/nucleus`,
//! which the install or the rollback set to the rollback target's binary
//! before writing the journal, so recovery never runs the candidate's code.
//!
//! The journal names the workspace root it belongs to. [`recover`] checks
//! the directory's owner and that root before any step, so a journal is
//! never completed against another workspace (review H1).

use crate::deps::Deps;
use crate::install::InstallTxn;
use crate::rollback::RollbackTxn;
use crate::store::{self, Layout};
use anyhow::{Context, Result, bail};
use nucleus_core::config::GenerationsConfig;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Txn {
    pub format: u32,
    /// The supervisor protocol the journal was written under. A journal of
    /// another protocol (an older one has no such field) is never changed
    /// or removed by this build: the binary that wrote it completes it
    /// (review r3 H1).
    pub protocol: u32,
    pub id: String,
    pub started_at: String,
    /// The workspace root (physical path) the transaction changes.
    pub root: std::path::PathBuf,
    /// The validated settings when the transaction started; recovery uses
    /// them, never a `nucleus.toml` that may have been broken since (M4).
    pub settings: GenerationsConfig,
    pub op: Op,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Op {
    Install(Box<InstallTxn>),
    Rollback(Box<RollbackTxn>),
}

pub fn load(l: &Layout) -> Result<Option<Txn>> {
    let t: Option<Txn> = store::read_versioned(&l.txn_path())?;
    if let Some(t) = &t {
        if t.format != store::FORMAT {
            bail!("{} has format {}, this build reads {}", l.txn_path().display(), t.format, store::FORMAT);
        }
    }
    Ok(t)
}

/// A new journal record for `l`'s workspace.
pub fn new(l: &Layout, id: String, settings: GenerationsConfig, op: Op) -> Txn {
    Txn { format: store::FORMAT, protocol: store::PROTOCOL, id, started_at: store::now(), root: nucleus_core::config::physical_path(&l.root), settings, op }
}

pub fn save(l: &Layout, t: &Txn) -> Result<()> {
    store::write_json(&l.txn_path(), t)
}

/// Remove the journal: the transaction is complete.
pub fn finish(l: &Layout) -> Result<()> {
    match std::fs::remove_file(l.txn_path()) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(e).with_context(|| format!("removing {}", l.txn_path().display())),
    }
    store::sync_dir(&l.dir)
}

/// What [`recover`] did.
#[derive(Debug)]
pub enum Recovered {
    /// No journal.
    Nothing,
    /// An interrupted install was completed: the candidate is installed and
    /// its window is open.
    InstallCompleted { generation: u64 },
    /// An interrupted install was undone: its binary had not been moved into
    /// place, and could not be, or it was interrupted while it prepared.
    /// The jobs it stopped run again.
    InstallAbandoned { generation: u64, why: String },
    /// An interrupted rollback was completed.
    RollbackCompleted(Box<crate::rollback::Report>, String),
    /// A rollback interrupted while it prepared (before anything that
    /// matters changed) was undone: the stopped jobs run again and the
    /// window decides again.
    RollbackNotStarted { reason: String },
    /// A completed rollback's stopped jobs were started again (an earlier
    /// start had failed).
    RollbackServicesStarted { target: u64, jobs: Vec<String> },
}

/// Complete the transaction in the journal, if any. The caller holds
/// `generations.lock`. An error leaves the journal in place for the next
/// attempt.
pub fn recover(l: &Layout, deps: &Deps) -> Result<Recovered> {
    store::check_owner(l)?;
    let Some(mut t) = load(l)? else { return Ok(Recovered::Nothing) };
    let root = nucleus_core::config::physical_path(&l.root);
    if nucleus_core::config::physical_path(&t.root) != root {
        bail!(
            "the journal {} belongs to the workspace {}, not {}: nothing was changed",
            l.txn_path().display(),
            t.root.display(),
            root.display()
        );
    }
    match t.op.clone() {
        // ADR-049 C1: the binary never moved; the install is undone and the
        // jobs it stopped run again.
        Op::Install(i) if i.phase == crate::install::InstallPhase::Preparing => {
            crate::install::abort_preparing(l, deps, &t.id, &i)
                .with_context(|| format!("undoing the interrupted install of generation {}", i.generation))?;
            Ok(Recovered::InstallAbandoned {
                generation: i.generation,
                why: "the install was interrupted before its binary moved; the jobs it stopped run again".into(),
            })
        }
        Op::Install(i) => match crate::install::resume(l, deps, &t, &i) {
            Ok(r) => {
                if l.txn_path().exists() {
                    bail!(
                        "generation {} is installed, but the jobs the install stopped could not all be started: {}",
                        i.generation,
                        r.started.err().unwrap_or_default()
                    );
                }
                Ok(Recovered::InstallCompleted { generation: i.generation })
            }
            Err(e) if e.downcast_ref::<crate::install::NotMoved>().is_some() => {
                let why = format!("{e:#}");
                crate::install::abandon(l, deps, &t.id, &i)?;
                Ok(Recovered::InstallAbandoned { generation: i.generation, why })
            }
            Err(e) => Err(e.context(format!("completing the interrupted install of generation {}", i.generation))),
        },
        Op::Rollback(r) if r.phase == crate::rollback::Phase::Preparing => {
            crate::rollback::abort_preparing(l, deps, &t.id, &r)
                .with_context(|| format!("undoing the interrupted preparation of the rollback to generation {}", r.target))?;
            Ok(Recovered::RollbackNotStarted { reason: r.reason.clone() })
        }
        Op::Rollback(r) => {
            let mut r = *r;
            let restarting = r.phase == crate::rollback::Phase::Restarting;
            let report = match crate::rollback::resume(l, deps, &mut t, &mut r, false) {
                Ok(report) => report,
                // Review r3 H2: the plan checked again under the writers
                // lock differed before anything changed; the preparation
                // was undone and the window decides again.
                Err(e) if e.downcast_ref::<crate::rollback::NotStarted>().is_some() => {
                    return Ok(Recovered::RollbackNotStarted { reason: format!("{}: {e:#}", r.reason) });
                }
                Err(e) => return Err(e.context(format!("completing the interrupted rollback to generation {}", r.target))),
            };
            if l.txn_path().exists() {
                bail!(
                    "the rollback to generation {} is complete, but the jobs it stopped could not all be started: {}",
                    r.target,
                    report.restarted.as_ref().err().cloned().unwrap_or_default()
                );
            }
            if restarting {
                return Ok(Recovered::RollbackServicesStarted { target: r.target, jobs: r.stopped.clone() });
            }
            Ok(Recovered::RollbackCompleted(Box::new(report), r.reason.clone()))
        }
    }
}
