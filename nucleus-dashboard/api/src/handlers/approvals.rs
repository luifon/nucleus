//! `/approvals/api` — "ask me first" approval requests (ADR-040).
//!
//! Reading the ADR-046 lines and the counts keeps ADR-015's tailnet-only
//! model. The list and a request's detail are redacted without the unlock
//! (review M7): the resolved action (recipients, commands, bodies), the
//! manifest and the working folder are the operator's data, and any tailnet
//! device or session could read them. Allow, Deny and revoking a rule need
//! the operator confirmation of ADR-040 §6 ([`super::operator_gate`]): an
//! unlock cookie this browser got from a fresh TOTP code or passkey. The
//! passkey routes (`/passkey/*`) hand out WebAuthn challenges, check
//! assertions and register passkeys with the terminal's enrollment code. A decision binds
//! to the action hash the page showed. Locking is refused cross-site
//! (review L1).

use super::operator_gate::{GateError, OperatorGate};
use axum::{
    extract::{rejection::JsonRejection, Query, State},
    http::{header, HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    Json, Router,
};
use nucleus_core::approvals::{self, epoch, route, store};
use nucleus_core::config::ApprovalsConfig;
use serde::{Deserialize, Serialize};
use std::path::PathBuf;
use std::sync::Arc;

pub struct ApprovalsState {
    pub workspace_root: PathBuf,
    pub cfg: ApprovalsConfig,
    pub gate: Arc<OperatorGate>,
}

/// Where this router is mounted.
pub const PREFIX: &str = "/approvals/api";

/// The routes, each with its class (`crate::route_policy`).
pub fn router(state: Arc<ApprovalsState>) -> Router {
    use crate::route_policy::{Method::{Get, Post}, Routes};
    Routes::new(PREFIX, state.gate.clone())
        .read(Get, "/list", list)
        // A device reads the redacted request and the action hash; the full
        // request (secret material) only with the short unlock, checked in
        // the handler.
        .read(Get, "/detail", detail)
        .act(Post, "/decide", decide)
        .read(Get, "/rules", rules)
        .act(Post, "/rules/revoke", revoke_rule)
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

/// The list: open requests, or the newest 100 of every state.
#[derive(Debug, Serialize, ts_rs::TS)]
#[ts(export)]
pub struct ApprovalList {
    pub requests: Vec<store::Request>,
    #[ts(type = "number")]
    pub open: i64,
    /// The rows' contents are hidden: this browser is not unlocked.
    pub redacted: bool,
}

#[derive(Debug, Serialize, ts_rs::TS)]
#[ts(export)]
pub struct ApprovalDetail {
    pub request: store::Request,
    pub events: Vec<store::Event>,
    /// A saved rule can be made from this request (a form submission on a
    /// site, from a named automation).
    pub can_save_rule: bool,
    /// The request's contents are hidden: this browser is not unlocked.
    pub redacted: bool,
}

/// What a request shows to a browser that is not unlocked: the kind, the
/// counts, the agent, the state and the hash; never the resolved action.
fn redact(mut r: store::Request) -> store::Request {
    r.identity_json = String::new();
    r.manifest_json = None;
    r.cwd = String::new();
    r.session_id = String::new();
    r.site = r.site.map(|_| "(unlock to see)".into());
    r.delivery = None;
    r.decided_ref = None;
    r.mac = None;
    r
}

#[derive(Debug, Deserialize, ts_rs::TS)]
#[ts(export)]
pub struct DecideReq {
    #[ts(type = "number")]
    pub id: i64,
    pub allow: bool,
    /// The action hash the page showed.
    pub action_hash: String,
    /// Also save a rule for this agent and site (form submissions).
    #[serde(default)]
    pub save_rule: bool,
}

#[derive(Debug, Deserialize, ts_rs::TS)]
#[ts(export)]
pub struct RevokeRuleReq {
    #[ts(type = "number")]
    pub id: i64,
}

#[derive(Debug, Deserialize, ts_rs::TS)]
#[ts(export)]
pub struct UnlockReq {
    pub code: String,
}

/// Whether this browser may approve now, and how it confirms.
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
/// `nucleus approvals passkey-enroll`.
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
    pub credential: approvals::passkey::RegistrationResponse,
}

/// A registered passkey (what the page shows).
#[derive(Debug, Serialize, ts_rs::TS)]
#[ts(export)]
pub struct PasskeyRegistered {
    pub label: String,
    pub created_at: String,
}

#[derive(Deserialize)]
struct ListQ {
    all: Option<bool>,
}

#[derive(Deserialize)]
struct IdQ {
    id: i64,
}

#[derive(Debug)]
pub enum ApprovalsError {
    NotFound(String),
    Conflict(String),
    Gate(GateError),
    Rejected(StatusCode, String),
    Other(String),
}

impl From<JsonRejection> for ApprovalsError {
    fn from(r: JsonRejection) -> Self {
        Self::Rejected(r.status(), r.body_text())
    }
}

impl ApprovalsError {
    fn other(e: impl std::fmt::Display) -> Self {
        Self::Other(e.to_string())
    }
}

impl IntoResponse for ApprovalsError {
    fn into_response(self) -> Response {
        let (status, msg, locked) = match self {
            Self::NotFound(m) => (StatusCode::NOT_FOUND, m, false),
            Self::Conflict(m) => (StatusCode::CONFLICT, m, false),
            Self::Gate(GateError::Locked(m)) => (StatusCode::UNAUTHORIZED, m, true),
            Self::Gate(GateError::Unavailable(m)) => (StatusCode::FORBIDDEN, m, true),
            Self::Gate(GateError::CrossSite(m)) => (StatusCode::FORBIDDEN, m, false),
            Self::Rejected(s, m) => (s, m, false),
            Self::Other(m) => (StatusCode::INTERNAL_SERVER_ERROR, m, false),
        };
        (status, Json(serde_json::json!({ "error": msg, "needs_confirmation": locked }))).into_response()
    }
}

async fn list(State(s): State<Arc<ApprovalsState>>, headers: HeaderMap, Query(q): Query<ListQ>) -> Result<Json<ApprovalList>, ApprovalsError> {
    let redacted = s.gate.check(&headers).is_err();
    let Some(pool) = store::open_read_only(&s.workspace_root).await.map_err(ApprovalsError::other)? else {
        return Ok(Json(ApprovalList { requests: vec![], open: 0, redacted }));
    };
    let ep = epoch::current(&s.workspace_root).map_err(ApprovalsError::other)?;
    let open = store::open_requests(&pool, &ep.token).await.map_err(ApprovalsError::other)?;
    let n = open.len() as i64;
    let requests = if q.all.unwrap_or(false) { store::recent(&pool, 100).await.map_err(ApprovalsError::other)? } else { open };
    let requests = if redacted { requests.into_iter().map(redact).collect() } else { requests };
    Ok(Json(ApprovalList { requests, open: n, redacted }))
}

async fn detail(State(s): State<Arc<ApprovalsState>>, headers: HeaderMap, Query(q): Query<IdQ>) -> Result<Json<ApprovalDetail>, ApprovalsError> {
    let redacted = s.gate.check(&headers).is_err();
    let pool = store::open_read_only(&s.workspace_root)
        .await
        .map_err(ApprovalsError::other)?
        .ok_or_else(|| ApprovalsError::NotFound(format!("no request #{}", q.id)))?;
    let request = store::get(&pool, q.id).await.map_err(ApprovalsError::other)?.ok_or_else(|| ApprovalsError::NotFound(format!("no request #{}", q.id)))?;
    let events = store::events(&pool, q.id).await.map_err(ApprovalsError::other)?;
    let can_save_rule =
        request.kind == approvals::ActionKind::FormSubmit.as_str() && request.site.is_some() && request.automation.is_some();
    let (request, events) = if redacted {
        (redact(request), events.into_iter().map(|mut e| { e.detail = String::new(); e }).collect())
    } else {
        (request, events)
    };
    Ok(Json(ApprovalDetail { request, events, can_save_rule, redacted }))
}

async fn decide(
    State(s): State<Arc<ApprovalsState>>,
    headers: HeaderMap,
    payload: Result<Json<DecideReq>, JsonRejection>,
) -> Result<Json<store::Request>, ApprovalsError> {
    s.gate.check(&headers).map_err(ApprovalsError::Gate)?;
    let Json(req) = payload?;
    let ep = epoch::current(&s.workspace_root).map_err(ApprovalsError::other)?;
    let pool = store::open(&s.workspace_root).await.map_err(ApprovalsError::other)?;
    let cause = format!("dashboard:{}:{}", req.id, approvals::random_hex(6).map_err(ApprovalsError::other)?);
    let d = store::Decision {
        allow: req.allow,
        expected_hash: Some(&req.action_hash),
        via: "dashboard",
        cause: &cause,
        notify: true,
        chat_session: None,
    };
    let r = match store::decide(&pool, &ep.token, &s.cfg, req.id, &d).await.map_err(ApprovalsError::other)? {
        Ok(r) => r,
        Err(store::NotDecided::Unknown) => return Err(ApprovalsError::NotFound(format!("no request #{}", req.id))),
        Err(e) => return Err(ApprovalsError::Conflict(format!("request #{}: {e}; nothing was done", req.id))),
    };
    if req.allow && req.save_rule {
        if let (Some(approvals::ActionKind::FormSubmit), Some(site), Some(auto)) = (r.kind(), r.site.as_deref(), r.automation.as_deref()) {
            store::add_rule(&pool, auto, site, approvals::ActionKind::FormSubmit, "dashboard", Some(r.id))
                .await
                .map_err(ApprovalsError::other)?;
        }
    }
    if let Err(e) = route::deliver(&s.workspace_root, &pool, &s.cfg, &r).await {
        tracing::warn!(request = r.id, err = %format!("{e:#}"), "approvals: typing the decision failed; the tick retries");
    }
    let r = store::get(&pool, r.id).await.map_err(ApprovalsError::other)?.unwrap_or(r);
    Ok(Json(r))
}

async fn rules(State(s): State<Arc<ApprovalsState>>) -> Result<Json<Vec<store::Rule>>, ApprovalsError> {
    let Some(pool) = store::open_read_only(&s.workspace_root).await.map_err(ApprovalsError::other)? else {
        return Ok(Json(vec![]));
    };
    Ok(Json(store::rules(&pool, false).await.map_err(ApprovalsError::other)?))
}

async fn revoke_rule(
    State(s): State<Arc<ApprovalsState>>,
    headers: HeaderMap,
    payload: Result<Json<RevokeRuleReq>, JsonRejection>,
) -> Result<Json<serde_json::Value>, ApprovalsError> {
    s.gate.check(&headers).map_err(ApprovalsError::Gate)?;
    let Json(req) = payload?;
    let pool = store::open(&s.workspace_root).await.map_err(ApprovalsError::other)?;
    if !store::revoke_rule(&pool, req.id).await.map_err(ApprovalsError::other)? {
        return Err(ApprovalsError::NotFound(format!("no active rule {}", req.id)));
    }
    Ok(Json(serde_json::json!({ "ok": true })))
}

fn status(s: &ApprovalsState, headers: &HeaderMap) -> UnlockStatus {
    let m = s.gate.methods();
    let method = m.usable.first().map(|x| x.to_string());
    let reason = (!m.reasons.is_empty()).then(|| m.reasons.join("; "));
    let remaining = if method.is_some() { s.gate.remaining(headers) } else { None };
    UnlockStatus {
        unlocked: remaining.is_some(),
        remaining_secs: remaining,
        method,
        methods: m.usable.iter().map(|x| x.to_string()).collect(),
        passkey_registration: m.passkey_registration,
        reason,
        unlock_minutes: s.cfg.dashboard.unlock_minutes,
    }
}

fn unix_now() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

fn unlocked_response(s: &ApprovalsState, headers: &HeaderMap, cookie: header::HeaderValue) -> Response {
    let mut st = status(s, headers);
    st.unlocked = true;
    st.remaining_secs = Some(s.cfg.dashboard.unlock_minutes.max(1) as u64 * 60);
    let mut r = ([(header::SET_COOKIE, cookie)], Json(st)).into_response();
    // The READ level (ruled 2026-11-20): an unlock also gives this device
    // its device cookie.
    if let Some(d) = s.gate.device_cookie() {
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

async fn passkey_options(State(s): State<Arc<ApprovalsState>>, headers: HeaderMap) -> Result<Response, ApprovalsError> {
    let (opts, set) = s.gate.passkey_request_options(&headers).map_err(ApprovalsError::Gate)?;
    Ok(with_ceremony(opts, set))
}

async fn passkey_unlock(
    State(s): State<Arc<ApprovalsState>>,
    headers: HeaderMap,
    payload: Result<Json<approvals::passkey::AssertionResponse>, JsonRejection>,
) -> Result<Response, ApprovalsError> {
    // Cross-site and method checks before the body is read.
    if let Some(why) = super::tasks::cross_site_reason(&headers) {
        return Err(ApprovalsError::Gate(GateError::CrossSite(why)));
    }
    let Json(req) = payload?;
    let cookie = s.gate.unlock_passkey(&headers, &req).map_err(ApprovalsError::Gate)?;
    Ok(unlocked_response(&s, &headers, cookie))
}

async fn passkey_register_options(
    State(s): State<Arc<ApprovalsState>>,
    headers: HeaderMap,
    payload: Result<Json<PasskeyRegisterOptionsReq>, JsonRejection>,
) -> Result<Response, ApprovalsError> {
    if let Some(why) = super::tasks::cross_site_reason(&headers) {
        return Err(ApprovalsError::Gate(GateError::CrossSite(why)));
    }
    let Json(req) = payload?;
    let (opts, set) = s.gate.passkey_creation_options(&headers, &req.code, unix_now()).map_err(ApprovalsError::Gate)?;
    Ok(with_ceremony(opts, set))
}

async fn passkey_register(
    State(s): State<Arc<ApprovalsState>>,
    headers: HeaderMap,
    payload: Result<Json<PasskeyRegisterReq>, JsonRejection>,
) -> Result<Json<PasskeyRegistered>, ApprovalsError> {
    if let Some(why) = super::tasks::cross_site_reason(&headers) {
        return Err(ApprovalsError::Gate(GateError::CrossSite(why)));
    }
    let Json(req) = payload?;
    let c = s.gate.register_passkey(&headers, &req.code, &req.credential, &req.label, unix_now()).map_err(ApprovalsError::Gate)?;
    Ok(Json(PasskeyRegistered { label: c.label, created_at: c.created_at }))
}

async fn unlock_status(State(s): State<Arc<ApprovalsState>>, headers: HeaderMap) -> Json<UnlockStatus> {
    Json(status(&s, &headers))
}

async fn unlock(
    State(s): State<Arc<ApprovalsState>>,
    headers: HeaderMap,
    payload: Result<Json<UnlockReq>, JsonRejection>,
) -> Result<Response, ApprovalsError> {
    let Json(req) = payload?;
    let cookie = s.gate.unlock(&headers, &req.code, unix_now()).map_err(ApprovalsError::Gate)?;
    Ok(unlocked_response(&s, &headers, cookie))
}

/// Lock every device (the READ level's device cookies; ruled 2026-11-20)
/// and this browser's unlock. Class act.
async fn lock_devices(State(s): State<Arc<ApprovalsState>>, headers: HeaderMap) -> Response {
    match s.gate.lock_devices(&headers) {
        Ok([unlock, device]) => {
            let mut r = Json(status(&s, &HeaderMap::new())).into_response();
            r.headers_mut().append(header::SET_COOKIE, unlock);
            r.headers_mut().append(header::SET_COOKIE, device);
            r
        }
        Err(e) => ApprovalsError::Gate(e).into_response(),
    }
}

async fn lock(State(s): State<Arc<ApprovalsState>>, headers: HeaderMap) -> Response {
    if let Some(why) = super::tasks::cross_site_reason(&headers) {
        return ApprovalsError::Gate(GateError::CrossSite(why)).into_response();
    }
    let cookie = s.gate.lock(&headers);
    ([(header::SET_COOKIE, cookie)], Json(status(&s, &HeaderMap::new()))).into_response()
}

#[cfg(test)]
mod tests;
