//! The operator confirmation of ADR-040 §6 for the dashboard routes that
//! approve, accept or unlock.
//!
//! ADR-015 authenticates the dashboard by tailnet membership alone, so any
//! process that reaches it (a worker machine, an injected session) can call
//! its routes. A covered route also needs an unlock cookie of this browser:
//! a random token the dashboard issued after a fresh operator confirmation
//! and keeps in memory with its expiry (`[approvals.dashboard]
//! unlock_minutes`, default 15). The cookie is `HttpOnly` and
//! `SameSite=Strict` (and `Secure` with `secure_cookie`); a request without a
//! valid one is refused and the page asks for a new confirmation.
//!
//! **Confirmation methods.** A TOTP code (`confirmation = "totp"`), checked
//! against the secret `nucleus approvals totp-setup` wrote; one code unlocks
//! once (a code is not accepted twice). A passkey (WebAuthn) is not available
//! in this build: it needs the dashboard's public origin as its relying-party
//! id, which is not decided (`docs/ADR-040-implementation-notes.md`). With
//! no usable method every covered route is refused: the confirmation fails
//! closed. Five wrong codes in five minutes lock the unlock route for five
//! minutes.
//!
//! A dashboard restart drops every unlock (they live in memory only).

use axum::http::{header, HeaderMap, HeaderValue};
use nucleus_core::config::ApprovalsDashboardConfig;
use std::collections::{HashMap, VecDeque};
use std::sync::Mutex;
use std::time::{Duration, Instant};

pub const COOKIE: &str = "nucleus_operator_unlock";
const MAX_FAILURES: usize = 5;
const FAILURE_WINDOW: Duration = Duration::from_secs(300);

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

pub struct OperatorGate {
    cfg: ApprovalsDashboardConfig,
    tokens: Mutex<HashMap<String, Instant>>,
    /// The newest TOTP time step accepted: an older or equal one is refused.
    last_step: Mutex<Option<u64>>,
    failures: Mutex<VecDeque<Instant>>,
    #[cfg(test)]
    open_for_tests: bool,
}

impl OperatorGate {
    pub fn new(cfg: ApprovalsDashboardConfig) -> OperatorGate {
        OperatorGate {
            cfg,
            tokens: Mutex::new(HashMap::new()),
            last_step: Mutex::new(None),
            failures: Mutex::new(VecDeque::new()),
            #[cfg(test)]
            open_for_tests: false,
        }
    }

    /// A gate that lets every request pass, for handler tests that are not
    /// about the gate.
    #[cfg(test)]
    pub fn open_for_tests() -> OperatorGate {
        OperatorGate { open_for_tests: true, ..OperatorGate::new(ApprovalsDashboardConfig::default()) }
    }

    fn lifetime(&self) -> Duration {
        Duration::from_secs(self.cfg.unlock_minutes.max(1) as u64 * 60)
    }

    /// The confirmation method in use, or why there is none.
    pub fn method(&self) -> Result<&'static str, String> {
        match self.cfg.confirmation.as_str() {
            "totp" => {
                let path = nucleus_core::approvals::totp::expand(&self.cfg.totp_secret_file);
                nucleus_core::approvals::totp::read_secret(&path)
                    .map(|_| "totp")
                    .map_err(|e| format!("the TOTP secret is not usable ({e:#}); run `nucleus approvals totp-setup` in a terminal"))
            }
            "passkey" | "webauthn" => Err("passkeys (WebAuthn) are not available in this build; use confirmation = \"totp\"".into()),
            "none" | "" => Err(
                "no operator confirmation is set up: set [approvals.dashboard] confirmation = \"totp\" and run \
                 `nucleus approvals totp-setup` in a terminal"
                    .into(),
            ),
            other => Err(format!("unknown confirmation method {other:?}")),
        }
    }

    fn cookie_token(headers: &HeaderMap) -> Option<String> {
        headers.get_all(header::COOKIE).iter().filter_map(|v| v.to_str().ok()).flat_map(|v| v.split(';')).find_map(|kv| {
            let (k, v) = kv.trim().split_once('=')?;
            (k == COOKIE && !v.is_empty()).then(|| v.to_string())
        })
    }

    /// Seconds left on this browser's unlock, if any.
    pub fn remaining(&self, headers: &HeaderMap) -> Option<u64> {
        let token = Self::cookie_token(headers)?;
        let mut tokens = self.tokens.lock().unwrap();
        let now = Instant::now();
        tokens.retain(|_, until| *until > now);
        tokens.get(&token).map(|until| until.duration_since(now).as_secs())
    }

    /// Check a request to a covered route.
    pub fn check(&self, headers: &HeaderMap) -> Result<(), GateError> {
        if let Some(why) = crate::handlers::tasks::cross_site_reason(headers) {
            return Err(GateError::CrossSite(why));
        }
        #[cfg(test)]
        if self.open_for_tests {
            return Ok(());
        }
        if let Err(why) = self.method() {
            return Err(GateError::Unavailable(why));
        }
        match self.remaining(headers) {
            Some(_) => Ok(()),
            None => Err(GateError::Locked(
                "this action needs a fresh operator confirmation (ADR-040 §6): enter a code to unlock this browser".into(),
            )),
        }
    }

    /// Check `code`; on success issue a token and the `Set-Cookie` value.
    pub fn unlock(&self, headers: &HeaderMap, code: &str, unix_now: u64) -> Result<HeaderValue, GateError> {
        if let Some(why) = crate::handlers::tasks::cross_site_reason(headers) {
            return Err(GateError::CrossSite(why));
        }
        let method = self.method().map_err(GateError::Unavailable)?;
        {
            let mut f = self.failures.lock().unwrap();
            let now = Instant::now();
            while f.front().is_some_and(|t| now.duration_since(*t) > FAILURE_WINDOW) {
                f.pop_front();
            }
            if f.len() >= MAX_FAILURES {
                return Err(GateError::Locked("too many wrong codes; wait five minutes".into()));
            }
        }
        let ok = match method {
            "totp" => {
                let path = nucleus_core::approvals::totp::expand(&self.cfg.totp_secret_file);
                let secret = nucleus_core::approvals::totp::read_secret(&path).map_err(|e| GateError::Unavailable(format!("{e:#}")))?;
                match nucleus_core::approvals::totp::verify(&secret, code, unix_now) {
                    Some(step) => {
                        let mut last = self.last_step.lock().unwrap();
                        if last.is_some_and(|l| step <= l) {
                            false // a code (or an older one) used before
                        } else {
                            *last = Some(step);
                            true
                        }
                    }
                    None => false,
                }
            }
            _ => false,
        };
        if !ok {
            self.failures.lock().unwrap().push_back(Instant::now());
            return Err(GateError::Locked("the code is not valid (or was used already)".into()));
        }
        let token = nucleus_core::approvals::random_hex(32).map_err(|e| GateError::Unavailable(format!("{e:#}")))?;
        let until = Instant::now() + self.lifetime();
        self.tokens.lock().unwrap().insert(token.clone(), until);
        let secure = if self.cfg.secure_cookie { "; Secure" } else { "" };
        let cookie = format!("{COOKIE}={token}; Path=/; Max-Age={}; HttpOnly; SameSite=Strict{secure}", self.lifetime().as_secs());
        HeaderValue::from_str(&cookie).map_err(|e| GateError::Unavailable(e.to_string()))
    }

    /// End this browser's unlock.
    pub fn lock(&self, headers: &HeaderMap) -> HeaderValue {
        if let Some(t) = Self::cookie_token(headers) {
            self.tokens.lock().unwrap().remove(&t);
        }
        HeaderValue::from_static("nucleus_operator_unlock=; Path=/; Max-Age=0; HttpOnly; SameSite=Strict")
    }

    #[cfg(test)]
    pub fn expire_all_for_tests(&self) {
        for until in self.tokens.lock().unwrap().values_mut() {
            *until = Instant::now() - Duration::from_secs(1);
        }
    }
}
