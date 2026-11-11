//! The authorization epoch (ADR-043 §4).
//!
//! A restore of database snapshots brings back rows as they were when the
//! snapshot was taken, including approval grants that were consumed after
//! it and confirmations that were answered after it. Such rows must not be
//! usable again. The epoch is a counter outside every snapshotted database:
//! each restore increments it before it writes a database, and every grant
//! or confirmation records the epoch it was issued in. A grant whose epoch
//! is not the current one is refused (ADR-040 reads [`current`]; its
//! approval store does not exist yet).
//!
//! The counter lives in `memory/authorization-epoch.json`. It is never part
//! of a snapshot, so a restore cannot move it back. Writes are serialized
//! with an exclusive lock on `memory/authorization-epoch.lock` and replace
//! the file with a rename, so a reader sees the old or the new value, never
//! a partial file. A missing file is epoch 0.

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use std::io::Write;
use std::os::fd::AsRawFd;
use std::path::{Path, PathBuf};

pub const EPOCH_PATH: &str = "memory/authorization-epoch.json";
const LOCK_PATH: &str = "memory/authorization-epoch.lock";

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct EpochFile {
    pub epoch: u64,
    /// One entry per increment, oldest first.
    #[serde(default)]
    pub history: Vec<EpochChange>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct EpochChange {
    pub epoch: u64,
    /// Canonical timestamp ([`crate::timestamp::now`]).
    pub at: String,
    /// Why the epoch changed, e.g. "restore of generation 7's snapshots".
    pub reason: String,
}

fn epoch_path(workspace_root: &Path) -> PathBuf {
    workspace_root.join(EPOCH_PATH)
}

/// The full record. A missing file is epoch 0 with no history; an
/// unreadable or invalid file is an error, so a caller that checks a grant
/// fails closed.
pub fn read(workspace_root: &Path) -> Result<EpochFile> {
    let path = epoch_path(workspace_root);
    match std::fs::read_to_string(&path) {
        Ok(text) => serde_json::from_str(&text).with_context(|| format!("parsing {}", path.display())),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(EpochFile::default()),
        Err(e) => Err(e).with_context(|| format!("reading {}", path.display())),
    }
}

/// The current epoch.
pub fn current(workspace_root: &Path) -> Result<u64> {
    Ok(read(workspace_root)?.epoch)
}

/// True when a grant or confirmation issued in `issued_in` is still valid.
pub fn is_current(workspace_root: &Path, issued_in: u64) -> Result<bool> {
    Ok(current(workspace_root)? == issued_in)
}

/// Start a new epoch and return its number. Every grant and confirmation
/// issued before it is refused from now on.
pub fn bump(workspace_root: &Path, reason: &str) -> Result<u64> {
    let memory = workspace_root.join("memory");
    if !memory.is_dir() {
        bail!("{} is not a directory", memory.display());
    }
    let lock = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(workspace_root.join(LOCK_PATH))
        .context("opening the authorization epoch lock")?;
    // SAFETY: flock on a descriptor this function owns; released on drop.
    if unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX) } != 0 {
        return Err(std::io::Error::last_os_error()).context("locking the authorization epoch");
    }
    let mut file = read(workspace_root)?;
    file.epoch += 1;
    file.history.push(EpochChange { epoch: file.epoch, at: crate::timestamp::now(), reason: reason.to_string() });
    let path = epoch_path(workspace_root);
    let tmp = path.with_extension(format!("json.tmp.{}", std::process::id()));
    {
        let mut f = std::fs::File::create(&tmp).with_context(|| format!("creating {}", tmp.display()))?;
        f.write_all(serde_json::to_string_pretty(&file)?.as_bytes())?;
        f.sync_all()?;
    }
    std::fs::rename(&tmp, &path).with_context(|| format!("replacing {}", path.display()))?;
    std::fs::File::open(&memory)?.sync_all()?;
    drop(lock);
    Ok(file.epoch)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn missing_file_is_epoch_zero_and_bump_counts_up() {
        let t = tempfile::tempdir().unwrap();
        std::fs::create_dir(t.path().join("memory")).unwrap();
        assert_eq!(current(t.path()).unwrap(), 0);
        assert!(is_current(t.path(), 0).unwrap());
        assert_eq!(bump(t.path(), "restore one").unwrap(), 1);
        assert_eq!(bump(t.path(), "restore two").unwrap(), 2);
        assert!(!is_current(t.path(), 1).unwrap(), "a grant from an earlier epoch is refused");
        let f = read(t.path()).unwrap();
        assert_eq!(f.history.len(), 2);
        assert_eq!(f.history[1].reason, "restore two");
        let leftovers: Vec<_> = std::fs::read_dir(t.path().join("memory"))
            .unwrap()
            .filter_map(|e| e.ok())
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .filter(|n| n.contains(".tmp."))
            .collect();
        assert!(leftovers.is_empty(), "no temporary file is left: {leftovers:?}");
    }

    #[test]
    fn an_invalid_file_is_an_error_not_epoch_zero() {
        let t = tempfile::tempdir().unwrap();
        std::fs::create_dir(t.path().join("memory")).unwrap();
        std::fs::write(t.path().join(EPOCH_PATH), b"{not json").unwrap();
        assert!(current(t.path()).is_err());
        assert!(bump(t.path(), "x").is_err());
    }
}
