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
//! The store keeps a session from passing a token the guard did not issue.
//! The guard refuses commands that name the state folder (R2-M2), and it
//! writes the store only into a real folder of mode 700 owned by the user,
//! through a new file it creates itself (R2-M1). It does not stop a program
//! that writes the store file without naming it in the command; the write
//! sandbox (ADR-041 layer 2) is the layer that keeps programs out of that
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

/// Create the state folder when it is missing, then check it (review
/// finding R2-M1): it must be a real folder (not a symlink), owned by the
/// user that runs the guard, with mode 700. The guard never writes into a
/// folder that fails a check.
fn checked_dir(dir: &Path) -> Result<(), String> {
    use std::os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt};
    if std::fs::symlink_metadata(dir).is_err() {
        if let Some(parent) = dir.parent() {
            std::fs::DirBuilder::new()
                .recursive(true)
                .mode(0o700)
                .create(parent)
                .map_err(|e| format!("{}: {e}", parent.display()))?;
        }
        match std::fs::DirBuilder::new().mode(0o700).create(dir) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(e) => return Err(format!("{}: {e}", dir.display())),
        }
    }
    let m = std::fs::symlink_metadata(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    if m.file_type().is_symlink() {
        return Err(format!("{} is a symlink; the state folder must be a real folder", dir.display()));
    }
    if !m.is_dir() {
        return Err(format!("{} is not a folder", dir.display()));
    }
    // SAFETY: geteuid has no preconditions.
    let uid = unsafe { libc::geteuid() };
    if m.uid() != uid {
        return Err(format!("{} is not owned by the user that runs the guard", dir.display()));
    }
    if m.permissions().mode() & 0o7777 != 0o700 {
        return Err(format!(
            "{} has mode {:o}; the state folder must have mode 700",
            dir.display(),
            m.permissions().mode() & 0o7777
        ));
    }
    Ok(())
}

/// Open a file in the state folder without following a symlink.
fn open_nofollow(path: &Path, opts: &mut std::fs::OpenOptions) -> Result<std::fs::File, String> {
    use std::os::unix::fs::OpenOptionsExt;
    opts.custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(path)
        .map_err(|e| format!("{}: {e}", path.display()))
}

/// Read the store. A missing file is an empty store; a store that is not a
/// regular file or not valid JSON reads as empty (no token passes).
fn read_store(path: &Path) -> Store {
    let Ok(mut f) = open_nofollow(path, std::fs::OpenOptions::new().read(true)) else {
        return Store::default();
    };
    if !f.metadata().map(|m| m.is_file()).unwrap_or(false) {
        return Store::default();
    }
    let mut b = Vec::new();
    if f.read_to_end(&mut b).is_err() {
        return Store::default();
    }
    serde_json::from_slice(&b).unwrap_or_default()
}

/// Hold an exclusive lock on `<dir>/lock` while `f` runs.
fn locked<T>(dir: &Path, f: impl FnOnce(&mut Store) -> Result<T, String>) -> Result<T, String> {
    use std::os::unix::fs::OpenOptionsExt;
    use std::os::unix::io::AsRawFd;
    checked_dir(dir)?;
    let lock = open_nofollow(
        &dir.join("lock"),
        std::fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .mode(0o600),
    )?;
    // SAFETY: flock on a descriptor this function owns.
    if unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX) } != 0 {
        return Err(format!("cannot lock {}", dir.display()));
    }
    let path = dir.join("tokens.json");
    let mut store = read_store(&path);
    let t = now();
    // An entry issued in the future (a clock change, or a store written by
    // something else) is dropped: it would never expire (R2-M2).
    store
        .tokens
        .retain(|_, v| v.issued_at <= t && t - v.issued_at <= LIFETIME_SECS);
    let out = f(&mut store)?;
    let text = serde_json::to_vec(&store).map_err(|e| e.to_string())?;
    // A new file under a random name, created exclusively and never through
    // a symlink (R2-M1); then renamed over the store. rename(2) replaces a
    // symlink at the destination itself, not the file it points to.
    let tmp = dir.join(format!("tokens.json.{}.tmp", random_token()?));
    let written = open_nofollow(
        &tmp,
        std::fs::OpenOptions::new()
            .create_new(true)
            .write(true)
            .mode(0o600),
    )
    .and_then(|mut f| {
        std::io::Write::write_all(&mut f, &text)
            .and_then(|()| f.sync_all())
            .map_err(|e| format!("{}: {e}", tmp.display()))
    });
    if let Err(e) = written {
        let _ = std::fs::remove_file(&tmp);
        return Err(e);
    }
    if let Err(e) = std::fs::rename(&tmp, &path) {
        let _ = std::fs::remove_file(&tmp);
        return Err(format!("{}: {e}", path.display()));
    }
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
        let root = tempfile::tempdir().unwrap();
        let d = root.path().join("state");
        let d = d.as_path();
        let t = issue(d, "b1").unwrap();
        assert_eq!(t.len(), TOKEN_LEN);
        assert_eq!(consume(d, &t, "b2").unwrap(), Err(Rejected::Mismatch));
        assert_eq!(consume(d, &t, "b1").unwrap(), Ok(()));
        assert_eq!(consume(d, &t, "b1").unwrap(), Err(Rejected::Unknown));
        assert_eq!(consume(d, "0123456789abcdef", "b1").unwrap(), Err(Rejected::Unknown));
    }
}
