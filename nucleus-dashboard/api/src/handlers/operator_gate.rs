//! The operator confirmation of ADR-040 §6 for the dashboard routes that
//! approve, accept or unlock.
//!
//! ADR-015 authenticates the dashboard by tailnet membership alone, so any
//! process that reaches it (a worker machine, an injected session) can call
//! its routes. A covered route also needs an unlock cookie of this browser:
//! a random token the dashboard issued after a fresh operator confirmation
//! and keeps in memory with its expiry (`[operator_auth]
//! unlock_minutes`, default 15); a request without a valid one is refused
//! and the page asks for a new confirmation.
//!
//! **Cookie names (ADR-053 "`__Host-` cookie names").** Each request has a
//! transport class ([`Transport`], decided by [`OperatorGate::transport`]
//! from the `[operator_auth] secure_cookie` setting, the
//! `X-Forwarded-Proto` value of the bundled proxy, the proxy's other
//! forwarding headers and the Host; the listener is `127.0.0.1` only).
//! Over https the unlock, device and passkey-ceremony cookies are
//! [`HTTPS_NAMES`]: `__Host-` names, `Secure; HttpOnly; SameSite=Strict;
//! Path=/`, no `Domain`. A browser keeps a `__Host-` cookie only from this
//! host itself, so a sibling or parent domain cannot set one. Loopback http
//! for development uses [`DEV_NAMES`] without `Secure`. Every other request
//! reads no cookie name and gets no cookie. A name sent more than once is
//! refused, not read by its first copy. The names before 2026-12-07
//! ([`OLD_UNLOCK`], [`OLD_DEVICE`], [`OLD_CEREMONY`]) are never read as a
//! credential: [`expire_old_cookies`] only expires them.
//!
//! **Confirmation methods** (`confirmation = "totp"`, `"passkey"` or
//! `"totp,passkey"`). A TOTP code, checked against the secret `nucleus
//! approvals totp-setup` wrote; one code unlocks once (a code is not
//! accepted twice). A passkey (WebAuthn, `nucleus_core::operator_auth::passkey`):
//! the page runs `navigator.credentials.get` with a challenge from
//! [`OperatorGate::passkey_request_options`] and [`OperatorGate::unlock_passkey`]
//! checks the assertion (origin, relying-party id, user verification,
//! signature, counter). A passkey is registered with an enrollment code the
//! operator's terminal issued (`nucleus operator-auth passkey-enroll`, with a
//! TOTP code); every registration, every enrollment cancelled by wrong codes
//! and every counter that went backwards sends the operator a WhatsApp
//! notice. Passkeys are not usable while no TOTP secret exists (review H1:
//! no trust on first use). Both methods issue the same cookie.
//!
//! **Ceremony binding** (review M1, L1). The passkey options routes set a
//! second cookie, the ceremony name of [`CookieNames`] (random, `HttpOnly`,
//! `SameSite=Strict`, path `/`, 10 minutes), and every
//! challenge is bound to it under an HMAC (`passkey::Challenges`). The
//! unlock and register routes accept a challenge only with the cookie it was
//! issued to. Challenges are not kept in a shared pool, so no visitor can
//! evict the operator's, and an assertion relayed from another browser is
//! refused. A method that is not
//! set up does not count; with no usable method every covered route is
//! refused: the confirmation fails closed.
//!
//! **Wrong codes (review M6).** The code check shares its state with the
//! terminal's (`nucleus_core::operator_auth::totp::check_code`, a file next to
//! the secret): a code is accepted once on either path. Five wrong codes in
//! five minutes lock code checks for five minutes; each further lockout lasts
//! twice as long; the fourth in a row holds until the operator runs
//! `nucleus operator-auth totp-unlock` in a terminal. Every lockout sends the
//! operator a WhatsApp notice. The counter is global, so a device that keeps
//! sending wrong codes can keep the dashboard locked: the notice tells the
//! operator, and WhatsApp, the session chat and the terminal still work.
//!
//! A dashboard restart drops every unlock (they live in memory only).

use axum::http::{header, HeaderMap, HeaderValue};
use nucleus_core::operator_auth::passkey::{self, AssertionResponse, Ceremony, Challenges, RegistrationResponse, RelyingParty};
use nucleus_core::config::OperatorAuthConfig;
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Mutex;
use std::time::{Duration, Instant};

/// The names of the three sign-in cookies for one transport.
#[derive(Debug, PartialEq, Eq)]
pub struct CookieNames {
    /// The short unlock (the ACT level).
    pub unlock: &'static str,
    /// The READ level's cookie (ruled 2026-11-20).
    pub device: &'static str,
    /// The browser's passkey ceremony binding (review M1).
    pub ceremony: &'static str,
    /// Every `Set-Cookie` of these names carries `Secure`.
    pub secure: bool,
}

/// The names over https.
pub const HTTPS_NAMES: CookieNames = CookieNames {
    unlock: "__Host-nucleus_operator_unlock",
    device: "__Host-nucleus_device",
    ceremony: "__Host-nucleus_passkey_ceremony",
    secure: true,
};

/// The names over plain http on loopback (development on this machine).
pub const DEV_NAMES: CookieNames = CookieNames {
    unlock: "nucleus_dev_operator_unlock",
    device: "nucleus_dev_device",
    ceremony: "nucleus_dev_passkey_ceremony",
    secure: false,
};

/// The names before 2026-12-07. They are never accepted as a credential;
/// when one arrives, the response expires it (at `Path=/` and at
/// [`OLD_CEREMONY_PATH`], where the old ceremony cookie lived). The
/// operator signs in again once after the update.
pub const OLD_UNLOCK: &str = "nucleus_operator_unlock";
pub const OLD_DEVICE: &str = "nucleus_device";
pub const OLD_CEREMONY: &str = "nucleus_passkey_ceremony";
pub const OLD_CEREMONY_PATH: &str = "/approvals/api/passkey";
const OLD_NAMES: [&str; 3] = [OLD_UNLOCK, OLD_DEVICE, OLD_CEREMONY];

const CEREMONY_MAX_AGE: u64 = 600;

/// The headers a forwarding proxy adds. A request that carries one without
/// `X-Forwarded-Proto: https` went through a proxy that did not say it
/// served https, so it is not development on this machine.
const FORWARDING_HEADERS: [&str; 4] = ["forwarded", "x-forwarded-for", "x-forwarded-host", "x-forwarded-proto"];

/// How the browser reached the dashboard ([`OperatorGate::transport`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Transport {
    /// The proxy served https, or `secure_cookie` is set.
    Https,
    /// Plain http for development on this machine: no forwarding header and
    /// one Host header with a loopback name (`localhost`, `*.localhost`,
    /// `127.0.0.0/8`, `::1`).
    LoopbackHttp,
    /// Every other request: no cookie name is read and no cookie is set.
    OtherHttp,
}

impl Transport {
    /// The names this class reads and writes; none for [`Transport::OtherHttp`].
    pub fn names(self) -> Option<&'static CookieNames> {
        match self {
            Transport::Https => Some(&HTTPS_NAMES),
            Transport::LoopbackHttp => Some(&DEV_NAMES),
            Transport::OtherHttp => None,
        }
    }
}

/// Is `host` (a Host header, with or without a port) a loopback name?
fn loopback_host(host: &str) -> bool {
    let name = if let Some(rest) = host.strip_prefix('[') {
        rest.split(']').next().unwrap_or("")
    } else {
        host.rsplit_once(':').filter(|(_, p)| p.bytes().all(|b| b.is_ascii_digit())).map_or(host, |(h, _)| h)
    };
    let name = name.trim_end_matches('.').to_ascii_lowercase();
    name == "localhost"
        || name.ends_with(".localhost")
        || name.parse::<std::net::IpAddr>().is_ok_and(|ip| ip.is_loopback())
}

/// What a request carries under one cookie name.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Sent {
    None,
    One(String),
    /// The name came more than once: a cookie of a parent or sibling domain
    /// can sit next to this host's, and the order does not say which is
    /// which, so neither is read.
    Ambiguous,
}

/// The values of cookie `name` in every `Cookie` header of the request.
fn sent(headers: &HeaderMap, name: &str) -> Sent {
    let mut found = Sent::None;
    for kv in headers.get_all(header::COOKIE).iter().filter_map(|v| v.to_str().ok()).flat_map(|v| v.split(';')) {
        let Some((k, v)) = kv.trim().split_once('=') else { continue };
        if k.trim() != name {
            continue;
        }
        // An empty value (a cleared cookie) carries nothing to read.
        if v.trim().is_empty() {
            continue;
        }
        found = match found {
            Sent::None => Sent::One(v.trim().to_string()),
            Sent::One(_) | Sent::Ambiguous => Sent::Ambiguous,
        };
    }
    found
}

/// Every non-empty value of cookie `name` in the request, duplicates included.
fn all_values(headers: &HeaderMap, name: &str) -> Vec<String> {
    headers
        .get_all(header::COOKIE)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(';'))
        .filter_map(|kv| kv.trim().split_once('='))
        .filter(|(k, v)| k.trim() == name && !v.trim().is_empty())
        .map(|(_, v)| v.trim().to_string())
        .collect()
}

/// The value of cookie `name` when the request sent it exactly once.
fn cookie_value(headers: &HeaderMap, name: &str) -> Option<String> {
    match sent(headers, name) {
        Sent::One(v) => Some(v),
        Sent::None | Sent::Ambiguous => None,
    }
}

fn set_cookie(names: &CookieNames, name: &str, value: &str, max_age: u64) -> String {
    let secure = if names.secure { "; Secure" } else { "" };
    format!("{name}={value}; Path=/; Max-Age={max_age}; HttpOnly; SameSite=Strict{secure}")
}

fn clearing(names: &CookieNames, name: &str, path: &str) -> HeaderValue {
    clearing_with(names.secure, name, path)
}

fn clearing_with(secure: bool, name: &str, path: &str) -> HeaderValue {
    let secure = if secure { "; Secure" } else { "" };
    HeaderValue::from_str(&format!("{name}=; Path={path}; Max-Age=0; HttpOnly; SameSite=Strict{secure}")).expect("cookie names are ASCII")
}

/// Why a covered route was refused.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GateError {
    /// No valid unlock cookie: confirm first.
    Locked(String),
    /// No confirmation method is set up: every covered route is refused.
    Unavailable(String),
    /// The request came from another site.
    CrossSite(String),
}

impl std::fmt::Display for GateError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            GateError::Locked(s) | GateError::Unavailable(s) | GateError::CrossSite(s) => f.write_str(s),
        }
    }
}

/// The code-owned WhatsApp notice of a new passkey.
pub const PASSKEY_REGISTERED_TEXT: &str = "🔑 A new passkey was registered for confirmations on the Nucleus dashboard. \
If it was not you, remove it in your terminal with nucleus operator-auth passkey-remove.";

/// The code-owned WhatsApp notice of a passkey whose counter went back.
pub const PASSKEY_COUNTER_TEXT: &str = "⚠️ A passkey confirmation on the Nucleus dashboard was refused: the passkey's \
signature counter went back, so it may have been copied. Check with nucleus operator-auth passkey-list in your terminal.";

/// The confirmation methods and their state.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Methods {
    /// Methods that can unlock now (`totp`, `passkey`).
    pub usable: Vec<&'static str>,
    /// Why each configured method that cannot is not usable.
    pub reasons: Vec<String>,
    /// A passkey can be registered (passkeys are configured and the
    /// relying party is valid).
    pub passkey_registration: bool,
}

pub struct OperatorGate {
    cfg: OperatorAuthConfig,
    rp: Result<RelyingParty, String>,
    passkeys: passkey::Store,
    challenges: Challenges,
    tokens: Mutex<HashMap<String, Instant>>,
    /// Where lockout notices are queued (the workspace), when known.
    workspace_root: Option<PathBuf>,
    /// The READ level (ruled 2026-11-20): the instance the device cookie
    /// binds to. Its key is read from next to the TOTP secret at each check
    /// and made only when a cookie is issued.
    instance: String,
    #[cfg(test)]
    open_for_tests: bool,
    #[cfg(test)]
    device_for_tests: bool,
}

impl OperatorGate {
    pub fn new(cfg: OperatorAuthConfig) -> OperatorGate {
        OperatorGate {
            rp: RelyingParty::from_config(&cfg).map_err(|e| format!("{e:#}")),
            passkeys: passkey::Store::from_config(&cfg),
            challenges: Challenges::new(),
            instance: String::new(),
            cfg,
            tokens: Mutex::new(HashMap::new()),
            workspace_root: None,
            #[cfg(test)]
            open_for_tests: false,
            #[cfg(test)]
            device_for_tests: false,
        }
    }

    /// Queue lockout notices through this workspace's outbound queue; the
    /// device cookie is bound to this workspace (the instance).
    pub fn with_workspace(mut self, ws: PathBuf) -> OperatorGate {
        self.instance = nucleus_core::operator_auth::device::instance_of(&ws);
        self.workspace_root = Some(ws);
        self
    }

    /// A gate that lets every request pass, for handler tests that are not
    /// about the gate.
    #[cfg(test)]
    pub fn open_for_tests() -> OperatorGate {
        OperatorGate { open_for_tests: true, ..OperatorGate::new(OperatorAuthConfig::default()) }
    }

    /// A gate of a device that holds its device cookie and no unlock: every
    /// READ route passes, every ACT route is refused as with no confirmation
    /// method set up (403).
    #[cfg(test)]
    pub fn device_for_tests() -> OperatorGate {
        OperatorGate::new(OperatorAuthConfig {
            reads: nucleus_core::config::DashboardReads::Device,
            ..Default::default()
        }).with_device_for_tests()
    }

    /// `self` with every READ route passing (a device cookie), the ACT
    /// routes unchanged.
    #[cfg(test)]
    pub fn with_device_for_tests(mut self) -> OperatorGate {
        self.device_for_tests = true;
        self
    }

    fn lifetime(&self) -> Duration {
        Duration::from_secs(self.cfg.unlock_minutes.max(1) as u64 * 60)
    }

    fn configured(&self) -> Vec<String> {
        self.cfg
            .confirmation
            .split([',', '+', ' '])
            .map(|m| m.trim().to_ascii_lowercase())
            .filter(|m| !m.is_empty() && m != "none")
            .collect()
    }

    /// The confirmation methods: which can unlock now and why the others
    /// cannot.
    pub fn methods(&self) -> Methods {
        let mut out = Methods::default();
        let configured = self.configured();
        if configured.is_empty() {
            out.reasons.push(
                "no operator confirmation is set up: set [operator_auth] confirmation = \"totp\" (and run \
                 `nucleus operator-auth totp-setup` in a terminal) or \"passkey\" (and run `nucleus operator-auth passkey-enroll`)"
                    .into(),
            );
        }
        for m in configured {
            match m.as_str() {
                "totp" => {
                    let path = nucleus_core::operator_auth::totp::expand(&self.cfg.totp_secret_file);
                    match nucleus_core::operator_auth::totp::read_secret(&path) {
                        Ok(_) => out.usable.push("totp"),
                        Err(e) => out.reasons.push(format!(
                            "the TOTP secret is not usable ({e:#}); run `nucleus operator-auth totp-setup` in a terminal"
                        )),
                    }
                }
                "passkey" | "webauthn" => match (&self.rp, self.passkeys.read()) {
                    _ if passkey::totp_secret_ready(&self.cfg).is_err() => out.reasons.push(passkey::NEEDS_TOTP.to_string()),
                    (Err(why), _) => out.reasons.push(format!("passkeys are not usable: {why}")),
                    (Ok(_), Err(e)) => out.reasons.push(format!("the passkey store is not usable: {e:#}")),
                    (Ok(_), Ok(f)) => {
                        out.passkey_registration = true;
                        if f.credentials.is_empty() {
                            out.reasons.push(
                                "no passkey is registered: run `nucleus operator-auth passkey-enroll` in a terminal, then \
                                 register one here"
                                    .into(),
                            );
                        } else if !out.usable.contains(&"passkey") {
                            out.usable.push("passkey");
                        }
                    }
                },
                other => out.reasons.push(format!("unknown confirmation method {other:?}")),
            }
        }
        out
    }

    /// The first usable confirmation method, or why there is none.
    pub fn method(&self) -> Result<&'static str, String> {
        let m = self.methods();
        m.usable.first().copied().ok_or_else(|| m.reasons.join("; "))
    }

    fn require(&self, headers: &HeaderMap, method: &str) -> Result<(), GateError> {
        if let Some(why) = crate::handlers::same_origin::cross_site_reason(headers) {
            return Err(GateError::CrossSite(why));
        }
        let m = self.methods();
        if !m.usable.contains(&method) {
            let why = if m.reasons.is_empty() { format!("{method} is not a confirmation method here") } else { m.reasons.join("; ") };
            return Err(GateError::Unavailable(why));
        }
        Ok(())
    }

    /// How this request reached the dashboard. The inputs, in order:
    ///
    /// 1. The listener: the dashboard binds `127.0.0.1` only (`run`), so
    ///    every request comes from this machine: its browser, or the bundled
    ///    tailnet proxy (Caddy, `tools/caddy/install.sh`).
    /// 2. `[operator_auth] secure_cookie = true`: every request is
    ///    [`Transport::Https`].
    /// 3. `X-Forwarded-Proto`: exactly one header field whose whole value is
    ///    `https` (ASCII case ignored, surrounding spaces ignored) is
    ///    [`Transport::Https`]; any other value, or more than one field, is
    ///    [`Transport::OtherHttp`]. The bundled proxy sets this header to the
    ///    scheme it served and replaces a value the client sent (it trusts
    ///    no proxy before it), so a client of the proxy cannot choose it.
    /// 4. Without `X-Forwarded-Proto`, a `Forwarded`, `X-Forwarded-For` or
    ///    `X-Forwarded-Host` header gives [`Transport::OtherHttp`] (a proxy
    ///    that did not say it served https).
    /// 5. Otherwise exactly one Host header with a loopback name is
    ///    [`Transport::LoopbackHttp`]; no Host, more than one, or another
    ///    name is [`Transport::OtherHttp`].
    ///
    /// Behind the bundled proxy every request carries the proxy's
    /// `X-Forwarded-Proto` and `X-Forwarded-For`, so no header a client
    /// sends (a loopback Host, its own `X-Forwarded-Proto`) can make it
    /// [`Transport::LoopbackHttp`].
    pub fn transport(&self, headers: &HeaderMap) -> Transport {
        if self.cfg.secure_cookie {
            return Transport::Https;
        }
        let protos: Vec<&HeaderValue> = headers.get_all("x-forwarded-proto").iter().collect();
        match protos.as_slice() {
            [] => {}
            [one] => {
                let https = one.to_str().is_ok_and(|v| v.trim().eq_ignore_ascii_case("https"));
                return if https { Transport::Https } else { Transport::OtherHttp };
            }
            _ => return Transport::OtherHttp,
        }
        if FORWARDING_HEADERS.iter().any(|h| headers.contains_key(*h)) {
            return Transport::OtherHttp;
        }
        let hosts: Vec<&HeaderValue> = headers.get_all(header::HOST).iter().collect();
        match hosts.as_slice() {
            [one] if one.to_str().is_ok_and(loopback_host) => Transport::LoopbackHttp,
            _ => Transport::OtherHttp,
        }
    }

    /// The names this request's cookies are read and written under; none
    /// for [`Transport::OtherHttp`].
    pub fn names(&self, headers: &HeaderMap) -> Option<&'static CookieNames> {
        self.transport(headers).names()
    }

    /// The names a new cookie is written under; none for a request that is
    /// not https or loopback http for development.
    fn issuing_names(&self, headers: &HeaderMap) -> Result<&'static CookieNames, GateError> {
        self.names(headers).ok_or_else(|| {
            GateError::Unavailable(
                "the dashboard signs in only over https, or over http on this machine (localhost); open its https address".into(),
            )
        })
    }

    fn cookie_token(&self, headers: &HeaderMap) -> Option<String> {
        cookie_value(headers, self.names(headers)?.unlock)
    }

    /// This browser's ceremony binding, when it sent a well-formed one.
    fn ceremony_binding(&self, headers: &HeaderMap) -> Option<String> {
        cookie_value(headers, self.names(headers)?.ceremony).filter(|v| v.len() == 32 && v.bytes().all(|b| b.is_ascii_hexdigit()))
    }

    /// The binding for a new challenge: the browser's own, or a new one and
    /// the `Set-Cookie` value that gives it to the browser.
    fn ceremony_for(&self, headers: &HeaderMap) -> Result<(String, Option<HeaderValue>), GateError> {
        if let Some(b) = self.ceremony_binding(headers) {
            return Ok((b, None));
        }
        let names = self.issuing_names(headers)?;
        let b = nucleus_core::operator_auth::random_hex(16).map_err(|e| GateError::Unavailable(format!("{e:#}")))?;
        let v = set_cookie(names, names.ceremony, &b, CEREMONY_MAX_AGE);
        let v = HeaderValue::from_str(&v).map_err(|e| GateError::Unavailable(e.to_string()))?;
        Ok((b, Some(v)))
    }

    /// The binding a finishing ceremony must carry.
    fn ceremony_required(&self, headers: &HeaderMap) -> Result<String, GateError> {
        self.ceremony_binding(headers)
            .ok_or_else(|| GateError::Locked("this browser did not start the passkey ceremony (no ceremony cookie); start again".into()))
    }

    /// Seconds left on this browser's unlock, if any.
    pub fn remaining(&self, headers: &HeaderMap) -> Option<u64> {
        self.remaining_of(&self.cookie_token(headers)?)
    }

    /// Seconds left on unlock token `token`, if it is valid.
    fn remaining_of(&self, token: &str) -> Option<u64> {
        let mut tokens = self.tokens.lock().unwrap();
        let now = Instant::now();
        tokens.retain(|_, until| *until > now);
        tokens.get(token).map(|until| until.duration_since(now).as_secs())
    }

    /// Check a request to a covered route.
    pub fn check(&self, headers: &HeaderMap) -> Result<(), GateError> {
        if let Some(why) = crate::handlers::same_origin::cross_site_reason(headers) {
            return Err(GateError::CrossSite(why));
        }
        #[cfg(test)]
        if self.open_for_tests {
            return Ok(());
        }
        if let Err(why) = self.method() {
            return Err(GateError::Unavailable(format!(
                "Dashboard action refused: {why}."
            )));
        }
        match self.remaining(headers) {
            Some(_) => Ok(()),
            None => Err(GateError::Locked(
                "this action needs a fresh operator confirmation: confirm with a code or a passkey to unlock this browser".into(),
            )),
        }
    }

    fn check_read(&self, headers: &HeaderMap) -> Result<(), GateError> {
        if self.cfg.reads == nucleus_core::config::DashboardReads::Device {
            return self.check_device(headers);
        }
        if let Some(why) = crate::handlers::same_origin::cross_site_reason(headers) {
            return Err(GateError::CrossSite(why));
        }
        Ok(())
    }

    /// Check a request to a READ route (ruled 2026-11-20): this device's
    /// device cookie, or this browser's short unlock. The device cookie
    /// never allows a state change ([`Self::check`] does not read it).
    pub fn check_device(&self, headers: &HeaderMap) -> Result<(), GateError> {
        if let Some(why) = crate::handlers::same_origin::cross_site_reason(headers) {
            return Err(GateError::CrossSite(why));
        }
        #[cfg(test)]
        if self.open_for_tests || self.device_for_tests {
            return Ok(());
        }
        if self.remaining(headers).is_some() {
            return Ok(());
        }
        let device = self.names(headers).and_then(|n| cookie_value(headers, n.device));
        if device.is_some_and(|token| self.device_token_valid(&token)) {
            return Ok(());
        }
        if let Err(why) = self.method() {
            return Err(GateError::Unavailable(why));
        }
        Err(GateError::Locked(
            "reading the dashboard needs this device unlocked: confirm once with a code or a passkey (it lasts days)".into(),
        ))
    }

    /// Is `token` a valid device token of this instance now?
    fn device_token_valid(&self, token: &str) -> bool {
        let key = std::fs::read(nucleus_core::operator_auth::device::key_path(&self.cfg.totp_secret_file)).ok().filter(|k| k.len() == 32);
        let Some(key) = key else { return false };
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
        // L-7: no authenticated epoch, no device cookie.
        let epoch = nucleus_core::operator_auth::device::epoch(&self.cfg.totp_secret_file);
        epoch.is_some_and(|epoch| nucleus_core::operator_auth::device::verify(&key, &self.instance, epoch, token, now))
    }

    /// The device cookie's `Set-Cookie` value, given with every unlock.
    pub fn device_cookie(&self, headers: &HeaderMap) -> Option<HeaderValue> {
        let names = self.issuing_names(headers).ok()?;
        let key = nucleus_core::operator_auth::device::load_or_create_key(&self.cfg.totp_secret_file)
            .map_err(|e| tracing::warn!("operator gate: the device key cannot be read or made ({e:#}); no device cookie"))
            .ok()?;
        let days = self.cfg.device_days.max(1) as u64;
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
        // L-7: an unlock with no authenticated epoch writes a new one first.
        let epoch = match nucleus_core::operator_auth::device::epoch(&self.cfg.totp_secret_file) {
            Some(e) => e,
            None => nucleus_core::operator_auth::device::lock_all(&self.cfg.totp_secret_file)
                .map_err(|e| tracing::warn!("operator gate: the device epoch cannot be written ({e:#}); no device cookie"))
                .ok()?,
        };
        let token = nucleus_core::operator_auth::device::issue(&key, &self.instance, epoch, now + days * 86_400);
        HeaderValue::from_str(&set_cookie(names, names.device, &token, days * 86_400)).ok()
    }

    /// Lock every device (the epoch rises: every device cookie is void) and
    /// this browser's short unlock; the expiring `Set-Cookie` values: those
    /// of [`Self::lock`] and this class's device name.
    pub fn lock_devices(&self, headers: &HeaderMap) -> Result<Vec<HeaderValue>, GateError> {
        nucleus_core::operator_auth::device::lock_all(&self.cfg.totp_secret_file).map_err(|e| GateError::Unavailable(format!("{e:#}")))?;
        let mut out = self.lock(headers);
        if let Some(names) = self.names(headers) {
            out.push(clearing(names, names.device, "/"));
        }
        Ok(out)
    }

    /// Check `code`; on success issue a token and the `Set-Cookie` value.
    pub fn unlock(&self, headers: &HeaderMap, code: &str, unix_now: u64) -> Result<HeaderValue, GateError> {
        if let Some(why) = crate::handlers::same_origin::cross_site_reason(headers) {
            return Err(GateError::CrossSite(why));
        }
        self.require(headers, "totp")?;
        let names = self.issuing_names(headers)?;
        use nucleus_core::operator_auth::totp::{self, CodeCheck};
        let path = totp::expand(&self.cfg.totp_secret_file);
        match totp::check_code(&path, code, unix_now).map_err(|e| GateError::Unavailable(format!("{e:#}")))? {
            CodeCheck::Accepted => {}
            CodeCheck::Wrong => return Err(GateError::Locked("the code is not valid (or was used already)".into())),
            CodeCheck::Locked { .. } => return Err(GateError::Locked("too many wrong codes; code checks are locked for now".into())),
            CodeCheck::HardLocked => {
                return Err(GateError::Locked(
                    "too many wrong codes; code checks stay locked until `nucleus operator-auth totp-unlock` runs in your terminal".into(),
                ))
            }
            CodeCheck::LockedNow { until, lockout, hard } => {
                if let Some(ws) = self.workspace_root.clone() {
                    let body = nucleus_core::operator_auth::lockout_text("dashboard", lockout, hard, until);
                    tokio::spawn(async move {
                        let key = format!("operator-auth:lockout:dashboard:{lockout}:{until}");
                        if let Err(e) = nucleus_core::operator_auth::notify_operator(&ws, &body, &key).await {
                            tracing::warn!(err = %format!("{e:#}"), "operator-auth: queuing the lockout notice failed");
                        }
                    });
                }
                return Err(GateError::Locked("the code is not valid; too many wrong codes, code checks are locked".into()));
            }
        }
        self.issue_cookie(names)
    }

    /// A new unlock token and its `Set-Cookie` value: the same cookie for
    /// every method.
    fn issue_cookie(&self, names: &CookieNames) -> Result<HeaderValue, GateError> {
        let token = nucleus_core::operator_auth::random_hex(32).map_err(|e| GateError::Unavailable(format!("{e:#}")))?;
        let until = Instant::now() + self.lifetime();
        self.tokens.lock().unwrap().insert(token.clone(), until);
        let cookie = set_cookie(names, names.unlock, &token, self.lifetime().as_secs());
        HeaderValue::from_str(&cookie).map_err(|e| GateError::Unavailable(e.to_string()))
    }

    fn notify(&self, body: &'static str, key: String) {
        if let Some(ws) = self.workspace_root.clone() {
            tokio::spawn(async move {
                if let Err(e) = nucleus_core::operator_auth::notify_operator(&ws, body, &key).await {
                    tracing::warn!(err = %format!("{e:#}"), "operator-auth: queuing a passkey notice failed");
                }
            });
        }
    }

    fn rp(&self) -> Result<&RelyingParty, GateError> {
        self.rp.as_ref().map_err(|why| GateError::Unavailable(format!("passkeys are not usable: {why}")))
    }

    /// The options for `navigator.credentials.get` (a new challenge bound
    /// to this browser) and the ceremony cookie to set, if it had none.
    pub fn passkey_request_options(&self, headers: &HeaderMap) -> Result<(passkey::RequestOptions, Option<HeaderValue>), GateError> {
        self.require(headers, "passkey")?;
        let rp = self.rp()?;
        let file = self.passkeys.read().map_err(|e| GateError::Unavailable(format!("{e:#}")))?;
        let (binding, set) = self.ceremony_for(headers)?;
        let challenge = self.challenges.issue(Ceremony::Assert, &binding).map_err(|e| GateError::Unavailable(format!("{e:#}")))?;
        Ok((passkey::request_options(rp, &file, &challenge), set))
    }

    /// Check a passkey assertion; on success issue a token and the
    /// `Set-Cookie` value.
    pub fn unlock_passkey(&self, headers: &HeaderMap, resp: &AssertionResponse) -> Result<HeaderValue, GateError> {
        self.require(headers, "passkey")?;
        let names = self.issuing_names(headers)?;
        let rp = self.rp()?;
        let binding = self.ceremony_required(headers)?;
        match passkey::finish_assertion(rp, &self.passkeys, &self.challenges, &binding, resp) {
            Ok(_) => self.issue_cookie(names),
            Err(e) => {
                if let Some(c) = e.downcast_ref::<passkey::CounterRegressed>() {
                    self.notify(PASSKEY_COUNTER_TEXT, format!("operator-auth:passkey-counter:{}:{}", c.stored, c.received));
                }
                Err(GateError::Locked(format!("the passkey confirmation was refused: {e:#}")))
            }
        }
    }

    fn require_registration(&self, headers: &HeaderMap) -> Result<&RelyingParty, GateError> {
        if let Some(why) = crate::handlers::same_origin::cross_site_reason(headers) {
            return Err(GateError::CrossSite(why));
        }
        let m = self.methods();
        if !m.passkey_registration {
            if passkey::totp_secret_ready(&self.cfg).is_err() {
                return Err(GateError::Unavailable(passkey::NEEDS_TOTP.into()));
            }
            return Err(GateError::Unavailable(format!("passkeys cannot be registered here: {}", m.reasons.join("; "))));
        }
        self.rp()
    }

    /// An enrollment-code refusal; the operator is told when wrong codes
    /// cancelled the enrollment (review M2).
    fn enrollment_refused(&self, e: anyhow::Error, prefix: &str) -> GateError {
        if e.downcast_ref::<passkey::EnrollmentCancelled>().is_some() {
            let id = nucleus_core::operator_auth::random_hex(6).unwrap_or_default();
            self.notify(passkey::ENROLL_CANCELLED_TEXT, format!("operator-auth:passkey-enroll-cancelled:{id}"));
        }
        GateError::Locked(format!("{prefix}{e:#}"))
    }

    /// The options for `navigator.credentials.create`, after the enrollment
    /// code is checked (a wrong one counts), and the ceremony cookie to set.
    pub fn passkey_creation_options(
        &self,
        headers: &HeaderMap,
        code: &str,
        unix_now: u64,
    ) -> Result<(passkey::CreationOptions, Option<HeaderValue>), GateError> {
        let rp = self.require_registration(headers)?;
        passkey::verify_enrollment(&self.passkeys, code, unix_now).map_err(|e| self.enrollment_refused(e, ""))?;
        let file = self.passkeys.read().map_err(|e| GateError::Unavailable(format!("{e:#}")))?;
        let (binding, set) = self.ceremony_for(headers)?;
        let challenge = self.challenges.issue(Ceremony::Register, &binding).map_err(|e| GateError::Unavailable(format!("{e:#}")))?;
        Ok((passkey::creation_options(rp, &file, &challenge), set))
    }

    /// Check a registration and store the passkey (the enrollment code is
    /// used up); the operator gets a WhatsApp notice. Registering does not
    /// unlock the browser.
    pub fn register_passkey(
        &self,
        headers: &HeaderMap,
        code: &str,
        resp: &RegistrationResponse,
        label: &str,
        unix_now: u64,
    ) -> Result<passkey::Credential, GateError> {
        let rp = self.require_registration(headers)?;
        let binding = self.ceremony_required(headers)?;
        let c = passkey::finish_registration(rp, &self.passkeys, &self.challenges, &binding, code, resp, label, unix_now)
            .map_err(|e| self.enrollment_refused(e, "the passkey was not registered: "))?;
        self.notify(PASSKEY_REGISTERED_TEXT, format!("operator-auth:passkey-registered:{}", c.id));
        Ok(c)
    }

    /// End this browser's unlock (the page's lock and sign-out). Every
    /// unlock token the request carries under any unlock name (this
    /// class's, the other class's and the old one, duplicates included) is
    /// invalidated, and the response expires this class's unlock name and
    /// every old name. A [`Transport::OtherHttp`] request reads no cookie
    /// and gets none.
    pub fn lock(&self, headers: &HeaderMap) -> Vec<HeaderValue> {
        let Some(names) = self.names(headers) else { return Vec::new() };
        {
            let mut tokens = self.tokens.lock().unwrap();
            for name in [HTTPS_NAMES.unlock, DEV_NAMES.unlock, OLD_UNLOCK] {
                for t in all_values(headers, name) {
                    tokens.remove(&t);
                }
            }
        }
        let mut out = vec![clearing(names, names.unlock, "/")];
        out.extend(expiring_old(names.secure));
        out
    }

    #[cfg(test)]
    pub fn expire_all_for_tests(&self) {
        for until in self.tokens.lock().unwrap().values_mut() {
            *until = Instant::now() - Duration::from_secs(1);
        }
    }
}

impl axum::response::IntoResponse for GateError {
    fn into_response(self) -> axum::response::Response {
        let code = match self {
            GateError::Locked(_) => axum::http::StatusCode::UNAUTHORIZED,
            GateError::Unavailable(_) | GateError::CrossSite(_) => axum::http::StatusCode::FORBIDDEN,
        };
        // `needs_confirmation`: the page opens its unlock step (a cross-site
        // request is refused without it).
        let needs = !matches!(self, GateError::CrossSite(_));
        (code, axum::Json(serde_json::json!({ "error": self.to_string(), "needs_confirmation": needs }))).into_response()
    }
}

/// A read that also carries this browser's short operator unlock.
#[derive(Clone, Copy)]
pub struct ConfirmedRead;

/// Apply the configured read policy. Device mode accepts the device
/// cookie or the short unlock.
pub async fn require_device(
    axum::extract::State(gate): axum::extract::State<std::sync::Arc<OperatorGate>>,
    mut req: axum::extract::Request,
    next: axum::middleware::Next,
) -> axum::response::Response {
    use axum::response::IntoResponse;
    match gate.check_read(req.headers()) {
        Ok(()) => {
            if gate.check(req.headers()).is_ok() {
                req.extensions_mut().insert(ConfirmedRead);
            }
            next.run(req).await
        }
        Err(e) => e.into_response(),
    }
}

/// The `Set-Cookie` values that expire every old name at `Path=/` and at
/// [`OLD_CEREMONY_PATH`].
fn expiring_old(secure: bool) -> Vec<HeaderValue> {
    OLD_NAMES.iter().flat_map(|n| ["/", OLD_CEREMONY_PATH].map(|p| clearing_with(secure, n, p))).collect()
}

/// A layer over the whole app. When a request of the https or loopback
/// http class carries a cookie under an old name (before 2026-12-07), its
/// response expires every old name ([`expiring_old`]). Nothing else
/// happens: the old value is not read as a credential, not accepted and
/// not carried over, and the request reaches the route as it came. A
/// [`Transport::OtherHttp`] request reads no cookie and gets none.
pub async fn expire_old_cookies(
    axum::extract::State(gate): axum::extract::State<std::sync::Arc<OperatorGate>>,
    req: axum::extract::Request,
    next: axum::middleware::Next,
) -> axum::response::Response {
    let expire = gate
        .names(req.headers())
        .filter(|_| OLD_NAMES.iter().any(|n| sent(req.headers(), n) != Sent::None))
        .map(|names| names.secure);
    let mut resp = next.run(req).await;
    if let Some(secure) = expire {
        // The handler's own values (a lock expires the same old names) come
        // after these.
        let handler_set: Vec<HeaderValue> = resp.headers().get_all(header::SET_COOKIE).iter().cloned().collect();
        resp.headers_mut().remove(header::SET_COOKIE);
        for h in expiring_old(secure).into_iter().chain(handler_set) {
            resp.headers_mut().append(header::SET_COOKIE, h);
        }
    }
    resp
}

/// The operator gate as a route layer (review C12-02, the ruling on every
/// state-changing route): `post(handler).route_layer(axum::middleware::from_fn_with_state(gate, require))`.
/// A request without this browser's unlock is refused before the handler
/// runs (401 when locked, 403 when no confirmation method is set up or the
/// request is cross-site).
pub async fn require(
    axum::extract::State(gate): axum::extract::State<std::sync::Arc<OperatorGate>>,
    req: axum::extract::Request,
    next: axum::middleware::Next,
) -> axum::response::Response {
    use axum::response::IntoResponse;
    match gate.check(req.headers()) {
        Ok(()) => next.run(req).await,
        Err(e) => e.into_response(),
    }
}

#[cfg(test)]
pub fn locked_for_tests(dir: &std::path::Path) -> OperatorGate {
    let secret = dir.join("secret/operator-totp");
    if !secret.exists() {
        nucleus_core::operator_auth::totp::write_new_secret(&secret, false).unwrap();
    }
    OperatorGate::new(OperatorAuthConfig {
        confirmation: "totp".into(),
        totp_secret_file: secret.to_string_lossy().to_string(),
        passkey_file: dir.join("secret/passkeys").to_string_lossy().to_string(),
        ..Default::default()
    })
}

#[cfg(test)]
mod layer_tests {
    use super::*;
    use axum::routing::post;
    use tower::ServiceExt;

    /// The gate layer covers the methods added before it on a path and not
    /// a method added after it (the chat routes: a gated POST or DELETE and
    /// an open GET on one path).
    #[tokio::test]
    async fn the_layer_gates_only_the_methods_before_it() {
        let dir = tempfile::tempdir().unwrap();
        let gate = std::sync::Arc::new(locked_for_tests(dir.path()));
        let app: axum::Router = axum::Router::new().route(
            "/x",
            post(|| async { "posted" }).route_layer(axum::middleware::from_fn_with_state(gate, require)).get(|| async { "read" }),
        );
        let get = app.clone().oneshot(axum::http::Request::get("/x").body(axum::body::Body::empty()).unwrap()).await.unwrap();
        assert_eq!(get.status(), axum::http::StatusCode::OK);
        let post = app.oneshot(axum::http::Request::post("/x").body(axum::body::Body::empty()).unwrap()).await.unwrap();
        assert_eq!(post.status(), axum::http::StatusCode::UNAUTHORIZED);
    }
}

#[cfg(test)]
mod cookie_tests {
    use super::*;
    use axum::routing::get;
    use tower::ServiceExt;

    /// A gate with a TOTP secret and device-level reads.
    fn gate(dir: &std::path::Path) -> OperatorGate {
        let secret = dir.join("secret/operator-totp");
        nucleus_core::operator_auth::totp::write_new_secret(&secret, false).unwrap();
        OperatorGate::new(OperatorAuthConfig {
            confirmation: "totp".into(),
            reads: nucleus_core::config::DashboardReads::Device,
            totp_secret_file: secret.to_string_lossy().to_string(),
            passkey_file: dir.join("secret/passkeys").to_string_lossy().to_string(),
            ..Default::default()
        })
    }

    fn headers(pairs: &[(&str, &str)]) -> HeaderMap {
        let mut h = HeaderMap::new();
        h.insert("sec-fetch-site", HeaderValue::from_static("same-origin"));
        for (k, v) in pairs {
            h.append(axum::http::HeaderName::from_bytes(k.as_bytes()).unwrap(), HeaderValue::from_str(v).unwrap());
        }
        h
    }

    const HTTPS: &[(&str, &str)] = &[("host", "dash.example.test"), ("x-forwarded-proto", "https")];
    const LOOPBACK: &[(&str, &str)] = &[("host", "127.0.0.1:8092")];

    /// A fresh unlock: the `Set-Cookie` text. Each call uses the next TOTP
    /// step (a code is accepted once).
    fn unlock(g: &OperatorGate, h: &HeaderMap, step: u64) -> Result<String, GateError> {
        let path = nucleus_core::operator_auth::totp::expand(&g.cfg.totp_secret_file);
        let secret = nucleus_core::operator_auth::totp::read_secret(&path).unwrap();
        let now = 2_000_000_000 + step * 30;
        let code = format!("{:06}", nucleus_core::operator_auth::totp::code_at(&secret, now / 30, 6));
        g.unlock(h, &code, now).map(|v| v.to_str().unwrap().to_string())
    }

    fn value_of(set_cookie: &str) -> String {
        set_cookie.split(';').next().unwrap().split_once('=').unwrap().1.to_string()
    }

    fn with_cookie(base: &[(&str, &str)], cookie: &str) -> HeaderMap {
        let mut h = headers(base);
        h.insert(header::COOKIE, HeaderValue::from_str(cookie).unwrap());
        h
    }

    #[test]
    fn over_https_the_cookies_are_host_prefixed_secure_and_strict() {
        let d = tempfile::tempdir().unwrap();
        let g = gate(d.path());
        let h = headers(HTTPS);
        assert_eq!(g.transport(&h), Transport::Https);
        let unlock = unlock(&g, &h, 0).unwrap();
        let device = g.device_cookie(&h).unwrap().to_str().unwrap().to_string();
        let (_, ceremony) = g.ceremony_for(&h).unwrap();
        let ceremony = ceremony.unwrap().to_str().unwrap().to_string();
        for (c, name) in [(&unlock, HTTPS_NAMES.unlock), (&device, HTTPS_NAMES.device), (&ceremony, HTTPS_NAMES.ceremony)] {
            assert!(name.starts_with("__Host-"), "{name}");
            assert!(c.starts_with(&format!("{name}=")), "{c}");
            let attrs: Vec<&str> = c.split(';').skip(1).map(str::trim).collect();
            for want in ["Path=/", "HttpOnly", "SameSite=Strict", "Secure"] {
                assert!(attrs.contains(&want), "{c} lacks {want}");
            }
            assert!(!c.to_ascii_lowercase().contains("domain"), "{c}");
        }
        // The new names are read; the unlock passes an act check and the
        // device cookie a read check.
        assert_eq!(g.check(&with_cookie(HTTPS, &format!("{}={}", HTTPS_NAMES.unlock, value_of(&unlock)))), Ok(()));
        assert_eq!(g.check_device(&with_cookie(HTTPS, &format!("{}={}", HTTPS_NAMES.device, value_of(&device)))), Ok(()));
        // `secure_cookie` makes every request https.
        let mut cfg = g.cfg.clone();
        cfg.secure_cookie = true;
        assert_eq!(OperatorGate::new(cfg).transport(&headers(LOOPBACK)), Transport::Https);
    }

    /// Development on this machine: plain http with a loopback Host gets
    /// the development names, without `Secure`, and reads only them.
    #[test]
    fn plain_http_on_loopback_still_signs_in() {
        let d = tempfile::tempdir().unwrap();
        let g = gate(d.path());
        for host in ["127.0.0.1:8092", "localhost:5173", "[::1]:8092", "app.localhost", "LOCALHOST"] {
            assert_eq!(g.transport(&headers(&[("host", host)])), Transport::LoopbackHttp, "{host}");
        }
        let h = headers(LOOPBACK);
        let unlock = unlock(&g, &h, 1).unwrap();
        assert!(unlock.starts_with(&format!("{}=", DEV_NAMES.unlock)), "{unlock}");
        assert!(!unlock.contains("Secure") && unlock.contains("SameSite=Strict") && unlock.contains("HttpOnly"), "{unlock}");
        let token = value_of(&unlock);
        assert_eq!(g.check(&with_cookie(LOOPBACK, &format!("{}={token}", DEV_NAMES.unlock))), Ok(()));
        // The https name is not read over http, nor the development name over https.
        assert!(g.check(&with_cookie(LOOPBACK, &format!("{}={token}", HTTPS_NAMES.unlock))).is_err());
        assert!(g.check(&with_cookie(HTTPS, &format!("{}={token}", DEV_NAMES.unlock))).is_err());
    }

    /// Plain http to a host that is not this machine: no sign-in cookie.
    #[test]
    fn plain_http_to_another_host_gets_no_cookie() {
        let d = tempfile::tempdir().unwrap();
        let g = gate(d.path());
        let h = headers(&[("host", "dash.example.test")]);
        assert_eq!(g.transport(&h), Transport::OtherHttp);
        assert!(matches!(unlock(&g, &h, 2), Err(GateError::Unavailable(_))));
        assert!(g.device_cookie(&h).is_none());
        assert!(g.ceremony_for(&h).is_err());
        for host in ["127.0.0.1.example.test", "localhost.example.test:80", "10.0.0.1:8092"] {
            assert_eq!(g.transport(&headers(&[("host", host)])), Transport::OtherHttp, "{host}");
        }
    }

    /// A parent or sibling domain can set a cookie with the dashboard's
    /// old names (`Domain=example.test`), and the browser sends it next to
    /// the dashboard's own in an order that does not say which is which. It
    /// cannot set a `__Host-` cookie. The parser reads the `__Host-` name
    /// only, and a name that came twice is refused, not read by its first
    /// copy.
    #[test]
    fn a_sibling_domain_duplicate_cannot_shadow_the_real_cookie() {
        let d = tempfile::tempdir().unwrap();
        let g = gate(d.path());
        let real = value_of(&unlock(&g, &headers(HTTPS), 3).unwrap());
        let u = HTTPS_NAMES.unlock;
        // A planted old-name cookie next to the real one, either order.
        for cookie in [format!("{OLD_UNLOCK}=forged; {u}={real}"), format!("{u}={real}; {OLD_UNLOCK}=forged")] {
            assert_eq!(g.check(&with_cookie(HTTPS, &cookie)), Ok(()), "{cookie}");
        }
        // Two values under the read name: neither is read, whatever the order.
        for cookie in [format!("{u}=forged; {u}={real}"), format!("{u}={real}; {u}=forged")] {
            assert!(matches!(g.check(&with_cookie(HTTPS, &cookie)), Err(GateError::Locked(_))), "{cookie}");
        }
        // The same over two Cookie header lines (HTTP/2 sends one per pair).
        let mut h = headers(HTTPS);
        h.append(header::COOKIE, HeaderValue::from_str(&format!("{u}=forged")).unwrap());
        h.append(header::COOKIE, HeaderValue::from_str(&format!("{u}={real}")).unwrap());
        assert!(g.check(&h).is_err());
        // An empty cleared value next to the real one does not hide it.
        assert_eq!(g.check(&with_cookie(HTTPS, &format!("{u}=; {u}={real}"))), Ok(()));
        assert_eq!(sent(&with_cookie(HTTPS, "a=1; b=2; a=3"), "a"), Sent::Ambiguous);
        assert_eq!(sent(&with_cookie(HTTPS, "a=1; b=2"), "a"), Sent::One("1".into()));
        assert_eq!(sent(&with_cookie(HTTPS, "ab=1"), "a"), Sent::None);
    }

    /// An app like the dashboard's: a read route, an act route, and the
    /// old-name expiry layer over both.
    fn app(g: std::sync::Arc<OperatorGate>) -> axum::Router {
        axum::Router::new()
            .route("/read", get(|| async { "read" }).route_layer(axum::middleware::from_fn_with_state(g.clone(), require_device)))
            .route("/act", get(|| async { "acted" }).route_layer(axum::middleware::from_fn_with_state(g.clone(), require)))
            .layer(axum::middleware::from_fn_with_state(g, expire_old_cookies))
    }

    async fn call(app: &axum::Router, path: &str, base: &[(&str, &str)], cookie: &str) -> (axum::http::StatusCode, Vec<String>) {
        let mut req = axum::http::Request::get(path).header("sec-fetch-site", "same-origin");
        for (k, v) in base {
            req = req.header(*k, *v);
        }
        if !cookie.is_empty() {
            req = req.header("cookie", cookie);
        }
        let r = app.clone().oneshot(req.body(axum::body::Body::empty()).unwrap()).await.unwrap();
        let set = r.headers().get_all(header::SET_COOKIE).iter().map(|v| v.to_str().unwrap().to_string()).collect();
        (r.status(), set)
    }

    #[test]
    fn the_parser_finds_a_confirmation_after_unrelated_cookies() {
        let d = tempfile::tempdir().unwrap();
        let g = gate(d.path());
        let device = value_of(g.device_cookie(&headers(HTTPS)).unwrap().to_str().unwrap());
        let mut h = headers(HTTPS);
        for index in 0..16 {
            let pair = format!("preference_{index}={}", "x".repeat(1024));
            h.append(header::COOKIE, HeaderValue::from_str(&pair).unwrap());
        }
        h.append(
            header::COOKIE,
            HeaderValue::from_str(&format!("{}={device}", HTTPS_NAMES.device)).unwrap(),
        );
        assert_eq!(g.check_device(&h), Ok(()));
    }

    /// Exactly the inputs of `transport` decide the class: `secure_cookie`,
    /// one `X-Forwarded-Proto` field, the other forwarding headers, and one
    /// loopback Host. A header a client of the bundled proxy adds cannot
    /// make a proxied request loopback http.
    #[test]
    fn the_transport_class_comes_only_from_the_listed_inputs() {
        let d = tempfile::tempdir().unwrap();
        let g = gate(d.path());
        let class = |pairs: &[(&str, &str)]| g.transport(&headers(pairs));
        // The bundled proxy sends `X-Forwarded-Proto: https` and
        // `X-Forwarded-For`; a client-chosen loopback Host stays https.
        assert_eq!(class(&[("host", "localhost"), ("x-forwarded-proto", "https"), ("x-forwarded-for", "100.64.0.2")]), Transport::Https);
        assert_eq!(class(&[("host", "dash.example.test"), ("x-forwarded-proto", " HTTPS ")]), Transport::Https);
        // A forwarded-protocol value that is not exactly https: no cookies.
        for proto in ["http", "https, http", "http, https", "", "wss"] {
            assert_eq!(class(&[("host", "localhost"), ("x-forwarded-proto", proto)]), Transport::OtherHttp, "{proto:?}");
        }
        let mut two = headers(&[("host", "localhost"), ("x-forwarded-proto", "https")]);
        two.append("x-forwarded-proto", HeaderValue::from_static("https"));
        assert_eq!(g.transport(&two), Transport::OtherHttp, "two X-Forwarded-Proto fields");
        // A proxy that did not say https: a loopback Host does not make it development.
        for h in ["x-forwarded-for", "x-forwarded-host", "forwarded"] {
            assert_eq!(class(&[("host", "127.0.0.1:8092"), (h, "x")]), Transport::OtherHttp, "{h}");
        }
        // No Host, or two Host fields: unknown, no cookies.
        assert_eq!(g.transport(&HeaderMap::new()), Transport::OtherHttp);
        let mut hosts = headers(&[("host", "localhost")]);
        hosts.append(header::HOST, HeaderValue::from_static("localhost"));
        assert_eq!(g.transport(&hosts), Transport::OtherHttp);
        // `secure_cookie` makes every request https, whatever the headers say.
        let mut cfg = g.cfg.clone();
        cfg.secure_cookie = true;
        let secure = OperatorGate::new(cfg);
        assert_eq!(secure.transport(&headers(&[("x-forwarded-proto", "http")])), Transport::Https);
        assert_eq!(secure.transport(&HeaderMap::new()), Transport::Https);
    }

    /// A request of the other class reads no cookie name: a valid unlock or
    /// device token under any name is not accepted, a lock neither reads nor
    /// sets a cookie, and nothing is issued.
    #[test]
    fn the_other_class_reads_and_writes_no_cookie() {
        let d = tempfile::tempdir().unwrap();
        let g = gate(d.path());
        let dev_token = value_of(&unlock(&g, &headers(LOOPBACK), 6).unwrap());
        let dev_device = value_of(g.device_cookie(&headers(LOOPBACK)).unwrap().to_str().unwrap());
        let other: &[(&str, &str)] = &[("host", "127.0.0.1:8092"), ("x-forwarded-for", "100.64.0.2")];
        let all = format!(
            "{}={dev_token}; {}={dev_token}; {}={dev_device}; {}={dev_device}",
            DEV_NAMES.unlock, HTTPS_NAMES.unlock, DEV_NAMES.device, HTTPS_NAMES.device
        );
        let h = with_cookie(other, &all);
        assert_eq!(g.transport(&h), Transport::OtherHttp);
        assert!(matches!(g.check(&h), Err(GateError::Locked(_))));
        assert!(g.check_device(&h).is_err());
        assert!(g.remaining(&h).is_none());
        assert!(g.lock(&h).is_empty());
        assert!(g.remaining_of(&dev_token).is_some(), "a lock of the other class reads no cookie");
        assert!(g.device_cookie(&h).is_none());
        assert!(matches!(unlock(&g, &h, 7), Err(GateError::Unavailable(_))));
    }

    /// The names before 2026-12-07 are never a credential, even with a live
    /// unlock token or a device token that verifies. The response only
    /// expires every old name at `Path=/` and at the old ceremony path,
    /// and sets no other cookie.
    #[tokio::test]
    async fn an_old_name_is_never_accepted_and_only_expired() {
        use axum::http::StatusCode;
        let d = tempfile::tempdir().unwrap();
        let g = std::sync::Arc::new(gate(d.path()));
        let token = value_of(&unlock(&g, &headers(HTTPS), 8).unwrap());
        let device = value_of(g.device_cookie(&headers(HTTPS)).unwrap().to_str().unwrap());
        let app = app(g.clone());
        let expired_all = |set: &Vec<String>, secure: bool| {
            OLD_NAMES.iter().all(|n| {
                ["/", OLD_CEREMONY_PATH].iter().all(|p| {
                    set.iter().any(|c| {
                        c.starts_with(&format!("{n}=;")) && c.contains(&format!("Path={p};")) && c.contains("Max-Age=0") && c.contains("Secure") == secure
                    })
                })
            })
        };
        let sets_a_credential = |set: &Vec<String>| set.iter().any(|c| !c.contains("Max-Age=0"));

        for (base, secure) in [(HTTPS, true), (LOOPBACK, false)] {
            let (status, set) = call(&app, "/act", base, &format!("{OLD_UNLOCK}={token}")).await;
            assert_eq!(status, StatusCode::UNAUTHORIZED, "a live token under the old unlock name");
            assert!(expired_all(&set, secure) && !sets_a_credential(&set), "{set:?}");
            let (status, set) = call(&app, "/read", base, &format!("{OLD_DEVICE}={device}")).await;
            assert_eq!(status, StatusCode::UNAUTHORIZED, "a valid device token under the old device name");
            assert!(expired_all(&set, secure) && !sets_a_credential(&set), "{set:?}");
            let (_, set) = call(&app, "/read", base, &format!("{OLD_CEREMONY}=00112233445566778899aabbccddeeff")).await;
            assert!(expired_all(&set, secure) && !sets_a_credential(&set), "{set:?}");
        }
        // Next to a valid new-name cookie the old one changes nothing but
        // its own expiry.
        let (status, set) = call(&app, "/read", HTTPS, &format!("{OLD_DEVICE}=forged; {}={device}", HTTPS_NAMES.device)).await;
        assert_eq!(status, StatusCode::OK);
        assert!(expired_all(&set, true) && !sets_a_credential(&set), "{set:?}");
        // No old name: no Set-Cookie at all.
        let (status, set) = call(&app, "/read", HTTPS, &format!("{}={device}", HTTPS_NAMES.device)).await;
        assert_eq!((status, set.len()), (StatusCode::OK, 0));
        // The other class: not even the expiry.
        let other: &[(&str, &str)] = &[("host", "dash.example.test")];
        let (status, set) = call(&app, "/read", other, &format!("{OLD_DEVICE}={device}")).await;
        assert_eq!((status, set.len()), (StatusCode::UNAUTHORIZED, 0), "{set:?}");
    }

    /// Browser lock (also the page's sign-out) invalidates every valid
    /// unlock token the request carries under any unlock name, duplicates
    /// included, and expires this class's unlock name and every old name.
    /// Device revocation does the same and also expires the device name.
    #[test]
    fn lock_and_revocation_expire_current_and_old_names_and_every_supplied_token() {
        let d = tempfile::tempdir().unwrap();
        let g = gate(d.path());
        let https = headers(HTTPS);
        let a = value_of(&unlock(&g, &https, 9).unwrap());
        let b = value_of(&unlock(&g, &https, 10).unwrap());
        let c = value_of(&unlock(&g, &headers(LOOPBACK), 11).unwrap());
        let e = value_of(&unlock(&g, &https, 12).unwrap());
        let kept = value_of(&unlock(&g, &https, 13).unwrap());
        let u = HTTPS_NAMES.unlock;
        let h = with_cookie(HTTPS, &format!("{u}={a}; {u}={b}; {}={c}; {OLD_UNLOCK}={e}", DEV_NAMES.unlock));
        let set: Vec<String> = g.lock(&h).iter().map(|v| v.to_str().unwrap().to_string()).collect();
        for t in [&a, &b, &c, &e] {
            assert!(g.remaining_of(t).is_none(), "token {t} is still valid");
        }
        assert!(g.remaining_of(&kept).is_some(), "a token the request did not carry stays valid");
        let expires = |set: &[String], name: &str, path: &str| {
            set.iter().any(|s| s.starts_with(&format!("{name}=;")) && s.contains(&format!("Path={path};")) && s.contains("Max-Age=0"))
        };
        assert!(expires(&set, u, "/"), "{set:?}");
        for n in OLD_NAMES {
            assert!(expires(&set, n, "/") && expires(&set, n, OLD_CEREMONY_PATH), "{n}: {set:?}");
        }
        assert!(set.iter().all(|s| s.contains("Secure")), "{set:?}");

        // Device revocation over loopback http: the development names.
        let t = value_of(&unlock(&g, &headers(LOOPBACK), 14).unwrap());
        let device = value_of(g.device_cookie(&headers(LOOPBACK)).unwrap().to_str().unwrap());
        let h = with_cookie(LOOPBACK, &format!("{}={t}; {}={device}; {OLD_UNLOCK}={kept}", DEV_NAMES.unlock, DEV_NAMES.device));
        assert_eq!(g.check_device(&h), Ok(()));
        let set: Vec<String> = g.lock_devices(&h).unwrap().iter().map(|v| v.to_str().unwrap().to_string()).collect();
        assert!(g.remaining_of(&t).is_none() && g.remaining_of(&kept).is_none());
        assert!(expires(&set, DEV_NAMES.unlock, "/") && expires(&set, DEV_NAMES.device, "/"), "{set:?}");
        for n in OLD_NAMES {
            assert!(expires(&set, n, "/") && expires(&set, n, OLD_CEREMONY_PATH), "{n}: {set:?}");
        }
        assert!(set.iter().all(|s| !s.contains("Secure")), "{set:?}");
        // The epoch rose: the device cookie no longer reads.
        assert!(g.check_device(&with_cookie(LOOPBACK, &format!("{}={device}", DEV_NAMES.device))).is_err());
    }
}
