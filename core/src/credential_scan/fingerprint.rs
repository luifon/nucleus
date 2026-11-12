//! Keyed fingerprints of credential values (ADR-045 §5).
//!
//! A fingerprint is HMAC-SHA256 of the value under a 32-byte key that is
//! created once per machine (`.nucleus/secrets/fingerprint.key`, mode 0600)
//! and never leaves it. The same value found in several places gets the
//! same fingerprint, so the report groups it, and the report holds no value
//! and no unkeyed hash of one.
//!
//! Residual: anyone who can read both the key and a report can test
//! guesses of a weak password against a fingerprint offline. Both files are
//! readable only by the operator's user, who can already read the stores
//! the values came from.

use anyhow::{Context, Result, bail};
use hmac::{Hmac, Mac};
use sha2::{Digest, Sha256};
use std::path::Path;
use zeroize::Zeroizing;

pub const KEY_FILE: &str = "fingerprint.key";
const KEY_LEN: usize = 32;

/// The per-machine fingerprint key, held in memory that is zeroed on drop.
pub struct Key(Zeroizing<[u8; KEY_LEN]>);

impl Key {
    /// Read the key from `dir`, creating it (mode 0600, created exclusively)
    /// when it does not exist. A key file of the wrong size, or readable by
    /// other users, is an error.
    pub fn load_or_create(dir: &Path) -> Result<Self> {
        use std::io::{Read, Write};
        use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
        let path = dir.join(KEY_FILE);
        match std::fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(&path) {
            Ok(mut f) => {
                let mut k = Zeroizing::new([0u8; KEY_LEN]);
                getrandom::getrandom(&mut k[..]).map_err(|e| anyhow::anyhow!("reading random bytes for the fingerprint key: {e}"))?;
                f.write_all(&k[..])?;
                f.sync_all()?;
                return Ok(Self(k));
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(e) => return Err(e).with_context(|| format!("creating {}", path.display())),
        }
        let meta = std::fs::symlink_metadata(&path)?;
        if !meta.is_file() {
            bail!("{} is not a regular file", path.display());
        }
        if meta.mode() & 0o077 != 0 {
            bail!("{} must be readable only by its owner (mode 0600)", path.display());
        }
        let mut f = std::fs::File::open(&path)?;
        let mut k = Zeroizing::new([0u8; KEY_LEN]);
        f.read_exact(&mut k[..]).with_context(|| format!("reading {}", path.display()))?;
        let mut rest = [0u8; 1];
        if f.read(&mut rest)? != 0 {
            bail!("{} is longer than {KEY_LEN} bytes", path.display());
        }
        Ok(Self(k))
    }

    /// A key from fixed bytes, for tests.
    pub fn from_bytes(bytes: [u8; KEY_LEN]) -> Self {
        Self(Zeroizing::new(bytes))
    }

    /// The fingerprint of `value`: the first 128 bits of the HMAC, in hex.
    pub fn fingerprint(&self, value: &str) -> String {
        let mut mac = <Hmac<Sha256> as Mac>::new_from_slice(&self.0[..]).expect("any key length");
        mac.update(value.as_bytes());
        hex(&mac.finalize().into_bytes()[..16])
    }

    /// Identifies the key in a report (first 32 bits of SHA-256 of the
    /// key), so a cleanup refuses a report made under another key.
    pub fn id(&self) -> String {
        hex(&Sha256::digest(&self.0[..])[..4])
    }
}

fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

/// The masked form of a finding: its kinds and its length in characters.
pub fn masked(kinds: &[&str], value: &str) -> String {
    format!("{}, {} characters", kinds.join("+"), value.chars().count())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn same_value_same_fingerprint_and_no_value_in_output() {
        let k = Key::from_bytes([7; KEY_LEN]);
        let a = k.fingerprint("Rt7-casa-99");
        assert_eq!(a, k.fingerprint("Rt7-casa-99"));
        assert_ne!(a, k.fingerprint("Rt7-casa-98"));
        assert_ne!(a, Key::from_bytes([8; KEY_LEN]).fingerprint("Rt7-casa-99"));
        assert_eq!(a.len(), 32);
        assert_eq!(masked(&["labeled-secret"], "Rt7-casa-99"), "labeled-secret, 11 characters");
    }

    #[test]
    fn key_file_is_created_once_and_checked() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let a = Key::load_or_create(dir.path()).unwrap();
        let b = Key::load_or_create(dir.path()).unwrap();
        assert_eq!(a.fingerprint("x"), b.fingerprint("x"));
        let path = dir.path().join(KEY_FILE);
        assert_eq!(std::fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o600);
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert!(Key::load_or_create(dir.path()).is_err());
    }
}
