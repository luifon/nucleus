//! Signed node requests (ADR-047 §1).
//!
//! Every request to a node daemon carries an Ed25519 signature over a
//! canonical string. The caller's private key stays on the calling machine
//! (`[nodes] key_file`, mode 0600); a node holds only public keys
//! (`[[nodes.callers]]`), so a compromised node cannot forge requests to
//! another one.
//!
//! The canonical string binds the request to one node, one caller and one
//! moment:
//!
//! ```text
//! nucleus-node-v1
//! <target node name>
//! <caller name>
//! <METHOD>
//! <path and query>
//! <unix seconds>
//! <nonce>
//! <hex sha256 of the body>
//! ```
//!
//! A request from a test instance (`[instance] test`, ADR-049 §6 step 2)
//! carries [`HEADER_INSTANCE`] = [`INSTANCE_TEST`], and its canonical string
//! starts with `nucleus-node-v1-test` instead ([`canonical_for`]). A daemon
//! accepts a request only when the caller's statement equals its own mode,
//! so a test instance and a live instance never accept each other's
//! requests; a daemon of an older build checks the `nucleus-node-v1` string
//! and so refuses a test caller's signature.
//!
//! The daemon refuses a timestamp outside `[nodes] clock_skew_secs`, a
//! timestamp from before the daemon started (no skew allowance backwards:
//! the nonce cache starts empty, so a request signed before a restart could
//! otherwise be replayed once), and a nonce it has already seen within the
//! window ([`NonceCache`]); so a captured request cannot be replayed, to the
//! same node or to another.

use anyhow::{bail, Context, Result};
use base64::Engine;
use ring::signature::{Ed25519KeyPair, KeyPair, UnparsedPublicKey, ED25519};
use sha2::{Digest, Sha256};
use std::collections::{HashMap, VecDeque};
use std::path::Path;

pub const HEADER_CALLER: &str = "x-nucleus-caller";
pub const HEADER_TIMESTAMP: &str = "x-nucleus-timestamp";
pub const HEADER_NONCE: &str = "x-nucleus-nonce";
pub const HEADER_SIGNATURE: &str = "x-nucleus-signature";
/// The caller's statement that it is a test instance (ADR-049 §6 step 2).
pub const HEADER_INSTANCE: &str = "x-nucleus-instance";
/// The value of [`HEADER_INSTANCE`] a test instance sends. No other value is
/// accepted; a live instance sends no header.
pub const INSTANCE_TEST: &str = "test";

const B64: base64::engine::GeneralPurpose = base64::engine::general_purpose::STANDARD;

/// The string a live instance's request signature covers.
pub fn canonical(target: &str, caller: &str, method: &str, path: &str, ts: i64, nonce: &str, body: &[u8]) -> String {
    canonical_for(false, target, caller, method, path, ts, nonce, body)
}

/// The string a request's signature covers; `test`: the caller is a test
/// instance.
#[allow(clippy::too_many_arguments)]
pub fn canonical_for(test: bool, target: &str, caller: &str, method: &str, path: &str, ts: i64, nonce: &str, body: &[u8]) -> String {
    let digest = Sha256::digest(body);
    let hex: String = digest.iter().map(|b| format!("{b:02x}")).collect();
    let version = if test { "nucleus-node-v1-test" } else { "nucleus-node-v1" };
    format!("{version}\n{target}\n{caller}\n{}\n{path}\n{ts}\n{nonce}\n{hex}", method.to_ascii_uppercase())
}

/// The caller's statement from its headers: `Some(true)` for a test
/// instance, `Some(false)` for no header (a live instance, or an older
/// build), `None` for any other value.
pub fn caller_is_test(value: Option<&str>) -> Option<bool> {
    match value {
        None => Some(false),
        Some(v) if v == INSTANCE_TEST => Some(true),
        Some(_) => None,
    }
}

/// A caller's signing key.
pub struct Signer {
    pair: Ed25519KeyPair,
}

impl Signer {
    pub fn from_pkcs8(der: &[u8]) -> Result<Self> {
        let pair = Ed25519KeyPair::from_pkcs8(der).map_err(|e| anyhow::anyhow!("not an Ed25519 PKCS#8 key: {e}"))?;
        Ok(Self { pair })
    }

    /// Load the key file, refusing one other users can read or that
    /// another user owns.
    pub fn load(path: &Path) -> Result<Self> {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        let meta = std::fs::metadata(path).with_context(|| format!("reading the node key {}", path.display()))?;
        if meta.permissions().mode() & 0o077 != 0 {
            bail!("the node key {} is readable by other users; chmod 600 it", path.display());
        }
        if meta.uid() != super::signer::current_uid() {
            bail!("the node key {} belongs to another user; it must be the signer broker's own file", path.display());
        }
        Self::from_pkcs8(&std::fs::read(path)?)
    }

    /// A new key as PKCS#8 bytes.
    pub fn generate() -> Result<Vec<u8>> {
        let rng = ring::rand::SystemRandom::new();
        let doc = Ed25519KeyPair::generate_pkcs8(&rng).map_err(|_| anyhow::anyhow!("generating a key failed"))?;
        Ok(doc.as_ref().to_vec())
    }

    /// Base64 public key, as `[[nodes.callers]] public_key` takes it.
    pub fn public_key_b64(&self) -> String {
        B64.encode(self.pair.public_key().as_ref())
    }

    pub fn sign(&self, canonical: &str) -> String {
        B64.encode(self.pair.sign(canonical.as_bytes()).as_ref())
    }
}

/// Verify a base64 signature with a base64 public key.
pub fn verify(public_key_b64: &str, canonical: &str, signature_b64: &str) -> bool {
    let (Ok(pk), Ok(sig)) = (B64.decode(public_key_b64.trim()), B64.decode(signature_b64.trim())) else {
        return false;
    };
    if pk.len() != 32 {
        return false;
    }
    UnparsedPublicKey::new(&ED25519, pk).verify(canonical.as_bytes(), &sig).is_ok()
}

/// A random nonce (128 bits, hex).
pub fn nonce() -> String {
    use ring::rand::SecureRandom;
    let mut b = [0u8; 16];
    ring::rand::SystemRandom::new().fill(&mut b).expect("system random");
    b.iter().map(|x| format!("{x:02x}")).collect()
}

/// Nonces seen within the clock-skew window, per caller.
pub struct NonceCache {
    window_secs: i64,
    seen: HashMap<String, i64>,
    order: VecDeque<(i64, String)>,
}

impl NonceCache {
    pub fn new(window_secs: u64) -> Self {
        Self { window_secs: window_secs as i64, seen: HashMap::new(), order: VecDeque::new() }
    }

    /// Record `caller`/`nonce` at `ts`; false when it was already seen.
    pub fn check_and_insert(&mut self, caller: &str, nonce: &str, ts: i64, now: i64) -> bool {
        // Entries older than twice the window can no longer pass the
        // timestamp check, so they cannot be replayed.
        while let Some((t, _)) = self.order.front() {
            if *t >= now - 2 * self.window_secs {
                break;
            }
            let (_, k) = self.order.pop_front().unwrap();
            self.seen.remove(&k);
        }
        let key = format!("{caller}\n{nonce}");
        if self.seen.contains_key(&key) {
            return false;
        }
        self.seen.insert(key.clone(), ts);
        self.order.push_back((now, key));
        true
    }
}

/// Why a signed request was refused. The daemon logs it and answers with a
/// generic refusal.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Refusal {
    MissingHeader(&'static str),
    UnknownCaller,
    NotFromTailnet,
    WrongPeer,
    BadSignature,
    Stale,
    Replayed,
    /// The caller is a test instance and this daemon is not, or the other
    /// way round (ADR-049 §6 step 2).
    InstanceMismatch,
}

/// Check one request's signature fields. Pure apart from the nonce cache.
#[allow(clippy::too_many_arguments)]
pub fn check(
    test_instance: bool,
    public_key_b64: &str,
    target: &str,
    caller: &str,
    method: &str,
    path: &str,
    ts: i64,
    nonce: &str,
    body: &[u8],
    signature: &str,
    now: i64,
    not_before: i64,
    skew_secs: u64,
    nonces: &mut NonceCache,
) -> std::result::Result<(), Refusal> {
    if nonce.len() < 16 || nonce.len() > 128 {
        return Err(Refusal::MissingHeader(HEADER_NONCE));
    }
    let skew = skew_secs as i64;
    // `not_before` is the daemon's start: its nonce cache knows nothing
    // older, so nothing signed earlier is accepted (review L1).
    if (now - ts).abs() > skew || ts < not_before {
        return Err(Refusal::Stale);
    }
    if !verify(public_key_b64, &canonical_for(test_instance, target, caller, method, path, ts, nonce, body), signature) {
        return Err(Refusal::BadSignature);
    }
    if !nonces.check_and_insert(caller, nonce, ts, now) {
        return Err(Refusal::Replayed);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sign_verify_and_refusals() {
        let s = Signer::from_pkcs8(&Signer::generate().unwrap()).unwrap();
        let other = Signer::from_pkcs8(&Signer::generate().unwrap()).unwrap();
        let pk = s.public_key_b64();
        let body = br#"{"x":1}"#;
        let c = canonical("homelab", "mac", "post", "/v1/sessions", 1000, "00112233445566778899aabbccddeeff", body);
        let sig = s.sign(&c);
        let mut n = NonceCache::new(60);
        let go = |n: &mut NonceCache, target: &str, sig: &str, ts: i64, now: i64, body: &[u8], nonce: &str| {
            check(false, &pk, target, "mac", "POST", "/v1/sessions", ts, nonce, body, sig, now, 0, 60, n)
        };
        let nonce = "00112233445566778899aabbccddeeff";
        assert_eq!(go(&mut n, "homelab", &sig, 1000, 1010, body, nonce), Ok(()));
        // The same request again is a replay.
        assert_eq!(go(&mut n, "homelab", &sig, 1000, 1011, body, nonce), Err(Refusal::Replayed));
        // Another target, body, key or a stale time fails.
        let mut n = NonceCache::new(60);
        assert_eq!(go(&mut n, "other", &sig, 1000, 1010, body, nonce), Err(Refusal::BadSignature));
        assert_eq!(go(&mut n, "homelab", &sig, 1000, 1010, b"{}", nonce), Err(Refusal::BadSignature));
        assert_eq!(go(&mut n, "homelab", &other.sign(&c), 1000, 1010, body, nonce), Err(Refusal::BadSignature));
        assert_eq!(go(&mut n, "homelab", &sig, 1000, 1100, body, nonce), Err(Refusal::Stale));
        assert_eq!(go(&mut n, "homelab", "!!", 1000, 1010, body, nonce), Err(Refusal::BadSignature));
        assert_eq!(go(&mut n, "homelab", &sig, 1000, 1010, body, "short"), Err(Refusal::MissingHeader(HEADER_NONCE)));
        // A request signed before the daemon started (beyond the skew) is refused.
        assert_eq!(
            check(false, &pk, "homelab", "mac", "POST", "/v1/sessions", 1000, nonce, body, &sig, 1000, 2000, 60, &mut n),
            Err(Refusal::Stale)
        );
        // Review L1: a request captured at T and replayed after a restart at
        // T+5 (inside the skew, with an empty nonce cache) is refused too.
        let mut fresh = NonceCache::new(60);
        assert_eq!(
            check(false, &pk, "homelab", "mac", "POST", "/v1/sessions", 1000, nonce, body, &sig, 1006, 1005, 60, &mut fresh),
            Err(Refusal::Stale)
        );
        // Signed at the restart second itself: accepted.
        assert_eq!(
            check(false, &pk, "homelab", "mac", "POST", "/v1/sessions", 1000, nonce, body, &sig, 1001, 1000, 60, &mut fresh),
            Ok(())
        );
    }

    #[test]
    fn nonce_cache_forgets_old_entries() {
        let mut n = NonceCache::new(10);
        assert!(n.check_and_insert("a", "n1", 0, 0));
        assert!(!n.check_and_insert("a", "n1", 0, 5));
        assert!(n.check_and_insert("b", "n1", 0, 5));
        assert!(n.check_and_insert("a", "n1", 30, 30));
    }

    #[test]
    fn key_file_permissions() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("k");
        std::fs::write(&p, Signer::generate().unwrap()).unwrap();
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert!(Signer::load(&p).is_err());
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o600)).unwrap();
        assert!(Signer::load(&p).is_ok());
    }
}
