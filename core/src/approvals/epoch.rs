//! The authorization epoch (ADR-043 §4).
//!
//! No epoch marker existed before ADR-040; this module defines it. The epoch
//! is a random token in the plain file `memory/authorization-epoch` (one
//! line: `<64 hex characters> <RFC 3339 time it started>`). It is not a
//! database, so ADR-043's snapshots of `memory/*.db` never contain it.
//!
//! Every approval request records the epoch it was created in. The store
//! uses a grant only when its epoch equals the current one, and closes a
//! pending request from another epoch. ADR-036 confirmations created before
//! the epoch started are closed by the work pipeline.
//!
//! [`bump`] starts a new epoch with a fresh random token: it is what a
//! restore of database snapshots calls (ADR-043 §3.3 and §5), after the
//! databases are back and before any queued work resumes. Because the token
//! is random, a bump never yields an earlier epoch's value, even when the
//! marker file itself came back from a backup.
//!
//! A missing file starts a new epoch (first use), which can only invalidate.
//!
//! The line carries a MAC under the approvals key (`<token> <start> <mac>`,
//! [`super::seal`]): a marker a session wrote back (an earlier token, to
//! bring back that epoch's grants) does not verify and fails closed until
//! the operator bumps it (review H3).

use anyhow::{bail, Context, Result};
use std::io::Write;
use std::path::{Path, PathBuf};

/// Relative to the workspace root.
pub const EPOCH_PATH: &str = "memory/authorization-epoch";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Epoch {
    pub token: String,
    /// When the epoch started (RFC 3339, UTC, milliseconds).
    pub started_at: String,
}

fn path(workspace_root: &Path) -> PathBuf {
    workspace_root.join(EPOCH_PATH)
}

const DOMAIN: &str = "nucleus approvals epoch v1";

fn line(e: &Epoch) -> Result<String> {
    Ok(format!("{} {} {}\n", e.token, e.started_at, super::seal::mac(DOMAIN, &format!("{} {}", e.token, e.started_at))?))
}

fn parse(text: &str) -> Option<Epoch> {
    let mut it = text.split_whitespace();
    let token = it.next()?;
    let started_at = it.next()?;
    let mac = it.next();
    if token.len() != 64 || !token.chars().all(|c| c.is_ascii_hexdigit()) {
        return None;
    }
    let token = token.to_ascii_lowercase();
    if !super::seal::verify(DOMAIN, &format!("{token} {started_at}"), mac).ok()? {
        return None;
    }
    Some(Epoch { token, started_at: started_at.to_string() })
}

fn fresh() -> Result<Epoch> {
    Ok(Epoch { token: super::random_hex(32)?, started_at: crate::timestamp::now() })
}

/// The current epoch when the marker exists; never creates it.
pub fn existing(workspace_root: &Path) -> Option<Epoch> {
    parse(&std::fs::read_to_string(path(workspace_root)).ok()?)
}

/// The current epoch; creates it when the file does not exist yet.
pub fn current(workspace_root: &Path) -> Result<Epoch> {
    let p = path(workspace_root);
    match std::fs::read_to_string(&p) {
        Ok(text) => match parse(&text) {
            Some(e) => Ok(e),
            None => bail!("{} is not a valid authorization epoch; run `nucleus approvals epoch bump`", p.display()),
        },
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            let e = fresh()?;
            // Two processes creating it at once: the first file wins.
            match std::fs::OpenOptions::new().write(true).create_new(true).open(&p) {
                Ok(mut f) => {
                    f.write_all(line(&e)?.as_bytes())?;
                    f.sync_all()?;
                    Ok(e)
                }
                Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {
                    let text = std::fs::read_to_string(&p)?;
                    parse(&text).with_context(|| format!("{} is not a valid authorization epoch", p.display()))
                }
                Err(err) => Err(err).with_context(|| format!("creating {}", p.display())),
            }
        }
        Err(e) => Err(e).with_context(|| format!("reading {}", p.display())),
    }
}

/// Start a new epoch (ADR-043 §4). Written to a temporary file and renamed
/// over the marker, so a reader sees the old or the new epoch, never a part.
pub fn bump(workspace_root: &Path) -> Result<Epoch> {
    let p = path(workspace_root);
    let e = fresh()?;
    let tmp = p.with_extension(format!("tmp-{}", std::process::id()));
    {
        let mut f = std::fs::File::create(&tmp).with_context(|| format!("creating {}", tmp.display()))?;
        f.write_all(line(&e)?.as_bytes())?;
        f.sync_all()?;
    }
    std::fs::rename(&tmp, &p).with_context(|| format!("replacing {}", p.display()))?;
    Ok(e)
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
        // A restored old marker followed by the bump a restore runs: a new
        // token again, never the restored one.
        std::fs::write(dir.path().join(EPOCH_PATH), line(&a).unwrap()).unwrap();
        assert_eq!(current(dir.path()).unwrap(), a);
        let c = bump(dir.path()).unwrap();
        assert!(c.token != a.token && c.token != b.token);
    }

    #[test]
    fn a_damaged_marker_fails_closed() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("memory")).unwrap();
        std::fs::write(dir.path().join(EPOCH_PATH), "nonsense\n").unwrap();
        assert!(current(dir.path()).is_err());
        // A marker written without the key (review H3).
        std::fs::write(dir.path().join(EPOCH_PATH), format!("{} 2026-01-01T00:00:00.000Z\n", "a".repeat(64))).unwrap();
        assert!(current(dir.path()).is_err());
        assert!(existing(dir.path()).is_none());
    }
}
