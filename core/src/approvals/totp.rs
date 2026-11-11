//! TOTP codes (RFC 6238: HMAC-SHA1, 30-second steps, 6 digits) for the
//! dashboard's operator confirmation (ADR-040 §6).
//!
//! The secret is created by `nucleus approvals totp-setup`, which only a
//! terminal (no Claude session among its ancestors) may run, and is written
//! with mode 0600 to `[approvals.dashboard] totp_secret_file`, outside the
//! workspace. The dashboard reads it to check a code. See
//! `docs/ADR-040-implementation-notes.md` for what protects the file from a
//! session running as the same user (and what does not).

use anyhow::{bail, Context, Result};
use hmac::{Hmac, Mac};
use std::path::{Path, PathBuf};

pub const STEP_SECS: u64 = 30;
pub const DIGITS: u32 = 6;

/// The code for time step `counter`.
pub fn code_at(secret: &[u8], counter: u64, digits: u32) -> u32 {
    let mut mac = Hmac::<sha1::Sha1>::new_from_slice(secret).expect("HMAC takes any key length");
    mac.update(&counter.to_be_bytes());
    let h = mac.finalize().into_bytes();
    let off = (h[h.len() - 1] & 0x0f) as usize;
    let bin = ((h[off] as u32 & 0x7f) << 24) | ((h[off + 1] as u32) << 16) | ((h[off + 2] as u32) << 8) | h[off + 3] as u32;
    bin % 10u32.pow(digits)
}

/// The time step of a code `code` valid at `unix` seconds, one step of clock
/// drift either way, or `None`. Constant-time comparison per candidate.
pub fn verify(secret: &[u8], code: &str, unix: u64) -> Option<u64> {
    let code = code.trim();
    if code.len() != DIGITS as usize || !code.chars().all(|c| c.is_ascii_digit()) {
        return None;
    }
    let given: u32 = code.parse().ok()?;
    let now = unix / STEP_SECS;
    let mut hit = None;
    for c in [now.saturating_sub(1), now, now + 1] {
        let expected = code_at(secret, c, DIGITS);
        // Same work for every candidate.
        let eq = subtle_eq(expected, given);
        if eq && hit.is_none() {
            hit = Some(c);
        }
    }
    hit
}

fn subtle_eq(a: u32, b: u32) -> bool {
    (a ^ b) == 0
}

/// The secret in base32 (no padding), as authenticator apps take it.
pub fn encode(secret: &[u8]) -> String {
    data_encoding::BASE32_NOPAD.encode(secret)
}

pub fn decode(text: &str) -> Result<Vec<u8>> {
    let clean: String = text.chars().filter(|c| !c.is_whitespace() && *c != '=').collect::<String>().to_ascii_uppercase();
    data_encoding::BASE32_NOPAD.decode(clean.as_bytes()).context("the TOTP secret is not base32")
}

/// The `otpauth://` URI an authenticator app imports.
pub fn otpauth_uri(secret: &[u8]) -> String {
    format!("otpauth://totp/Nucleus:operator?secret={}&issuer=Nucleus&algorithm=SHA1&digits={DIGITS}&period={STEP_SECS}", encode(secret))
}

/// `~/` expanded.
pub fn expand(path: &str) -> PathBuf {
    match path.strip_prefix("~/") {
        Some(rest) => std::env::var("HOME").map(|h| PathBuf::from(h).join(rest)).unwrap_or_else(|_| PathBuf::from(path)),
        None => PathBuf::from(path),
    }
}

/// Read the secret file; refused unless it is a regular file readable only
/// by its owner.
pub fn read_secret(path: &Path) -> Result<Vec<u8>> {
    let meta = std::fs::symlink_metadata(path).with_context(|| format!("reading {}", path.display()))?;
    if !meta.file_type().is_file() {
        bail!("{} is not a regular file", path.display());
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if meta.permissions().mode() & 0o077 != 0 {
            bail!("{} must be readable by its owner only (chmod 600)", path.display());
        }
    }
    let secret = decode(std::fs::read_to_string(path)?.trim())?;
    if secret.len() < 16 {
        bail!("the TOTP secret in {} is too short", path.display());
    }
    Ok(secret)
}

/// Create a new secret file (mode 0600); refused when one exists unless
/// `force`.
pub fn write_new_secret(path: &Path, force: bool) -> Result<Vec<u8>> {
    if path.exists() && !force {
        bail!("{} exists; pass --force to replace it (every authenticator entry made from it stops working)", path.display());
    }
    let secret = hex_bytes(&super::random_hex(20)?);
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let tmp = path.with_extension("tmp");
    {
        use std::io::Write;
        let mut opts = std::fs::OpenOptions::new();
        opts.write(true).create(true).truncate(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        let mut f = opts.open(&tmp).with_context(|| format!("creating {}", tmp.display()))?;
        f.write_all(format!("{}\n", encode(&secret)).as_bytes())?;
        f.sync_all()?;
    }
    std::fs::rename(&tmp, path)?;
    Ok(secret)
}

fn hex_bytes(h: &str) -> Vec<u8> {
    (0..h.len()).step_by(2).filter_map(|i| u8::from_str_radix(&h[i..i + 2], 16).ok()).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rfc6238_sha1_vectors() {
        let secret = b"12345678901234567890";
        // RFC 6238 appendix B, SHA1, 8 digits.
        for (t, code) in [(59u64, 94287082u32), (1111111109, 7081804), (1111111111, 14050471), (1234567890, 89005924), (2000000000, 69279037)] {
            assert_eq!(code_at(secret, t / STEP_SECS, 8), code, "t={t}");
        }
        assert_eq!(code_at(secret, 59 / STEP_SECS, 6), 287082);
    }

    #[test]
    fn verify_accepts_one_step_of_drift_only() {
        let secret = b"12345678901234567890";
        let t = 1111111109;
        let code = format!("{:06}", code_at(secret, t / STEP_SECS, 6));
        assert_eq!(verify(secret, &code, t), Some(t / STEP_SECS));
        assert!(verify(secret, &code, t + STEP_SECS).is_some());
        assert!(verify(secret, &code, t + 3 * STEP_SECS).is_none());
        assert!(verify(secret, "12345", t).is_none());
        assert!(verify(secret, "abcdef", t).is_none());
    }

    #[test]
    fn secret_file_round_trip_and_permissions() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("totp");
        let s = write_new_secret(&p, false).unwrap();
        assert_eq!(s.len(), 20);
        assert_eq!(read_secret(&p).unwrap(), s);
        assert!(write_new_secret(&p, false).is_err());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o644)).unwrap();
            assert!(read_secret(&p).is_err());
        }
        assert!(otpauth_uri(&s).starts_with("otpauth://totp/Nucleus:operator?secret="));
    }
}
