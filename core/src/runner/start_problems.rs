//! Standing start problems (review of the first real run, M5): a session
//! start that fails on a screen only the operator can clear (not logged in,
//! the login picker, the added-folder confirmation, a folder trust screen
//! Nucleus may not confirm or whose folder does not match) fails the same
//! way on every later start in that configuration folder until the
//! operator acts. Such a start is not retried, and each problem is one
//! record, keyed by (configuration folder, cause, folder), in
//! `memory/start-problems.json` of the instance. The first failure records
//! it ([`Observed::first`]: the caller sends its one notice); later ones
//! only count. The needs-you list shows one line per record
//! (`needs_you::sources::StartProblems`). The next start in that
//! configuration folder that passes the start screens for the same folder
//! (or any folder, for a login cause) clears it: observed behaviour, not a
//! read of Claude Code's own files.

use super::StartError;
use anyhow::Result;
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

/// The record file, under the instance's workspace root.
pub const FILE: &str = "memory/start-problems.json";

/// True for a start error that only the operator can clear: no retry.
pub fn standing(e: &StartError) -> bool {
    matches!(
        e,
        StartError::NotLoggedIn
            | StartError::LoginPicker
            | StartError::AddedFolderConfirmation
            | StartError::FolderTrustNotAllowed
            | StartError::TrustFolderMismatch
    )
}

/// The standing start error named `name` (a record's `cause`).
pub fn cause_of(name: &str) -> Option<StartError> {
    [
        StartError::NotLoggedIn,
        StartError::LoginPicker,
        StartError::AddedFolderConfirmation,
        StartError::FolderTrustNotAllowed,
        StartError::TrustFolderMismatch,
    ]
    .into_iter()
    .find(|e| e.name() == name)
}

/// True when `e`'s chain holds a standing start error.
pub fn is_standing(e: &anyhow::Error) -> bool {
    super::start_error(e).is_some_and(standing)
}

/// One standing problem.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Problem {
    /// The start error's name (`StartError::name`).
    pub cause: String,
    /// The Claude Code configuration folder of the failed start.
    pub config_dir: String,
    /// The folder the screen was about (the working folder, or the added
    /// folder); empty for a login cause.
    pub folder: String,
    pub first_at: String,
    pub last_at: String,
    /// Failed starts since the first.
    pub count: u64,
}

impl Problem {
    fn key(&self) -> (&str, &str, &str) {
        (&self.config_dir, &self.cause, &self.folder)
    }
}

/// Attached to the error of a start that failed on a standing problem:
/// `first` when this start recorded it (the one notice goes out).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Observed {
    pub first: bool,
}

impl std::fmt::Display for Observed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(if self.first {
            "a standing start problem, recorded now"
        } else {
            "a standing start problem, already recorded"
        })
    }
}

/// The [`Observed`] marker in `e`'s chain.
pub fn observed(e: &anyhow::Error) -> Option<Observed> {
    e.downcast_ref::<Observed>().copied()
}

/// What a start was about: its configuration folder, working folder and
/// added folders.
#[derive(Debug, Clone)]
pub struct StartPlace {
    pub config_dir: PathBuf,
    pub cwd: PathBuf,
    pub added: Vec<PathBuf>,
}

fn canon(p: &Path) -> String {
    std::fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf()).to_string_lossy().into_owned()
}

/// The folder a cause is about, for its key.
fn folder_of(e: &StartError, place: &StartPlace) -> String {
    match e {
        StartError::NotLoggedIn | StartError::LoginPicker => String::new(),
        StartError::AddedFolderConfirmation => place.added.last().map(|p| canon(p)).unwrap_or_else(|| canon(&place.cwd)),
        _ => canon(&place.cwd),
    }
}

/// Record the outcome of a start and return it: an error with a standing
/// cause gets the [`Observed`] marker (recorded, or counted); a success
/// clears the records it proves fixed. A failure of the record itself is
/// logged and never changes the start's own result.
pub fn observe<T>(root: &Path, place: &StartPlace, result: Result<T>) -> Result<T> {
    match result {
        Ok(v) => {
            if let Err(e) = clear(root, place) {
                tracing::warn!(err = %format!("{e:#}"), "start problems: clearing failed");
            }
            Ok(v)
        }
        Err(e) => {
            let Some(se) = super::start_error(&e).filter(|s| standing(s)).cloned() else { return Err(e) };
            match record(root, place, &se, &crate::timestamp::now()) {
                Ok(first) => Err(e.context(Observed { first })),
                Err(r) => {
                    tracing::warn!(err = %format!("{r:#}"), "start problems: recording failed");
                    Err(e.context(Observed { first: true }))
                }
            }
        }
    }
}

/// Record a standing failure; true when it is new.
pub fn record(root: &Path, place: &StartPlace, e: &StartError, now: &str) -> Result<bool> {
    let p = Problem {
        cause: e.name().to_string(),
        config_dir: canon(&place.config_dir),
        folder: folder_of(e, place),
        first_at: now.to_string(),
        last_at: now.to_string(),
        count: 1,
    };
    with_locked(root, |list| {
        if let Some(old) = list.iter_mut().find(|o| o.key() == p.key()) {
            old.last_at = p.last_at.clone();
            old.count += 1;
            return false;
        }
        list.push(p.clone());
        true
    })
}

/// Remove the records a passing start in `place` proves fixed: same
/// configuration folder, and a login cause, or the folder is the working
/// folder or an added folder of this start.
pub fn clear(root: &Path, place: &StartPlace) -> Result<()> {
    if !root.join(FILE).exists() {
        return Ok(());
    }
    let config = canon(&place.config_dir);
    let mut folders: Vec<String> = place.added.iter().map(|p| canon(p)).collect();
    folders.push(canon(&place.cwd));
    with_locked(root, |list| {
        list.retain(|p| !(p.config_dir == config && (p.folder.is_empty() || folders.contains(&p.folder))));
    })
}

/// Every record.
pub fn list(root: &Path) -> Result<Vec<Problem>> {
    match std::fs::read_to_string(root.join(FILE)) {
        Ok(t) if t.trim().is_empty() => Ok(Vec::new()),
        Ok(t) => Ok(serde_json::from_str(&t)?),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Vec::new()),
        Err(e) => Err(e.into()),
    }
}

fn with_locked<R>(root: &Path, f: impl FnOnce(&mut Vec<Problem>) -> R) -> Result<R> {
    use std::os::fd::AsRawFd;
    let path = root.join(FILE);
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let lock = std::fs::OpenOptions::new().create(true).truncate(false).write(true).open(path.with_extension("lock"))?;
    if unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX) } != 0 {
        anyhow::bail!("locking {}: {}", path.display(), std::io::Error::last_os_error());
    }
    let mut items = list(root).unwrap_or_default();
    let before = items.clone();
    let out = f(&mut items);
    if items != before {
        let tmp = path.with_extension("json.tmp");
        std::fs::write(&tmp, serde_json::to_string_pretty(&items)?)?;
        std::fs::rename(&tmp, &path)?;
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn place(t: &Path, cwd: &str) -> StartPlace {
        std::fs::create_dir_all(t.join(cwd)).unwrap();
        std::fs::create_dir_all(t.join("conf")).unwrap();
        StartPlace { config_dir: t.join("conf"), cwd: t.join(cwd), added: vec![] }
    }

    /// Review M5: a standing failure is one record however often it
    /// repeats (the first observation is the one that sends a notice), and
    /// the next start that passes in that place clears it.
    #[test]
    fn a_standing_problem_is_one_record_until_a_start_passes() {
        let t = tempfile::tempdir().unwrap();
        let root = t.path().join("ws");
        let ws = place(t.path(), "ws");
        let mut ws_added = ws.clone();
        ws_added.added = vec![t.path().join("ws/.nucleus")];
        std::fs::create_dir_all(t.path().join("ws/.nucleus")).unwrap();
        let fail = || -> Result<()> { Err(anyhow::Error::new(StartError::AddedFolderConfirmation).context("spawning")) };
        let e1 = observe(&root, &ws_added, fail()).unwrap_err();
        assert_eq!(observed(&e1), Some(Observed { first: true }));
        let e1 = e1.context("fire session for reminder #4");
        assert_eq!(observed(&e1), Some(Observed { first: true }), "found under a later context");
        assert!(is_standing(&e1));
        for _ in 0..3 {
            let e = observe(&root, &ws_added, fail()).unwrap_err();
            assert_eq!(observed(&e), Some(Observed { first: false }), "later fires send no notice");
            assert!(is_standing(&e));
        }
        let all = list(&root).unwrap();
        assert_eq!(all.len(), 1);
        assert_eq!((all[0].cause.as_str(), all[0].count), ("added-folder-confirmation", 4));
        // A passing start in another folder of the same configuration folder
        // does not clear it; one with the same added folder does.
        observe(&root, &place(t.path(), "other"), Ok(())).unwrap();
        assert_eq!(list(&root).unwrap().len(), 1);
        observe(&root, &ws_added, Ok(())).unwrap();
        assert!(list(&root).unwrap().is_empty());
        // A login cause is cleared by any passing start there.
        let e = observe(&root, &ws, Err::<(), _>(anyhow::Error::new(StartError::NotLoggedIn))).unwrap_err();
        assert_eq!(observed(&e), Some(Observed { first: true }));
        observe(&root, &place(t.path(), "other"), Ok(())).unwrap();
        assert!(list(&root).unwrap().is_empty());
        // A transient error is not standing and records nothing.
        let e = observe(&root, &ws, Err::<(), _>(anyhow::Error::new(StartError::NotReady { waited: std::time::Duration::from_secs(60) }))).unwrap_err();
        assert_eq!(observed(&e), None);
        assert!(!is_standing(&e));
        assert!(list(&root).unwrap().is_empty());
    }
}
