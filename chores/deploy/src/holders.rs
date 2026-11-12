//! Processes that have files of the workspace open.
//!
//! The ADR-043 writer registry names every process that opened a database
//! through `nucleus_core::db`. The WhatsApp bot (TypeScript) opens its
//! databases with its own SQLite driver and holds the login state's files,
//! so the move also looks at the open files themselves: `/proc/<pid>/fd` on
//! Linux, `lsof` on macOS.

use anyhow::Result;
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct Holder {
    pub pid: i32,
    pub command: String,
    pub path: PathBuf,
}

impl std::fmt::Display for Holder {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "pid {} `{}` has {} open", self.pid, self.command, self.path.display())
    }
}

fn canonical_set(dirs: &[PathBuf]) -> Vec<PathBuf> {
    dirs.iter().filter_map(|d| std::fs::canonicalize(d).ok()).collect()
}

/// Every other process with a file under one of `dirs` open.
#[cfg(target_os = "linux")]
pub fn under(dirs: &[PathBuf]) -> Result<Vec<Holder>> {
    under_in(Path::new("/proc"), dirs)
}

/// [`under`] with the proc file system at `proc` (tests). Fails closed
/// (review L4): an unreadable `proc`, or a process of this user whose open
/// files cannot be listed for another reason than permissions, is an
/// error, not "nothing open". Processes of other users, and non-dumpable
/// ones, are skipped: they cannot be read without root, and the files moved
/// are this user's, 0600.
#[cfg(target_os = "linux")]
pub fn under_in(proc: &Path, dirs: &[PathBuf]) -> Result<Vec<Holder>> {
    use anyhow::Context;
    use std::os::unix::fs::MetadataExt;
    let dirs = canonical_set(dirs);
    let me = std::process::id() as i32;
    // SAFETY: getuid never fails.
    let uid = unsafe { libc::getuid() };
    let mut out = BTreeSet::new();
    let procs = std::fs::read_dir(proc).with_context(|| format!("listing {} to find open files", proc.display()))?;
    for p in procs.flatten() {
        let Some(pid) = p.file_name().to_str().and_then(|s| s.parse::<i32>().ok()) else { continue };
        if pid == me {
            continue;
        }
        let fds = match std::fs::read_dir(p.path().join("fd")) {
            Ok(f) => f,
            // Exited meanwhile.
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            // A non-dumpable process of this user (the user manager's
            // `(sd-pam)`, setuid helpers): unreadable without root, like
            // another user's. Nucleus writers (nucleus, node) are dumpable.
            Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied => continue,
            Err(e) => match std::fs::metadata(p.path()) {
                Err(_) => continue,
                Ok(m) if m.uid() != uid => continue,
                Ok(_) => return Err(e).with_context(|| format!("listing the open files of pid {pid}")),
            },
        };
        for fd in fds.flatten() {
            let Ok(target) = std::fs::read_link(fd.path()) else { continue };
            if dirs.iter().any(|d| target.starts_with(d)) {
                let command = std::fs::read(p.path().join("cmdline"))
                    .map(|b| String::from_utf8_lossy(&b).replace('\0', " ").trim().to_string())
                    .unwrap_or_default();
                out.insert(Holder { pid, command, path: target });
            }
        }
    }
    Ok(out.into_iter().collect())
}

/// Every other process with a file under one of `dirs` open (`lsof +D`).
#[cfg(target_os = "macos")]
pub fn under(dirs: &[PathBuf]) -> Result<Vec<Holder>> {
    use anyhow::Context;
    let me = std::process::id() as i32;
    let mut out = BTreeSet::new();
    for d in canonical_set(dirs) {
        let o = std::process::Command::new("/usr/sbin/lsof")
            .args(["-n", "-P", "-F", "pcn", "+D"])
            .arg(&d)
            .output()
            .context("running lsof")?;
        // lsof exits 1 when nothing is open; anything else, or an error
        // other than a warning, fails closed (review L4).
        let err = String::from_utf8_lossy(&o.stderr);
        let real_error = err.lines().any(|l| !l.trim().is_empty() && !l.contains("WARNING"));
        if !matches!(o.status.code(), Some(0) | Some(1)) || (o.status.code() == Some(1) && real_error) {
            anyhow::bail!("lsof could not list the open files under {}: {}", d.display(), err.trim());
        }
        let text = String::from_utf8_lossy(&o.stdout);
        let (mut pid, mut cmd) = (0, String::new());
        for line in text.lines() {
            let (tag, rest) = line.split_at(line.len().min(1));
            match tag {
                "p" => pid = rest.parse().unwrap_or(0),
                "c" => cmd = rest.to_string(),
                "n" if pid != 0 && pid != me => {
                    out.insert(Holder { pid, command: cmd.clone(), path: PathBuf::from(rest) });
                }
                _ => {}
            }
        }
    }
    Ok(out.into_iter().collect())
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
pub fn under(_dirs: &[PathBuf]) -> Result<Vec<Holder>> {
    anyhow::bail!("finding open files is not supported on this system")
}

/// Shorten `path` for a message.
pub fn rel(root: &Path, path: &Path) -> String {
    path.strip_prefix(root).unwrap_or(path).display().to_string()
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;

    #[test]
    fn finds_another_process_with_a_file_open() {
        let t = tempfile::tempdir().unwrap();
        let f = t.path().join("x.db");
        std::fs::write(&f, b"x").unwrap();
        assert!(under(&[t.path().to_path_buf()]).unwrap().is_empty());
        let mut child = std::process::Command::new("/bin/sh")
            .args(["-c", "exec 3<\"$1\"; exec sleep 30", "sh"])
            .arg(&f)
            .spawn()
            .unwrap();
        let mut found = Vec::new();
        for _ in 0..50 {
            found = under(&[t.path().to_path_buf()]).unwrap();
            // Until the child's `exec sleep`: before it, it is still `sh`.
            if found.iter().any(|h| h.command.contains("sleep")) {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
        child.kill().unwrap();
        child.wait().unwrap();
        assert_eq!(found.len(), 1, "{found:?}");
        assert_eq!(found[0].pid, child.id() as i32);
        assert!(found[0].command.contains("sleep"));
        // Its own open files never count.
        let _own = std::fs::File::open(&f).unwrap();
        assert!(under(&[t.path().to_path_buf()]).unwrap().is_empty());
        // Review L4: a scan that cannot run is an error, not "nothing open".
        assert!(under_in(&t.path().join("no-proc"), &[t.path().to_path_buf()]).is_err());
    }
}
