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

use crate::deps::Deps;
use crate::install::InstallTxn;
use crate::rollback::RollbackTxn;
use crate::store::{self, Layout};
use anyhow::{Context, Result, bail};
use nucleus_core::config::GenerationsConfig;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Txn {
    pub format: u32,
    pub id: String,
    pub started_at: String,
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
    let t: Option<Txn> = store::read_json(&l.txn_path())?;
    if let Some(t) = &t {
        if t.format != store::FORMAT {
            bail!("{} has format {}, this build reads {}", l.txn_path().display(), t.format, store::FORMAT);
        }
    }
    Ok(t)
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
    /// place, and could not be.
    InstallAbandoned { generation: u64, why: String },
    /// An interrupted rollback was completed.
    RollbackCompleted(Box<crate::rollback::Report>, String),
}

/// Complete the transaction in the journal, if any. The caller holds
/// `generations.lock`. An error leaves the journal in place for the next
/// attempt.
pub fn recover(l: &Layout, deps: &Deps) -> Result<Recovered> {
    let Some(mut t) = load(l)? else { return Ok(Recovered::Nothing) };
    match t.op.clone() {
        Op::Install(i) => match crate::install::resume(l, deps, &t, &i) {
            Ok(_) => Ok(Recovered::InstallCompleted { generation: i.generation }),
            Err(e) if e.downcast_ref::<crate::install::NotMoved>().is_some() => {
                let why = format!("{e:#}");
                crate::install::abandon(l, &i)?;
                Ok(Recovered::InstallAbandoned { generation: i.generation, why })
            }
            Err(e) => Err(e.context(format!("completing the interrupted install of generation {}", i.generation))),
        },
        Op::Rollback(r) => {
            let mut r = *r;
            let report = crate::rollback::resume(l, deps, &mut t, &mut r, false)
                .with_context(|| format!("completing the interrupted rollback to generation {}", r.target))?;
            Ok(Recovered::RollbackCompleted(Box::new(report), r.reason.clone()))
        }
    }
}
