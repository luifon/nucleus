//! `/approvals/api` — "ask me first" approval requests (ADR-040).
//!
//! Reading the ADR-046 lines and the counts keeps ADR-015's tailnet-only
//! model. The list and a request's detail are redacted without the unlock
//! (review M7): the resolved action (recipients, commands, bodies), the
//! manifest and the working folder are the operator's data, and any tailnet
//! device or session could read them. Allow, Deny and revoking a rule need
//! the operator confirmation of ADR-040 §6 ([`super::operator_gate`]): an
//! unlock cookie this browser got from a fresh TOTP code. A decision binds
//! to the action hash the page showed. Locking is refused cross-site
//! (review L1).

use super::operator_gate::{GateError, OperatorGate};
use axum::{
    extract::{rejection::JsonRejection, Query, State},
    http::{header, HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    routing::{get, post},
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

pub fn router(state: Arc<ApprovalsState>) -> Router {
    Router::new()
        .route("/list", get(list))
        .route("/detail", get(detail))
        .route("/needs-you", get(needs_you))
        .route("/decide", post(decide))
        .route("/rules", get(rules))
        .route("/rules/revoke", post(revoke_rule))
        .route("/unlock", get(unlock_status).post(unlock))
        .route("/lock", post(lock))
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
    /// `totp`, or null when no method is set up (covered routes refuse).
    pub method: Option<String>,
    /// Why there is no method, when there is none.
    pub reason: Option<String>,
    #[ts(type = "number")]
    pub unlock_minutes: u32,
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

async fn needs_you(State(s): State<Arc<ApprovalsState>>) -> Result<Json<Vec<route::NeedsYouLine>>, ApprovalsError> {
    let Some(pool) = store::open_read_only(&s.workspace_root).await.map_err(ApprovalsError::other)? else {
        return Ok(Json(vec![]));
    };
    let ep = epoch::current(&s.workspace_root).map_err(ApprovalsError::other)?;
    Ok(Json(route::needs_you(&pool, &ep.token).await.map_err(ApprovalsError::other)?))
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
    let (method, reason) = match s.gate.method() {
        Ok(m) => (Some(m.to_string()), None),
        Err(why) => (None, Some(why)),
    };
    let remaining = if method.is_some() { s.gate.remaining(headers) } else { None };
    UnlockStatus { unlocked: remaining.is_some(), remaining_secs: remaining, method, reason, unlock_minutes: s.cfg.dashboard.unlock_minutes }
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
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
    let cookie = s.gate.unlock(&headers, &req.code, now).map_err(ApprovalsError::Gate)?;
    let mut st = status(&s, &headers);
    st.unlocked = true;
    st.remaining_secs = Some(s.cfg.dashboard.unlock_minutes as u64 * 60);
    Ok(([(header::SET_COOKIE, cookie)], Json(st)).into_response())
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
