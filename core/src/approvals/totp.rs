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
    let tmp = temp_path(path);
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

/// The sidecar extensions of the secret file ([`sidecar`]): the used-code
/// record, the lock and the check state. Each is protected as the secret is
/// (`seal::Protected`, the ADR-041 sandbox `denyWrite`).
pub const SIDECARS: [&str; 3] = ["used", "locked", "state"];

/// The temporary file [`write_new_secret`] writes before the rename.
pub fn temp_path(secret: &Path) -> PathBuf {
    secret.with_extension("tmp")
}

/// `<secret file>.<ext>`: the files kept next to the secret (same folder,
/// same protection).
pub fn sidecar(secret: &Path, ext: &str) -> PathBuf {
    let mut name = secret.file_name().map(|n| n.to_os_string()).unwrap_or_default();
    name.push(format!(".{ext}"));
    secret.with_file_name(name)
}

/// Wrong codes in this window count toward one lockout.
pub const FAILURE_WINDOW_SECS: u64 = 300;
/// Wrong codes in the window that start a lockout.
pub const MAX_FAILURES: usize = 5;
/// The first lockout lasts this long; each next one twice as long.
pub const FIRST_LOCKOUT_SECS: u64 = 300;
/// After this many lockouts in a row the code check stays locked until the
/// operator runs `nucleus approvals totp-unlock` in a terminal.
pub const HARD_LOCK_AFTER: u32 = 4;

/// The code-check state shared by the dashboard and the CLI
/// (`<secret>.state`): the newest step used (a code is never accepted twice,
/// on either path), recent wrong codes and the lockouts (review M6).
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct CheckState {
    #[serde(default)]
    pub last_step: Option<u64>,
    #[serde(default)]
    pub failures: Vec<u64>,
    #[serde(default)]
    pub lockouts: u32,
    #[serde(default)]
    pub locked_until: Option<u64>,
    #[serde(default)]
    pub hard_locked: bool,
}

/// What one code check gave.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CodeCheck {
    /// The code is valid and was not used before.
    Accepted,
    /// Wrong, or used before.
    Wrong,
    /// Wrong, and this one started a lockout (`n`-th in a row).
    LockedNow { until: u64, lockout: u32, hard: bool },
    /// Locked: no code is checked until `until` (unix seconds).
    Locked { until: u64 },
    /// Locked until the operator's terminal runs `totp-unlock`.
    HardLocked,
}

impl CheckState {
    /// Apply one code (pure; `valid_step` is the step the code matched).
    pub fn apply(&mut self, valid_step: Option<u64>, now: u64) -> CodeCheck {
        if self.hard_locked {
            return CodeCheck::HardLocked;
        }
        if let Some(until) = self.locked_until {
            if now < until {
                return CodeCheck::Locked { until };
            }
            self.locked_until = None;
        }
        self.failures.retain(|t| now.saturating_sub(*t) <= FAILURE_WINDOW_SECS);
        match valid_step {
            Some(step) if self.last_step.is_none_or(|l| step > l) => {
                self.last_step = Some(step);
                self.failures.clear();
                self.lockouts = 0;
                CodeCheck::Accepted
            }
            _ => {
                self.failures.push(now);
                if self.failures.len() < MAX_FAILURES {
                    return CodeCheck::Wrong;
                }
                self.failures.clear();
                self.lockouts += 1;
                if self.lockouts >= HARD_LOCK_AFTER {
                    self.hard_locked = true;
                    return CodeCheck::LockedNow { until: u64::MAX, lockout: self.lockouts, hard: true };
                }
                let until = now + FIRST_LOCKOUT_SECS * (1u64 << (self.lockouts - 1).min(16));
                self.locked_until = Some(until);
                CodeCheck::LockedNow { until, lockout: self.lockouts, hard: false }
            }
        }
    }
}

fn with_state<T>(secret_path: &Path, f: impl FnOnce(&mut CheckState) -> T) -> Result<T> {
    use std::io::{Read, Seek, SeekFrom, Write};
    let p = sidecar(secret_path, "state");
    let mut opts = std::fs::OpenOptions::new();
    opts.read(true).write(true).create(true).truncate(false);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let mut file = opts.open(&p).with_context(|| format!("opening {}", p.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::io::AsRawFd;
        // SAFETY: a valid descriptor; the lock ends when the file closes.
        if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX) } != 0 {
            bail!("locking {}", p.display());
        }
    }
    let mut text = String::new();
    file.read_to_string(&mut text)?;
    // An unreadable state counts as hard-locked: fail closed.
    let mut st: CheckState = if text.trim().is_empty() {
        CheckState::default()
    } else {
        serde_json::from_str(&text).unwrap_or(CheckState { hard_locked: true, ..Default::default() })
    };
    let out = f(&mut st);
    file.set_len(0)?;
    file.seek(SeekFrom::Start(0))?;
    file.write_all(serde_json::to_string(&st)?.as_bytes())?;
    file.sync_all()?;
    Ok(out)
}

/// Check `code` against the secret at `secret_path`, with the shared replay
/// and lockout state.
pub fn check_code(secret_path: &Path, code: &str, unix: u64) -> Result<CodeCheck> {
    let secret = read_secret(secret_path)?;
    let step = verify(&secret, code, unix);
    with_state(secret_path, |st| st.apply(step, unix))
}

/// End a lockout, hard or not (the operator's terminal).
pub fn clear_lock(secret_path: &Path) -> Result<()> {
    with_state(secret_path, |st| {
        st.hard_locked = false;
        st.locked_until = None;
        st.lockouts = 0;
        st.failures.clear();
    })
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

    #[test]
    fn lockouts_escalate_then_hold_until_the_terminal_clears_them() {
        let mut st = CheckState::default();
        let mut now = 1_000_000;
        for _ in 0..MAX_FAILURES - 1 {
            assert_eq!(st.apply(None, now), CodeCheck::Wrong);
        }
        let CodeCheck::LockedNow { until, lockout: 1, hard: false } = st.apply(None, now) else { panic!() };
        assert_eq!(until, now + FIRST_LOCKOUT_SECS);
        // A valid code is not even checked while locked.
        assert_eq!(st.apply(Some(99), now + 1), CodeCheck::Locked { until });
        now = until;
        for _ in 0..MAX_FAILURES - 1 {
            st.apply(None, now);
        }
        let CodeCheck::LockedNow { until, lockout: 2, .. } = st.apply(None, now) else { panic!() };
        assert_eq!(until, now + 2 * FIRST_LOCKOUT_SECS, "the second lockout is twice as long");
        for _ in 2..HARD_LOCK_AFTER {
            now = st.locked_until.unwrap();
            for _ in 0..MAX_FAILURES {
                st.apply(None, now);
            }
        }
        assert!(st.hard_locked);
        assert_eq!(st.apply(Some(99), now + 10_000_000), CodeCheck::HardLocked);
    }

    #[test]
    fn a_code_is_accepted_once_across_the_shared_state() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("totp");
        let secret = write_new_secret(&p, false).unwrap();
        let now = 1_700_000_000;
        let code = format!("{:06}", code_at(&secret, now / STEP_SECS, DIGITS));
        assert_eq!(check_code(&p, &code, now).unwrap(), CodeCheck::Accepted);
        assert_eq!(check_code(&p, &code, now).unwrap(), CodeCheck::Wrong, "replayed on the other path");
        clear_lock(&p).unwrap();
    }
}
