//! Folders under the instance's `memory/` that sessions can write
//! (ADR-049 C4 fix round: C4-1, C4-2, C4-5).
//!
//! `memory/` is in the agentic sessions' sandbox write list, so a session
//! can put a symbolic link, a FIFO or a file of another owner where a
//! Nucleus program expects its own folder or file. Programs that run
//! outside the sandbox (`usage refresh`, the status line command, the
//! skill-use recorder) therefore never follow a path there: the workspace
//! root is opened once (trusted configuration), `memory` and the folder
//! below it are opened with `O_NOFOLLOW | O_DIRECTORY` relative to their
//! parent's descriptor, the folder must be a real directory owned by this
//! user, and every file is opened, checked (`fstat`: a regular file),
//! renamed and removed relative to that folder's descriptor, never by a
//! path. Anything else is refused with a named error and nothing is
//! changed.

use crate::vault::fsx::{self, Kind};
use rustix::fs::{Mode, OFlags};
use std::ffi::OsStr;
use std::io::{Read, Write};
use std::os::fd::{AsFd, OwnedFd};
use std::path::Path;

const DIR_FLAGS: OFlags = OFlags::RDONLY.union(OFlags::DIRECTORY).union(OFlags::NOFOLLOW).union(OFlags::CLOEXEC);

fn refused(what: String) -> std::io::Error {
    std::io::Error::new(std::io::ErrorKind::PermissionDenied, what)
}

/// Open `<root>/memory/<name>` (creating `<name>` with mode 0700 when
/// `create`), without following a link at either step. It must be a real
/// directory owned by this user.
pub fn open_subdir(root: &Path, name: &str, create: bool) -> std::io::Result<OwnedFd> {
    let root_fd = rustix::fs::open(root, OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC, Mode::empty())?;
    let memory = rustix::fs::openat(&root_fd, "memory", DIR_FLAGS, Mode::empty())
        .map_err(|e| refused(format!("{}/memory is not a real directory ({e})", root.display())))?;
    if create {
        match rustix::fs::mkdirat(&memory, name, Mode::from_raw_mode(0o700)) {
            Ok(()) => {}
            Err(e) if e == rustix::io::Errno::EXIST => {}
            Err(e) => return Err(e.into()),
        }
    }
    let dir = rustix::fs::openat(&memory, name, DIR_FLAGS, Mode::empty()).map_err(|e| {
        if e == rustix::io::Errno::NOENT {
            std::io::Error::from(std::io::ErrorKind::NotFound)
        } else {
            refused(format!("memory/{name} is not a real directory ({e})"))
        }
    })?;
    let st = rustix::fs::fstat(&dir)?;
    // SAFETY: geteuid has no preconditions.
    if st.st_uid != unsafe { libc::geteuid() } {
        return Err(refused(format!("memory/{name} is not owned by this user")));
    }
    Ok(dir)
}

/// Read the regular file `name` in `dir` (at most `max` bytes): `Ok(None)`
/// when it does not exist; an error for a link, a FIFO or any other type
/// (opened non-blocking, so a FIFO never blocks).
pub fn read_regular(dir: impl AsFd, name: &OsStr, max: u64) -> std::io::Result<Option<Vec<u8>>> {
    match fsx::open_file_at(dir, name) {
        Ok((f, id)) => {
            if id.size > max {
                return Err(refused(format!("{} is larger than {max} bytes", name.to_string_lossy())));
            }
            let mut buf = Vec::new();
            f.take(max).read_to_end(&mut buf)?;
            Ok(Some(buf))
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

/// The type of `name` in `dir`, without following a link.
pub fn kind_of(dir: impl AsFd, name: &OsStr) -> std::io::Result<Option<Kind>> {
    match fsx::stat_at(dir, name) {
        Ok(id) => Ok(Some(id.kind)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

/// Append `line` to the regular file `name` in `dir` (created with mode
/// 0600), first moving it to `rotated` when it is `max` bytes or more. A
/// link or any other type at `name` or `rotated` refuses the write.
pub fn append_line(dir: impl AsFd, name: &str, rotated: &str, line: &str, max: u64) -> std::io::Result<()> {
    let dir = dir.as_fd();
    for n in [name, rotated] {
        if let Some(k) = kind_of(dir, OsStr::new(n))? {
            if k != Kind::File {
                return Err(refused(format!("{n} is not a regular file")));
            }
        }
    }
    if let Ok(id) = fsx::stat_at(dir, OsStr::new(name)) {
        if id.size >= max {
            rustix::fs::renameat(dir, name, dir, rotated)?;
        }
    }
    let fd = rustix::fs::openat(
        dir,
        name,
        OFlags::WRONLY | OFlags::APPEND | OFlags::CREATE | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
        Mode::from_raw_mode(0o600),
    )?;
    if fsx::Ident::of(&fd)?.kind != Kind::File {
        return Err(refused(format!("{name} is not a regular file")));
    }
    std::fs::File::from(fd).write_all(line.as_bytes())
}

/// Write `bytes` as `name` in `dir`: a new file under `tmp` (exclusive,
/// no link followed), then renamed over `name`.
pub fn write_new(dir: impl AsFd, tmp: &str, name: &str, bytes: &[u8]) -> std::io::Result<()> {
    let dir = dir.as_fd();
    let fd = rustix::fs::openat(
        dir,
        tmp,
        OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::from_raw_mode(0o600),
    )?;
    let written = std::fs::File::from(fd).write_all(bytes);
    if let Err(e) = written.and_then(|()| rustix::fs::renameat(dir, tmp, dir, name).map_err(Into::into)) {
        let _ = rustix::fs::unlinkat(dir, tmp, rustix::fs::AtFlags::empty());
        return Err(e);
    }
    Ok(())
}

/// Remove the regular file `name` in `dir` (never a link's target).
pub fn remove(dir: impl AsFd, name: &OsStr) -> std::io::Result<()> {
    rustix::fs::unlinkat(dir, name, rustix::fs::AtFlags::empty())?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_link_or_a_fifo_is_refused_and_nothing_outside_changes() {
        let d = tempfile::tempdir().unwrap();
        let root = d.path().join("ws");
        std::fs::create_dir_all(root.join("memory")).unwrap();
        let outside = d.path().join("outside");
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(outside.join("settings.json"), "{}").unwrap();
        std::os::unix::fs::symlink(&outside, root.join("memory/logs")).unwrap();
        assert!(open_subdir(&root, "logs", true).is_err(), "a link to a folder is refused");
        std::fs::remove_file(root.join("memory/logs")).unwrap();
        let logs = open_subdir(&root, "logs", true).unwrap();
        std::os::unix::fs::symlink(outside.join("settings.json"), root.join("memory/logs/f.log")).unwrap();
        assert!(append_line(&logs, "f.log", "f.log.1", "x\n", 1024).is_err());
        assert_eq!(std::fs::read_to_string(outside.join("settings.json")).unwrap(), "{}");
        let fifo = root.join("memory/logs/p.json");
        let ok = std::process::Command::new("mkfifo").arg(&fifo).status().unwrap();
        assert!(ok.success());
        assert!(read_regular(&logs, OsStr::new("p.json"), 4096).is_err(), "a FIFO is refused without blocking");
        append_line(&logs, "g.log", "g.log.1", "a\n", 4).unwrap();
        append_line(&logs, "g.log", "g.log.1", "b\n", 1).unwrap();
        assert_eq!(std::fs::read_to_string(root.join("memory/logs/g.log.1")).unwrap(), "a\n");
        assert_eq!(std::fs::read_to_string(root.join("memory/logs/g.log")).unwrap(), "b\n");
    }
}
