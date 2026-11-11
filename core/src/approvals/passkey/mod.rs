//! The passkey (WebAuthn) confirmation of ADR-040 §6, next to the TOTP code.
//!
//! The dashboard is the relying party: its origin and relying-party id come
//! from `[approvals.dashboard] passkey_origin` and `passkey_rp_id`, or, when
//! they are empty, from `NUCLEUS_PUBLIC_URL` ([`fill_from_public_url`]). Both
//! are sealed with the other approval settings (`seal::SealedSettings`).
//!
//! **Registration** needs an enrollment code the operator's terminal issued
//! (`nucleus approvals passkey-enroll`: the terminal checks of ADR-040 §7,
//! with a TOTP code once a TOTP secret exists). The code is single use, lives
//! [`ENROLL_MINUTES`] minutes, is kept only as its SHA-256, and five wrong
//! codes cancel it. The browser then runs `navigator.credentials.create`
//! with a challenge from the dashboard; [`finish_registration`] checks the
//! client data (type, challenge, origin, not cross-origin), the
//! authenticator data (relying-party id hash, user present, user verified,
//! attested credential) and stores the credential's public key. Attestation
//! is not checked (the page asks for `none`): what is trusted is the
//! operator's enrollment code, not the authenticator's maker.
//!
//! **Assertion** ([`finish_assertion`]) checks the client data the same way
//! (`webauthn.get`), the relying-party id hash, user presence and user
//! verification, the signature over `authenticatorData ‖ SHA-256(clientData)`
//! with the stored key, the user handle when one is sent, and the signature
//! counter: once either the stored or the received counter is not zero, the
//! received one must be greater ([`CounterRegressed`] otherwise, which the
//! dashboard reports to the operator; the credential's counter is left as it
//! was). A challenge is random, single use, bound to its ceremony and lives
//! [`CHALLENGE_LIFETIME`]; at most [`MAX_CHALLENGES`] wait at once.
//!
//! Algorithms: ES256 (P-256) and EdDSA (Ed25519), verified with `ring`.
//!
//! **The store** is one JSON file outside the workspace
//! (`passkey_file`, default `~/.config/nucleus/operator-passkeys`), mode 0600,
//! read only when it is a regular file its owner alone can read, updated
//! under an exclusive lock on `<file>.lock` and replaced atomically through
//! `<file>.tmp`. The approvals hook refuses reads and writes of all three
//! (`seal::Protected`), as for the TOTP secret.

pub mod cbor;
pub mod soft;
#[cfg(test)]
mod tests;

use crate::config::ApprovalsDashboardConfig;
use anyhow::{anyhow, bail, Context, Result};
use base64::engine::general_purpose::URL_SAFE_NO_PAD as B64;
use base64::Engine;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, Instant};

pub const ALG_ES256: i64 = -7;
pub const ALG_EDDSA: i64 = -8;
/// How long a challenge stays valid.
pub const CHALLENGE_LIFETIME: Duration = Duration::from_secs(300);
/// At most this many challenges wait at once; a new one drops the oldest.
pub const MAX_CHALLENGES: usize = 16;
/// At most this many registered passkeys.
pub const MAX_CREDENTIALS: usize = 10;
/// How long an enrollment code is valid.
pub const ENROLL_MINUTES: u64 = 10;
/// Wrong enrollment codes that cancel the enrollment.
pub const ENROLL_MAX_FAILURES: u32 = 5;
/// The browser's ceremony timeout (milliseconds).
pub const TIMEOUT_MS: u64 = 120_000;
/// The default store, outside the workspace.
pub const DEFAULT_FILE: &str = "~/.config/nucleus/operator-passkeys";

const FLAG_UP: u8 = 0x01;
const FLAG_UV: u8 = 0x04;
const FLAG_AT: u8 = 0x40;
const FLAG_ED: u8 = 0x80;

fn b64d(what: &str, s: &str) -> Result<Vec<u8>> {
    B64.decode(s.trim_end_matches('=')).map_err(|e| anyhow!("{what} is not base64url: {e}"))
}

pub fn b64e(b: &[u8]) -> String {
    B64.encode(b)
}

fn sha256(b: &[u8]) -> [u8; 32] {
    Sha256::digest(b).into()
}

fn random(n: usize) -> Result<Vec<u8>> {
    use ring::rand::SecureRandom;
    let mut buf = vec![0u8; n];
    ring::rand::SystemRandom::new().fill(&mut buf).map_err(|_| anyhow!("no random bytes"))?;
    Ok(buf)
}

fn ct_eq(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

// ── the relying party ───────────────────────────────────────────────────

/// The dashboard as a WebAuthn relying party.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RelyingParty {
    /// The relying-party id: the origin's host or a parent domain of it.
    pub id: String,
    /// The page origin the browser reports (`https://host[:port]`).
    pub origin: String,
}

/// `(scheme, host, port)` of an origin without path, user or query.
fn parse_origin(origin: &str) -> Result<(String, String, Option<u16>)> {
    let o = origin.trim();
    let (scheme, rest) = o.split_once("://").ok_or_else(|| anyhow!("{o:?} is not an origin (scheme://host)"))?;
    let scheme = scheme.to_ascii_lowercase();
    if rest.contains(['/', '?', '#', '@']) || rest.is_empty() {
        bail!("{o:?} is not an origin: no path, query or user part");
    }
    let (host, port) = match rest.rsplit_once(':') {
        Some((h, p)) => (h.to_string(), Some(p.parse::<u16>().map_err(|_| anyhow!("{o:?} has a bad port"))?)),
        None => (rest.to_string(), None),
    };
    let host = host.to_ascii_lowercase();
    if host.is_empty() || !host.chars().all(|c| c.is_ascii_alphanumeric() || c == '.' || c == '-') {
        bail!("{o:?} has a host WebAuthn cannot use (a DNS name)");
    }
    let local = host == "localhost";
    match scheme.as_str() {
        "https" => {}
        "http" if local => {}
        _ => bail!("{o:?}: a passkey needs an https origin (or http://localhost)"),
    }
    Ok((scheme, host, port))
}

impl RelyingParty {
    pub fn new(id: &str, origin: &str) -> Result<RelyingParty> {
        let (scheme, host, port) = parse_origin(origin)?;
        let id = id.trim().trim_end_matches('.').to_ascii_lowercase();
        if id.is_empty() {
            bail!("the passkey relying-party id is empty");
        }
        let suffix = host == id || host.ends_with(&format!(".{id}"));
        if !suffix || (!id.contains('.') && id != "localhost") {
            bail!("the relying-party id {id:?} is neither the origin's host {host:?} nor a parent domain of it");
        }
        let origin = match port {
            Some(p) => format!("{scheme}://{host}:{p}"),
            None => format!("{scheme}://{host}"),
        };
        Ok(RelyingParty { id, origin })
    }

    /// From `[approvals.dashboard]`, after [`fill_from_public_url`].
    pub fn from_config(cfg: &ApprovalsDashboardConfig) -> Result<RelyingParty> {
        if cfg.passkey_origin.trim().is_empty() {
            bail!("no passkey origin: set NUCLEUS_PUBLIC_URL or [approvals.dashboard] passkey_origin, then reseal");
        }
        let id = if cfg.passkey_rp_id.trim().is_empty() {
            parse_origin(&cfg.passkey_origin)?.1
        } else {
            cfg.passkey_rp_id.clone()
        };
        RelyingParty::new(&id, &cfg.passkey_origin)
    }
}

/// Take the passkey origin and relying-party id from the dashboard's public
/// URL where `nucleus.toml` leaves them empty. Called by `Settings::load`
/// before the seal overlay, so a seal records the resolved values.
pub fn fill_from_public_url(cfg: &mut ApprovalsDashboardConfig, public_url: Option<&str>) {
    if cfg.passkey_origin.trim().is_empty() {
        if let Some(u) = public_url.map(str::trim).filter(|u| !u.is_empty()) {
            let (scheme, rest) = u.split_once("://").unwrap_or(("https", u));
            let authority = rest.split(['/', '?', '#']).next().unwrap_or_default();
            if !authority.is_empty() {
                cfg.passkey_origin = format!("{}://{}", scheme.to_ascii_lowercase(), authority.to_ascii_lowercase());
            }
        }
    }
    if cfg.passkey_rp_id.trim().is_empty() {
        if let Ok((_, host, _)) = parse_origin(&cfg.passkey_origin) {
            cfg.passkey_rp_id = host;
        }
    }
}

// ── the store ───────────────────────────────────────────────────────────

/// A registered passkey's public key.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "alg")]
pub enum PublicKey {
    /// P-256, coordinates base64url.
    #[serde(rename = "ES256")]
    Es256 { x: String, y: String },
    /// Ed25519, the key base64url.
    #[serde(rename = "EdDSA")]
    Ed25519 { x: String },
}

impl PublicKey {
    fn alg(&self) -> i64 {
        match self {
            PublicKey::Es256 { .. } => ALG_ES256,
            PublicKey::Ed25519 { .. } => ALG_EDDSA,
        }
    }

    fn verify(&self, msg: &[u8], sig: &[u8]) -> Result<()> {
        use ring::signature::{UnparsedPublicKey, ECDSA_P256_SHA256_ASN1, ED25519};
        let ok = match self {
            PublicKey::Es256 { x, y } => {
                let mut point = vec![0x04];
                point.extend(b64d("x", x)?);
                point.extend(b64d("y", y)?);
                UnparsedPublicKey::new(&ECDSA_P256_SHA256_ASN1, point).verify(msg, sig).is_ok()
            }
            PublicKey::Ed25519 { x } => UnparsedPublicKey::new(&ED25519, b64d("x", x)?).verify(msg, sig).is_ok(),
        };
        if !ok {
            bail!("the passkey's signature does not verify");
        }
        Ok(())
    }

    /// From a COSE key (RFC 9053): EC2 P-256 with ES256, OKP Ed25519 with
    /// EdDSA. Anything else is refused.
    fn from_cose(v: &cbor::Value) -> Result<PublicKey> {
        let int = |k| v.get_int(k).and_then(cbor::Value::as_int);
        let bytes32 = |k, what| -> Result<String> {
            let b = v.get_int(k).and_then(cbor::Value::as_bytes).ok_or_else(|| anyhow!("the COSE key has no {what}"))?;
            if b.len() != 32 {
                bail!("the COSE key's {what} is {} bytes, not 32", b.len());
            }
            Ok(b64e(b))
        };
        match (int(1), int(3), int(-1)) {
            (Some(2), Some(a), Some(1)) if a == ALG_ES256 as i128 => Ok(PublicKey::Es256 { x: bytes32(-2, "x")?, y: bytes32(-3, "y")? }),
            (Some(1), Some(a), Some(6)) if a == ALG_EDDSA as i128 => Ok(PublicKey::Ed25519 { x: bytes32(-2, "x")? }),
            (kty, alg, crv) => bail!("unsupported passkey key (kty {kty:?}, alg {alg:?}, crv {crv:?}): only ES256 and EdDSA"),
        }
    }
}

/// One registered passkey.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Credential {
    /// The credential id, base64url.
    pub id: String,
    pub key: PublicKey,
    pub sign_count: u32,
    pub label: String,
    /// The relying-party id it was registered for.
    pub rp_id: String,
    pub created_at: String,
    #[serde(default)]
    pub last_used_at: Option<String>,
}

/// An enrollment the terminal opened.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Enrollment {
    /// SHA-256 of the normalized code, hex.
    pub code_sha256: String,
    /// Unix seconds.
    pub expires: u64,
    #[serde(default)]
    pub failures: u32,
}

/// The store file's content.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PasskeyFile {
    /// The WebAuthn user handle of the operator, base64url (random, made at
    /// the first enrollment).
    #[serde(default)]
    pub user_handle: String,
    #[serde(default)]
    pub credentials: Vec<Credential>,
    #[serde(default)]
    pub enrollment: Option<Enrollment>,
}

/// `<file>.<ext>` next to the store.
pub fn sidecar(file: &Path, ext: &str) -> PathBuf {
    let mut name = file.file_name().map(|n| n.to_os_string()).unwrap_or_default();
    name.push(format!(".{ext}"));
    file.with_file_name(name)
}

/// The sidecars of the store: the lock and the temporary file.
pub const SIDECARS: [&str; 2] = ["lock", "tmp"];

#[derive(Debug, Clone)]
pub struct Store {
    pub path: PathBuf,
}

impl Store {
    pub fn new(path: impl Into<PathBuf>) -> Store {
        Store { path: path.into() }
    }

    pub fn from_config(cfg: &ApprovalsDashboardConfig) -> Store {
        let p = if cfg.passkey_file.trim().is_empty() { DEFAULT_FILE } else { cfg.passkey_file.as_str() };
        Store::new(super::totp::expand(p))
    }

    fn read_unlocked(&self) -> Result<PasskeyFile> {
        let meta = match std::fs::symlink_metadata(&self.path) {
            Ok(m) => m,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(PasskeyFile::default()),
            Err(e) => return Err(e).with_context(|| format!("reading {}", self.path.display())),
        };
        if !meta.file_type().is_file() {
            bail!("{} is not a regular file", self.path.display());
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            if meta.permissions().mode() & 0o077 != 0 {
                bail!("{} must be readable by its owner only (chmod 600)", self.path.display());
            }
        }
        let text = std::fs::read_to_string(&self.path)?;
        serde_json::from_str(&text).with_context(|| format!("{} is not a passkey store", self.path.display()))
    }

    /// The store's content; a missing file is an empty store.
    pub fn read(&self) -> Result<PasskeyFile> {
        let _lock = self.lock()?;
        self.read_unlocked()
    }

    fn lock(&self) -> Result<std::fs::File> {
        if let Some(dir) = self.path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let p = sidecar(&self.path, "lock");
        let mut opts = std::fs::OpenOptions::new();
        opts.read(true).write(true).create(true).truncate(false);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        let file = opts.open(&p).with_context(|| format!("opening {}", p.display()))?;
        #[cfg(unix)]
        {
            use std::os::unix::io::AsRawFd;
            // SAFETY: a valid descriptor; the lock ends when the file closes.
            if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX) } != 0 {
                bail!("locking {}", p.display());
            }
        }
        Ok(file)
    }

    /// Change the store under its lock; written only when `f` succeeds.
    pub fn update<T>(&self, f: impl FnOnce(&mut PasskeyFile) -> Result<T>) -> Result<T> {
        let _lock = self.lock()?;
        let mut file = self.read_unlocked()?;
        let out = f(&mut file)?;
        let tmp = sidecar(&self.path, "tmp");
        {
            use std::io::Write;
            let mut opts = std::fs::OpenOptions::new();
            opts.write(true).create(true).truncate(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                opts.mode(0o600);
            }
            let mut w = opts.open(&tmp).with_context(|| format!("creating {}", tmp.display()))?;
            w.write_all(serde_json::to_string_pretty(&file)?.as_bytes())?;
            w.sync_all()?;
        }
        std::fs::rename(&tmp, &self.path)?;
        Ok(out)
    }
}

// ── enrollment ──────────────────────────────────────────────────────────

fn normalize_code(code: &str) -> String {
    code.chars().filter(|c| c.is_ascii_alphanumeric()).map(|c| c.to_ascii_uppercase()).collect()
}

fn code_hash(code: &str) -> String {
    sha256(normalize_code(code).as_bytes()).iter().map(|b| format!("{b:02x}")).collect()
}

/// Open an enrollment (the operator's terminal; the caller checks who runs
/// it) and return its one-time code, `XXXX-XXXX-XXXX-XXXX`. Replaces an
/// enrollment that was open.
pub fn start_enrollment(store: &Store, now: u64) -> Result<String> {
    let raw = data_encoding::BASE32_NOPAD.encode(&random(10)?);
    let code = raw.as_bytes().chunks(4).map(|c| String::from_utf8_lossy(c).into_owned()).collect::<Vec<_>>().join("-");
    store.update(|f| {
        if f.user_handle.is_empty() {
            f.user_handle = b64e(&random(16)?);
        }
        f.enrollment = Some(Enrollment { code_sha256: code_hash(&code), expires: now + ENROLL_MINUTES * 60, failures: 0 });
        Ok(())
    })?;
    Ok(code)
}

/// Check `code` against the open enrollment; `consume` closes it on
/// success. A wrong code counts; [`ENROLL_MAX_FAILURES`] cancel it.
fn check_enrollment(f: &mut PasskeyFile, code: &str, now: u64, consume: bool) -> Result<()> {
    let Some(e) = f.enrollment.as_mut() else {
        bail!("no passkey enrollment is open: run `nucleus approvals passkey-enroll` in your terminal");
    };
    if e.expires <= now {
        f.enrollment = None;
        bail!("the enrollment code expired: run `nucleus approvals passkey-enroll` again");
    }
    if !ct_eq(code_hash(code).as_bytes(), e.code_sha256.as_bytes()) {
        e.failures += 1;
        if e.failures >= ENROLL_MAX_FAILURES {
            f.enrollment = None;
            bail!("the enrollment code is not valid; too many wrong codes, the enrollment is cancelled");
        }
        bail!("the enrollment code is not valid");
    }
    if consume {
        f.enrollment = None;
    }
    Ok(())
}

/// Check an enrollment code without using it (before the browser ceremony).
/// A wrong code is counted.
pub fn verify_enrollment(store: &Store, code: &str, now: u64) -> Result<()> {
    // A wrong code must be recorded, so the failure is written: run the
    // check inside the update and carry its result out.
    let r = store.update(|f| Ok(check_enrollment(f, code, now, false)))?;
    r
}

/// Remove the passkey whose id or label is `which` (the operator's
/// terminal). Returns the removed credential.
pub fn remove(store: &Store, which: &str) -> Result<Credential> {
    store.update(|f| {
        let hits: Vec<usize> =
            f.credentials.iter().enumerate().filter(|(_, c)| c.id == which || c.id.starts_with(which) && which.len() >= 6 || c.label == which).map(|(i, _)| i).collect();
        match hits.as_slice() {
            [i] => Ok(f.credentials.remove(*i)),
            [] => bail!("no passkey {which:?}"),
            _ => bail!("{which:?} names more than one passkey; use its id"),
        }
    })
}

// ── challenges ──────────────────────────────────────────────────────────

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Ceremony {
    Register,
    Assert,
}

/// Challenges the dashboard handed out, in memory.
#[derive(Default)]
pub struct Challenges {
    inner: Mutex<Vec<(Vec<u8>, Ceremony, Instant)>>,
}

impl Challenges {
    pub fn new() -> Challenges {
        Challenges::default()
    }

    /// A new random challenge for `kind`.
    pub fn issue(&self, kind: Ceremony) -> Result<Vec<u8>> {
        let c = random(32)?;
        let mut v = self.inner.lock().unwrap();
        let now = Instant::now();
        v.retain(|(_, _, at)| now.duration_since(*at) < CHALLENGE_LIFETIME);
        while v.len() >= MAX_CHALLENGES {
            v.remove(0);
        }
        v.push((c.clone(), kind, now));
        Ok(c)
    }

    /// Use `challenge` once: true when it was issued for `kind` and is still
    /// valid.
    pub fn take(&self, challenge: &[u8], kind: Ceremony) -> bool {
        let mut v = self.inner.lock().unwrap();
        let now = Instant::now();
        v.retain(|(_, _, at)| now.duration_since(*at) < CHALLENGE_LIFETIME);
        match v.iter().position(|(c, k, _)| *k == kind && ct_eq(c, challenge)) {
            Some(i) => {
                v.remove(i);
                true
            }
            None => false,
        }
    }

    #[cfg(test)]
    pub fn age_all(&self, by: Duration) {
        for (_, _, at) in self.inner.lock().unwrap().iter_mut() {
            *at = at.checked_sub(by).unwrap_or(*at);
        }
    }
}

// ── options ─────────────────────────────────────────────────────────────

/// One entry of `excludeCredentials` / `allowCredentials`.
#[derive(Debug, Clone, Serialize, Deserialize, ts_rs::TS)]
#[ts(export)]
pub struct CredentialRef {
    #[serde(rename = "type")]
    pub kind: String,
    /// base64url
    pub id: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, ts_rs::TS)]
#[ts(export)]
pub struct RpEntity {
    pub id: String,
    pub name: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, ts_rs::TS)]
#[ts(export)]
#[serde(rename_all = "camelCase")]
pub struct UserEntity {
    /// base64url
    pub id: String,
    pub name: String,
    pub display_name: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, ts_rs::TS)]
#[ts(export)]
pub struct CredParam {
    #[serde(rename = "type")]
    pub kind: String,
    #[ts(type = "number")]
    pub alg: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize, ts_rs::TS)]
#[ts(export)]
#[serde(rename_all = "camelCase")]
pub struct AuthenticatorSelection {
    pub resident_key: String,
    pub user_verification: String,
}

/// `PublicKeyCredentialCreationOptions`, buffers as base64url strings (the
/// page converts them).
#[derive(Debug, Clone, Serialize, Deserialize, ts_rs::TS)]
#[ts(export)]
#[serde(rename_all = "camelCase")]
pub struct CreationOptions {
    pub challenge: String,
    pub rp: RpEntity,
    pub user: UserEntity,
    pub pub_key_cred_params: Vec<CredParam>,
    pub exclude_credentials: Vec<CredentialRef>,
    pub authenticator_selection: AuthenticatorSelection,
    pub attestation: String,
    #[ts(type = "number")]
    pub timeout: u64,
}

/// `PublicKeyCredentialRequestOptions`, buffers as base64url strings.
#[derive(Debug, Clone, Serialize, Deserialize, ts_rs::TS)]
#[ts(export)]
#[serde(rename_all = "camelCase")]
pub struct RequestOptions {
    pub challenge: String,
    pub rp_id: String,
    pub allow_credentials: Vec<CredentialRef>,
    pub user_verification: String,
    #[ts(type = "number")]
    pub timeout: u64,
}

fn refs(file: &PasskeyFile) -> Vec<CredentialRef> {
    file.credentials.iter().map(|c| CredentialRef { kind: "public-key".into(), id: c.id.clone() }).collect()
}

pub fn creation_options(rp: &RelyingParty, file: &PasskeyFile, challenge: &[u8]) -> CreationOptions {
    CreationOptions {
        challenge: b64e(challenge),
        rp: RpEntity { id: rp.id.clone(), name: "Nucleus".into() },
        user: UserEntity { id: file.user_handle.clone(), name: "operator".into(), display_name: "Nucleus operator".into() },
        pub_key_cred_params: [ALG_ES256, ALG_EDDSA].map(|alg| CredParam { kind: "public-key".into(), alg }).to_vec(),
        exclude_credentials: refs(file),
        authenticator_selection: AuthenticatorSelection { resident_key: "preferred".into(), user_verification: "required".into() },
        attestation: "none".into(),
        timeout: TIMEOUT_MS,
    }
}

pub fn request_options(rp: &RelyingParty, file: &PasskeyFile, challenge: &[u8]) -> RequestOptions {
    RequestOptions {
        challenge: b64e(challenge),
        rp_id: rp.id.clone(),
        allow_credentials: refs(file),
        user_verification: "required".into(),
        timeout: TIMEOUT_MS,
    }
}

// ── responses ───────────────────────────────────────────────────────────

/// What the page sends after `navigator.credentials.create` (buffers as
/// base64url).
#[derive(Debug, Clone, Serialize, Deserialize, ts_rs::TS)]
#[ts(export)]
pub struct RegistrationResponse {
    pub id: String,
    pub client_data_json: String,
    pub attestation_object: String,
}

/// What the page sends after `navigator.credentials.get` (buffers as
/// base64url).
#[derive(Debug, Clone, Serialize, Deserialize, ts_rs::TS)]
#[ts(export)]
pub struct AssertionResponse {
    pub id: String,
    pub client_data_json: String,
    pub authenticator_data: String,
    pub signature: String,
    #[serde(default)]
    pub user_handle: Option<String>,
}

/// The signature counter did not grow: the passkey may have been copied.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CounterRegressed {
    pub label: String,
    pub stored: u32,
    pub received: u32,
}

impl std::fmt::Display for CounterRegressed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "the signature counter of passkey {:?} went from {} to {}: it may have been copied; the confirmation is refused",
            self.label, self.stored, self.received
        )
    }
}

impl std::error::Error for CounterRegressed {}

/// Check the client data JSON; return its challenge.
fn check_client_data(rp: &RelyingParty, raw: &[u8], typ: &str) -> Result<Vec<u8>> {
    let v: serde_json::Value = serde_json::from_slice(raw).context("the client data is not JSON")?;
    if v.get("type").and_then(|t| t.as_str()) != Some(typ) {
        bail!("the client data is not a {typ} ceremony");
    }
    if v.get("origin").and_then(|o| o.as_str()) != Some(rp.origin.as_str()) {
        bail!("the client data's origin is not the dashboard's ({})", rp.origin);
    }
    if v.get("crossOrigin").and_then(|c| c.as_bool()) == Some(true) || v.get("topOrigin").is_some() {
        bail!("the ceremony ran in a cross-origin frame");
    }
    let c = v.get("challenge").and_then(|c| c.as_str()).ok_or_else(|| anyhow!("the client data has no challenge"))?;
    b64d("the challenge", c)
}

/// Parsed authenticator data (WebAuthn §6.1).
struct AuthData {
    rp_id_hash: [u8; 32],
    flags: u8,
    sign_count: u32,
    attested: Option<(Vec<u8>, PublicKey)>,
}

fn parse_auth_data(b: &[u8]) -> Result<AuthData> {
    if b.len() < 37 {
        bail!("the authenticator data is too short");
    }
    let rp_id_hash: [u8; 32] = b[..32].try_into()?;
    let flags = b[32];
    let sign_count = u32::from_be_bytes(b[33..37].try_into()?);
    let mut pos = 37;
    let attested = if flags & FLAG_AT != 0 {
        if b.len() < pos + 18 {
            bail!("the attested credential data is cut short");
        }
        pos += 16; // AAGUID
        let len = u16::from_be_bytes(b[pos..pos + 2].try_into()?) as usize;
        pos += 2;
        if len == 0 || len > 1023 || b.len() < pos + len {
            bail!("the credential id has a bad length");
        }
        let id = b[pos..pos + len].to_vec();
        pos += len;
        let (key, used) = cbor::decode(&b[pos..])?;
        pos += used;
        Some((id, PublicKey::from_cose(&key)?))
    } else {
        None
    };
    if flags & FLAG_ED != 0 {
        let (ext, used) = cbor::decode(&b[pos..])?;
        if !matches!(ext, cbor::Value::Map(_)) {
            bail!("the authenticator extensions are not a map");
        }
        pos += used;
    }
    if pos != b.len() {
        bail!("{} unexpected bytes after the authenticator data", b.len() - pos);
    }
    Ok(AuthData { rp_id_hash, flags, sign_count, attested })
}

fn check_flags(rp: &RelyingParty, ad: &AuthData) -> Result<()> {
    if !ct_eq(&ad.rp_id_hash, &sha256(rp.id.as_bytes())) {
        bail!("the passkey was made for another relying party than {}", rp.id);
    }
    if ad.flags & FLAG_UP == 0 {
        bail!("the authenticator did not confirm user presence");
    }
    if ad.flags & FLAG_UV == 0 {
        bail!("the authenticator did not verify the user (Touch ID, Face ID or the device PIN is required)");
    }
    Ok(())
}

fn clean_label(label: &str) -> String {
    let l: String = label.chars().filter(|c| !c.is_control()).take(40).collect();
    let l = l.trim();
    if l.is_empty() { "passkey".into() } else { l.to_string() }
}

/// Check a registration and store the new passkey. `code` is the
/// enrollment code; it is used up by a registration that succeeds.
pub fn finish_registration(
    rp: &RelyingParty,
    store: &Store,
    challenges: &Challenges,
    code: &str,
    resp: &RegistrationResponse,
    label: &str,
    now: u64,
) -> Result<Credential> {
    let cdj = b64d("clientDataJSON", &resp.client_data_json)?;
    let challenge = check_client_data(rp, &cdj, "webauthn.create")?;
    if !challenges.take(&challenge, Ceremony::Register) {
        bail!("the challenge is unknown, used or expired; start again");
    }
    let att = cbor::decode_all(&b64d("attestationObject", &resp.attestation_object)?)?;
    if att.get_text("fmt").and_then(cbor::Value::as_text).is_none() || !matches!(att.get_text("attStmt"), Some(cbor::Value::Map(_))) {
        bail!("the attestation object has no format or statement");
    }
    let ad = att.get_text("authData").and_then(cbor::Value::as_bytes).ok_or_else(|| anyhow!("the attestation object has no authenticator data"))?;
    let ad = parse_auth_data(ad)?;
    check_flags(rp, &ad)?;
    let Some((id, key)) = ad.attested else { bail!("the authenticator data carries no new credential") };
    if !ct_eq(&b64d("the credential id", &resp.id)?, &id) {
        bail!("the credential id does not match the authenticator data");
    }
    let id = b64e(&id);
    store.update(|f| {
        check_enrollment(f, code, now, true)?;
        if f.credentials.iter().any(|c| c.id == id) {
            bail!("this passkey is registered already");
        }
        if f.credentials.len() >= MAX_CREDENTIALS {
            bail!("{MAX_CREDENTIALS} passkeys are registered; remove one first (`nucleus approvals passkey-remove`)");
        }
        let c = Credential {
            id: id.clone(),
            key,
            sign_count: ad.sign_count,
            label: clean_label(label),
            rp_id: rp.id.clone(),
            created_at: crate::timestamp::now(),
            last_used_at: None,
        };
        f.credentials.push(c.clone());
        Ok(c)
    })
}

/// Check an assertion against the registered passkeys; update the
/// passkey's counter. A counter that did not grow is a [`CounterRegressed`]
/// error (downcast it to report it).
pub fn finish_assertion(rp: &RelyingParty, store: &Store, challenges: &Challenges, resp: &AssertionResponse) -> Result<Credential> {
    let cdj = b64d("clientDataJSON", &resp.client_data_json)?;
    let challenge = check_client_data(rp, &cdj, "webauthn.get")?;
    if !challenges.take(&challenge, Ceremony::Assert) {
        bail!("the challenge is unknown, used or expired; start again");
    }
    let raw_ad = b64d("authenticatorData", &resp.authenticator_data)?;
    let ad = parse_auth_data(&raw_ad)?;
    check_flags(rp, &ad)?;
    if ad.attested.is_some() {
        bail!("an assertion carries no new credential");
    }
    let sig = b64d("the signature", &resp.signature)?;
    let id = b64e(&b64d("the credential id", &resp.id)?);
    let mut msg = raw_ad.clone();
    msg.extend(sha256(&cdj));
    store.update(|f| {
        if let Some(h) = resp.user_handle.as_deref().filter(|h| !h.is_empty()) {
            if !ct_eq(&b64d("the user handle", h)?, &b64d("the stored user handle", &f.user_handle)?) {
                bail!("the passkey belongs to another user");
            }
        }
        let c = f.credentials.iter_mut().find(|c| c.id == id).ok_or_else(|| anyhow!("this passkey is not registered"))?;
        if c.rp_id != rp.id {
            bail!("this passkey was registered for {}, not {}", c.rp_id, rp.id);
        }
        c.key.verify(&msg, &sig)?;
        if (ad.sign_count != 0 || c.sign_count != 0) && ad.sign_count <= c.sign_count {
            return Err(anyhow::Error::new(CounterRegressed { label: c.label.clone(), stored: c.sign_count, received: ad.sign_count }));
        }
        c.sign_count = ad.sign_count;
        c.last_used_at = Some(crate::timestamp::now());
        Ok(c.clone())
    })
}

/// The algorithm name of a credential, for listings.
pub fn alg_name(c: &Credential) -> &'static str {
    match c.key.alg() {
        ALG_ES256 => "ES256",
        _ => "EdDSA",
    }
}
