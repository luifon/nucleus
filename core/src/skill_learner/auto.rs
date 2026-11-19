//! The lock and the target kinds of learned changes (ADR-042 §6, ADR-049
//! C10). The per-target automatic mode of ADR-042 §6.5 (the decision
//! streak, the proposal, `on`/`off`) was removed by ADR-049 C10: what
//! applies by itself is decided per change ([`super::apply`]).
//!
//! An applied change and a revert take [`lock`], and so does a retirement,
//! so a change is never written while its target is being reverted.

use anyhow::{Context, Result, bail};
use serde::Serialize;
use std::path::Path;

/// A held lock of the automatic edits (released on drop).
pub struct AutoLock {
    _file: std::fs::File,
}

/// Take the lock of the automatic edits (`memory/auto-edits.lock`). Not
/// reentrant: a holder must not take it again.
pub async fn lock(workspace_root: &Path) -> Result<AutoLock> {
    let path = workspace_root.join("memory").join("auto-edits.lock");
    tokio::task::spawn_blocking(move || {
        use std::os::fd::AsRawFd;
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let file = std::fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(&path)
            .with_context(|| format!("opening {}", path.display()))?;
        for _ in 0..600 {
            // SAFETY: flock on a descriptor this function owns.
            if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0 {
                return Ok(AutoLock { _file: file });
            }
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
        bail!("another process holds the automatic-edit lock")
    })
    .await?
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, ts_rs::TS)]
#[serde(rename_all = "lowercase")]
#[ts(export)]
pub enum TargetKind {
    Skill,
    Knowledge,
}

impl TargetKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Skill => "skill",
            Self::Knowledge => "knowledge",
        }
    }
    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "skill" => Some(Self::Skill),
            "knowledge" => Some(Self::Knowledge),
            _ => None,
        }
    }
}
