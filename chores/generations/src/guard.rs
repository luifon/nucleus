//! The guard of an install (ADR-049 C1 fix round H1).
//!
//! Before an install stops any job, it starts this guard from its own
//! binary as a detached process (its own session, so a closed terminal or a
//! signal to the installer's process group does not reach it). The guard
//! watches the installer's process by pid and start time. While the
//! installer runs, the guard only reads the journal: when the journal has
//! left the `preparing` phase, belongs to another transaction, or is gone,
//! the guard exits without acting. When the installer has ended while the
//! journal is still `preparing` (kill -9, a crash, a closed terminal that
//! ended it before it could act), the guard takes `generations.lock` (the
//! lock every install, rollback and supervisor pass takes, so it never acts
//! at the same time as a `generations` command), reads the journal again,
//! and undoes the install exactly as a recovery does
//! ([`crate::install::abort_preparing`]): generation N and its snapshots
//! removed, the install gate opened, the stopped jobs started, the journal
//! removed. The undo can run twice: a second run finds no journal, or
//! repeats steps that are already done.
//!
//! When the guard itself is ended first, the journal stays; the next
//! `generations` command of a build of supervisor protocol 4 completes it
//! (`txn::recover`, run at the start of every install, rollback and
//! supervisor pass).

use crate::deps::Deps;
use crate::install::InstallPhase;
use crate::store::{self, Layout};
use crate::txn::{self, Op};
use anyhow::{Context, Result};
use nucleus_core::restore_gate::GateProc;
use std::time::Duration;

/// What the guard did.
#[derive(Debug, PartialEq, Eq)]
pub enum Outcome {
    /// The journal left the preparing phase or is gone: nothing to do.
    Passed,
    /// The installer ended while preparing; the guard undid the install.
    Undone,
}

/// Watch the installer `installer` of the install journal `txn`, reading
/// every `poll`; act as described in the module documentation.
pub fn run(l: &Layout, deps: &Deps, txn_id: &str, installer: &GateProc, poll: Duration) -> Result<Outcome> {
    loop {
        if !preparing(l, txn_id) {
            return Ok(Outcome::Passed);
        }
        if !installer.alive() {
            break;
        }
        std::thread::sleep(poll);
    }
    let _lock = store::FileLock::acquire(&l.lock_path())?;
    let Some(t) = txn::load(l)? else { return Ok(Outcome::Passed) };
    match &t.op {
        Op::Install(i) if t.id == txn_id && i.phase == InstallPhase::Preparing => {
            crate::install::abort_preparing(l, deps, &t.id, i)
                .with_context(|| format!("undoing the install of generation {} after its installer ended", i.generation))?;
            deps.alerter.alert(
                &format!("{txn_id}:guard"),
                &format!(
                    "⚠️ The install of generation {} ended before it finished preparing; it was undone and the stopped jobs run again. Nothing was installed.",
                    i.generation
                ),
            );
            Ok(Outcome::Undone)
        }
        _ => Ok(Outcome::Passed),
    }
}

/// The journal is this install's and still preparing. A journal that cannot
/// be read counts as preparing, so the guard keeps watching.
fn preparing(l: &Layout, txn_id: &str) -> bool {
    match txn::load(l) {
        Ok(Some(t)) => t.id == txn_id && matches!(&t.op, Op::Install(i) if i.phase == InstallPhase::Preparing),
        Ok(None) => false,
        Err(_) => true,
    }
}
