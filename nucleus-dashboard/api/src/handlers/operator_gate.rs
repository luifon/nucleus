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
//! closed.
//!
//! **Wrong codes (review M6).** The code check shares its state with the
//! terminal's (`nucleus_core::approvals::totp::check_code`, a file next to
//! the secret): a code is accepted once on either path. Five wrong codes in
//! five minutes lock code checks for five minutes; each further lockout lasts
//! twice as long; the fourth in a row holds until the operator runs
//! `nucleus approvals totp-unlock` in a terminal. Every lockout sends the
//! operator a WhatsApp notice. The counter is global, so a device that keeps
//! sending wrong codes can keep the dashboard locked: the notice tells the
//! operator, and WhatsApp, the session chat and the terminal still work.
//!
//! A dashboard restart drops every unlock (they live in memory only).

use axum::http::{header, HeaderMap, HeaderValue};
use nucleus_core::config::ApprovalsDashboardConfig;
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Mutex;
use std::time::{Duration, Instant};

pub const COOKIE: &str = "nucleus_operator_unlock";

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
    /// Where lockout notices are queued (the workspace), when known.
    workspace_root: Option<PathBuf>,
    #[cfg(test)]
    open_for_tests: bool,
}

impl OperatorGate {
    pub fn new(cfg: ApprovalsDashboardConfig) -> OperatorGate {
        OperatorGate {
            cfg,
            tokens: Mutex::new(HashMap::new()),
            workspace_root: None,
            #[cfg(test)]
            open_for_tests: false,
        }
    }

    /// Queue lockout notices through this workspace's outbound queue.
    pub fn with_workspace(mut self, ws: PathBuf) -> OperatorGate {
        self.workspace_root = Some(ws);
        self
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
        if method != "totp" {
            return Err(GateError::Unavailable(format!("unknown method {method}")));
        }
        use nucleus_core::approvals::totp::{self, CodeCheck};
        let path = totp::expand(&self.cfg.totp_secret_file);
        match totp::check_code(&path, code, unix_now).map_err(|e| GateError::Unavailable(format!("{e:#}")))? {
            CodeCheck::Accepted => {}
            CodeCheck::Wrong => return Err(GateError::Locked("the code is not valid (or was used already)".into())),
            CodeCheck::Locked { .. } => return Err(GateError::Locked("too many wrong codes; code checks are locked for now".into())),
            CodeCheck::HardLocked => {
                return Err(GateError::Locked(
                    "too many wrong codes; code checks stay locked until `nucleus approvals totp-unlock` runs in your terminal".into(),
                ))
            }
            CodeCheck::LockedNow { until, lockout, hard } => {
                if let Some(ws) = self.workspace_root.clone() {
                    let body = nucleus_core::approvals::route::lockout_text("dashboard", lockout, hard, until);
                    tokio::spawn(async move {
                        let key = format!("approvals:lockout:dashboard:{lockout}:{until}");
                        if let Err(e) = nucleus_core::approvals::route::notify_operator(&ws, &body, &key).await {
                            tracing::warn!(err = %format!("{e:#}"), "approvals: queuing the lockout notice failed");
                        }
                    });
                }
                return Err(GateError::Locked("the code is not valid; too many wrong codes, code checks are locked".into()));
            }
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
