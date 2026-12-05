//! Integrity of the generation restore epoch.

use anyhow::{Context, Result, bail};
use hmac::{Hmac, Mac};
use sha2::Sha256;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

// Preserve verification of epoch markers already written before ADR-040 was withdrawn.
const KEY_FILE: &str = ".config/nucleus/approvals-key";

static TEST_KEY: OnceLock<Vec<u8>> = OnceLock::new();

/// Use a fixed key instead of the key file, for test processes of other
/// crates (the dashboard). The first call wins.
pub fn use_key_for_tests(key: &[u8]) {
    let _ = TEST_KEY.set(key.to_vec());
}

fn home() -> Result<PathBuf> {
    match std::env::var_os("HOME") {
        Some(h) if !h.is_empty() => Ok(PathBuf::from(h)),
        _ => bail!("HOME is not set"),
    }
}

pub fn key_path() -> Result<PathBuf> {
    private_path(KEY_FILE, Path::new("."))
}

fn private_path(relative: &str, workspace: &Path) -> Result<PathBuf> {
    let workspace = std::path::absolute(workspace)?;
    if let Some(dir) = crate::instance::claude_config_dir(&workspace, None) {
        let path = dir
            .join("approvals")
            .join(Path::new(relative).file_name().unwrap());
        let root = dir.parent().context("test instance has no workspace")?;
        anyhow::ensure!(
            crate::instance::inside(root, &dir) && crate::instance::inside(&dir, &path),
            "epoch key files must stay inside the test instance's Claude configuration"
        );
        return Ok(path);
    }
    Ok(home()?.join(relative))
}

/// The authorization epoch key; created (mode 0600, folder 0700) on first use.
pub fn key() -> Result<Vec<u8>> {
    if let Some(k) = TEST_KEY.get() {
        return Ok(k.clone());
    }
    #[cfg(test)]
    {
        return Ok(b"nucleus approvals unit-test key, never used outside tests".to_vec());
    }
    #[allow(unreachable_code)]
    load_or_create(&key_path()?)
}

fn check_private(path: &Path, meta: &std::fs::Metadata) -> Result<()> {
    if !meta.file_type().is_file() {
        bail!("{} is not a regular file", path.display());
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if meta.permissions().mode() & 0o077 != 0 {
            bail!(
                "{} must be readable by its owner only (chmod 600)",
                path.display()
            );
        }
    }
    Ok(())
}

pub fn load_or_create(path: &Path) -> Result<Vec<u8>> {
    match std::fs::symlink_metadata(path) {
        Ok(meta) => {
            check_private(path, &meta)?;
            let text = std::fs::read_to_string(path)?;
            let k = hex_decode(text.trim()).with_context(|| {
                format!("{} is not a valid authorization epoch key", path.display())
            })?;
            if k.len() < 32 {
                bail!("{} is not a valid authorization epoch key", path.display());
            }
            Ok(k)
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            if let Some(dir) = path.parent() {
                std::fs::create_dir_all(dir)?;
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt;
                    let _ = std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700));
                }
            }
            let hex = crate::operator_auth::random_hex(32)?;
            let mut opts = std::fs::OpenOptions::new();
            opts.write(true).create_new(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                opts.mode(0o600);
            }
            match opts.open(path) {
                Ok(mut f) => {
                    use std::io::Write;
                    f.write_all(format!("{hex}\n").as_bytes())?;
                    f.sync_all()?;
                    hex_decode(&hex)
                }
                // Another process created it first: use that one.
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => load_or_create(path),
                Err(e) => Err(e).with_context(|| format!("creating {}", path.display())),
            }
        }
        Err(e) => Err(e).with_context(|| format!("reading {}", path.display())),
    }
}

fn hex_decode(h: &str) -> Result<Vec<u8>> {
    if !h.len().is_multiple_of(2) || !h.chars().all(|c| c.is_ascii_hexdigit()) {
        bail!("not hex");
    }
    Ok((0..h.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&h[i..i + 2], 16).unwrap_or(0))
        .collect())
}

/// HMAC-SHA256 under the authorization epoch key over `domain`, a zero byte and
/// `data`; hex.
pub fn mac(domain: &str, data: &str) -> Result<String> {
    Ok(mac_with(&key()?, domain, data))
}

pub fn mac_with(key: &[u8], domain: &str, data: &str) -> String {
    let mut m = Hmac::<Sha256>::new_from_slice(key).expect("HMAC takes any key length");
    m.update(domain.as_bytes());
    m.update(&[0]);
    m.update(data.as_bytes());
    m.finalize()
        .into_bytes()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// Constant-time comparison of two hex MACs.
pub fn verify(domain: &str, data: &str, given: Option<&str>) -> Result<bool> {
    let Some(given) = given else { return Ok(false) };
    let expected = mac(domain, data)?;
    if expected.len() != given.len() {
        return Ok(false);
    }
    Ok(expected
        .bytes()
        .zip(given.bytes())
        .fold(0u8, |acc, (a, b)| acc | (a ^ b))
        == 0)
}

// ── sealed settings ──────────────────────────────────────────────────────
