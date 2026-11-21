//! The dashboard's device cookie (ADR-049 dashboard access, ruled
//! 2026-11-20): the READ level of the dashboard. A device gets it when it
//! completes an unlock (a TOTP code or a passkey); it lasts `[approvals.dashboard]
//! device_days` (default 30) and never allows a state change.
//!
//! The cookie is `v1.<epoch>.<expiry>.<mac>`: an HMAC-SHA256 over the
//! instance (the canonical workspace root), the epoch and the expiry, with a
//! key that lives where the unlock's own secret lives: the folder of
//! `[approvals.dashboard] totp_secret_file` (`~/.config/nucleus/` by
//! default), file `dashboard-device-key` (mode 0600). Every session kind's
//! sandbox denies that folder, the runner sandbox reads nothing outside its
//! clone and private folder, and the approvals hook refuses reads of the key.
//! A process cannot make a cookie: it needs the one-time code or the
//! passkey. `nucleus approvals lock-devices` (the operator's terminal) and
//! the dashboard's "lock all devices" raise the epoch in
//! `dashboard-device-epoch`: every cookie issued before is void.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use ring::hmac;

const DOMAIN: &str = "nucleus-dashboard-device-v1";
pub const KEY_FILE: &str = "dashboard-device-key";
pub const EPOCH_FILE: &str = "dashboard-device-epoch";

/// The folder of the TOTP secret (where the device key lives).
fn dir_of(totp_secret_file: &str) -> PathBuf {
    let p = super::totp::expand(totp_secret_file);
    p.parent().map(Path::to_path_buf).unwrap_or_else(|| PathBuf::from("."))
}

pub fn key_path(totp_secret_file: &str) -> PathBuf {
    dir_of(totp_secret_file).join(KEY_FILE)
}

pub fn epoch_path(totp_secret_file: &str) -> PathBuf {
    dir_of(totp_secret_file).join(EPOCH_FILE)
}

fn write_private(path: &Path, bytes: &[u8]) -> Result<()> {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    let dir = path.parent().context("a file in a folder")?;
    std::fs::create_dir_all(dir)?;
    let tmp = dir.join(format!(".{}.{}.tmp", path.file_name().and_then(|n| n.to_str()).unwrap_or("f"), std::process::id()));
    {
        let mut f = std::fs::OpenOptions::new().write(true).create(true).truncate(true).mode(0o600).open(&tmp)?;
        f.write_all(bytes)?;
        f.sync_all()?;
    }
    std::fs::rename(&tmp, path)?;
    Ok(())
}

/// The key, created (32 random bytes, mode 0600) when missing.
pub fn load_or_create_key(totp_secret_file: &str) -> Result<Vec<u8>> {
    let p = key_path(totp_secret_file);
    match std::fs::read(&p) {
        Ok(k) if k.len() == 32 => Ok(k),
        Ok(_) => anyhow::bail!("{} is not a 32-byte key", p.display()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            let hex = super::random_hex(32)?;
            let k: Vec<u8> = (0..32).map(|i| u8::from_str_radix(&hex[2 * i..2 * i + 2], 16).unwrap_or(0)).collect();
            write_private(&p, &k)?;
            // L-7: the epoch is written with the key, so a missing epoch file
            // afterwards means it was removed.
            write_epoch(totp_secret_file, &k, 0)?;
            Ok(k)
        }
        Err(e) => Err(e).with_context(|| format!("reading {}", p.display())),
    }
}

fn epoch_mac(key: &[u8], n: u64) -> String {
    let k = hmac::Key::new(hmac::HMAC_SHA256, key);
    hmac::sign(&k, format!("nucleus-device-epoch|{n}").as_bytes()).as_ref().iter().map(|b| format!("{b:02x}")).collect()
}

fn write_epoch(totp_secret_file: &str, key: &[u8], n: u64) -> Result<()> {
    write_private(&epoch_path(totp_secret_file), format!("{n}.{}", epoch_mac(key, n)).as_bytes())
}

/// The current epoch, authenticated (S3 fix round, L-7): the file holds the
/// number and its MAC under the device key. `None` when the key exists and
/// the epoch file is missing, unreadable, unsigned or its MAC is wrong:
/// every device cookie is refused until the next unlock writes a new epoch.
/// `Some(0)` only when there is no key yet (no cookie can verify then).
pub fn epoch(totp_secret_file: &str) -> Option<u64> {
    let key = match std::fs::read(key_path(totp_secret_file)) {
        Ok(k) if k.len() == 32 => k,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Some(0),
        _ => return None,
    };
    let text = std::fs::read_to_string(epoch_path(totp_secret_file)).ok()?;
    let (n, mac) = text.trim().split_once('.')?;
    let n: u64 = n.parse().ok()?;
    // Compared as a MAC check (constant time), not as text.
    let k = hmac::Key::new(hmac::HMAC_SHA256, &key);
    let tag: Vec<u8> = (0..mac.len() / 2).map(|i| mac.get(2 * i..2 * i + 2).and_then(|h| u8::from_str_radix(h, 16).ok())).collect::<Option<_>>()?;
    hmac::verify(&k, format!("nucleus-device-epoch|{n}").as_bytes(), &tag).ok()?;
    Some(n)
}

/// Lock all devices: raise the epoch (every cookie issued before is void).
/// A missing or invalid epoch file starts above the number it held.
pub fn lock_all(totp_secret_file: &str) -> Result<u64> {
    let key = load_or_create_key(totp_secret_file)?;
    let shown = std::fs::read_to_string(epoch_path(totp_secret_file)).ok().and_then(|t| t.trim().split('.').next().and_then(|n| n.parse::<u64>().ok()));
    let next = epoch(totp_secret_file).or(shown).unwrap_or(0) + 1;
    write_epoch(totp_secret_file, &key, next)?;
    Ok(next)
}

/// The instance a cookie is bound to: the canonical workspace root.
pub fn instance_of(workspace_root: &Path) -> String {
    workspace_root.canonicalize().unwrap_or_else(|_| workspace_root.to_path_buf()).to_string_lossy().into_owned()
}

fn mac(key: &[u8], instance: &str, epoch: u64, expiry: u64) -> String {
    let k = hmac::Key::new(hmac::HMAC_SHA256, key);
    let tag = hmac::sign(&k, format!("{DOMAIN}\n{instance}\n{epoch}\n{expiry}").as_bytes());
    tag.as_ref().iter().map(|b| format!("{b:02x}")).collect()
}

/// A cookie value for `instance` at `epoch`, valid until `expiry` (Unix
/// seconds).
pub fn issue(key: &[u8], instance: &str, epoch: u64, expiry: u64) -> String {
    format!("v1.{epoch}.{expiry}.{}", mac(key, instance, epoch, expiry))
}

/// Whether `token` is a cookie of `instance` at the current `epoch`, not
/// expired at `now` (Unix seconds).
pub fn verify(key: &[u8], instance: &str, epoch: u64, token: &str, now: u64) -> bool {
    let mut it = token.split('.');
    let (Some("v1"), Some(e), Some(x), Some(m), None) = (it.next(), it.next(), it.next(), it.next(), it.next()) else { return false };
    let (Ok(e), Ok(x)) = (e.parse::<u64>(), x.parse::<u64>()) else { return false };
    if e != epoch || x <= now {
        return false;
    }
    let k = hmac::Key::new(hmac::HMAC_SHA256, key);
    let Ok(tag) = (0..m.len() / 2).map(|i| u8::from_str_radix(m.get(2 * i..2 * i + 2).unwrap_or("zz"), 16)).collect::<std::result::Result<Vec<u8>, _>>() else { return false };
    hmac::verify(&k, format!("{DOMAIN}\n{instance}\n{e}\n{x}").as_bytes(), &tag).is_ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_cookie_is_bound_to_its_instance_epoch_and_expiry() {
        let d = tempfile::tempdir().unwrap();
        let secret = d.path().join("operator-totp").to_string_lossy().into_owned();
        let k = load_or_create_key(&secret).unwrap();
        assert_eq!(load_or_create_key(&secret).unwrap(), k, "created once");
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(std::fs::metadata(key_path(&secret)).unwrap().permissions().mode() & 0o777, 0o600);
        let t = issue(&k, "/ws", 0, 2000);
        assert!(verify(&k, "/ws", 0, &t, 1000));
        assert!(!verify(&k, "/other", 0, &t, 1000), "another instance");
        assert!(!verify(&k, "/ws", 0, &t, 2000), "expired");
        assert!(!verify(&[7u8; 32], "/ws", 0, &t, 1000), "another key");
        assert!(!verify(&k, "/ws", 0, &t.replace("v1.0.2000", "v1.0.9999"), 1000), "a changed expiry");
        assert_eq!(lock_all(&secret).unwrap(), 1);
        assert!(!verify(&k, "/ws", epoch(&secret).unwrap(), &t, 1000), "locked: the epoch moved");
        // L-7: a removed, unsigned or forged epoch file refuses every cookie.
        let t1 = issue(&k, "/ws", 1, 2000);
        assert!(verify(&k, "/ws", epoch(&secret).unwrap(), &t1, 1000));
        std::fs::remove_file(epoch_path(&secret)).unwrap();
        assert_eq!(epoch(&secret), None, "a removed epoch file is no epoch 0");
        std::fs::write(epoch_path(&secret), "0").unwrap();
        assert_eq!(epoch(&secret), None, "unsigned");
        std::fs::write(epoch_path(&secret), format!("0.{}", "0".repeat(64))).unwrap();
        assert_eq!(epoch(&secret), None, "a wrong MAC");
        assert_eq!(lock_all(&secret).unwrap(), 1, "the next unlock writes a new epoch");
        assert!(!verify(&k, "/ws", 0, "garbage", 1000));
    }
}
