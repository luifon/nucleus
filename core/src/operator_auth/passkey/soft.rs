//! A software authenticator for tests of the passkey confirmation (ADR-040
//! §6). It makes real ES256 or Ed25519 keys and signs real WebAuthn
//! ceremonies, so the verifier is tested end to end without a browser. It is
//! built only for tests (`cfg(test)` or the `test-soft` feature).

use super::{b64e, cbor, sha256, AssertionResponse, RegistrationResponse, FLAG_AT, FLAG_UP, FLAG_UV};
use ring::rand::SystemRandom;
use ring::signature::{EcdsaKeyPair, Ed25519KeyPair, KeyPair, ECDSA_P256_SHA256_ASN1_SIGNING};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Alg {
    Es256,
    Ed25519,
}

pub struct SoftAuthenticator {
    alg: Alg,
    pkcs8: Vec<u8>,
    pub credential_id: Vec<u8>,
    /// The relying-party id it signs for (its hash goes into the data).
    pub rp_id: String,
    pub sign_count: u32,
    /// Whether the counter grows with each assertion (false: always 0, as
    /// many synced passkeys do).
    pub counting: bool,
    /// The flags it reports (user present and verified by default).
    pub flags: u8,
    /// The user handle it returns in assertions.
    pub user_handle: Option<String>,
    /// Report a P-256 key that is not on the curve (a test of the check).
    pub off_curve: bool,
}

impl SoftAuthenticator {
    pub fn new(alg: Alg, rp_id: &str) -> SoftAuthenticator {
        let rng = SystemRandom::new();
        let pkcs8 = match alg {
            Alg::Es256 => EcdsaKeyPair::generate_pkcs8(&ECDSA_P256_SHA256_ASN1_SIGNING, &rng).expect("key").as_ref().to_vec(),
            Alg::Ed25519 => Ed25519KeyPair::generate_pkcs8(&rng).expect("key").as_ref().to_vec(),
        };
        SoftAuthenticator {
            alg,
            pkcs8,
            credential_id: super::random(16).expect("random"),
            rp_id: rp_id.to_string(),
            sign_count: 0,
            counting: true,
            flags: FLAG_UP | FLAG_UV,
            user_handle: None,
            off_curve: false,
        }
    }

    /// A copy with the same key, credential id and state.
    pub fn clone_key(&self) -> SoftAuthenticator {
        SoftAuthenticator {
            alg: self.alg,
            pkcs8: self.pkcs8.clone(),
            credential_id: self.credential_id.clone(),
            rp_id: self.rp_id.clone(),
            sign_count: self.sign_count,
            counting: self.counting,
            flags: self.flags,
            user_handle: self.user_handle.clone(),
            off_curve: self.off_curve,
        }
    }

    fn cose(&self) -> cbor::Value {
        use cbor::Value::{Bytes, Int, Map};
        match self.alg {
            Alg::Es256 => {
                let rng = SystemRandom::new();
                let k = EcdsaKeyPair::from_pkcs8(&ECDSA_P256_SHA256_ASN1_SIGNING, &self.pkcs8, &rng).expect("key");
                let p = k.public_key().as_ref();
                let mut y = p[33..65].to_vec();
                if self.off_curve {
                    y[31] ^= 1;
                }
                Map(vec![
                    (Int(1), Int(2)),
                    (Int(3), Int(super::ALG_ES256 as i128)),
                    (Int(-1), Int(1)),
                    (Int(-2), Bytes(p[1..33].to_vec())),
                    (Int(-3), Bytes(y)),
                ])
            }
            Alg::Ed25519 => {
                let k = Ed25519KeyPair::from_pkcs8(&self.pkcs8).expect("key");
                Map(vec![
                    (Int(1), Int(1)),
                    (Int(3), Int(super::ALG_EDDSA as i128)),
                    (Int(-1), Int(6)),
                    (Int(-2), Bytes(k.public_key().as_ref().to_vec())),
                ])
            }
        }
    }

    fn sign(&self, msg: &[u8]) -> Vec<u8> {
        match self.alg {
            Alg::Es256 => {
                let rng = SystemRandom::new();
                let k = EcdsaKeyPair::from_pkcs8(&ECDSA_P256_SHA256_ASN1_SIGNING, &self.pkcs8, &rng).expect("key");
                k.sign(&rng, msg).expect("sign").as_ref().to_vec()
            }
            Alg::Ed25519 => Ed25519KeyPair::from_pkcs8(&self.pkcs8).expect("key").sign(msg).as_ref().to_vec(),
        }
    }

    /// The client data a browser on `origin` writes for `options`.
    pub fn client_data(typ: &str, origin: &str, options: &serde_json::Value) -> serde_json::Value {
        serde_json::json!({
            "type": typ,
            "challenge": options["challenge"].as_str().unwrap_or_default(),
            "origin": origin,
            "crossOrigin": false,
        })
    }

    /// `navigator.credentials.create` on `origin` for `options`.
    pub fn register(&mut self, origin: &str, options: &serde_json::Value) -> RegistrationResponse {
        let cd = Self::client_data("webauthn.create", origin, options);
        self.register_with(&cd)
    }

    /// A registration with this client data (for tests of the checks).
    pub fn register_with(&mut self, client_data: &serde_json::Value) -> RegistrationResponse {
        let mut ad = sha256(self.rp_id.as_bytes()).to_vec();
        ad.push(self.flags | FLAG_AT);
        ad.extend(self.sign_count.to_be_bytes());
        ad.extend([0u8; 16]);
        ad.extend((self.credential_id.len() as u16).to_be_bytes());
        ad.extend(&self.credential_id);
        ad.extend(cbor::encode(&self.cose()));
        let att = cbor::Value::Map(vec![
            (cbor::Value::Text("fmt".into()), cbor::Value::Text("none".into())),
            (cbor::Value::Text("attStmt".into()), cbor::Value::Map(vec![])),
            (cbor::Value::Text("authData".into()), cbor::Value::Bytes(ad)),
        ]);
        RegistrationResponse {
            id: b64e(&self.credential_id),
            client_data_json: b64e(client_data.to_string().as_bytes()),
            attestation_object: b64e(&cbor::encode(&att)),
        }
    }

    /// `navigator.credentials.get` on `origin` for `options`.
    pub fn assert(&mut self, origin: &str, options: &serde_json::Value) -> AssertionResponse {
        let cd = Self::client_data("webauthn.get", origin, options);
        self.assert_with(&cd)
    }

    /// An assertion with this client data (for tests of the checks).
    pub fn assert_with(&mut self, client_data: &serde_json::Value) -> AssertionResponse {
        if self.counting {
            self.sign_count += 1;
        }
        let mut ad = sha256(self.rp_id.as_bytes()).to_vec();
        ad.push(self.flags);
        ad.extend(self.sign_count.to_be_bytes());
        let cdj = client_data.to_string();
        let mut msg = ad.clone();
        msg.extend(sha256(cdj.as_bytes()));
        AssertionResponse {
            id: b64e(&self.credential_id),
            client_data_json: b64e(cdj.as_bytes()),
            authenticator_data: b64e(&ad),
            signature: b64e(&self.sign(&msg)),
            user_handle: self.user_handle.clone(),
        }
    }
}
