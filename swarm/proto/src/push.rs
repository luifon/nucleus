//! Minimal Web Push (RFC 8291 aes128gcm, RFC 8292 VAPID). No transport;
//! encryption and signing use ring, with no custom cryptographic primitive.
use crate::wire::PushSubscription;
use base64::{engine::general_purpose::URL_SAFE_NO_PAD as B64, Engine};
use ring::{
    aead, agreement, hkdf,
    rand::{SecureRandom, SystemRandom},
    signature::{self, KeyPair},
};
pub fn encode(b: &[u8]) -> String {
    B64.encode(b)
}
pub fn decode(s: &str) -> Result<Vec<u8>, String> {
    B64.decode(s).map_err(|_| "push-key-malformed".into())
}
pub fn generate() -> Result<String, String> {
    signature::EcdsaKeyPair::generate_pkcs8(
        &signature::ECDSA_P256_SHA256_FIXED_SIGNING,
        &SystemRandom::new(),
    )
    .map(|k| encode(k.as_ref()))
    .map_err(|_| "push-key-generation".into())
}
fn pair(pkcs8: &str) -> Result<signature::EcdsaKeyPair, String> {
    signature::EcdsaKeyPair::from_pkcs8(
        &signature::ECDSA_P256_SHA256_FIXED_SIGNING,
        &decode(pkcs8)?,
        &SystemRandom::new(),
    )
    .map_err(|_| "push-vapid-key-malformed".into())
}
pub fn public_key(pkcs8: &str) -> Result<String, String> {
    Ok(encode(pair(pkcs8)?.public_key().as_ref()))
}
struct Length(usize);
impl hkdf::KeyType for Length {
    fn len(&self) -> usize {
        self.0
    }
}
fn expand(prk: &hkdf::Prk, info: &[u8], n: usize) -> Result<Vec<u8>, String> {
    let mut out = vec![0; n];
    prk.expand(&[info], Length(n))
        .map_err(|_| "push-hkdf")?
        .fill(&mut out)
        .map_err(|_| "push-hkdf")?;
    Ok(out)
}
fn key_nonce(
    auth: &[u8],
    shared: &[u8],
    ua: &[u8],
    server: &[u8],
    salt: &[u8],
) -> Result<(Vec<u8>, Vec<u8>), String> {
    let prk = hkdf::Salt::new(hkdf::HKDF_SHA256, auth).extract(shared);
    let mut info = b"WebPush: info\0".to_vec();
    info.extend_from_slice(ua);
    info.extend_from_slice(server);
    let ikm = expand(&prk, &info, 32)?;
    let prk = hkdf::Salt::new(hkdf::HKDF_SHA256, salt).extract(&ikm);
    Ok((
        expand(&prk, b"Content-Encoding: aes128gcm\0", 16)?,
        expand(&prk, b"Content-Encoding: nonce\0", 12)?,
    ))
}
pub fn encrypt(subscription: &PushSubscription, text: &str) -> Result<Vec<u8>, String> {
    if text.len() > 1000 {
        return Err("push-text-too-long".into());
    }
    let ua = decode(&subscription.p256dh)?;
    let auth = decode(&subscription.auth)?;
    if ua.len() != 65 || ua[0] != 4 || auth.len() != 16 {
        return Err("push-key-malformed".into());
    }
    let rng = SystemRandom::new();
    let secret = agreement::EphemeralPrivateKey::generate(&agreement::ECDH_P256, &rng)
        .map_err(|_| "push-ecdh")?;
    let server = secret.compute_public_key().map_err(|_| "push-ecdh")?;
    let mut salt = [0u8; 16];
    rng.fill(&mut salt).map_err(|_| "push-random")?;
    let (key, nonce) = agreement::agree_ephemeral(
        secret,
        &agreement::UnparsedPublicKey::new(&agreement::ECDH_P256, &ua),
        |shared| key_nonce(&auth, shared, &ua, server.as_ref(), &salt),
    )
    .map_err(|_| "push-ecdh")??;
    let key = aead::LessSafeKey::new(
        aead::UnboundKey::new(&aead::AES_128_GCM, &key).map_err(|_| "push-aead")?,
    );
    let mut body = text.as_bytes().to_vec();
    body.push(2);
    key.seal_in_place_append_tag(
        aead::Nonce::try_assume_unique_for_key(&nonce).map_err(|_| "push-nonce")?,
        aead::Aad::empty(),
        &mut body,
    )
    .map_err(|_| "push-aead")?;
    let mut out = salt.to_vec();
    out.extend_from_slice(&4096u32.to_be_bytes());
    out.push(65);
    out.extend_from_slice(server.as_ref());
    out.extend(body);
    Ok(out)
}
pub fn authorization(
    pkcs8: &str,
    audience: &str,
    subject: &str,
    expires_at: i64,
) -> Result<String, String> {
    let pair = pair(pkcs8)?;
    let header = encode(br#"{"typ":"JWT","alg":"ES256"}"#);
    let mut claims = serde_json::json!({"aud":audience,"exp":expires_at});
    if subject.starts_with("https://") {
        claims["sub"] = serde_json::Value::String(subject.into());
    }
    let payload = encode(
        serde_json::to_string(&claims)
            .map_err(|_| "push-jwt")?
            .as_bytes(),
    );
    let input = format!("{header}.{payload}");
    let sig = pair
        .sign(&SystemRandom::new(), input.as_bytes())
        .map_err(|_| "push-sign")?;
    Ok(format!(
        "vapid t={input}.{}, k={}",
        encode(sig.as_ref()),
        encode(pair.public_key().as_ref())
    ))
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn encrypted_push_decrypts_only_with_the_browser_key_and_vapid_verifies() {
        let rng = SystemRandom::new();
        let ua = agreement::EphemeralPrivateKey::generate(&agreement::ECDH_P256, &rng).unwrap();
        let public = ua.compute_public_key().unwrap();
        let auth = [7u8; 16];
        let s = PushSubscription {
            endpoint: "https://push.example.test/sub".into(),
            p256dh: encode(public.as_ref()),
            auth: encode(&auth),
        };
        let packet = encrypt(
            &s,
            "Nucleus has no primary. https://dash.example.test/swarm",
        )
        .unwrap();
        assert_eq!(&packet[16..20], &4096u32.to_be_bytes());
        assert_eq!(packet[20], 65);
        let (key, nonce) = agreement::agree_ephemeral(
            ua,
            &agreement::UnparsedPublicKey::new(&agreement::ECDH_P256, &packet[21..86]),
            |shared| {
                key_nonce(
                    &auth,
                    shared,
                    public.as_ref(),
                    &packet[21..86],
                    &packet[..16],
                )
            },
        )
        .unwrap()
        .unwrap();
        let key = aead::LessSafeKey::new(aead::UnboundKey::new(&aead::AES_128_GCM, &key).unwrap());
        let mut body = packet[86..].to_vec();
        let plain = key
            .open_in_place(
                aead::Nonce::try_assume_unique_for_key(&nonce).unwrap(),
                aead::Aad::empty(),
                &mut body,
            )
            .unwrap();
        assert_eq!(
            plain,
            b"Nucleus has no primary. https://dash.example.test/swarm\x02"
        );
        let private = generate().unwrap();
        let a = authorization(
            &private,
            "https://push.example.test",
            "https://dash.example.test",
            100,
        )
        .unwrap();
        let token = a
            .strip_prefix("vapid t=")
            .unwrap()
            .split(", k=")
            .next()
            .unwrap();
        let parts: Vec<_> = token.split('.').collect();
        signature::UnparsedPublicKey::new(
            &signature::ECDSA_P256_SHA256_FIXED,
            decode(&public_key(&private).unwrap()).unwrap(),
        )
        .verify(
            format!("{}.{}", parts[0], parts[1]).as_bytes(),
            &decode(parts[2]).unwrap(),
        )
        .unwrap();
        let mut wrong = s.clone();
        wrong.auth = "invalid".into();
        assert!(encrypt(&wrong, "text").is_err());
    }
}
