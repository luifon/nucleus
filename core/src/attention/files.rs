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

/// Make a rename or delete in `dir` durable.
pub fn sync_dir(dir: &Path) -> Result<()> {
    std::fs::File::open(dir)
        .and_then(|d| d.sync_all())
        .with_context(|| format!("syncing the folder {}", dir.display()))
}

/// Write `bytes` as the new file `dir/name` with `mode`: a hidden temporary
/// file, synced to disk, then linked to the final name (which must not
/// exist) and the folder synced. `dir` must exist.
pub fn write_new(dir: &Path, name: &str, bytes: &[u8], mode: u32) -> Result<PathBuf> {
    let target = dir.join(name);
    let temp = dir.join(format!(".{name}.{}.tmp", std::process::id()));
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
