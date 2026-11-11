//! The restore gate (ADR-043 §4).
//!
//! While a rollback restores database snapshots, nothing may write to the
//! databases: a write made during the restore is either overwritten without
//! appearing in the lost-writes list, or it lands in a half-restored state.
//! The rollback stops the launchd jobs first; the gate covers every other
//! way the binary can start while the restore runs: a job started by
//! launchd after a reboot before the restore resumed, a `nucleus` command
//! run by the WhatsApp bot or by a task worker, a terminal.
//!
//! The gate is the file `memory/restore-in-progress.json`. The rollback
//! writes it (synced) after the writers are stopped and before the first
//! database is changed, and removes it only after the restored databases are
//! reconciled and every open confirmation is closed. While it exists the
//! `nucleus` binary refuses every command except the ones the rollback and
//! the window need ([`EXEMPT`]).

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::io::Write;
use std::path::{Path, PathBuf};

pub const GATE_PATH: &str = "memory/restore-in-progress.json";

/// Commands that run while the gate is closed: the generations commands
/// (the rollback and its recovery), the checks of a build, and help.
pub const EXEMPT: &[&str] =
    &["generations", "rollback", "self-test", "schema-versions", "--version", "-V", "version", "-h", "--help", "help"];

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Gate {
    /// The rollback transaction that holds the gate.
    pub txn: String,
    pub since: String,
    pub reason: String,
}

pub fn path(workspace_root: &Path) -> PathBuf {
    workspace_root.join(GATE_PATH)
}

/// Close the gate. Written to a temporary file, synced and renamed.
pub fn close(workspace_root: &Path, gate: &Gate) -> Result<()> {
    let path = path(workspace_root);
    let dir = path.parent().context("gate path has no parent")?;
    let tmp = dir.join(format!(".restore-in-progress.json.tmp.{}", std::process::id()));
    {
        let mut f = std::fs::File::create(&tmp).with_context(|| format!("creating {}", tmp.display()))?;
        f.write_all(serde_json::to_string_pretty(gate)?.as_bytes())?;
        f.sync_all()?;
    }
    std::fs::rename(&tmp, &path).with_context(|| format!("writing {}", path.display()))?;
    std::fs::File::open(dir).and_then(|d| d.sync_all()).with_context(|| format!("syncing {}", dir.display()))
}

/// Open the gate again. A missing file is already open.
pub fn open(workspace_root: &Path) -> Result<()> {
    let path = path(workspace_root);
    match std::fs::remove_file(&path) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e).with_context(|| format!("removing {}", path.display())),
    }
    let dir = path.parent().context("gate path has no parent")?;
    std::fs::File::open(dir).and_then(|d| d.sync_all()).with_context(|| format!("syncing {}", dir.display()))
}

/// The closed gate, if any. A file that cannot be read or parsed counts as
/// closed (fail closed), with its error as the reason.
pub fn closed(workspace_root: &Path) -> Option<Gate> {
    let path = path(workspace_root);
    match std::fs::read_to_string(&path) {
        Ok(text) => Some(serde_json::from_str(&text).unwrap_or_else(|e| Gate {
            txn: "unknown".into(),
            since: String::new(),
            reason: format!("{} cannot be parsed: {e}", path.display()),
        })),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) => Some(Gate { txn: "unknown".into(), since: String::new(), reason: format!("{} cannot be read: {e}", path.display()) }),
    }
}

/// The workspace roots a process of the binary may write to: the checkout
/// whose `target/release/nucleus` it runs (every launchd job), and
/// `NUCLEUS_WORKSPACE_ROOT` when set.
pub fn roots_of_this_process() -> Vec<PathBuf> {
    let mut out = Vec::new();
    if let Ok(exe) = std::env::current_exe() {
        let exe = std::fs::canonicalize(&exe).unwrap_or(exe);
        if let Some(root) = exe.parent().filter(|p| p.ends_with("target/release")).and_then(|p| p.parent()).and_then(|p| p.parent()) {
            out.push(root.to_path_buf());
        }
    }
    if let Ok(r) = std::env::var("NUCLEUS_WORKSPACE_ROOT") {
        let r = PathBuf::from(r);
        if !out.contains(&r) {
            out.push(r);
        }
    }
    out
}

/// Refuse `command` while a restore holds the gate in any of `roots`.
pub fn check(command: &str, roots: &[PathBuf]) -> Result<()> {
    if EXEMPT.contains(&command) {
        return Ok(());
    }
    for root in roots {
        if let Some(g) = closed(root) {
            anyhow::bail!(
                "a database restore is in progress in {} (rollback {}, since {}: {}); `nucleus {command}` does not run until it ends",
                root.display(),
                g.txn,
                g.since,
                g.reason
            );
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_closed_gate_refuses_writers_and_lets_the_rollback_run() {
        let t = tempfile::tempdir().unwrap();
        std::fs::create_dir(t.path().join("memory")).unwrap();
        let roots = vec![t.path().to_path_buf()];
        assert!(check("reminders", &roots).is_ok());
        close(t.path(), &Gate { txn: "r-1".into(), since: "now".into(), reason: "restore".into() }).unwrap();
        let e = check("reminders", &roots).unwrap_err();
        assert!(format!("{e}").contains("restore is in progress"), "{e}");
        assert!(check("tasks", &roots).is_err());
        assert!(check("generations", &roots).is_ok());
        assert!(check("rollback", &roots).is_ok());
        std::fs::write(path(t.path()), "{broken").unwrap();
        assert!(check("work", &roots).is_err(), "an unreadable gate counts as closed");
        open(t.path()).unwrap();
        assert!(check("reminders", &roots).is_ok());
        open(t.path()).unwrap();
    }
}
