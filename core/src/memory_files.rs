//! The mode and group of the database files in `memory/` (review of the
//! takeover acceptance fixes, H1 and L5): one policy, applied wherever a
//! database file there is created or replaced.
//!
//! The policy per file ([`access`]):
//! - `tasks.db` and its `-wal`, `-shm` and `-journal` files: readable by the
//!   signer broker's group ([`Access::SignerRead`]). The broker (its own OS
//!   user, `tools/deploy/setup-signer-user.sh`) reads the task ledger
//!   read-only; a read-only open of a database in write-ahead-log mode needs
//!   the database, `-wal` and `-shm` readable. Mode 0640 and the group of
//!   `memory/` when `memory/` carries the signer's group (the script sets
//!   it, with the set-group-ID bit on Linux); 0600 otherwise.
//! - every other database file in `memory/` (`*.db` and its side files):
//!   [`Access::Private`], mode 0600, whatever the creator's umask gave it.
//!
//! "`memory/` carries the signer's group" is read from the folder itself:
//! its group is not this process's primary group. A workspace without the
//! signer (a user-private group on Linux, `staff` on macOS) keeps every
//! database 0600, so the macOS `staff` group never gets the ledger.
//!
//! SQLite creates `-wal` and `-shm` with the database file's mode and the
//! folder's group rule, so the database's own mode carries to them by
//! cause. A file that is renamed into `memory/` keeps the group of the
//! folder it was made in: a replacement of a signer-readable database is
//! therefore created in `memory/` itself ([`place_at`]), where it takes the
//! folder's group, and a workspace user who is not a member of the signer's
//! group could not change it afterwards.

use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::Path;

use anyhow::{bail, Context, Result};

/// Who may read a database file in `memory/`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Access {
    /// The workspace user only: 0600.
    Private,
    /// Also the signer broker's group (the task ledger): 0640 and the
    /// group of `memory/`, when `memory/` carries the signer's group.
    SignerRead,
}

/// The databases the signer's group reads.
pub const SIGNER_READ: &[&str] = &["tasks.db"];

/// The side files SQLite makes beside a database.
pub const SIDE_FILES: &[&str] = &["-wal", "-shm", "-journal"];

/// The policy of the file `name` directly in `memory/`: `None` for a file
/// that is not a database or a database's side file.
pub fn access(name: &str) -> Option<Access> {
    let base = SIDE_FILES.iter().find_map(|s| name.strip_suffix(s)).unwrap_or(name);
    if !base.ends_with(".db") || base.starts_with('.') || base.contains('/') {
        return None;
    }
    Some(if SIGNER_READ.contains(&base) { Access::SignerRead } else { Access::Private })
}

/// The mode of a file of `access`, with or without the signer's group on
/// `memory/`.
pub fn mode(access: Access, signer_group: bool) -> u32 {
    match (access, signer_group) {
        (Access::SignerRead, true) => 0o640,
        _ => 0o600,
    }
}

#[cfg(test)]
static TEST_SIGNER_GROUP: std::sync::Mutex<Vec<std::path::PathBuf>> = std::sync::Mutex::new(Vec::new());

/// Tests: treat the folder `memory` as carrying the signer's group (its own
/// group stands in for the signer's; a test cannot make a second group).
#[cfg(test)]
pub(crate) fn declare_signer_group_for_tests(memory: &Path) {
    TEST_SIGNER_GROUP.lock().unwrap_or_else(|p| p.into_inner()).push(memory.to_path_buf());
}

/// The signer's group of the folder `memory`: its group when that is not
/// this process's primary group, else `None`.
pub fn signer_group(memory: &Path) -> Option<u32> {
    let m = std::fs::metadata(memory).ok()?;
    #[cfg(test)]
    if TEST_SIGNER_GROUP.lock().unwrap_or_else(|p| p.into_inner()).iter().any(|p| p == memory) {
        return Some(m.gid());
    }
    // SAFETY: getegid has no preconditions.
    (m.gid() != unsafe { libc::getegid() }).then_some(m.gid())
}

/// The workspace's `memory/` folder of a database path directly in it.
fn memory_of(path: &Path) -> Option<&Path> {
    let parent = path.parent()?;
    (parent.file_name()? == "memory").then_some(parent)
}

/// Give the file at `path` (directly in a `memory/` folder) the policy's
/// mode and group. A file that is not a database, does not exist, is not a
/// regular file or belongs to another user is left alone. A signer-readable
/// file whose group cannot be made `memory/`'s is an error that names the
/// remedy.
pub fn apply(path: &Path) -> Result<()> {
    let (Some(name), Some(memory)) = (path.file_name().and_then(|n| n.to_str()), memory_of(path)) else { return Ok(()) };
    let Some(access) = access(name) else { return Ok(()) };
    let Ok(m) = std::fs::symlink_metadata(path) else { return Ok(()) };
    // SAFETY: geteuid has no preconditions.
    if !m.file_type().is_file() || m.uid() != unsafe { libc::geteuid() } {
        return Ok(());
    }
    let group = signer_group(memory);
    let want = mode(access, group.is_some());
    if m.mode() & 0o777 != want {
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(want)).with_context(|| format!("setting the mode of {}", path.display()))?;
    }
    if let (Access::SignerRead, Some(g)) = (access, group) {
        if m.gid() != g {
            if let Err(e) = rustix::fs::chown(path, None, Some(rustix::fs::Gid::from_raw(g))) {
                bail!(
                    "{} does not carry the group of memory/ (gid {g}, the signer's) and this user cannot give it ({e}); \
                     the signer broker cannot read the task ledger: run tools/deploy/setup-signer-user.sh --apply again",
                    path.display()
                );
            }
        }
    }
    Ok(())
}

/// [`apply`] to the database at `path` and each of its side files present.
pub fn apply_db(path: &Path) -> Result<()> {
    apply(path)?;
    for s in SIDE_FILES {
        apply(Path::new(&format!("{}{s}", path.display())))?;
    }
    Ok(())
}

/// [`apply_db`], logging an error instead of returning it (a path whose
/// own work must go on).
pub fn log_apply_db(path: &Path) {
    if let Err(e) = apply_db(path) {
        tracing::error!(db = %path.display(), err = %format!("{e:#}"), "memory files: the database's mode or group");
    }
}

/// [`apply`] to every database file of `<ws>/memory`; the errors, one line
/// each (the caller logs them; nothing stops).
pub fn apply_all(ws: &Path) -> Vec<String> {
    let memory = ws.join("memory");
    let Ok(rd) = std::fs::read_dir(&memory) else { return Vec::new() };
    let mut out = Vec::new();
    for e in rd.flatten() {
        if let Err(err) = apply(&e.path()) {
            out.push(format!("{err:#}"));
        }
    }
    out
}

/// Install the finished file `name` of the folder `from` (a staging
/// folder) as the database `db` of the `memory/` folder `memory_fd` (at
/// `memory`), by rename, with the policy's mode and group. A
/// signer-readable database is copied into a new file made in `memory/`
/// itself (it takes the folder's group), synced and renamed over `db`;
/// the staging file is then removed. Every other database is renamed as it
/// is, after its mode is set. Links are never followed; at every point
/// `memory/<db>` is the complete old or the complete new file.
pub fn place_at(from: &rustix::fd::OwnedFd, name: &str, memory_fd: &rustix::fd::OwnedFd, memory: &Path, db: &str) -> Result<()> {
    use rustix::fs::{Mode, OFlags};
    let access = access(db).with_context(|| format!("{db} is not a database name"))?;
    let group = signer_group(memory);
    let want = Mode::from_raw_mode(mode(access, group.is_some()) as rustix::fs::RawMode);
    let src = rustix::fs::openat(from, name, OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC, Mode::empty()).context("opening the staging file")?;
    let (Access::SignerRead, Some(g)) = (access, group) else {
        rustix::fs::fchmod(&src, want).context("setting the staging file's mode")?;
        drop(src);
        rustix::fs::renameat(from, name, memory_fd, db).context("renaming the staging file over the database")?;
        return Ok(());
    };
    remove_leftovers(memory, db);
    let tmp = format!(".{db}.place-{}", crate::secret::random_hex(8)?);
    let out = rustix::fs::openat(memory_fd, &tmp, OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC, want)
        .context("creating the database's new file in memory/")?;
    let r = (|| -> Result<()> {
        rustix::fs::fchmod(&out, want)?;
        let st = rustix::fs::fstat(&out)?;
        if st.st_gid != g && rustix::fs::fchown(&out, None, Some(rustix::fs::Gid::from_raw(g))).is_err() {
            bail!(
                "a new file in memory/ does not take its group (gid {g}, the signer's): memory/ lost its set-group-ID bit; \
                 run tools/deploy/setup-signer-user.sh --apply again"
            );
        }
        let mut w = std::fs::File::from(out.try_clone()?);
        let mut r = std::fs::File::from(src);
        std::io::copy(&mut r, &mut w).context("copying the staging file into memory/")?;
        w.sync_all()?;
        rustix::fs::renameat(memory_fd, &tmp, memory_fd, db).context("renaming the new file over the database")?;
        Ok(())
    })();
    if r.is_err() {
        let _ = rustix::fs::unlinkat(memory_fd, &tmp, rustix::fs::AtFlags::empty());
        return r;
    }
    let _ = rustix::fs::unlinkat(from, name, rustix::fs::AtFlags::empty());
    Ok(())
}

/// The new files of an earlier [`place_at`] that stopped before its rename.
fn remove_leftovers(memory: &Path, db: &str) {
    let prefix = format!(".{db}.place-");
    if let Ok(rd) = std::fs::read_dir(memory) {
        for e in rd.flatten() {
            if e.file_name().to_str().is_some_and(|n| n.starts_with(&prefix)) {
                let _ = std::fs::remove_file(e.path());
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_policy_names_every_database_file() {
        assert_eq!(access("tasks.db"), Some(Access::SignerRead));
        for s in ["tasks.db-wal", "tasks.db-shm", "tasks.db-journal"] {
            assert_eq!(access(s), Some(Access::SignerRead), "{s}");
        }
        for s in ["backup_offsite.db", "swarm.db", "machine_state.db", "chore_state_machine.db", "swarm.db-wal", "chore_state_machine.db-shm"] {
            assert_eq!(access(s), Some(Access::Private), "{s}");
        }
        for s in ["node.log", "authorization-epoch.json", ".tasks.db.place-00", "tasks.db.recv-1", "generations.lock"] {
            assert_eq!(access(s), None, "{s}");
        }
        assert_eq!(mode(Access::SignerRead, true), 0o640);
        assert_eq!(mode(Access::SignerRead, false), 0o600);
        assert_eq!(mode(Access::Private, true), 0o600);
    }

    /// L5: a database created 0644 under umask 022 (backup_offsite.db, swarm.db on
    /// the test instance) becomes 0600 with its side files; a workspace
    /// without the signer's group keeps tasks.db 0600 too.
    #[test]
    fn apply_gives_each_database_its_mode() {
        let d = tempfile::tempdir().unwrap();
        let memory = d.path().join("memory");
        std::fs::create_dir(&memory).unwrap();
        // A temporary folder can inherit its parent's group on macOS.
        let gid = rustix::fs::Gid::from_raw(unsafe { libc::getegid() });
        rustix::fs::chown(&memory, None, Some(gid)).unwrap();
        for f in ["backup_offsite.db", "backup_offsite.db-wal", "tasks.db", "node.log"] {
            std::fs::write(memory.join(f), b"x").unwrap();
            std::fs::set_permissions(memory.join(f), std::fs::Permissions::from_mode(0o644)).unwrap();
        }
        assert!(apply_all(d.path()).is_empty());
        let m = |f: &str| std::fs::metadata(memory.join(f)).unwrap().mode() & 0o777;
        assert_eq!((m("backup_offsite.db"), m("backup_offsite.db-wal"), m("tasks.db"), m("node.log")), (0o600, 0o600, 0o600, 0o644));
        declare_signer_group_for_tests(&memory);
        apply_db(&memory.join("tasks.db")).unwrap();
        assert_eq!(m("tasks.db"), 0o640);
    }
}
