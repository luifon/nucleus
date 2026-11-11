//! The secret-store adapter for the self-hosted Bitwarden-protocol server
//! (Vaultwarden), ADR-045 §1–§3.
//!
//! [`Vaultwarden`] implements [`SecretStore`]:
//!
//! - **ping**: `GET /alive`.
//! - **unlock**: `POST /identity/accounts/prelogin` (the KDF), then the
//!   master key and the server hash ([`crypto`]), `POST
//!   /identity/connect/token` (password grant) for an access token, the
//!   encrypted user key and private key, then `GET /api/accounts/profile`
//!   for the organization key of the configured organization. The result
//!   ([`Unlocked`]) keeps only that organization key and the tokens; the
//!   master key, the user key and the private key are zeroed as soon as the
//!   organization key is decrypted.
//! - **fetch by reference**: `GET /api/ciphers/<id>`. Only an item of the
//!   configured organization is accepted (the machine's collection, §2); an
//!   item the server refuses, or one of another organization or of the
//!   account itself, is [`StoreError::NotFound`]. The item's own key, when
//!   it has one, is decrypted with the organization key first.
//!
//! Memory only: no cookie store, no proxy from the environment, no cache, no
//! file written. Each fetch goes to the server. An expired access token is
//! renewed with the refresh token; when that fails the broker reports the
//! store as an error and the operator unlocks again.
//!
//! The tests run against a fake server ([`fake`]) on the loopback interface;
//! nothing here contacts a real store.

pub mod crypto;
#[cfg(test)]
pub mod fake;

use super::allowlist::StoreConfig;
use super::secret::Secret;
use super::store::{LoginItem, SecretStore, StoreError, UnlockedStore};
use async_trait::async_trait;
use crypto::{Kdf, SymKey};
use serde::Deserialize;
use std::time::{Duration, Instant};
use tokio::sync::Mutex;
use url::Url;
use zeroize::Zeroizing;

/// Time limit of each request to the server.
pub const REQUEST_TIMEOUT: Duration = Duration::from_secs(20);
/// Renew the access token this long before it expires.
const RENEW_BEFORE: Duration = Duration::from_secs(60);

pub struct Vaultwarden {
    base: Url,
    email: String,
    organization_id: String,
    device_id: String,
    /// The `[store]` KDF pin (review M2).
    kdf_pin: Kdf,
    http: reqwest::Client,
}

impl Vaultwarden {
    /// The adapter for `[store]`. The CA file, when set, must be protected
    /// like the allowlist (`trusted_owners`).
    pub fn new(cfg: &StoreConfig, trusted_owners: &[u32]) -> anyhow::Result<Self> {
        let mut b = Self::client_builder().https_only(true);
        if let Some(ca) = &cfg.ca_file {
            super::allowlist::check_protected_path(ca, trusted_owners)?;
            let pem = std::fs::read(ca)?;
            let certs = reqwest::Certificate::from_pem_bundle(&pem)?;
            if certs.is_empty() {
                anyhow::bail!("[store] ca_file holds no certificate");
            }
            // Only the configured authorities: a public CA cannot issue for
            // the store's name (review L7).
            b = b.tls_built_in_root_certs(false);
            for cert in certs {
                b = b.add_root_certificate(cert);
            }
        }
        Self::with_client(cfg.url.clone(), cfg, b.build()?)
    }

    fn client_builder() -> reqwest::ClientBuilder {
        reqwest::Client::builder()
            .no_proxy()
            .timeout(REQUEST_TIMEOUT)
            .redirect(reqwest::redirect::Policy::none())
            .user_agent("nucleus-broker")
    }

    fn with_client(base: Url, cfg: &StoreConfig, http: reqwest::Client) -> anyhow::Result<Self> {
        let mut base = base;
        if !base.path().ends_with('/') {
            base.set_path(&format!("{}/", base.path()));
        }
        Ok(Self {
            base,
            email: cfg.email.trim().to_lowercase(),
            organization_id: cfg.organization_id.trim().to_lowercase(),
            device_id: cfg.device_id.clone().unwrap_or_else(|| uuid::Uuid::new_v4().to_string()),
            kdf_pin: cfg.kdf_pin()?,
            http,
        })
    }

    /// The adapter against a plain-HTTP loopback server (tests only).
    #[cfg(test)]
    pub fn for_test(base: Url, cfg: &StoreConfig) -> Self {
        Self::with_client(base, cfg, Self::client_builder().build().unwrap()).unwrap()
    }

    fn url(&self, path: &str) -> Url {
        self.base.join(path).expect("static path")
    }
}

/// Largest answer read for prelogin, token and profile requests (review L6).
const SMALL_BODY: usize = 64 * 1024;
/// Largest answer read for one item.
const ITEM_BODY: usize = 1024 * 1024;

/// The whole body, read chunk by chunk into zeroed memory, refused past
/// `limit` bytes so a hostile server cannot grow the broker's memory
/// (review L6). Each chunk is zeroed after the copy (review L5).
async fn body(mut r: reqwest::Response, limit: usize, what: &str) -> Result<Zeroizing<Vec<u8>>, StoreError> {
    if r.content_length().is_some_and(|n| n > limit as u64) {
        return Err(StoreError::Other(format!("{what}: the answer is larger than {limit} bytes")));
    }
    let mut out = Zeroizing::new(Vec::new());
    while let Some(chunk) = r.chunk().await.map_err(transport)? {
        if out.len() + chunk.len() > limit {
            return Err(StoreError::Other(format!("{what}: the answer is larger than {limit} bytes")));
        }
        out.extend_from_slice(&chunk);
        // `Bytes` is shared and immutable; when this is its only owner,
        // the buffer is zeroed before it is freed.
        if let Ok(mut b) = chunk.try_into_mut() {
            zeroize::Zeroize::zeroize(&mut b[..]);
        }
    }
    Ok(out)
}

/// A transport failure is "unreachable"; anything the server said is not.
fn transport(e: reqwest::Error) -> StoreError {
    if e.is_connect() || e.is_timeout() || e.is_request() {
        StoreError::Unreachable
    } else {
        StoreError::Other(format!("store response: {e}"))
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Prelogin {
    #[serde(alias = "Kdf")]
    kdf: u8,
    #[serde(alias = "KdfIterations")]
    kdf_iterations: u32,
    #[serde(default, alias = "KdfMemory")]
    kdf_memory: Option<u32>,
    #[serde(default, alias = "KdfParallelism")]
    kdf_parallelism: Option<u32>,
}

#[derive(Deserialize)]
struct Token {
    access_token: String,
    #[serde(default)]
    expires_in: Option<u64>,
    #[serde(default)]
    refresh_token: Option<String>,
    #[serde(alias = "Key")]
    key: Option<String>,
    #[serde(alias = "PrivateKey", alias = "privateKey")]
    private_key: Option<String>,
}

#[derive(Deserialize)]
struct Profile {
    #[serde(alias = "Organizations", default)]
    organizations: Vec<ProfileOrg>,
}

#[derive(Deserialize)]
struct ProfileOrg {
    #[serde(alias = "Id")]
    id: String,
    #[serde(alias = "Key")]
    key: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Cipher {
    #[serde(default, alias = "OrganizationId")]
    organization_id: Option<String>,
    #[serde(default, alias = "Key")]
    key: Option<String>,
    #[serde(default, alias = "Login")]
    login: Option<CipherLogin>,
    #[serde(default, alias = "Fields")]
    fields: Option<Vec<CipherField>>,
    #[serde(default, alias = "Notes")]
    notes: Option<String>,
}

#[derive(Deserialize)]
struct CipherLogin {
    #[serde(default, alias = "Username")]
    username: Option<String>,
    #[serde(default, alias = "Password")]
    password: Option<String>,
}

#[derive(Deserialize)]
struct CipherField {
    #[serde(default, alias = "Name")]
    name: Option<String>,
    #[serde(default, alias = "Value")]
    value: Option<String>,
}

#[async_trait]
impl SecretStore for Vaultwarden {
    async fn ping(&self) -> Result<(), StoreError> {
        let r = self.http.get(self.url("alive")).send().await.map_err(transport)?;
        if r.status().is_success() { Ok(()) } else { Err(StoreError::Unreachable) }
    }

    async fn unlock(&self, master: &Secret) -> Result<Box<dyn UnlockedStore>, StoreError> {
        // 1. The account's KDF.
        let pre: Prelogin = {
            let r = self
                .http
                .post(self.url("identity/accounts/prelogin"))
                .json(&serde_json::json!({ "email": self.email }))
                .send()
                .await
                .map_err(transport)?;
            if !r.status().is_success() {
                return Err(StoreError::Other(format!("prelogin answered {}", r.status())));
            }
            serde_json::from_slice(&body(r, SMALL_BODY, "prelogin").await?).map_err(|e| StoreError::Other(format!("prelogin: {e}")))?
        };
        let kdf = Kdf::from_prelogin(pre.kdf, pre.kdf_iterations, pre.kdf_memory, pre.kdf_parallelism)
            .map_err(|e| StoreError::Other(e.to_string()))?;
        // Review M2: a server (or a man in the middle) that answers a weaker
        // or another KDF than the pin gets no hash derived from it.
        if !kdf.at_least(&self.kdf_pin) {
            return Err(StoreError::Other(format!("prelogin answered {kdf:?}, weaker than or not the pinned {:?}; nothing was sent", self.kdf_pin)));
        }
        // 2. The master key and the server hash (the KDF is CPU-bound).
        let (pw, email) = (Zeroizing::new(master.expose().to_string()), self.email.clone());
        let (mk, hash) = tokio::task::spawn_blocking(move || {
            let mk = crypto::master_key(&pw, &email, kdf)?;
            let hash = crypto::server_hash(&mk, &pw);
            Ok::<_, crypto::CryptoError>((mk, hash))
        })
        .await
        .map_err(|e| StoreError::Other(format!("key derivation: {e}")))?
        .map_err(|e| StoreError::Other(e.to_string()))?;
        // 3. The token, the user key and the private key.
        let form = [
            ("grant_type", "password"),
            ("username", self.email.as_str()),
            ("password", hash.as_str()),
            ("scope", "api offline_access"),
            ("client_id", "cli"),
            ("deviceType", "23"),
            ("deviceIdentifier", self.device_id.as_str()),
            ("deviceName", "nucleus-broker"),
        ];
        let r = self.http.post(self.url("identity/connect/token")).form(&form).send().await.map_err(transport)?;
        drop(hash);
        let status = r.status();
        if status == reqwest::StatusCode::BAD_REQUEST || status == reqwest::StatusCode::UNAUTHORIZED {
            // A wrong password, or a second factor this account must not have.
            return Err(StoreError::BadUnlock);
        }
        if !status.is_success() {
            return Err(StoreError::Other(format!("token request answered {status}")));
        }
        let raw = body(r, SMALL_BODY, "token response").await?;
        let tok: Token = serde_json::from_slice(&raw).map_err(|e| StoreError::Other(format!("token response: {e}")))?;
        drop(raw);
        let (Some(enc_user_key), Some(enc_private)) = (tok.key.as_deref(), tok.private_key.as_deref()) else {
            return Err(StoreError::Other("the token response has no account keys".into()));
        };
        let stretched = crypto::stretch(&mk);
        drop(mk);
        // A user key that does not decrypt under the password's key is a
        // wrong password too (the server hash matched another derivation).
        let user_key = SymKey::from_slice(&crypto::decrypt(enc_user_key, &stretched).map_err(|_| StoreError::BadUnlock)?)
            .map_err(|e| StoreError::Other(e.to_string()))?;
        drop(stretched);
        let private_der = crypto::decrypt(enc_private, &user_key).map_err(|e| StoreError::Other(format!("private key: {e}")))?;
        let private = crypto::private_key(&private_der).map_err(|e| StoreError::Other(format!("private key: {e}")))?;
        drop(private_der);
        drop(user_key);
        // 4. The organization key.
        let access = Zeroizing::new(tok.access_token.clone());
        let r = self.http.get(self.url("api/accounts/profile")).bearer_auth(access.as_str()).send().await.map_err(transport)?;
        if !r.status().is_success() {
            return Err(StoreError::Other(format!("profile answered {}", r.status())));
        }
        let profile: Profile =
            serde_json::from_slice(&body(r, SMALL_BODY, "profile").await?).map_err(|e| StoreError::Other(format!("profile: {e}")))?;
        let Some(org) = profile.organizations.iter().find(|o| o.id.to_lowercase() == self.organization_id) else {
            return Err(StoreError::Other("the account is not a member of the configured organization".into()));
        };
        let enc_org = org.key.as_deref().ok_or_else(|| StoreError::Other("the organization has no key".into()))?;
        let org_key = SymKey::from_slice(&crypto::decrypt_rsa(enc_org, &private).map_err(|e| StoreError::Other(format!("organization key: {e}")))?)
            .map_err(|e| StoreError::Other(e.to_string()))?;
        drop(private);
        Ok(Box::new(Unlocked {
            base: self.base.clone(),
            http: self.http.clone(),
            organization_id: self.organization_id.clone(),
            org_key,
            tokens: Mutex::new(Tokens {
                access,
                refresh: tok.refresh_token.map(Zeroizing::new),
                expires: Instant::now() + Duration::from_secs(tok.expires_in.unwrap_or(3600)),
            }),
        }))
    }
}

struct Tokens {
    access: Zeroizing<String>,
    refresh: Option<Zeroizing<String>>,
    expires: Instant,
}

/// The unlocked account: the organization key and the tokens, in memory
/// only. Dropping it is the lock.
pub struct Unlocked {
    base: Url,
    http: reqwest::Client,
    organization_id: String,
    org_key: SymKey,
    tokens: Mutex<Tokens>,
}

impl Unlocked {
    /// A valid access token, renewed when it is about to expire.
    async fn access(&self) -> Result<Zeroizing<String>, StoreError> {
        let mut t = self.tokens.lock().await;
        if Instant::now() + RENEW_BEFORE < t.expires {
            return Ok(t.access.clone());
        }
        let Some(refresh) = t.refresh.clone() else {
            return Err(StoreError::Other("the access token expired and there is no refresh token; unlock again".into()));
        };
        let form = [("grant_type", "refresh_token"), ("client_id", "cli"), ("refresh_token", refresh.as_str())];
        let r = self.http.post(self.base.join("identity/connect/token").unwrap()).form(&form).send().await.map_err(transport)?;
        if !r.status().is_success() {
            return Err(StoreError::Other(format!("token renewal answered {}; unlock again", r.status())));
        }
        let raw = body(r, SMALL_BODY, "token renewal").await?;
        let tok: Token = serde_json::from_slice(&raw).map_err(|e| StoreError::Other(format!("token renewal: {e}")))?;
        t.access = Zeroizing::new(tok.access_token.clone());
        if let Some(r) = tok.refresh_token {
            t.refresh = Some(Zeroizing::new(r));
        }
        t.expires = Instant::now() + Duration::from_secs(tok.expires_in.unwrap_or(3600));
        Ok(t.access.clone())
    }

    /// The item `id` from the server, with the key that decrypts its fields.
    async fn cipher(&self, id: &str) -> Result<(Cipher, Option<SymKey>), StoreError> {
        // The id goes into a path: only an identifier is accepted.
        if id.is_empty() || id.len() > 64 || !id.chars().all(|c| c.is_ascii_alphanumeric() || c == '-') {
            return Err(StoreError::NotFound);
        }
        let access = self.access().await?;
        let r = self
            .http
            .get(self.base.join(&format!("api/ciphers/{id}")).unwrap())
            .bearer_auth(access.as_str())
            .send()
            .await
            .map_err(transport)?;
        drop(access);
        let status = r.status();
        if matches!(status.as_u16(), 400 | 403 | 404) {
            return Err(StoreError::NotFound);
        }
        if !status.is_success() {
            return Err(StoreError::Other(format!("item request answered {status}")));
        }
        let raw = body(r, ITEM_BODY, "item").await?;
        let c: Cipher = serde_json::from_slice(&raw).map_err(|e| StoreError::Other(format!("item: {e}")))?;
        drop(raw);
        // §2: only the machine's organization collection.
        if c.organization_id.as_deref().map(str::to_lowercase).as_deref() != Some(self.organization_id.as_str()) {
            return Err(StoreError::NotFound);
        }
        let item_key = match c.key.as_deref() {
            Some(k) => Some(
                SymKey::from_slice(&crypto::decrypt(k, &self.org_key).map_err(|e| StoreError::Other(format!("item key: {e}")))?)
                    .map_err(|e| StoreError::Other(e.to_string()))?,
            ),
            None => None,
        };
        Ok((c, item_key))
    }

    fn text(&self, enc: Option<&str>, item_key: Option<&SymKey>) -> Result<Secret, StoreError> {
        let enc = enc.ok_or(StoreError::NotFound)?;
        let mut v = crypto::decrypt_text(enc, item_key.unwrap_or(&self.org_key)).map_err(|e| StoreError::Other(format!("field: {e}")))?;
        Ok(Secret::new(std::mem::take(&mut *v)))
    }
}

#[async_trait]
impl UnlockedStore for Unlocked {
    async fn login(&self, item: &str) -> Result<LoginItem, StoreError> {
        let (c, k) = self.cipher(item).await?;
        let login = c.login.as_ref().ok_or(StoreError::NotFound)?;
        Ok(LoginItem {
            username: self.text(login.username.as_deref(), k.as_ref())?,
            password: self.text(login.password.as_deref(), k.as_ref())?,
        })
    }

    /// `password` and `username` are the login's; `notes` the item's notes;
    /// any other name is a custom field, matched on its decrypted name.
    async fn field(&self, item: &str, field: &str) -> Result<Secret, StoreError> {
        let (c, k) = self.cipher(item).await?;
        let k = k.as_ref();
        match field {
            "password" => self.text(c.login.as_ref().and_then(|l| l.password.as_deref()), k),
            "username" => self.text(c.login.as_ref().and_then(|l| l.username.as_deref()), k),
            "notes" => self.text(c.notes.as_deref(), k),
            name => {
                for f in c.fields.iter().flatten() {
                    let Some(n) = f.name.as_deref() else { continue };
                    let n = crypto::decrypt_text(n, k.unwrap_or(&self.org_key)).map_err(|e| StoreError::Other(format!("field name: {e}")))?;
                    if n.as_str() == name {
                        return self.text(f.value.as_deref(), k);
                    }
                }
                Err(StoreError::NotFound)
            }
        }
    }
}

#[cfg(test)]
mod tests;
