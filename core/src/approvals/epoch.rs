//! The authorization epoch as the approval store uses it (ADR-040, ADR-043
//! §4).
//!
//! There is one epoch marker, [`crate::authz_epoch`]
//! (`memory/authorization-epoch.json`). Every approval request records the
//! marker's random token; the store uses a grant only when its token equals
//! the current one, and closes a pending request from another epoch as
//! `revoked`. ADR-036 confirmations record the marker's counter and are
//! closed by the work pipeline when they were created before the epoch
//! started. A restore of database snapshots starts a new epoch
//! ([`crate::authz_epoch::bump`]) before it writes a database, so every
//! grant, request and confirmation from before the restore stops counting.
//!
//! A marker that does not verify fails closed until [`bump`]
//! (`nucleus approvals epoch bump`).

use anyhow::Result;
use std::path::Path;

/// Relative to the workspace root.
pub const EPOCH_PATH: &str = crate::authz_epoch::EPOCH_PATH;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Epoch {
    pub token: String,
    /// When the epoch started (RFC 3339, UTC, milliseconds).
    pub started_at: String,
}

impl From<crate::authz_epoch::Marker> for Epoch {
    fn from(m: crate::authz_epoch::Marker) -> Epoch {
        Epoch { token: m.token, started_at: m.started_at }
    }
}

/// The current epoch when the marker exists and verifies; never creates it.
pub fn existing(workspace_root: &Path) -> Option<Epoch> {
    crate::authz_epoch::existing(workspace_root).map(Epoch::from)
}

/// The current epoch; creates the marker (epoch 0) when it does not exist.
pub fn current(workspace_root: &Path) -> Result<Epoch> {
    Ok(crate::authz_epoch::marker(workspace_root)?.into())
}

/// Start a new epoch (the operator's `nucleus approvals epoch bump`).
pub fn bump(workspace_root: &Path) -> Result<Epoch> {
    Ok(crate::authz_epoch::bump_marker(workspace_root, "nucleus approvals epoch bump")?.into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn created_once_then_stable_and_bump_changes_it() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("memory")).unwrap();
        let a = current(dir.path()).unwrap();
        assert_eq!(a, current(dir.path()).unwrap());
        let b = bump(dir.path()).unwrap();
        assert_ne!(a.token, b.token);
        assert_eq!(b, current(dir.path()).unwrap());
        assert_eq!(crate::authz_epoch::current(dir.path()).unwrap(), 1, "one marker: the counter moved too");
    }

    #[test]
    fn a_damaged_marker_fails_closed() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("memory")).unwrap();
        std::fs::write(dir.path().join(EPOCH_PATH), "nonsense\n").unwrap();
        assert!(current(dir.path()).is_err());
        assert!(existing(dir.path()).is_none());
        // The operator's bump recovers.
        let e = bump(dir.path()).unwrap();
        assert_eq!(current(dir.path()).unwrap(), e);
    }
}
