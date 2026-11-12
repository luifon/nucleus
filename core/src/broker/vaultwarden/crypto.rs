//! The Bitwarden client-side cryptography the broker needs to read one
//! organization item (ADR-045 §1–§3).
//!
//! - The master key: PBKDF2-SHA256 over the master password with the
//!   lowercase e-mail as salt, or Argon2id with SHA-256 of that e-mail as
//!   salt, as the server's prelogin answer says.
//! - The server authentication hash: one PBKDF2-SHA256 round of the master
//!   key with the password as salt.
//! - The stretched master key: HKDF-Expand-SHA256 of the master key with
//!   the infos `enc` and `mac`.
//! - Type 2 cipher strings (`2.<iv>|<data>|<mac>`): AES-256-CBC with
//!   PKCS#7 padding and HMAC-SHA256 over IV and data, checked before
//!   decryption in constant time. Types 0 and 1 (no or weaker MAC) are
//!   refused.
//! - Type 4 cipher strings (`4.<data>`): RSA-OAEP-SHA1 under the account's
//!   public key (the organization key).
//!
//! Every key and every decrypted buffer is held in memory that is zeroed
//! on drop. Nothing here touches a file.

use aes::cipher::{BlockDecryptMut, KeyIvInit, block_padding::Pkcs7};
use base64::Engine;
use base64::engine::general_purpose::STANDARD as B64;
use hmac::{Hmac, Mac};
use sha2::{Digest, Sha256};
use zeroize::Zeroizing;

type HmacSha256 = Hmac<Sha256>;
type Aes256CbcDec = cbc::Decryptor<aes::Aes256>;

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum CryptoError {
    #[error("the cipher string is malformed")]
    Malformed,
    #[error("the cipher string type {0} is not accepted")]
    Type(String),
    #[error("the cipher string's MAC does not match (wrong key or altered data)")]
    Mac,
    #[error("the cipher string does not decrypt")]
    Decrypt,
    #[error("the key derivation parameters are out of range: {0}")]
    Kdf(String),
}

/// A 64-byte symmetric key: 32 bytes for AES-256, 32 for HMAC-SHA256.
pub struct SymKey(Zeroizing<[u8; 64]>);

impl SymKey {
    pub fn from_slice(b: &[u8]) -> Result<Self, CryptoError> {
        if b.len() != 64 {
            return Err(CryptoError::Malformed);
        }
        let mut k = Zeroizing::new([0u8; 64]);
        k.copy_from_slice(b);
        Ok(Self(k))
    }
    fn enc(&self) -> &[u8] {
        &self.0[..32]
    }
    fn mac(&self) -> &[u8] {
        &self.0[32..]
    }
    #[cfg(test)]
    pub fn bytes(&self) -> &[u8; 64] {
        &self.0
    }
}

impl std::fmt::Debug for SymKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("SymKey(..)")
    }
}

/// The account's key derivation, from the prelogin answer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kdf {
    Pbkdf2 { iterations: u32 },
    Argon2id { iterations: u32, memory_mib: u32, parallelism: u32 },
}

/// The lowest PBKDF2 work the broker derives with: Bitwarden's default
/// since 2023. A server that answers less is refused before anything is
/// derived (review M2: a lower count sent with the server hash is an
/// offline guessing aid for the master password).
pub const PBKDF2_MIN_ITERATIONS: u32 = 600_000;
/// Bitwarden's own Argon2id minimums (passes, MiB, lanes).
pub const ARGON2_MIN: (u32, u32, u32) = (2, 15, 1);

impl Kdf {
    /// The prelogin fields (`kdf` 0 = PBKDF2-SHA256, 1 = Argon2id), bounded
    /// so a hostile or broken server cannot make the broker spin or
    /// allocate without limit, and cannot lower the work below
    /// [`PBKDF2_MIN_ITERATIONS`] or Bitwarden's Argon2id minimums.
    pub fn from_prelogin(kdf: u8, iterations: u32, memory: Option<u32>, parallelism: Option<u32>) -> Result<Self, CryptoError> {
        match kdf {
            0 if (PBKDF2_MIN_ITERATIONS..=2_000_000).contains(&iterations) => Ok(Kdf::Pbkdf2 { iterations }),
            0 => Err(CryptoError::Kdf(format!("PBKDF2 iterations {iterations}"))),
            1 => {
                let memory_mib = memory.unwrap_or(64);
                let parallelism = parallelism.unwrap_or(4);
                let (t, m, p) = ARGON2_MIN;
                if !(t..=10).contains(&iterations) || !(m..=1024).contains(&memory_mib) || !(p..=16).contains(&parallelism) {
                    return Err(CryptoError::Kdf(format!("Argon2id t={iterations} m={memory_mib}MiB p={parallelism}")));
                }
                Ok(Kdf::Argon2id { iterations, memory_mib, parallelism })
            }
            other => Err(CryptoError::Kdf(format!("kdf type {other}"))),
        }
    }

    /// The `[store]` pin: the KDF the operator set for the account, as
    /// minimums (`kdf = "pbkdf2" | "argon2id"`, `kdf_iterations`, and for
    /// Argon2id `kdf_memory_mib` and `kdf_parallelism`). Every field is
    /// required; the same bounds as a prelogin answer apply.
    pub fn pin(kind: &str, iterations: u32, memory_mib: Option<u32>, parallelism: Option<u32>) -> Result<Self, CryptoError> {
        match kind {
            "pbkdf2" if memory_mib.is_none() && parallelism.is_none() => Self::from_prelogin(0, iterations, None, None),
            "pbkdf2" => Err(CryptoError::Kdf("kdf_memory_mib and kdf_parallelism go with argon2id".into())),
            "argon2id" => match (memory_mib, parallelism) {
                (Some(m), Some(p)) => Self::from_prelogin(1, iterations, Some(m), Some(p)),
                _ => Err(CryptoError::Kdf("argon2id needs kdf_memory_mib and kdf_parallelism".into())),
            },
            other => Err(CryptoError::Kdf(format!("kdf {other:?} (pbkdf2 or argon2id)"))),
        }
    }

    /// Whether this KDF (a prelogin answer) is the pinned kind with at
    /// least the pinned work. A server cannot move the account to a weaker
    /// or another KDF without the operator changing the pin.
    pub fn at_least(&self, pin: &Kdf) -> bool {
        match (self, pin) {
            (Kdf::Pbkdf2 { iterations: a }, Kdf::Pbkdf2 { iterations: b }) => a >= b,
            (
                Kdf::Argon2id { iterations: a, memory_mib: am, parallelism: ap },
                Kdf::Argon2id { iterations: b, memory_mib: bm, parallelism: bp },
            ) => a >= b && am >= bm && ap >= bp,
            _ => false,
        }
    }
}

/// The master key (32 bytes) of `password` for `email`.
pub fn master_key(password: &str, email: &str, kdf: Kdf) -> Result<Zeroizing<[u8; 32]>, CryptoError> {
    let salt = email.trim().to_lowercase();
    let mut out = Zeroizing::new([0u8; 32]);
    match kdf {
        Kdf::Pbkdf2 { iterations } => {
            pbkdf2::pbkdf2_hmac::<Sha256>(password.as_bytes(), salt.as_bytes(), iterations, &mut *out);
        }
        Kdf::Argon2id { iterations, memory_mib, parallelism } => {
            let salt = Sha256::digest(salt.as_bytes());
            let params = argon2::Params::new(memory_mib * 1024, iterations, parallelism, Some(32))
                .map_err(|e| CryptoError::Kdf(e.to_string()))?;
            argon2::Argon2::new(argon2::Algorithm::Argon2id, argon2::Version::V0x13, params)
                .hash_password_into(password.as_bytes(), &salt, &mut *out)
                .map_err(|e| CryptoError::Kdf(e.to_string()))?;
        }
    }
    Ok(out)
}

/// The hash the server checks at login: base64 of one PBKDF2-SHA256 round
/// of the master key, salted with the password.
pub fn server_hash(master_key: &[u8; 32], password: &str) -> Zeroizing<String> {
    let mut out = Zeroizing::new([0u8; 32]);
    pbkdf2::pbkdf2_hmac::<Sha256>(master_key, password.as_bytes(), 1, &mut *out);
    Zeroizing::new(B64.encode(*out))
}

/// The stretched master key: HKDF-Expand of the master key, `enc` and `mac`.
pub fn stretch(master_key: &[u8; 32]) -> SymKey {
    let hk = hkdf::Hkdf::<Sha256>::from_prk(master_key).expect("32-byte PRK");
    let mut k = Zeroizing::new([0u8; 64]);
    hk.expand(b"enc", &mut k[..32]).expect("32-byte output");
    hk.expand(b"mac", &mut k[32..]).expect("32-byte output");
    SymKey(k)
}

fn b64(s: &str) -> Result<Vec<u8>, CryptoError> {
    B64.decode(s.trim()).map_err(|_| CryptoError::Malformed)
}

/// Decrypt a type 2 cipher string with `key`. The MAC is checked first.
pub fn decrypt(enc: &str, key: &SymKey) -> Result<Zeroizing<Vec<u8>>, CryptoError> {
    let (ty, rest) = enc.split_once('.').ok_or(CryptoError::Malformed)?;
    if ty != "2" {
        return Err(CryptoError::Type(ty.chars().take(4).collect()));
    }
    let mut parts = rest.split('|');
    let (Some(iv), Some(data), Some(mac), None) = (parts.next(), parts.next(), parts.next(), parts.next()) else {
        return Err(CryptoError::Malformed);
    };
    let (iv, data, mac) = (b64(iv)?, b64(data)?, b64(mac)?);
    if iv.len() != 16 || data.is_empty() || data.len() % 16 != 0 {
        return Err(CryptoError::Malformed);
    }
    let mut m = <HmacSha256 as Mac>::new_from_slice(key.mac()).expect("HMAC takes any key length");
    m.update(&iv);
    m.update(&data);
    m.verify_slice(&mac).map_err(|_| CryptoError::Mac)?;
    let mut buf = Zeroizing::new(data);
    let n = Aes256CbcDec::new_from_slices(key.enc(), &iv)
        .map_err(|_| CryptoError::Decrypt)?
        .decrypt_padded_mut::<Pkcs7>(&mut buf)
        .map_err(|_| CryptoError::Decrypt)?
        .len();
    buf.truncate(n);
    Ok(buf)
}

/// Decrypt a type 2 cipher string that holds UTF-8 text.
pub fn decrypt_text(enc: &str, key: &SymKey) -> Result<Zeroizing<String>, CryptoError> {
    let bytes = decrypt(enc, key)?;
    let s = std::str::from_utf8(&bytes).map_err(|_| CryptoError::Decrypt)?;
    Ok(Zeroizing::new(s.to_string()))
}

/// Decrypt a type 4 cipher string (RSA-OAEP-SHA1) with the account's
/// private key.
pub fn decrypt_rsa(enc: &str, key: &rsa::RsaPrivateKey) -> Result<Zeroizing<Vec<u8>>, CryptoError> {
    let (ty, data) = enc.split_once('.').ok_or(CryptoError::Malformed)?;
    if ty != "4" {
        return Err(CryptoError::Type(ty.chars().take(4).collect()));
    }
    // A type 4 string may carry a MAC part after '|' in old clients; the
    // OAEP padding authenticates the plaintext, so only the data is read.
    let data = b64(data.split('|').next().unwrap_or(""))?;
    key.decrypt(rsa::Oaep::new::<sha1::Sha1>(), &data).map(Zeroizing::new).map_err(|_| CryptoError::Decrypt)
}

/// The account's private key from its PKCS#8 DER bytes.
pub fn private_key(der: &[u8]) -> Result<rsa::RsaPrivateKey, CryptoError> {
    use rsa::pkcs8::DecodePrivateKey;
    rsa::RsaPrivateKey::from_pkcs8_der(der).map_err(|_| CryptoError::Decrypt)
}

/// Encryption for the tests' fake server (the broker never encrypts).
#[cfg(test)]
pub mod testenc {
    use super::*;
    use aes::cipher::BlockEncryptMut;
    type Aes256CbcEnc = cbc::Encryptor<aes::Aes256>;

    pub fn encrypt(plain: &[u8], key: &SymKey) -> String {
        let mut iv = [0u8; 16];
        getrandom::getrandom(&mut iv).unwrap();
        let ct = Aes256CbcEnc::new_from_slices(key.enc(), &iv).unwrap().encrypt_padded_vec_mut::<Pkcs7>(plain);
        let mut m = <HmacSha256 as Mac>::new_from_slice(key.mac()).unwrap();
        m.update(&iv);
        m.update(&ct);
        let mac = m.finalize().into_bytes();
        format!("2.{}|{}|{}", B64.encode(iv), B64.encode(ct), B64.encode(mac))
    }

    pub fn encrypt_rsa(plain: &[u8], key: &rsa::RsaPublicKey) -> String {
        let mut rng = rsa::rand_core::OsRng;
        format!("4.{}", B64.encode(key.encrypt(&mut rng, rsa::Oaep::new::<sha1::Sha1>(), plain).unwrap()))
    }

    pub fn random_key() -> SymKey {
        let mut k = [0u8; 64];
        getrandom::getrandom(&mut k).unwrap();
        SymKey::from_slice(&k).unwrap()
    }
}

#[cfg(test)]
mod tests {
    use super::testenc::*;
    use super::*;

    /// The derivation chain, step by step against the primitives: the salt
    /// is the trimmed lowercase e-mail, the server hash is one round salted
    /// with the password, the stretch is HKDF-Expand without extract.
    #[test]
    fn pbkdf2_master_key_and_hash_are_the_bitwarden_ones() {
        let mk = master_key("correct horse", "User@Example.com ", Kdf::Pbkdf2 { iterations: 5000 }).unwrap();
        let mut expect = [0u8; 32];
        pbkdf2::pbkdf2_hmac::<Sha256>(b"correct horse", b"user@example.com", 5000, &mut expect);
        assert_eq!(*mk, expect, "salt is the trimmed lowercase e-mail");
        let h = server_hash(&mk, "correct horse");
        let mut one = [0u8; 32];
        pbkdf2::pbkdf2_hmac::<Sha256>(&expect, b"correct horse", 1, &mut one);
        assert_eq!(h.as_str(), B64.encode(one));
        // Stretch: HKDF-Expand (no extract) with infos enc / mac.
        let s = stretch(&mk);
        let hk = hkdf::Hkdf::<Sha256>::from_prk(&expect).unwrap();
        let mut enc = [0u8; 32];
        hk.expand(b"enc", &mut enc).unwrap();
        assert_eq!(&s.bytes()[..32], &enc);
    }

    #[test]
    fn type2_round_trip_and_mac_checked_first() {
        let k = random_key();
        let c = encrypt(b"s3cret value", &k);
        assert_eq!(&*decrypt_text(&c, &k).unwrap(), "s3cret value");
        // Another key: the MAC fails before any decryption.
        assert_eq!(decrypt(&c, &random_key()).unwrap_err(), CryptoError::Mac);
        // Altered data.
        let mut parts: Vec<String> = c.split_once('.').unwrap().1.split('|').map(String::from).collect();
        let mut data = B64.decode(&parts[1]).unwrap();
        data[0] ^= 1;
        parts[1] = B64.encode(data);
        assert_eq!(decrypt(&format!("2.{}", parts.join("|")), &k).unwrap_err(), CryptoError::Mac);
        // Types without the MAC are refused.
        assert!(matches!(decrypt("0.aaaa|bbbb", &k), Err(CryptoError::Type(_))));
        assert!(matches!(decrypt("1.aaaa|bbbb|cccc", &k), Err(CryptoError::Type(_))));
        assert_eq!(decrypt("2.!!|x|y", &k).unwrap_err(), CryptoError::Malformed);
    }

    #[test]
    fn kdf_bounds() {
        assert!(Kdf::from_prelogin(0, 600_000, None, None).is_ok());
        assert!(Kdf::from_prelogin(0, 1, None, None).is_err());
        // Review M2: the old floor of 5 000 is refused.
        assert!(Kdf::from_prelogin(0, 5_000, None, None).is_err());
        assert!(Kdf::from_prelogin(0, 599_999, None, None).is_err());
        assert!(Kdf::from_prelogin(0, u32::MAX, None, None).is_err());
        assert!(Kdf::from_prelogin(1, 3, Some(64), Some(4)).is_ok());
        assert!(Kdf::from_prelogin(1, 3, Some(1 << 20), Some(4)).is_err());
        assert!(Kdf::from_prelogin(7, 3, None, None).is_err());
    }

    /// Review M2: the pin is required in full, and a prelogin answer must
    /// be the pinned kind with at least the pinned work.
    #[test]
    fn kdf_pin_refuses_weaker_or_other_answers() {
        let pb = Kdf::pin("pbkdf2", 600_000, None, None).unwrap();
        assert!(Kdf::pin("pbkdf2", 5_000, None, None).is_err());
        assert!(Kdf::pin("pbkdf2", 600_000, Some(64), None).is_err());
        assert!(Kdf::pin("argon2id", 3, None, Some(4)).is_err());
        assert!(Kdf::pin("scrypt", 3, None, None).is_err());
        let ar = Kdf::pin("argon2id", 3, Some(64), Some(4)).unwrap();
        assert!(Kdf::Pbkdf2 { iterations: 600_000 }.at_least(&pb));
        assert!(Kdf::Pbkdf2 { iterations: 700_000 }.at_least(&pb));
        assert!(!Kdf::Pbkdf2 { iterations: 599_999 }.at_least(&pb));
        // Another kind is refused, even a strong one.
        assert!(!Kdf::Argon2id { iterations: 10, memory_mib: 1024, parallelism: 16 }.at_least(&pb));
        assert!(!Kdf::Pbkdf2 { iterations: 2_000_000 }.at_least(&ar));
        assert!(Kdf::Argon2id { iterations: 3, memory_mib: 64, parallelism: 4 }.at_least(&ar));
        assert!(!Kdf::Argon2id { iterations: 2, memory_mib: 64, parallelism: 4 }.at_least(&ar));
        assert!(!Kdf::Argon2id { iterations: 3, memory_mib: 32, parallelism: 4 }.at_least(&ar));
        assert!(!Kdf::Argon2id { iterations: 3, memory_mib: 64, parallelism: 1 }.at_least(&ar));
    }

    #[test]
    fn argon2id_master_key_uses_the_hashed_email_salt() {
        let kdf = Kdf::from_prelogin(1, 2, Some(16), Some(1)).unwrap();
        let mk = master_key("pw", "a-user@example.com", kdf).unwrap();
        let mut expect = [0u8; 32];
        let params = argon2::Params::new(16 * 1024, 2, 1, Some(32)).unwrap();
        argon2::Argon2::new(argon2::Algorithm::Argon2id, argon2::Version::V0x13, params)
            .hash_password_into(b"pw", &Sha256::digest(b"a-user@example.com"), &mut expect)
            .unwrap();
        assert_eq!(*mk, expect);
    }
}
