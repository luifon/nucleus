//! Resolve and pin executables before starting them.

use anyhow::{bail, Context, Result};
use std::path::{Path, PathBuf};

/// A pinned executable changed (or became unreadable) since it was pinned.
#[derive(Debug)]
pub struct ToolChanged(pub String);

impl std::fmt::Display for ToolChanged {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}
impl std::error::Error for ToolChanged {}

/// One pinned executable: its canonical path and SHA-256.
#[derive(Debug, Clone)]
pub struct Pin {
    pub path: PathBuf,
    sha256: String,
}

impl Pin {
    pub fn new(path: &Path) -> Result<Pin> {
        let path = path.canonicalize().with_context(|| format!("resolving {}", path.display()))?;
        let sha256 = file_sha256(&path)?;
        Ok(Pin { path, sha256 })
    }

    /// A pin from settings (ADR-049 S5): `path` must be the absolute,
    /// canonical path of a regular file whose SHA-256 is `sha256` now; the
    /// hash is checked again before every start ([`Pin::command`]).
    pub fn pinned(path: &Path, sha256: &str) -> Result<Pin> {
        let want = sha256.trim().to_ascii_lowercase();
        if want.len() != 64 || !want.chars().all(|c| c.is_ascii_hexdigit()) {
            anyhow::bail!("the pinned SHA-256 of {} is not 64 hex characters", path.display());
        }
        if !path.is_absolute() {
            anyhow::bail!("the pinned path {} is not absolute", path.display());
        }
        let canonical = path.canonicalize().with_context(|| format!("resolving {}", path.display()))?;
        if canonical != path {
            anyhow::bail!("the pinned path {} is not canonical (it resolves to {})", path.display(), canonical.display());
        }
        let p = Pin { path: canonical, sha256: want };
        p.verify().map_err(|why| anyhow::anyhow!("{why} (the pinned SHA-256 does not match)"))?;
        Ok(p)
    }

    /// `Err(reason)` when the file changed or cannot be read.
    pub fn verify(&self) -> std::result::Result<(), String> {
        match file_sha256(&self.path) {
            Ok(h) if h == self.sha256 => Ok(()),
            Ok(_) => Err(format!("executable-changed: {}", name(&self.path))),
            Err(_) => Err(format!("executable-unreadable: {}", name(&self.path))),
        }
    }

    /// A command for this executable, created only after the hash check
    /// passed.
    pub fn command(&self) -> Result<tokio::process::Command> {
        self.verify().map_err(|why| anyhow::Error::new(ToolChanged(why)))?;
        Ok(tokio::process::Command::new(&self.path))
    }

}

fn name(p: &Path) -> String {
    p.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default()
}

fn file_sha256(path: &Path) -> Result<String> {
    use sha2::{Digest, Sha256};
    use std::io::Read;
    let mut f = std::fs::File::open(path).with_context(|| format!("opening {}", path.display()))?;
    let mut h = Sha256::new();
    let mut buf = vec![0u8; 1 << 16];
    loop {
        let n = f.read(&mut buf)?;
        if n == 0 {
            break;
        }
        h.update(&buf[..n]);
    }
    Ok(h.finalize().iter().map(|b| format!("{b:02x}")).collect())
}

/// `name` as an absolute path: itself when absolute, else the first
/// executable file of that name on `PATH`.
pub fn resolve_bin(name: &str) -> Result<PathBuf> {
    let p = Path::new(name);
    if p.is_absolute() {
        if p.is_file() {
            return Ok(p.to_path_buf());
        }
        bail!("{name} does not exist");
    }
    if name.contains('/') || name.is_empty() {
        bail!("{name:?} is neither an absolute path nor a command name");
    }
    let path = std::env::var_os("PATH").context("PATH is not set")?;
    for dir in std::env::split_paths(&path) {
        let c = dir.join(name);
        if c.is_file() && c.is_absolute() {
            return Ok(c);
        }
    }
    bail!("{name} is not on PATH")
}

static GIT: std::sync::OnceLock<std::result::Result<Pin, String>> = std::sync::OnceLock::new();

/// This process's git: resolved through `PATH` and pinned at first use.
pub fn git_pin() -> Result<&'static Pin> {
    GIT.get_or_init(|| resolve_bin("git").and_then(|p| Pin::new(&p)).map_err(|e| format!("{e:#}")))
        .as_ref()
        .map_err(|e| anyhow::anyhow!("git: {e}"))
}
