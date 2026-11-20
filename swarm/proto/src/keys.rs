//! Ed25519 keys for reports and answers (ADR-049 §2.7: "The decider trusts a
//! node's key"). A key file holds PKCS#8 bytes, mode 0600, owned by the user
//! that signs with it; public keys travel as base64.

use base64::Engine;
use ring::signature::{Ed25519KeyPair, KeyPair, UnparsedPublicKey, ED25519};
use std::path::Path;

const B64: base64::engine::GeneralPurpose = base64::engine::general_purpose::STANDARD;

/// A private key that signs.
pub struct SigningKey {
    pair: Ed25519KeyPair,
}

impl SigningKey {
    pub fn from_pkcs8(der: &[u8]) -> Result<Self, String> {
        Ed25519KeyPair::from_pkcs8(der).map(|pair| Self { pair }).map_err(|e| format!("not an Ed25519 PKCS#8 key: {e}"))
    }

    /// Load a key file, refusing one that other users can read or that
    /// another user owns.
    pub fn load(path: &Path) -> Result<Self, String> {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        let meta = std::fs::metadata(path).map_err(|e| format!("reading the key {}: {e}", path.display()))?;
        if meta.permissions().mode() & 0o077 != 0 {
            return Err(format!("the key {} is readable by other users; chmod 600 it", path.display()));
        }
        // SAFETY: getuid has no preconditions.
        if meta.uid() != unsafe { libc::getuid() } {
            return Err(format!("the key {} belongs to another user", path.display()));
        }
        let der = std::fs::read(path).map_err(|e| format!("reading the key {}: {e}", path.display()))?;
        Self::from_pkcs8(&der)
    }

    /// A new key as PKCS#8 bytes.
    pub fn generate() -> Result<Vec<u8>, String> {
        let rng = ring::rand::SystemRandom::new();
        Ed25519KeyPair::generate_pkcs8(&rng).map(|d| d.as_ref().to_vec()).map_err(|_| "generating a key failed".to_string())
    }

    /// Write a new key file at `path` (mode 0600, created new: an existing
    /// file is never replaced). Returns the public key.
    pub fn create_file(path: &Path) -> Result<String, String> {
        use std::io::Write;
        use std::os::unix::fs::OpenOptionsExt;
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir).map_err(|e| format!("creating {}: {e}", dir.display()))?;
        }
        let der = Self::generate()?;
        let mut f = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(path)
            .map_err(|e| format!("creating the key {}: {e}", path.display()))?;
        f.write_all(&der).and_then(|()| f.sync_all()).map_err(|e| format!("writing the key {}: {e}", path.display()))?;
        Ok(Self::from_pkcs8(&der)?.public_key_b64())
    }

    /// The base64 public key.
    pub fn public_key_b64(&self) -> String {
        B64.encode(self.pair.public_key().as_ref())
    }

    /// The base64 signature of `message`.
    pub fn sign(&self, message: &[u8]) -> String {
        B64.encode(self.pair.sign(message).as_ref())
    }
}

/// Whether `public_key_b64` is a well-formed Ed25519 public key.
pub fn valid_public_key(public_key_b64: &str) -> bool {
    B64.decode(public_key_b64.trim()).is_ok_and(|k| k.len() == 32)
}

/// Verify a base64 signature of `message` with a base64 public key.
pub fn verify(public_key_b64: &str, message: &[u8], signature_b64: &str) -> bool {
    let (Ok(pk), Ok(sig)) = (B64.decode(public_key_b64.trim()), B64.decode(signature_b64.trim())) else {
        return false;
    };
    pk.len() == 32 && UnparsedPublicKey::new(&ED25519, pk).verify(message, &sig).is_ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_key_file_signs_and_is_refused_when_others_can_read_it() {
        use std::os::unix::fs::PermissionsExt;
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("k/report.key");
        let public = SigningKey::create_file(&p).unwrap();
        assert!(SigningKey::create_file(&p).is_err(), "an existing key is never replaced");
        let k = SigningKey::load(&p).unwrap();
        assert_eq!(k.public_key_b64(), public);
        let sig = k.sign(b"m");
        assert!(verify(&public, b"m", &sig) && !verify(&public, b"n", &sig));
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o640)).unwrap();
        assert!(SigningKey::load(&p).is_err());
        assert!(valid_public_key(&public) && !valid_public_key("abc"));
    }
}
