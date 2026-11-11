//! Replace a settings file only if it still holds what the writer read
//! (`nucleus sandbox replace-file`, used by
//! `tools/sandbox/install-sandbox-settings.sh`).
//!
//! A checksum followed by a rename cannot detect an edit made between the
//! two. This module exchanges the new file and the target in one system call
//! (`renamex_np(RENAME_SWAP)` on macOS, `renameat2(RENAME_EXCHANGE)` on
//! Linux) and then hashes what it displaced: that is exactly the content the
//! target held at the instant of the exchange. When it is not the expected
//! content, a second exchange puts it back and the call fails. A target that
//! must not exist yet is created with `RENAME_EXCL` / `RENAME_NOREPLACE`,
//! which fails when another writer created it first.
//!
//! The limit: an editor that writes into the target in place during the
//! microseconds between the two exchanges of a refused attempt writes into
//! the new file, which the second exchange moves away; it is kept at the
//! temporary path, not lost silently, and the call reports it. Cooperating
//! Nucleus installers also hold the shared lock
//! (`tools/lib/settings-lock.sh`).

use anyhow::{Context, Result, bail};
use std::ffi::CString;
use std::os::unix::ffi::OsStrExt;
use std::path::Path;

/// What the target must hold for the replacement to happen.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Expect {
    /// The target does not exist.
    Absent,
    /// The target's content has this SHA-256 (lowercase hex).
    Sha256(String),
}

/// The outcome of [`replace`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    /// `new` is now the target. With [`Expect::Sha256`] the previous content
    /// is at `backup`.
    Replaced,
    /// The target changed (or appeared) since it was read; nothing was
    /// replaced and `new` is still at its own path.
    Changed,
}

fn cstr(p: &Path) -> Result<CString> {
    CString::new(p.as_os_str().as_bytes()).with_context(|| format!("{} contains a NUL byte", p.display()))
}

#[cfg(target_os = "macos")]
fn rename_flags(from: &Path, to: &Path, exchange: bool) -> std::io::Result<()> {
    let (a, b) = (cstr(from).map_err(std::io::Error::other)?, cstr(to).map_err(std::io::Error::other)?);
    let flag = if exchange { libc::RENAME_SWAP } else { libc::RENAME_EXCL };
    // SAFETY: both arguments are valid NUL-terminated paths for the call.
    let r = unsafe { libc::renamex_np(a.as_ptr(), b.as_ptr(), flag) };
    if r == 0 { Ok(()) } else { Err(std::io::Error::last_os_error()) }
}

#[cfg(target_os = "linux")]
fn rename_flags(from: &Path, to: &Path, exchange: bool) -> std::io::Result<()> {
    let (a, b) = (cstr(from).map_err(std::io::Error::other)?, cstr(to).map_err(std::io::Error::other)?);
    let flag = if exchange { libc::RENAME_EXCHANGE } else { libc::RENAME_NOREPLACE };
    // SAFETY: both arguments are valid NUL-terminated paths for the call.
    let r = unsafe { libc::renameat2(libc::AT_FDCWD, a.as_ptr(), libc::AT_FDCWD, b.as_ptr(), flag) };
    if r == 0 { Ok(()) } else { Err(std::io::Error::last_os_error()) }
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
fn rename_flags(_from: &Path, _to: &Path, _exchange: bool) -> std::io::Result<()> {
    Err(std::io::Error::other("an atomic exchange is available on macOS and Linux only"))
}

fn sha256_file(p: &Path) -> Result<String> {
    use sha2::{Digest, Sha256};
    let bytes = std::fs::read(p).with_context(|| format!("reading {}", p.display()))?;
    Ok(format!("{:x}", Sha256::digest(&bytes)))
}

/// Put `new` at `target` if `target` still matches `expect`. `new` must be
/// in the same folder as `target` (one file system). With
/// [`Expect::Sha256`] the displaced content is moved to `backup`.
pub fn replace(new: &Path, target: &Path, expect: &Expect, backup: &Path) -> Result<Outcome> {
    if new.parent() != target.parent() {
        bail!("{} and {} must be in the same folder", new.display(), target.display());
    }
    match expect {
        Expect::Absent => match rename_flags(new, target, false) {
            Ok(()) => Ok(Outcome::Replaced),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => Ok(Outcome::Changed),
            Err(e) => Err(e).with_context(|| format!("creating {}", target.display())),
        },
        Expect::Sha256(want) => {
            match rename_flags(new, target, true) {
                Ok(()) => {}
                // The target was removed since it was read.
                Err(e) if e.kind() == std::io::ErrorKind::NotFound && new.exists() => return Ok(Outcome::Changed),
                Err(e) => return Err(e).with_context(|| format!("exchanging {} and {}", new.display(), target.display())),
            }
            // `new` now holds what the target held at the exchange.
            let displaced = sha256_file(new)?;
            if displaced.eq_ignore_ascii_case(want) {
                std::fs::rename(new, backup).with_context(|| format!("keeping the previous file at {}", backup.display()))?;
                return Ok(Outcome::Replaced);
            }
            rename_flags(new, target, true)
                .with_context(|| format!("putting the concurrently changed {} back (it is at {})", target.display(), new.display()))?;
            Ok(Outcome::Changed)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sha(s: &str) -> String {
        use sha2::{Digest, Sha256};
        format!("{:x}", Sha256::digest(s.as_bytes()))
    }

    #[test]
    fn replaces_when_unchanged_and_keeps_the_previous_file() {
        let d = tempfile::tempdir().unwrap();
        let (t, n, b) = (d.path().join("s.json"), d.path().join(".s.new"), d.path().join("s.json.bak"));
        std::fs::write(&t, "old").unwrap();
        std::fs::write(&n, "new").unwrap();
        assert_eq!(replace(&n, &t, &Expect::Sha256(sha("old")), &b).unwrap(), Outcome::Replaced);
        assert_eq!(std::fs::read_to_string(&t).unwrap(), "new");
        assert_eq!(std::fs::read_to_string(&b).unwrap(), "old");
        assert!(!n.exists());
    }

    #[test]
    fn a_concurrent_edit_is_kept_and_reported() {
        let d = tempfile::tempdir().unwrap();
        let (t, n, b) = (d.path().join("s.json"), d.path().join(".s.new"), d.path().join("s.json.bak"));
        // The installer read "old"; another writer has since written a hook.
        std::fs::write(&t, "old + a hook added meanwhile").unwrap();
        std::fs::write(&n, "new").unwrap();
        assert_eq!(replace(&n, &t, &Expect::Sha256(sha("old")), &b).unwrap(), Outcome::Changed);
        assert_eq!(std::fs::read_to_string(&t).unwrap(), "old + a hook added meanwhile");
        assert_eq!(std::fs::read_to_string(&n).unwrap(), "new");
        assert!(!b.exists());
    }

    #[test]
    fn a_removed_target_is_reported() {
        let d = tempfile::tempdir().unwrap();
        let (t, n, b) = (d.path().join("s.json"), d.path().join(".s.new"), d.path().join("s.json.bak"));
        std::fs::write(&n, "new").unwrap();
        assert_eq!(replace(&n, &t, &Expect::Sha256(sha("old")), &b).unwrap(), Outcome::Changed);
        assert!(!t.exists());
    }

    #[test]
    fn create_only_when_still_absent() {
        let d = tempfile::tempdir().unwrap();
        let (t, n, b) = (d.path().join("s.json"), d.path().join(".s.new"), d.path().join("s.json.bak"));
        std::fs::write(&n, "new").unwrap();
        assert_eq!(replace(&n, &t, &Expect::Absent, &b).unwrap(), Outcome::Replaced);
        assert_eq!(std::fs::read_to_string(&t).unwrap(), "new");
        // Another writer created it first.
        std::fs::write(&n, "newer").unwrap();
        assert_eq!(replace(&n, &t, &Expect::Absent, &b).unwrap(), Outcome::Changed);
        assert_eq!(std::fs::read_to_string(&t).unwrap(), "new");
    }

    #[test]
    fn refuses_files_in_different_folders() {
        let d = tempfile::tempdir().unwrap();
        std::fs::create_dir(d.path().join("x")).unwrap();
        let err = replace(&d.path().join("x/n"), &d.path().join("t"), &Expect::Absent, &d.path().join("b")).unwrap_err();
        assert!(err.to_string().contains("same folder"));
    }
}
