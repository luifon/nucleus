//! Files only trusted owners can change.
//!
//! The off-site backup job (`nucleus backup offsite run`, ADR-039
//! amendment) runs as its own OS user and reads its configuration, its
//! restic binary and its storage key from files that the workspace user
//! must not be able to replace. These checks refuse a file (or a directory
//! above it) that someone outside `owners` could write.

use anyhow::{Context, Result, bail};
use std::path::Path;

/// `path` is a regular file protected by [`check_protected`], and so is
/// every directory above it up to `/`: owned by one of `owners` and not
/// writable by group or others. A directory that others may write is
/// accepted only with the sticky bit and a trusted owner (`/tmp`): there
/// nobody but an entry's owner can rename or remove it. Otherwise a user who
/// can write an ancestor (for example a `/usr/local` owned by the workspace
/// user) could move the checked file aside and put another file at its path.
/// The path must be canonical (no symbolic link in it, no `.` or `..`).
pub fn check_protected_path(path: &Path, owners: &[u32]) -> Result<()> {
    let canonical = std::fs::canonicalize(path).with_context(|| format!("reading {}", path.display()))?;
    if canonical != path {
        bail!("{} is not a canonical path (it resolves to {})", path.display(), canonical.display());
    }
    check_protected(path, owners, false)?;
    match path.parent() {
        Some(d) => check_protected_dirs(d, owners),
        None => Ok(()),
    }
}

/// `dir` and every directory above it are owned by one of `owners` and not
/// writable by group or others (sticky directories excepted, see
/// [`check_protected_path`]). `dir` must be canonical.
pub fn check_protected_dirs(dir: &Path, owners: &[u32]) -> Result<()> {
    use std::os::unix::fs::MetadataExt;
    let mut dir = Some(dir);
    while let Some(d) = dir {
        let meta = std::fs::symlink_metadata(d).with_context(|| format!("reading {}", d.display()))?;
        if !meta.is_dir() {
            bail!("{} is not a directory", d.display());
        }
        if !owners.contains(&meta.uid()) {
            bail!("{} is owned by uid {}, not by a trusted owner", d.display(), meta.uid());
        }
        let sticky = meta.mode() & 0o1000 != 0;
        if meta.mode() & 0o022 != 0 && !sticky {
            bail!("{} is writable by group or others", d.display());
        }
        dir = d.parent();
    }
    Ok(())
}

/// `path` is not a symbolic link, is a file (or a directory when `dir`),
/// is owned by one of `owners`, and is not writable by group or others.
pub fn check_protected(path: &Path, owners: &[u32], dir: bool) -> Result<()> {
    use std::os::unix::fs::MetadataExt;
    let meta = std::fs::symlink_metadata(path).with_context(|| format!("reading {}", path.display()))?;
    if meta.file_type().is_symlink() {
        bail!("{} is a symbolic link", path.display());
    }
    if dir != meta.is_dir() || (!dir && !meta.is_file()) {
        bail!("{} is not a {}", path.display(), if dir { "directory" } else { "regular file" });
    }
    if !owners.contains(&meta.uid()) {
        bail!("{} is owned by uid {}, not by a trusted owner", path.display(), meta.uid());
    }
    if meta.mode() & 0o022 != 0 {
        bail!("{} is writable by group or others", path.display());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    fn mode(p: &Path, m: u32) {
        std::fs::set_permissions(p, std::fs::Permissions::from_mode(m)).unwrap();
    }

    #[test]
    fn refuses_files_others_can_write_and_links() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        // SAFETY: getuid has no preconditions.
        let me = unsafe { libc::getuid() };
        let owners = [0, me];
        mode(&root, 0o755);
        let dir = root.join("etc");
        std::fs::create_dir(&dir).unwrap();
        mode(&dir, 0o755);
        let p = dir.join("config.toml");
        std::fs::write(&p, "x").unwrap();
        mode(&p, 0o644);
        assert!(check_protected(&p, &owners, false).is_ok());
        assert!(check_protected(&p, &[0], false).is_err() || me == 0, "owner not trusted");
        mode(&p, 0o666);
        assert!(check_protected(&p, &owners, false).is_err(), "world-writable");
        mode(&p, 0o644);
        let link = dir.join("link.toml");
        std::os::unix::fs::symlink(&p, &link).unwrap();
        assert!(check_protected(&link, &owners, false).is_err(), "symlink");
        assert!(check_protected(&dir, &owners, false).is_err(), "a directory is not a file");
        assert!(check_protected(&dir, &owners, true).is_ok());
    }

    /// A directory above the file that others can write lets them swap the
    /// file, so it is refused even when the file itself is protected.
    #[test]
    fn refuses_a_writable_ancestor() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        // SAFETY: getuid has no preconditions.
        let me = unsafe { libc::getuid() };
        let owners = [0, me];
        let outer = root.join("usr-local");
        let inner = outer.join("etc");
        std::fs::create_dir_all(&inner).unwrap();
        for d in [&root, &outer, &inner] {
            mode(d, 0o755);
        }
        let p = inner.join("config.toml");
        std::fs::write(&p, "x").unwrap();
        mode(&p, 0o644);
        // Two levels up, writable by the group: refused.
        mode(&outer, 0o775);
        let err = check_protected_dirs(&inner, &owners).unwrap_err().to_string();
        assert!(err.contains("usr-local") && err.contains("writable"), "{err}");
        // Writable by others but sticky (like /tmp): accepted at that level.
        mode(&outer, 0o1777);
        let err = check_protected_dirs(&inner, &owners).err().map(|e| e.to_string()).unwrap_or_default();
        assert!(!err.contains("usr-local"), "{err}");
        // An ancestor owned by an untrusted user: refused.
        assert!(check_protected_path(&p, &[me]).is_err() || me == 0, "/ is owned by root, not trusted here");
        // A path through a symbolic link is not canonical.
        let link = root.join("via-link");
        std::os::unix::fs::symlink(&inner, &link).unwrap();
        let err = check_protected_path(&link.join("config.toml"), &owners).unwrap_err().to_string();
        assert!(err.contains("not a canonical path"), "{err}");
    }
}
