//! File system helpers: physical path resolution (review finding H2) and
//! reading input files without blocking on a FIFO or a device (H14).
//!
//! The kernel resolves every component of a path except the last one through
//! symlinks, and `..` goes to the parent of the folder a symlink points to,
//! not to the folder that holds the link. `rm` removes the last component
//! itself (a link, not its target) unless the path ends with `/`, in which
//! case the kernel follows the link. `truncate` and `>` always follow the last
//! component. The guard lists and checks the real path, and shows the written
//! path next to it when the two differ.

use std::ffi::OsString;
use std::io::Read;
use std::path::{Component, Path, PathBuf};

/// A path operand as the command writes it and as the kernel resolves it.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct Target {
    /// The operand as written (after quote removal and glob expansion).
    pub written: String,
    /// The written path made absolute against the real working folder,
    /// without resolving anything: what a reader of the command expects.
    pub lexical: PathBuf,
    /// The parent folder resolved physically, the last component as written.
    pub real: PathBuf,
    /// The operand ends with `/` (the kernel follows a final symlink).
    pub trailing_slash: bool,
    /// The last component is `.` or `..` (rm and rmdir refuse it).
    pub dot_last: bool,
}

impl Target {
    /// The real path with the last component followed too (`truncate`, `>`,
    /// or an operand that ends with `/`).
    pub fn followed(&self) -> PathBuf {
        canonical_prefix(&self.real)
    }

    /// The path a delete of this operand acts on.
    pub fn acted(&self) -> PathBuf {
        if self.trailing_slash || self.dot_last {
            self.followed()
        } else {
            self.real.clone()
        }
    }
}

/// `p` with its longest existing prefix canonicalized.
pub fn canonical_prefix(p: &Path) -> PathBuf {
    let mut rest: Vec<OsString> = Vec::new();
    let mut cur = p.to_path_buf();
    loop {
        if let Ok(c) = cur.canonicalize() {
            let mut out = c;
            for r in rest.iter().rev() {
                out.push(r);
            }
            return out;
        }
        match (cur.parent(), cur.file_name()) {
            (Some(parent), Some(name)) => {
                rest.push(name.to_os_string());
                cur = parent.to_path_buf();
            }
            _ => return p.to_path_buf(),
        }
    }
}

/// Lexical absolute path: `rel` joined onto `cwd`, `.` and `..` removed.
pub fn lexical(cwd: &Path, rel: &str) -> PathBuf {
    let joined = if rel.starts_with('/') {
        PathBuf::from(rel)
    } else {
        cwd.join(rel)
    };
    let mut out = PathBuf::from("/");
    for c in joined.components() {
        match c {
            Component::ParentDir => {
                out.pop();
            }
            Component::Normal(n) => out.push(n),
            _ => {}
        }
    }
    out
}

/// Resolve the folder part of a path the way the kernel does: each existing
/// prefix through symlinks, `..` from the real folder.
fn physical(start: PathBuf, comps: &[Component]) -> PathBuf {
    let mut cur = start;
    for c in comps {
        match c {
            Component::RootDir => cur = PathBuf::from("/"),
            Component::CurDir | Component::Prefix(_) => {}
            Component::ParentDir => {
                if let Ok(real) = cur.canonicalize() {
                    cur = real;
                }
                cur.pop();
            }
            Component::Normal(n) => {
                cur.push(n);
                if let Ok(real) = cur.canonicalize() {
                    cur = real;
                }
            }
        }
    }
    cur
}

/// Resolve one operand written relative to `cwd`.
pub fn resolve(cwd: &Path, written: &str) -> Target {
    let real_cwd = canonical_prefix(cwd);
    let start = if written.starts_with('/') {
        PathBuf::from("/")
    } else {
        real_cwd.clone()
    };
    let comps: Vec<Component> = Path::new(written).components().collect();
    let trailing_slash = written.len() > 1 && written.ends_with('/');
    let last_is_dot = matches!(
        comps.last(),
        Some(Component::CurDir | Component::ParentDir)
    ) || written.ends_with("/.")
        || written == ".";
    let (real, dot_last) = match comps.split_last() {
        Some((Component::Normal(name), parent)) if !last_is_dot => {
            (physical(start, parent).join(name), false)
        }
        _ => (physical(start, &comps), true),
    };
    Target {
        written: written.to_string(),
        lexical: lexical(&real_cwd, written),
        real,
        trailing_slash,
        dot_last,
    }
}

/// Paths whose meaning depends on the process that opens them: procfs
/// (`/proc/self`, `/proc/thread-self`, `/proc/<pid>/cwd|root|fd`) and the
/// descriptor folders (`/dev/fd`, `/dev/stdin|stdout|stderr`, which on
/// Linux are links into `/proc/self`). The guard would resolve them in its
/// own process, not in the shell that runs the command.
fn process_bound(p: &Path) -> bool {
    p.starts_with("/proc")
        || p.starts_with("/dev/fd")
        || ["/dev/stdin", "/dev/stdout", "/dev/stderr"].iter().any(|d| p == Path::new(d))
}

/// `written` (in folder `cwd`) reaches a process-bound path: as written,
/// or through any symlink on the way, chains included (the links are read,
/// not followed, so `/proc/self` is never resolved in the guard). Too many
/// links count as reaching one.
pub fn process_relative(cwd: &Path, written: &str) -> bool {
    use std::collections::VecDeque;
    use std::ffi::OsStr;
    let start = if written.starts_with('/') { PathBuf::from(written) } else { cwd.join(written) };
    let mut queue: VecDeque<OsString> = start.components().filter_map(|c| match c {
        Component::Normal(n) => Some(n.to_os_string()),
        Component::ParentDir => Some(OsString::from("..")),
        _ => None,
    }).collect();
    let mut cur = PathBuf::from("/");
    let mut hops = 0;
    while let Some(c) = queue.pop_front() {
        if c == OsStr::new("..") {
            cur.pop();
            continue;
        }
        let next = cur.join(&c);
        if process_bound(&next) {
            return true;
        }
        match std::fs::symlink_metadata(&next) {
            Ok(m) if m.file_type().is_symlink() => {
                hops += 1;
                if hops > 40 {
                    return true;
                }
                let Ok(tgt) = std::fs::read_link(&next) else { return true };
                if tgt.is_absolute() {
                    cur = PathBuf::from("/");
                }
                let parts: Vec<OsString> = tgt.components().filter_map(|c| match c {
                    Component::Normal(n) => Some(n.to_os_string()),
                    Component::ParentDir => Some(OsString::from("..")),
                    _ => None,
                }).collect();
                for p in parts.into_iter().rev() {
                    queue.push_front(p);
                }
            }
            _ => cur = next,
        }
    }
    process_bound(&cur)
}

/// What `opened` returns for a process-bound path: `read_regular` refuses
/// it.
const PROCESS_BOUND_MARK: &str = "/proc/.delete-guard-process-bound";

/// The path the kernel opens for `rel` written in `cwd`: every component,
/// the last one too, resolved through symlinks, and `..` taken from the real
/// folder (review finding R2-H6). Use it for every file the guard reads in
/// place of the command (input redirections, `xargs -a`, sourced files, SQL
/// files, the files of the emulated `cat`, `grep`, `ls`) and for `git -C`.
pub fn opened(cwd: &Path, rel: &str) -> PathBuf {
    if process_relative(cwd, rel) {
        // Resolved in the guard's process it would name another file.
        return PathBuf::from(PROCESS_BOUND_MARK);
    }
    resolve(cwd, rel).followed()
}

/// The folder a `cd` goes to: logical (`cd dir`, the shells' default) keeps
/// `..` lexical; `-P` resolves it physically.
pub fn cd_target(cwd: &Path, written: &str, physical_mode: bool) -> PathBuf {
    if physical_mode {
        let t = resolve(cwd, written);
        canonical_prefix(&t.real)
    } else {
        lexical(cwd, written)
    }
}

/// Most bytes the guard reads from one input file.
pub const MAX_READ: u64 = 16 * 1024 * 1024;

/// Read a regular file without following it into a FIFO or a device: the
/// file is opened non-blocking and must be a regular file of at most
/// `MAX_READ` bytes.
pub fn read_regular(p: &Path) -> Result<Vec<u8>, String> {
    use std::os::unix::fs::OpenOptionsExt;
    if p.starts_with("/proc") {
        return Err("the file is read through /proc or /dev/fd, which name another file in the guard's process than in the command's; write the real path".into());
    }
    let f = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(p)
        .map_err(|e| format!("{}: {e}", p.display()))?;
    let meta = f
        .metadata()
        .map_err(|e| format!("{}: {e}", p.display()))?;
    if !meta.is_file() {
        return Err(format!(
            "{} is not a regular file; the guard reads only regular files",
            p.display()
        ));
    }
    if meta.len() > MAX_READ {
        return Err(format!(
            "{} is larger than {} bytes",
            p.display(),
            MAX_READ
        ));
    }
    let mut buf = Vec::new();
    f.take(MAX_READ + 1)
        .read_to_end(&mut buf)
        .map_err(|e| format!("{}: {e}", p.display()))?;
    Ok(buf)
}

pub fn read_regular_string(p: &Path) -> Result<String, String> {
    String::from_utf8(read_regular(p)?).map_err(|_| format!("{} is not UTF-8 text", p.display()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lexical_and_physical() {
        assert_eq!(lexical(Path::new("/a/b"), "../c/./d"), PathBuf::from("/a/c/d"));
        let d = tempfile::tempdir().unwrap();
        let root = d.path().canonicalize().unwrap();
        std::fs::create_dir_all(root.join("work")).unwrap();
        std::fs::create_dir_all(root.join("out/deep")).unwrap();
        std::os::unix::fs::symlink(root.join("out/deep"), root.join("work/l")).unwrap();
        let t = resolve(&root.join("work"), "l/../x");
        assert_eq!(t.real, root.join("out/x"));
        assert_eq!(t.lexical, root.join("work/x"));
        let t = resolve(&root.join("work"), "l");
        assert_eq!(t.real, root.join("work/l"));
        assert_eq!(t.acted(), root.join("work/l"));
        let t = resolve(&root.join("work"), "l/");
        assert!(t.trailing_slash);
        assert_eq!(t.acted(), root.join("out/deep"));
        assert!(resolve(&root, "work/..").dot_last);
    }
}
