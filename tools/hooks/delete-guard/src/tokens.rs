//! Tokens for the second attempt (review findings M1 and M3).
//!
//! A token is 16 random hex digits read from the operating system's random
//! source. It cannot be computed from the command. The guard stores each
//! token it issues with what it was issued for: the session id of the hook
//! input, the working folder, the command (without the token comment) and the
//! hash of the list. A token passes once, within `LIFETIME`, and only for the
//! same session, folder, command and list; the list is computed again when
//! the token is used. The store is a JSON file in the user's state folder,
//! changed under an exclusive lock and replaced through a rename.
//!
//! The store keeps a session from passing a token the guard did not issue. It
//! does not stop a process that writes the store file itself; the write
//! sandbox (ADR-041 layer 2) is the layer that keeps sessions out of that
//! folder.

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

pub const LIFETIME_SECS: u64 = 600;
pub const TOKEN_LEN: usize = 16;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
struct Issued {
    issued_at: u64,
    /// SHA-256 over session, folder, command and manifest hash.
    binding: String,
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct Store {
    tokens: BTreeMap<String, Issued>,
}

/// The state folder: `$NUCLEUS_DELETE_GUARD_STATE`, else
/// `$XDG_STATE_HOME/nucleus/delete-guard`, else
/// `~/.local/state/nucleus/delete-guard`.
pub fn default_dir(home: &Path) -> PathBuf {
    if let Some(p) = std::env::var_os("NUCLEUS_DELETE_GUARD_STATE").filter(|p| !p.is_empty()) {
        return PathBuf::from(p);
    }
    if let Some(x) = std::env::var_os("XDG_STATE_HOME").filter(|p| !p.is_empty()) {
        return PathBuf::from(x).join("nucleus/delete-guard");
    }
    home.join(".local/state/nucleus/delete-guard")
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

pub fn binding(session: &str, cwd: &Path, command: &str, manifest_hash: &str) -> String {
    let mut h = Sha256::new();
    for p in [
        "delete-guard token v2",
        session,
        &cwd.to_string_lossy(),
        command,
        manifest_hash,
    ] {
        h.update(p.as_bytes());
        h.update([0u8]);
    }
    h.finalize().iter().map(|b| format!("{b:02x}")).collect()
}

fn random_token() -> Result<String, String> {
    let mut f = std::fs::File::open("/dev/urandom").map_err(|e| format!("/dev/urandom: {e}"))?;
    let mut b = [0u8; TOKEN_LEN / 2];
    f.read_exact(&mut b).map_err(|e| format!("/dev/urandom: {e}"))?;
    Ok(b.iter().map(|x| format!("{x:02x}")).collect())
}

/// Hold an exclusive lock on `<dir>/lock` while `f` runs.
fn locked<T>(dir: &Path, f: impl FnOnce(&mut Store) -> Result<T, String>) -> Result<T, String> {
    use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
    use std::os::unix::io::AsRawFd;
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(dir)
        .map_err(|e| format!("{}: {e}", dir.display()))?;
    let lock = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .mode(0o600)
        .open(dir.join("lock"))
        .map_err(|e| format!("{}: {e}", dir.join("lock").display()))?;
    // SAFETY: flock on a descriptor this function owns.
    if unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX) } != 0 {
        return Err(format!("cannot lock {}", dir.display()));
    }
    let path = dir.join("tokens.json");
    let mut store: Store = match std::fs::read(&path) {
        Ok(b) => serde_json::from_slice(&b).unwrap_or_default(),
        Err(_) => Store::default(),
    };
    let t = now();
    store
        .tokens
        .retain(|_, v| t.saturating_sub(v.issued_at) <= LIFETIME_SECS);
    let out = f(&mut store)?;
    let tmp = dir.join(format!("tokens.json.{}", std::process::id()));
    let text = serde_json::to_vec(&store).map_err(|e| e.to_string())?;
    std::fs::OpenOptions::new()
        .create(true)
        .truncate(true)
        .write(true)
        .mode(0o600)
        .open(&tmp)
        .and_then(|mut f| std::io::Write::write_all(&mut f, &text))
        .map_err(|e| format!("{}: {e}", tmp.display()))?;
    std::fs::rename(&tmp, &path).map_err(|e| format!("{}: {e}", path.display()))?;
    drop(lock);
    Ok(out)
}

/// Issue a new token for this binding.
pub fn issue(dir: &Path, binding: &str) -> Result<String, String> {
    let token = random_token()?;
    let b = binding.to_string();
    let tk = token.clone();
    locked(dir, move |s| {
        s.tokens.insert(
            tk,
            Issued {
                issued_at: now(),
                binding: b,
            },
        );
        Ok(())
    })?;
    Ok(token)
}

/// Why a given token does not pass.
#[derive(Debug, PartialEq, Eq)]
pub enum Rejected {
    /// Not issued, already used, or older than the lifetime.
    Unknown,
    /// Issued for another session, folder, command or list.
    Mismatch,
}

/// Use a token: passes once when it was issued for this binding.
pub fn consume(dir: &Path, token: &str, binding: &str) -> Result<Result<(), Rejected>, String> {
    let token = token.to_string();
    let binding = binding.to_string();
    locked(dir, move |s| {
        Ok(match s.tokens.get(&token) {
            None => Err(Rejected::Unknown),
            Some(i) if i.binding != binding => Err(Rejected::Mismatch),
            Some(_) => {
                s.tokens.remove(&token);
                Ok(())
            }
        })
    })
}

/// Make every stored token `secs` seconds older (tests of the lifetime).
#[cfg(test)]
pub fn age_all(dir: &Path, secs: u64) {
    let path = dir.join("tokens.json");
    let mut store: Store = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    for v in store.tokens.values_mut() {
        v.issued_at = v.issued_at.saturating_sub(secs);
    }
    std::fs::write(&path, serde_json::to_vec(&store).unwrap()).unwrap();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn issue_and_consume_once() {
        let d = tempfile::tempdir().unwrap();
        let t = issue(d.path(), "b1").unwrap();
        assert_eq!(t.len(), TOKEN_LEN);
        assert_eq!(consume(d.path(), &t, "b2").unwrap(), Err(Rejected::Mismatch));
        assert_eq!(consume(d.path(), &t, "b1").unwrap(), Ok(()));
        assert_eq!(consume(d.path(), &t, "b1").unwrap(), Err(Rejected::Unknown));
        assert_eq!(consume(d.path(), "0123456789abcdef", "b1").unwrap(), Err(Rejected::Unknown));
    }
}
