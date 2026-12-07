//! File helpers of the list's own files: private folders, durable renames.
use anyhow::{Context, Result};
use std::io::Write;
use std::path::{Path, PathBuf};

/// Create `dir` (and parents) and give it mode 0700, also when it existed.
pub fn private_dir(dir: &Path) -> Result<()> {
    std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
    give_mode(dir, 0o700)
}

/// Give `path` exactly `mode` (Unix only).
pub fn give_mode(path: &Path, mode: u32) -> Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let current = std::fs::metadata(path)?.permissions().mode() & 0o777;
        if current != mode {
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode))
                .with_context(|| format!("setting the mode of {}", path.display()))?;
        }
    }
    Ok(())
}

/// Read the regular file `path` without following a link, and at most
/// `max` bytes of it: `Ok(None)` when it is larger (only `max + 1` bytes
/// are read). A link, a folder or another kind of file is an error of kind
/// `InvalidInput`.
pub fn read_bounded(path: &Path, max: u64) -> std::io::Result<Option<Vec<u8>>> {
    use std::io::Read;
    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    let file = options.open(path).map_err(|e| {
        // O_NOFOLLOW on a link fails with ELOOP.
        if e.raw_os_error() == Some(libc::ELOOP) {
            std::io::Error::new(std::io::ErrorKind::InvalidInput, format!("{} is a link", path.display()))
        } else {
            e
        }
    })?;
    if !file.metadata()?.file_type().is_file() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!("{} is not a regular file", path.display()),
        ));
    }
    let mut bytes = Vec::new();
    file.take(max.saturating_add(1)).read_to_end(&mut bytes)?;
    Ok((bytes.len() as u64 <= max).then_some(bytes))
}

/// An exclusive `flock` on a lock file, held until dropped.
pub struct Lock(#[allow(dead_code)] std::fs::File);

/// Take an exclusive lock on the file `path` (created when missing, mode
/// 0600) without waiting; `Ok(None)` when another process holds it.
pub fn try_lock(path: &Path) -> Result<Option<Lock>> {
    let mut options = std::fs::OpenOptions::new();
    options.read(true).write(true).create(true).truncate(false);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let file = options.open(path).with_context(|| format!("opening {}", path.display()))?;
    match rustix::fs::flock(&file, rustix::fs::FlockOperation::NonBlockingLockExclusive) {
        Ok(()) => Ok(Some(Lock(file))),
        Err(e) if e == rustix::io::Errno::WOULDBLOCK => Ok(None),
        Err(e) => Err(std::io::Error::from(e)).with_context(|| format!("locking {}", path.display())),
    }
}

/// Make a rename or delete in `dir` durable.
pub fn sync_dir(dir: &Path) -> Result<()> {
    std::fs::File::open(dir)
        .and_then(|d| d.sync_all())
        .with_context(|| format!("syncing the folder {}", dir.display()))
}

/// Write `bytes` as the new file `dir/name` with `mode`: a hidden temporary
/// file, synced to disk, then linked to the final name (which must not
/// exist) and the folder synced. `dir` must exist. The temporary name is
/// short and does not contain `name`, so a final name that fits the file
/// system also has a temporary name that fits.
pub fn write_new(dir: &Path, name: &str, bytes: &[u8], mode: u32) -> Result<PathBuf> {
    static COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let target = dir.join(name);
    let count = COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let temp = dir.join(format!(".needs-me-{}-{count}.tmp", std::process::id()));
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(mode);
    }
    let written = (|| {
        let mut file = options.open(&temp).with_context(|| format!("writing {}", temp.display()))?;
        give_mode(&temp, mode)?;
        file.write_all(bytes)?;
        file.sync_all()?;
        drop(file);
        std::fs::hard_link(&temp, &target).with_context(|| format!("naming {}", target.display()))?;
        Ok::<_, anyhow::Error>(())
    })();
    let _ = std::fs::remove_file(&temp);
    written?;
    sync_dir(dir)?;
    Ok(target)
}
