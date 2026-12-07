//! Authentication routes for the workspace dashboard.

use super::operator_gate::{GateError, OperatorGate};
use axum::{
    Json, Router,
    extract::{State, rejection::JsonRejection},
    http::{HeaderMap, StatusCode, header},
    response::{IntoResponse, Response},
};
use nucleus_core::operator_auth;
use serde::{Deserialize, Serialize};
use std::sync::Arc;

pub struct OperatorState {
    pub gate: Arc<OperatorGate>,
    pub unlock_minutes: u32,
}

/// Where this router is mounted.
pub const PREFIX: &str = "/operator/api";

/// The routes, each with its class (`crate::route_policy`).
pub fn router(state: Arc<OperatorState>) -> Router {
    use crate::route_policy::{
        Method::{Get, Post},
        Routes,
    };
    Routes::new(PREFIX, state.gate.clone())
        .act(Post, "/lock-devices", lock_devices)
        .open(Get, "/unlock", "the gate's own: reports whether this browser is unlocked", unlock_status)
        .open(Post, "/unlock", "the gate's own: unlocks this browser with a one-time code", unlock)
        .open(Post, "/lock", "the gate's own: ends this browser's unlock; same-site only", lock)
        .open(Post, "/passkey/options", "the gate's own: the challenge for a passkey unlock, bound to this browser's ceremony cookie", passkey_options)
        .open(Post, "/passkey/unlock", "the gate's own: unlocks this browser with a passkey assertion", passkey_unlock)
        .open(Post, "/passkey/register/options", "the gate's own: the registration challenge; it needs the terminal's enrollment code", passkey_register_options)
        .open(Post, "/passkey/register", "the gate's own: registers a passkey with the terminal's enrollment code", passkey_register)
        .finish()
        .with_state(state)
}

#[derive(Debug, Deserialize, ts_rs::TS)]
#[ts(export)]
pub struct UnlockReq {
    pub code: String,
}

/// Whether this browser is unlocked, and how it confirms.
#[derive(Debug, Serialize, ts_rs::TS)]
#[ts(export)]
pub struct UnlockStatus {
    pub unlocked: bool,
    /// Seconds left on the unlock.
    #[ts(type = "number | null")]
    pub remaining_secs: Option<u64>,
    /// The first usable method (`totp` or `passkey`), or null when none is
    /// set up (covered routes refuse).
    pub method: Option<String>,
    /// Every method that can unlock now.
    pub methods: Vec<String>,
    /// A passkey can be registered here (with the terminal's enrollment
    /// code).
    pub passkey_registration: bool,
    /// Why there is no method, or why a configured one is not usable.
    pub reason: Option<String>,
    #[ts(type = "number")]
    pub unlock_minutes: u32,
}

/// Start a passkey registration: the enrollment code from
/// `nucleus operator-auth passkey-enroll`.
#[derive(Debug, Deserialize, ts_rs::TS)]
#[ts(export)]
pub struct PasskeyRegisterOptionsReq {
    pub code: String,
}

/// Finish a passkey registration.
#[derive(Debug, Deserialize, ts_rs::TS)]
#[ts(export)]
pub struct PasskeyRegisterReq {
    pub code: String,
    /// A name for the passkey (at most 40 characters are kept).
    pub label: String,
    pub credential: operator_auth::passkey::RegistrationResponse,
}

/// A registered passkey (what the page shows).
#[derive(Debug, Serialize, ts_rs::TS)]
#[ts(export)]
pub struct PasskeyRegistered {
    pub label: String,
    pub created_at: String,
}

#[derive(Debug)]
pub enum OperatorError {
    Gate(GateError),
    Rejected(StatusCode, String),
}

impl From<JsonRejection> for OperatorError {
    fn from(r: JsonRejection) -> Self {
        Self::Rejected(r.status(), r.body_text())
    }
}

impl IntoResponse for OperatorError {
    fn into_response(self) -> Response {
        let (status, msg, locked) = match self {
            Self::Gate(GateError::Locked(m)) => (StatusCode::UNAUTHORIZED, m, true),
            Self::Gate(GateError::Unavailable(m)) => (StatusCode::FORBIDDEN, m, true),
            Self::Gate(GateError::CrossSite(m)) => (StatusCode::FORBIDDEN, m, false),
            Self::Rejected(s, m) => (s, m, false),
        };
        (
            status,
            Json(serde_json::json!({ "error": msg, "needs_confirmation": locked })),
        )
            .into_response()
    }
}

fn status(s: &OperatorState, headers: &HeaderMap) -> UnlockStatus {
    let m = s.gate.methods();
    let method = m.usable.first().map(|x| x.to_string());
    let reason = (!m.reasons.is_empty()).then(|| m.reasons.join("; "));
    let remaining = if method.is_some() {
        s.gate.remaining(headers)
    } else {
        None
    };
    UnlockStatus {
        unlocked: remaining.is_some(),
        remaining_secs: remaining,
        method,
        methods: m.usable.iter().map(|x| x.to_string()).collect(),
        passkey_registration: m.passkey_registration,
        reason,
        unlock_minutes: s.unlock_minutes,
    }
}

fn unix_now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn unlocked_response(
    s: &OperatorState,
    headers: &HeaderMap,
    cookie: header::HeaderValue,
) -> Response {
    let mut st = status(s, headers);
    st.unlocked = true;
    st.remaining_secs = Some(s.unlock_minutes.max(1) as u64 * 60);
    let mut r = ([(header::SET_COOKIE, cookie)], Json(st)).into_response();
    // The READ level (ruled 2026-11-20): an unlock also gives this device
    // its device cookie.
    if let Some(d) = s.gate.device_cookie(headers) {
        r.headers_mut().append(header::SET_COOKIE, d);
    }
    r
}

/// A JSON body with the ceremony cookie, when the browser had none.
fn with_ceremony<T: Serialize>(body: T, set: Option<header::HeaderValue>) -> Response {
    match set {
        Some(c) => ([(header::SET_COOKIE, c)], Json(body)).into_response(),
        None => Json(body).into_response(),
    }
}

async fn passkey_options(
    State(s): State<Arc<OperatorState>>,
    headers: HeaderMap,
) -> Result<Response, OperatorError> {
    let (opts, set) = s
        .gate
        .passkey_request_options(&headers)
        .map_err(OperatorError::Gate)?;
    Ok(with_ceremony(opts, set))
}

async fn passkey_unlock(
    State(s): State<Arc<OperatorState>>,
    headers: HeaderMap,
    payload: Result<Json<operator_auth::passkey::AssertionResponse>, JsonRejection>,
) -> Result<Response, OperatorError> {
    // Cross-site and method checks before the body is read.
    if let Some(why) = super::same_origin::cross_site_reason(&headers) {
        return Err(OperatorError::Gate(GateError::CrossSite(why)));
    }
    let Json(req) = payload?;
    let cookie = s
        .gate
        .unlock_passkey(&headers, &req)
        .map_err(OperatorError::Gate)?;
    Ok(unlocked_response(&s, &headers, cookie))
}

async fn passkey_register_options(
    State(s): State<Arc<OperatorState>>,
    headers: HeaderMap,
    payload: Result<Json<PasskeyRegisterOptionsReq>, JsonRejection>,
) -> Result<Response, OperatorError> {
    if let Some(why) = super::same_origin::cross_site_reason(&headers) {
        return Err(OperatorError::Gate(GateError::CrossSite(why)));
    }
    let Json(req) = payload?;
    let (opts, set) = s
        .gate
        .passkey_creation_options(&headers, &req.code, unix_now())
        .map_err(OperatorError::Gate)?;
    Ok(with_ceremony(opts, set))
}

async fn passkey_register(
    State(s): State<Arc<OperatorState>>,
    headers: HeaderMap,
    payload: Result<Json<PasskeyRegisterReq>, JsonRejection>,
) -> Result<Json<PasskeyRegistered>, OperatorError> {
    if let Some(why) = super::same_origin::cross_site_reason(&headers) {
        return Err(OperatorError::Gate(GateError::CrossSite(why)));
    }
    let Json(req) = payload?;
    let c = s
        .gate
        .register_passkey(&headers, &req.code, &req.credential, &req.label, unix_now())
        .map_err(OperatorError::Gate)?;
    Ok(Json(PasskeyRegistered {
        label: c.label,
        created_at: c.created_at,
    }))
}

async fn unlock_status(
    State(s): State<Arc<OperatorState>>,
    headers: HeaderMap,
) -> Json<UnlockStatus> {
    Json(status(&s, &headers))
}

async fn unlock(
    State(s): State<Arc<OperatorState>>,
    headers: HeaderMap,
    payload: Result<Json<UnlockReq>, JsonRejection>,
) -> Result<Response, OperatorError> {
    let Json(req) = payload?;
    let cookie = s
        .gate
        .unlock(&headers, &req.code, unix_now())
        .map_err(OperatorError::Gate)?;
    Ok(unlocked_response(&s, &headers, cookie))
}

/// Lock every device (the READ level's device cookies; ruled 2026-11-20)
/// and this browser's unlock. Class act.
async fn lock_devices(State(s): State<Arc<OperatorState>>, headers: HeaderMap) -> Response {
    match s.gate.lock_devices(&headers) {
        Ok(cookies) => with_cookies(Json(status(&s, &HeaderMap::new())).into_response(), cookies),
        Err(e) => OperatorError::Gate(e).into_response(),
    }
}

async fn lock(State(s): State<Arc<OperatorState>>, headers: HeaderMap) -> Response {
    if let Some(why) = super::same_origin::cross_site_reason(&headers) {
        return OperatorError::Gate(GateError::CrossSite(why)).into_response();
    }
    let cookies = s.gate.lock(&headers);
    with_cookies(Json(status(&s, &HeaderMap::new())).into_response(), cookies)
}

/// `r` with one `Set-Cookie` header per value.
fn with_cookies(mut r: Response, cookies: Vec<header::HeaderValue>) -> Response {
    for c in cookies {
        r.headers_mut().append(header::SET_COOKIE, c);
    }
    r
}
