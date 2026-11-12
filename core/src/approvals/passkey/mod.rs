//! The passkey (WebAuthn) confirmation of ADR-040 §6, next to the TOTP code.
//!
//! The dashboard is the relying party: its origin and relying-party id come
//! from `[approvals.dashboard] passkey_origin` and `passkey_rp_id`, or, when
//! they are empty, from `NUCLEUS_PUBLIC_URL` ([`fill_from_public_url`]). Both
//! are sealed with the other approval settings (`seal::SealedSettings`).
//!
//! **Registration** needs an enrollment code the operator's terminal issued
//! (`nucleus approvals passkey-enroll`: the terminal checks of ADR-040 §7
//! and a TOTP code typed on `/dev/tty`). There is no trust on first use
//! (review H1): without a TOTP secret, passkeys are refused everywhere
//! ([`totp_secret_ready`]). Opening an enrollment, removing a passkey and an
//! enrollment cancelled by wrong codes each send the operator a code-owned
//! WhatsApp notice ([`ENROLL_OPENED_TEXT`], [`PASSKEY_REMOVED_TEXT`],
//! [`ENROLL_CANCELLED_TEXT`]). The code is single use, lives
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
//! was).
//!
//! **Challenges** ([`Challenges`], review M1 and L1) are not kept in a shared
//! pool a visitor could fill: each one carries its random nonce, its time and
//! its ceremony under an HMAC (a key of the dashboard process) that also
//! covers the browser's ceremony binding (an `HttpOnly`, `SameSite=Strict`
//! cookie the dashboard sets on the options route). A challenge is accepted
//! only from the browser it was issued to, for its ceremony, within
//! [`CHALLENGE_LIFETIME`], and once: it is marked used only after the
//! ceremony verified (signature, or enrollment code), so the used set grows
//! only with the operator's own ceremonies. No visitor can evict another's.
//!
//! Algorithms: ES256 (P-256) and EdDSA (Ed25519), verified with `ring`.
//!
//! **The store** is one JSON file outside the workspace
//! (`passkey_file`, default `~/.config/nucleus/operator-passkeys`), mode 0600,
//! read only when it is a regular file its owner alone can read, updated
//! under an exclusive lock on `<file>.lock` and replaced atomically through
//! `<file>.tmp`. Reads open the file without following a symlink and check
//! the open descriptor; the temporary file is removed first and created new
//! without following a symlink (review L3). The approvals hook refuses reads and writes of all three
//! (`seal::Protected`), as for the TOTP secret.

pub mod cbor;
/// The software authenticator of the tests (review L7: not in release
/// builds; the dashboard's tests enable the `test-soft` feature).
#[cfg(any(test, feature = "test-soft"))]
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
use std::time::Duration;

pub const ALG_ES256: i64 = -7;
pub const ALG_EDDSA: i64 = -8;
/// How long a challenge stays valid.
pub const CHALLENGE_LIFETIME: Duration = Duration::from_secs(300);
/// Used challenges remembered at once (only verified ceremonies add one).
pub const MAX_USED_CHALLENGES: usize = 4096;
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

/// The code-owned WhatsApp notice sent when the terminal opens an enrollment
/// (before the code is printed).
pub const ENROLL_OPENED_TEXT: &str = "🔑 A passkey enrollment for the Nucleus dashboard was opened in a terminal \
(nucleus approvals passkey-enroll). If it was not you, check your terminal sessions and run nucleus approvals \
passkey-list.";

/// The code-owned WhatsApp notice of an enrollment cancelled by wrong codes.
pub const ENROLL_CANCELLED_TEXT: &str = "⚠️ A passkey enrollment for the Nucleus dashboard was cancelled after too \
many wrong enrollment codes. If it was not you, something is guessing the code.";

/// The code-owned WhatsApp notice sent when the terminal removes a passkey
/// (before it is removed).
pub const PASSKEY_REMOVED_TEXT: &str = "🔑 A passkey is being removed from the Nucleus dashboard confirmations \
(nucleus approvals passkey-remove). If it was not you, check your terminal sessions and run nucleus approvals \
passkey-list.";

/// Why passkeys cannot be used without a TOTP secret (review H1).
pub const NEEDS_TOTP: &str = "passkeys need a TOTP secret, which proves the operator when a passkey is enrolled or \
removed: run `nucleus approvals totp-setup` in your terminal first";

/// Passkeys are usable only once a TOTP secret exists: enrolling and
/// removing one needs a TOTP code, so no passkey is trusted on first use.
pub fn totp_secret_ready(cfg: &ApprovalsDashboardConfig) -> Result<()> {
    let path = super::totp::expand(&cfg.totp_secret_file);
    super::totp::read_secret(&path).map(|_| ()).map_err(|e| anyhow!("{NEEDS_TOTP} ({e:#})"))
}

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
    // Review L4: browsers refuse these, so a passkey made for them would
    // never work. Refused here with the reason instead.
    let last = host.trim_end_matches('.').rsplit('.').next().unwrap_or_default();
    if !last.is_empty() && last.chars().all(|c| c.is_ascii_digit()) {
        bail!("{o:?}: a passkey needs a DNS name, not an IP address (use the machine's tailnet name)");
    }
    let local = host == "localhost";
    match scheme.as_str() {
        "https" => {}
        "http" if local => {}
        _ => bail!("{o:?}: a passkey needs an https origin (or http://localhost)"),
    }
    match (scheme.as_str(), port) {
        (_, Some(0)) => bail!("{o:?} has port 0"),
        ("https", Some(443)) | ("http", Some(80)) => {
            bail!("{o:?}: leave out the default port (browsers report the origin without it)")
        }
        _ => {}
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

/// What `nucleus approvals passkey-enroll` checks before it asks for the
/// TOTP code (review H1 and L8): a TOTP secret exists, and the relying
/// party is valid, with a reseal instruction when a seal left it empty.
pub fn enroll_preconditions(cfg: &crate::config::ApprovalsConfig) -> Result<RelyingParty> {
    totp_secret_ready(&cfg.dashboard)?;
    if cfg.seal == super::seal::SealState::Sealed && cfg.dashboard.passkey_origin.trim().is_empty() {
        bail!(
            "the approval settings were sealed before passkeys had an origin, so the dashboard would refuse the \
             passkey: set NUCLEUS_PUBLIC_URL (or [approvals.dashboard] passkey_origin), run `nucleus approvals seal`, \
             then enroll"
        );
    }
    RelyingParty::from_config(&cfg.dashboard).context("a passkey needs the dashboard's origin")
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

    /// A P-256 key must be a point on the curve (review L5): ring's ECDH
    /// validates the peer point, so an agreement with a throwaway key tells.
    fn check_point(&self) -> Result<()> {
        use ring::agreement::{agree_ephemeral, EphemeralPrivateKey, UnparsedPublicKey, ECDH_P256};
        let PublicKey::Es256 { x, y } = self else { return Ok(()) };
        let mut point = vec![0x04];
        point.extend(b64d("x", x)?);
        point.extend(b64d("y", y)?);
        let rng = ring::rand::SystemRandom::new();
        let mine = EphemeralPrivateKey::generate(&ECDH_P256, &rng).map_err(|_| anyhow!("no ECDH key"))?;
        agree_ephemeral(mine, &UnparsedPublicKey::new(&ECDH_P256, &point), |_| ())
            .map_err(|_| anyhow!("the passkey's P-256 key is not a point on the curve"))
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
            (Some(2), Some(a), Some(1)) if a == ALG_ES256 as i128 => {
                let k = PublicKey::Es256 { x: bytes32(-2, "x")?, y: bytes32(-3, "y")? };
                k.check_point()?;
                Ok(k)
            }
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
        use std::io::Read;
        // Opened without following a symlink; the checks are on the open
        // descriptor, so nothing can swap the file between them (review L3).
        let mut opts = std::fs::OpenOptions::new();
        opts.read(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
        }
        let mut file = match opts.open(&self.path) {
            Ok(f) => f,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(PasskeyFile::default()),
            #[cfg(unix)]
            Err(e) if e.raw_os_error() == Some(libc::ELOOP) => bail!("{} is a symlink, not a regular file", self.path.display()),
            Err(e) => return Err(e).with_context(|| format!("reading {}", self.path.display())),
        };
        let meta = file.metadata()?;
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
        let mut text = String::new();
        file.read_to_string(&mut text)?;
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
            // A stale (or planted) temporary file or symlink is removed, and
            // the new one is created new, without following a symlink, so it
            // always has mode 0600 and lands where it is named (review L3).
            match std::fs::remove_file(&tmp) {
                Ok(()) => {}
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => return Err(e).with_context(|| format!("removing {}", tmp.display())),
            }
            let mut opts = std::fs::OpenOptions::new();
            opts.write(true).create_new(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                opts.mode(0o600).custom_flags(libc::O_NOFOLLOW);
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

/// The enrollment was cancelled by too many wrong codes (the dashboard
/// reports it to the operator).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EnrollmentCancelled;

impl std::fmt::Display for EnrollmentCancelled {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("the enrollment code is not valid; too many wrong codes, the enrollment is cancelled")
    }
}

impl std::error::Error for EnrollmentCancelled {}

/// Check `code` against the open enrollment; `consume` closes it on
/// success. A wrong code counts; [`ENROLL_MAX_FAILURES`] cancel it
/// ([`EnrollmentCancelled`]). Callers write the store even when this fails,
/// so the count and the cancellation are kept (review L2).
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
            return Err(anyhow::Error::new(EnrollmentCancelled));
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

/// The index of the one passkey whose id (or its start, 6+ characters) or
/// label is `which`.
pub fn find(f: &PasskeyFile, which: &str) -> Result<usize> {
    let hits: Vec<usize> = f
        .credentials
        .iter()
        .enumerate()
        .filter(|(_, c)| c.id == which || c.id.starts_with(which) && which.len() >= 6 || c.label == which)
        .map(|(i, _)| i)
        .collect();
    match hits.as_slice() {
        [i] => Ok(*i),
        [] => bail!("no passkey {which:?}"),
        _ => bail!("{which:?} names more than one passkey; use its id"),
    }
}

/// Remove the passkey whose id or label is `which` (the operator's
/// terminal). Returns the removed credential.
pub fn remove(store: &Store, which: &str) -> Result<Credential> {
    store.update(|f| {
        let i = find(f, which)?;
        Ok(f.credentials.remove(i))
    })
}

// ── challenges ──────────────────────────────────────────────────────────

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Ceremony {
    Register,
    Assert,
}

/// The challenges of one dashboard process: stateless (nothing a visitor
/// can fill or evict), bound to the requesting browser, single use.
///
/// A challenge is `nonce(16) ‖ issued(8, unix seconds) ‖ ceremony(1) ‖
/// HMAC-SHA256(key, nonce ‖ issued ‖ ceremony ‖ binding)(32)`, with a random
/// key made when the process starts (a restart ends every ceremony). The
/// binding is the browser's ceremony cookie. A challenge is marked used only
/// by [`Challenges::consume`] after its ceremony verified.
pub struct Challenges {
    key: [u8; 32],
    /// SHA-256 of used challenges and when they expire (unix seconds).
    used: Mutex<Vec<([u8; 32], u64)>>,
    #[cfg(test)]
    skew: Mutex<u64>,
}

impl Default for Challenges {
    fn default() -> Self {
        Challenges::new()
    }
}

const NONCE_LEN: usize = 16;
const CHALLENGE_LEN: usize = NONCE_LEN + 8 + 1 + 32;
const CHALLENGE_REFUSED: &str = "the challenge is unknown, used or expired; start again";

impl Challenges {
    pub fn new() -> Challenges {
        let mut key = [0u8; 32];
        key.copy_from_slice(&random(32).expect("the system's random source"));
        Challenges {
            key,
            used: Mutex::new(Vec::new()),
            #[cfg(test)]
            skew: Mutex::new(0),
        }
    }

    fn now(&self) -> u64 {
        let n = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
        #[cfg(test)]
        let n = n + *self.skew.lock().unwrap();
        n
    }

    fn mac(&self, head: &[u8], binding: &str) -> [u8; 32] {
        use hmac::{Hmac, Mac};
        let mut m = Hmac::<Sha256>::new_from_slice(&self.key).expect("HMAC takes any key length");
        m.update(b"nucleus-passkey-challenge\0");
        m.update(head);
        m.update(binding.as_bytes());
        m.finalize().into_bytes().into()
    }

    fn kind_byte(kind: Ceremony) -> u8 {
        match kind {
            Ceremony::Register => 1,
            Ceremony::Assert => 2,
        }
    }

    /// A new challenge for `kind`, bound to the browser's `binding` (its
    /// ceremony cookie; never empty).
    pub fn issue(&self, kind: Ceremony, binding: &str) -> Result<Vec<u8>> {
        if binding.is_empty() {
            bail!("a challenge needs the browser's ceremony binding");
        }
        let mut c = random(NONCE_LEN)?;
        c.extend(self.now().to_be_bytes());
        c.push(Self::kind_byte(kind));
        let mac = self.mac(&c, binding);
        c.extend(mac);
        Ok(c)
    }

    /// Check `challenge` without using it: issued by this process to
    /// `binding` for `kind`, not expired, not used.
    pub fn check(&self, challenge: &[u8], kind: Ceremony, binding: &str) -> Result<()> {
        let ok = challenge.len() == CHALLENGE_LEN && !binding.is_empty() && {
            let (head, mac) = challenge.split_at(NONCE_LEN + 9);
            let issued = u64::from_be_bytes(head[NONCE_LEN..NONCE_LEN + 8].try_into().unwrap_or_default());
            let now = self.now();
            ct_eq(mac, &self.mac(head, binding))
                && head[NONCE_LEN + 8] == Self::kind_byte(kind)
                && issued <= now + 5
                && now.saturating_sub(issued) < CHALLENGE_LIFETIME.as_secs()
        };
        if !ok || self.is_used(challenge) {
            bail!("{CHALLENGE_REFUSED}");
        }
        Ok(())
    }

    fn is_used(&self, challenge: &[u8]) -> bool {
        let h = sha256(challenge);
        self.used.lock().unwrap().iter().any(|(u, _)| ct_eq(u, &h))
    }

    /// Mark a checked challenge used, after its ceremony verified. Fails when
    /// it was used meanwhile.
    pub fn consume(&self, challenge: &[u8]) -> Result<()> {
        let h = sha256(challenge);
        let now = self.now();
        let mut used = self.used.lock().unwrap();
        used.retain(|(_, until)| *until > now);
        if used.iter().any(|(u, _)| ct_eq(u, &h)) {
            bail!("{CHALLENGE_REFUSED}");
        }
        if used.len() >= MAX_USED_CHALLENGES {
            bail!("too many passkey ceremonies in the last minutes; try again later");
        }
        used.push((h, now + CHALLENGE_LIFETIME.as_secs() + 10));
        Ok(())
    }

    /// Move this process's clock forward (tests of expiry).
    #[cfg(test)]
    pub fn age_all(&self, by: Duration) {
        *self.skew.lock().unwrap() += by.as_secs();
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
    binding: &str,
    code: &str,
    resp: &RegistrationResponse,
    label: &str,
    now: u64,
) -> Result<Credential> {
    let cdj = b64d("clientDataJSON", &resp.client_data_json)?;
    let challenge = check_client_data(rp, &cdj, "webauthn.create")?;
    challenges.check(&challenge, Ceremony::Register, binding)?;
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
    // A wrong code is written (counted, or the enrollment cancelled) even
    // though the registration fails (review L2); the other refusals leave
    // the store as it was, so the code stays usable.
    let r = store.update(|f| {
        if let Err(e) = check_enrollment(f, code, now, true) {
            return Ok(Err(e));
        }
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
        challenges.consume(&challenge)?;
        f.credentials.push(c.clone());
        Ok(Ok(c))
    })?;
    r
}

/// Check an assertion against the registered passkeys; update the
/// passkey's counter. A counter that did not grow is a [`CounterRegressed`]
/// error (downcast it to report it).
pub fn finish_assertion(
    rp: &RelyingParty,
    store: &Store,
    challenges: &Challenges,
    binding: &str,
    resp: &AssertionResponse,
) -> Result<Credential> {
    let cdj = b64d("clientDataJSON", &resp.client_data_json)?;
    let challenge = check_client_data(rp, &cdj, "webauthn.get")?;
    challenges.check(&challenge, Ceremony::Assert, binding)?;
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
        // A verified assertion uses its challenge up, also when its counter
        // is then refused.
        challenges.consume(&challenge)?;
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
