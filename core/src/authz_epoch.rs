//! The authorization epoch (ADR-043 §4, ADR-040): one marker for every
//! grant and confirmation.
//!
//! A restore of database snapshots brings back rows as they were when the
//! snapshot was taken, including approval grants that were used after it
//! and confirmations that were answered after it. Such rows must not be
//! usable again. The epoch is a marker outside every snapshotted database:
//! each restore starts a new epoch before it writes a database, and every
//! ADR-040 request and every ADR-036 confirmation records the epoch it was
//! created in.
//!
//! The marker is `memory/authorization-epoch.json`, written only here:
//!
//! - `epoch`: a counter, one more at every new epoch. ADR-036
//!   confirmations store it (`work.db` `confirmations.epoch`), the rollback
//!   journal records it, `history` lists one entry per change.
//! - `token`: 64 random hex characters, new at every epoch. ADR-040 requests
//!   store it; a grant is used only in the epoch whose token it carries. A
//!   random value never repeats, even when the marker file itself came back
//!   from a backup.
//! - `started_at`: when the epoch started. Confirmations created before it
//!   are closed by the work pipeline.
//! - `mac`: HMAC-SHA256 under the approvals key
//!   ([`crate::approvals::seal`]) over the counter, the token and the start.
//!   A marker a session wrote (to bring back an earlier epoch's grants) does
//!   not verify, and every check fails closed until the next [`bump`].
//!
//! A missing file is epoch 0. [`current`] and [`existing`] never create it;
//! [`marker`] creates epoch 0 with a token on first use (an approval
//! request needs a token). It is never part of a snapshot, so a restore
//! cannot move it back. Writes are serialized with an exclusive lock on
//! `memory/authorization-epoch.lock` and replace the file with a rename, so
//! a reader sees the old or the new marker, never a partial file.
//!
//! [`bump`] is the one way to start an epoch: the rollback's restore (ADR-043
//! §3.3, §5) and `nucleus approvals epoch bump` both call it. It works on a
//! marker that does not verify or does not parse (that is how the operator
//! recovers one); the counter then continues from the larger of the last
//! readable value plus one and the current Unix time in seconds, so it does
//! not repeat a value an earlier marker had.

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use std::io::Write;
use std::os::fd::AsRawFd;
use std::path::{Path, PathBuf};

pub const EPOCH_PATH: &str = "memory/authorization-epoch.json";
pub const LOCK_PATH: &str = "memory/authorization-epoch.lock";
const DOMAIN: &str = "nucleus authorization epoch v2";

/// The file as stored.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct EpochFile {
    pub epoch: u64,
    #[serde(default)]
    pub token: String,
    #[serde(default)]
    pub started_at: String,
    #[serde(default)]
    pub mac: String,
    /// One entry per change, oldest first.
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

/// The current epoch: what a request or a confirmation records.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Marker {
    pub epoch: u64,
    pub token: String,
    pub started_at: String,
}

fn epoch_path(workspace_root: &Path) -> PathBuf {
    workspace_root.join(EPOCH_PATH)
}

fn mac_data(epoch: u64, token: &str, started_at: &str) -> String {
    format!("{epoch} {token} {started_at}")
}

fn valid_token(t: &str) -> bool {
    t.len() == 64 && t.chars().all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase())
}

/// The marker of a parsed file, when its MAC verifies.
fn verified(f: &EpochFile) -> Result<Marker> {
    if !valid_token(&f.token) || f.started_at.is_empty() {
        bail!("the authorization epoch has no valid token; run `nucleus approvals epoch bump`");
    }
    if !crate::approvals::seal::verify(DOMAIN, &mac_data(f.epoch, &f.token, &f.started_at), Some(&f.mac))? {
        bail!("the authorization epoch does not verify (it was not written by Nucleus); run `nucleus approvals epoch bump`");
    }
    Ok(Marker { epoch: f.epoch, token: f.token.clone(), started_at: f.started_at.clone() })
}

fn parse(path: &Path, text: &str) -> Result<EpochFile> {
    serde_json::from_str(text).with_context(|| format!("parsing {}", path.display()))
}

/// The full record, verified. A missing file is epoch 0 with no history; an
/// unreadable, invalid or unverified file is an error, so a caller that
/// checks a grant fails closed.
pub fn read(workspace_root: &Path) -> Result<EpochFile> {
    let path = epoch_path(workspace_root);
    match std::fs::read_to_string(&path) {
        Ok(text) => {
            let f = parse(&path, &text)?;
            verified(&f).with_context(|| path.display().to_string())?;
            Ok(f)
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(EpochFile::default()),
        Err(e) => Err(e).with_context(|| format!("reading {}", path.display())),
    }
}

/// The current epoch counter (0 before the first marker).
pub fn current(workspace_root: &Path) -> Result<u64> {
    Ok(read(workspace_root)?.epoch)
}

/// True when a confirmation issued in `issued_in` is still valid.
pub fn is_current(workspace_root: &Path, issued_in: u64) -> Result<bool> {
    Ok(current(workspace_root)? == issued_in)
}

/// The current marker when the file exists and verifies; never creates it.
pub fn existing(workspace_root: &Path) -> Option<Marker> {
    let path = epoch_path(workspace_root);
    let f = parse(&path, &std::fs::read_to_string(&path).ok()?).ok()?;
    verified(&f).ok()
}

/// The current marker; creates epoch 0 with a fresh token when the file does
/// not exist yet.
pub fn marker(workspace_root: &Path) -> Result<Marker> {
    let path = epoch_path(workspace_root);
    if path.exists() {
        let f = read(workspace_root)?;
        return verified(&f);
    }
    let _lock = lock(workspace_root)?;
    // Another process may have created it while this one waited.
    if path.exists() {
        return verified(&read(workspace_root)?);
    }
    let f = fresh(0, Vec::new())?;
    write(workspace_root, &f)?;
    verified(&f)
}

/// Start a new epoch and return its counter. Every grant and confirmation
/// issued before it is refused from now on.
pub fn bump(workspace_root: &Path, reason: &str) -> Result<u64> {
    Ok(bump_marker(workspace_root, reason)?.epoch)
}

/// [`bump`], returning the new marker.
pub fn bump_marker(workspace_root: &Path, reason: &str) -> Result<Marker> {
    let _lock = lock(workspace_root)?;
    let path = epoch_path(workspace_root);
    let (previous, mut history, note) = match std::fs::read_to_string(&path) {
        Ok(text) => match parse(&path, &text) {
            Ok(f) => {
                let note = verified(&f).err().map(|_| " (the earlier marker did not verify)");
                (Some(f.epoch), f.history, note)
            }
            Err(_) => (None, Vec::new(), Some(" (the earlier marker could not be read)")),
        },
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => (Some(0), Vec::new(), None),
        Err(e) => return Err(e).with_context(|| format!("reading {}", path.display())),
    };
    let unix = chrono::Utc::now().timestamp().max(0) as u64;
    let epoch = match (previous, note) {
        (Some(p), None) => p + 1,
        // A marker that cannot be trusted: its counter may be lower than an
        // earlier one, so continue above both it and the wall clock.
        (Some(p), Some(_)) => (p + 1).max(unix),
        (None, _) => unix.max(1),
    };
    let now = crate::timestamp::now();
    history.push(EpochChange { epoch, at: now, reason: format!("{reason}{}", note.unwrap_or("")) });
    let f = fresh(epoch, history)?;
    write(workspace_root, &f)?;
    verified(&f)
}

fn fresh(epoch: u64, history: Vec<EpochChange>) -> Result<EpochFile> {
    let token = crate::approvals::random_hex(32)?;
    let started_at = crate::timestamp::now();
    let mac = crate::approvals::seal::mac(DOMAIN, &mac_data(epoch, &token, &started_at))?;
    Ok(EpochFile { epoch, token, started_at, mac, history })
}

fn lock(workspace_root: &Path) -> Result<std::fs::File> {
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
    Ok(lock)
}

/// Replace the marker through a rename (the caller holds the lock).
fn write(workspace_root: &Path, f: &EpochFile) -> Result<()> {
    let path = epoch_path(workspace_root);
    let tmp = path.with_extension(format!("json.tmp.{}", std::process::id()));
    {
        let mut file = std::fs::File::create(&tmp).with_context(|| format!("creating {}", tmp.display()))?;
        file.write_all(serde_json::to_string_pretty(f)?.as_bytes())?;
        file.sync_all()?;
    }
    std::fs::rename(&tmp, &path).with_context(|| format!("replacing {}", path.display()))?;
    std::fs::File::open(workspace_root.join("memory"))?.sync_all()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ws() -> tempfile::TempDir {
        let t = tempfile::tempdir().unwrap();
        std::fs::create_dir(t.path().join("memory")).unwrap();
        t
    }

    #[test]
    fn missing_file_is_epoch_zero_and_bump_counts_up() {
        let t = ws();
        assert_eq!(current(t.path()).unwrap(), 0);
        assert!(existing(t.path()).is_none());
        assert!(!t.path().join(EPOCH_PATH).exists(), "reading the counter does not create the marker");
        assert!(is_current(t.path(), 0).unwrap());
        assert_eq!(bump(t.path(), "restore one").unwrap(), 1);
        assert_eq!(bump(t.path(), "restore two").unwrap(), 2);
        assert!(!is_current(t.path(), 1).unwrap(), "a confirmation from an earlier epoch is refused");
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
    fn the_first_marker_is_epoch_zero_and_every_bump_gets_a_new_token() {
        let t = ws();
        let a = marker(t.path()).unwrap();
        assert_eq!(a.epoch, 0);
        assert_eq!(marker(t.path()).unwrap(), a, "stable until a bump");
        assert_eq!(existing(t.path()).unwrap(), a);
        let b = bump_marker(t.path(), "restore").unwrap();
        assert_eq!(b.epoch, 1);
        assert_ne!(a.token, b.token);
        // A restored copy of the old marker verifies (it was written by
        // Nucleus), and the bump after it gives a token never seen before.
        let old = std::fs::read_to_string(t.path().join(EPOCH_PATH)).unwrap();
        bump(t.path(), "x").unwrap();
        std::fs::write(t.path().join(EPOCH_PATH), &old).unwrap();
        assert_eq!(marker(t.path()).unwrap(), b);
        let c = bump_marker(t.path(), "restore again").unwrap();
        assert!(c.token != a.token && c.token != b.token);
    }

    #[test]
    fn an_invalid_or_forged_file_fails_closed_until_a_bump() {
        let t = ws();
        std::fs::write(t.path().join(EPOCH_PATH), b"{not json").unwrap();
        assert!(current(t.path()).is_err());
        assert!(marker(t.path()).is_err());
        assert!(existing(t.path()).is_none());
        // The bump recovers, above the wall clock: no earlier counter can
        // come back.
        let e = bump(t.path(), "operator recovery").unwrap();
        assert!(e >= 1_700_000_000, "{e}");
        assert!(read(t.path()).unwrap().history[0].reason.contains("could not be read"));

        // A marker written without the key: a counter and token chosen by
        // a session.
        let forged = EpochFile {
            epoch: 3,
            token: "a".repeat(64),
            started_at: "2026-01-01T00:00:00.000Z".into(),
            mac: "0".repeat(64),
            history: vec![],
        };
        std::fs::write(t.path().join(EPOCH_PATH), serde_json::to_string(&forged).unwrap()).unwrap();
        assert!(current(t.path()).is_err());
        assert!(marker(t.path()).is_err());
        let e = bump(t.path(), "recover").unwrap();
        assert!(e > 3 && current(t.path()).unwrap() == e);
        assert!(read(t.path()).unwrap().history.last().unwrap().reason.contains("did not verify"));
    }
}
