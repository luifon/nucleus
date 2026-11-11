//! Broker routes of the dashboard (ADR-045 §4 and §6): the "logins" page.
//!
//!   GET  /broker/api/state                       locked or unlocked (no confirmation)
//!   POST /broker/api/unlock                      unlock with the master password
//!   POST /broker/api/lock                        lock the broker
//!   GET  /broker/api/steps                       logins waiting at the operator's step
//!   GET  /broker/api/live-view/{step}/frame      the newest screencast frame (?after=<seq>)
//!   POST /broker/api/live-view/{step}/input      the operator's clicks and keystrokes
//!
//! **Who may call.** Every route but `state` passes two checks, in order,
//! before anything reaches the broker:
//!
//! 1. The connection's peer is not an agent session: the dashboard listens
//!    on the loopback interface, and a peer process of the dashboard's own
//!    OS user with a `claude`, `codex` or `node` ancestor is refused
//!    ([`nucleus_core::local_peer`]). The tailnet proxy runs as another OS
//!    user and passes.
//! 2. ADR-040 §6's operator confirmation: the dashboard's one
//!    [`OperatorGate`], the same check as Allow/Deny on the approvals page.
//!    Without a browser unlocked by a TOTP code the routes answer 401
//!    (locked) or 403 (no confirmation method, or a cross-site request).
//!
//! **The broker.** Requests go to the machine's broker over its socket after
//! the owner check of `broker::client` (the socket belongs to the broker's
//! own OS user and its directory chain cannot be replaced), at every
//! request. The broker accepts the dashboard only when its allowlist names
//! it (`[dashboard]`): the dashboard's OS user and its root-owned
//! executable, with no session in its ancestry. The steps, frames and input
//! verbs are the dashboard's alone; sessions get none of them.
//!
//! **The master password** is read from the request body into a buffer
//! zeroed after use, sent once on one connection, and never logged, echoed
//! in an error, stored, or kept: a body that does not parse is refused with
//! a fixed message. The page holds it only in the input field until the
//! request is sent.

use super::operator_gate::{GateError, OperatorGate};
use axum::extract::connect_info::ConnectInfo;
use axum::extract::{Path, Query, Request, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use nucleus_core::broker::protocol::{self as proto, InputEvent, OutRequest};
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;

/// Largest request body (the unlock and the input batches are small).
const MAX_BODY: usize = 16 * 1024;

/// The machine's broker, as the routes reach it.
#[async_trait::async_trait]
pub trait BrokerConn: Send + Sync {
    async fn send(&self, req: &OutRequest<'_>) -> anyhow::Result<proto::Response>;
}

/// The broker's socket, owner-checked at every request
/// ([`nucleus_core::broker::client::broker_uid`]).
pub struct SocketBroker {
    pub socket: PathBuf,
}

#[async_trait::async_trait]
impl BrokerConn for SocketBroker {
    async fn send(&self, req: &OutRequest<'_>) -> anyhow::Result<proto::Response> {
        if !self.socket.exists() {
            anyhow::bail!("there is no login broker on this machine ({} is missing)", self.socket.display());
        }
        let uid = nucleus_core::broker::client::broker_uid(&self.socket)?;
        nucleus_core::broker::client::request_to_broker(&self.socket, uid, req).await
    }
}

/// Decides whether a connection's peer is an agent session.
pub trait PeerCheck: Send + Sync {
    /// Why the peer counts as a session, or `None`.
    fn session_reason(&self, peer: Option<SocketAddr>) -> Option<String>;
}

/// The loopback peer's process ancestry ([`nucleus_core::local_peer`]).
pub struct SystemPeerCheck {
    /// The dashboard's own listening port.
    pub local_port: u16,
}

impl PeerCheck for SystemPeerCheck {
    fn session_reason(&self, peer: Option<SocketAddr>) -> Option<String> {
        nucleus_core::local_peer::session_reason(peer, self.local_port)
    }
}

pub struct BrokerRoutes {
    pub gate: Arc<OperatorGate>,
    pub broker: Arc<dyn BrokerConn>,
    pub peer: Arc<dyn PeerCheck>,
    /// The workspace and the broker socket, for the failed-unlock item
    /// (`broker::alert::check`) after a failed unlock. `None` in tests.
    pub alert: Option<(PathBuf, PathBuf)>,
}

pub fn router(state: Arc<BrokerRoutes>) -> Router {
    Router::new()
        .route("/state", get(get_state))
        .route("/unlock", post(unlock))
        .route("/lock", post(lock))
        .route("/steps", get(steps))
        .route("/live-view/{step}/frame", get(frame))
        .route("/live-view/{step}/input", post(input))
        .with_state(state)
}

// ------------------------------------------------------------------ wire

/// The broker's state for the logins page.
#[derive(Debug, Serialize, ts_rs::TS)]
#[ts(export)]
pub struct BrokerView {
    /// False when the broker cannot be reached; `reason` says why.
    pub available: bool,
    pub reason: Option<String>,
    pub unlocked: bool,
    pub store_reachable: bool,
    /// Whether the broker accepts this dashboard (`[dashboard]` in its
    /// allowlist): without it, unlock in a terminal.
    pub dashboard: bool,
    #[ts(type = "number")]
    pub failed_unlocks: u64,
    /// Failed unlocks in this locked period.
    #[ts(type = "number")]
    pub failed_in_episode: u64,
    #[ts(type = "number")]
    pub unlock_blocked_secs: u64,
    /// Secret requests refused in this locked period.
    #[ts(type = "number")]
    pub waiting: u64,
    #[ts(type = "number")]
    pub operator_steps: u64,
}

/// The unlock request. The server reads it into a zeroed buffer, not
/// through this type; it documents the wire shape.
#[derive(Debug, Deserialize, ts_rs::TS)]
#[ts(export)]
#[allow(dead_code)]
pub struct BrokerUnlockReq {
    pub master: String,
}

/// A login waiting at the operator's step.
#[derive(Debug, Serialize, ts_rs::TS)]
#[ts(export)]
pub struct LoginStep {
    pub id: String,
    /// The broker's credential reference (a name from its allowlist).
    pub reference: String,
    #[ts(type = "number")]
    pub age_secs: u64,
    #[ts(type = "number")]
    pub expires_in_secs: u64,
}

/// One screencast frame of a step's page.
#[derive(Debug, Serialize, ts_rs::TS)]
#[ts(export)]
pub struct LiveFrame {
    #[ts(type = "number")]
    pub seq: u64,
    /// JPEG, base64.
    pub jpeg: String,
    /// The page's viewport in CSS pixels: input coordinates use these.
    pub width: u32,
    pub height: u32,
}

#[derive(Debug, Serialize, ts_rs::TS)]
#[ts(export)]
pub struct LiveFrameResp {
    /// `null` when no frame newer than `after` came within the wait.
    pub frame: Option<LiveFrame>,
}

/// One input event, in the page's CSS pixels (mirrors the broker's
/// `InputEvent`, which bounds every field).
#[derive(Debug, Clone, Serialize, Deserialize, ts_rs::TS)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
#[ts(export)]
pub enum LiveInputEvent {
    Mouse {
        /// `move`, `down`, `up` or `wheel`.
        action: String,
        x: f64,
        y: f64,
        #[serde(default)]
        button: Option<String>,
        #[serde(default)]
        clicks: u8,
        #[serde(default)]
        delta_x: f64,
        #[serde(default)]
        delta_y: f64,
        #[serde(default)]
        modifiers: u8,
    },
    Key {
        /// `down` or `up`.
        action: String,
        key: String,
        #[serde(default)]
        code: String,
        #[serde(default)]
        text: Option<String>,
        #[serde(default)]
        modifiers: u8,
    },
    Text {
        text: String,
    },
}

impl From<LiveInputEvent> for InputEvent {
    fn from(e: LiveInputEvent) -> Self {
        match e {
            LiveInputEvent::Mouse { action, x, y, button, clicks, delta_x, delta_y, modifiers } => {
                InputEvent::Mouse { action, x, y, button, clicks, delta_x, delta_y, modifiers }
            }
            LiveInputEvent::Key { action, key, code, text, modifiers } => InputEvent::Key { action, key, code, text, modifiers },
            LiveInputEvent::Text { text } => InputEvent::Text { text },
        }
    }
}

#[derive(Debug, Deserialize, ts_rs::TS)]
#[serde(deny_unknown_fields)]
#[ts(export)]
pub struct LiveInputReq {
    pub events: Vec<LiveInputEvent>,
}

#[derive(Deserialize)]
struct FrameQuery {
    #[serde(default)]
    after: u64,
}

// ---------------------------------------------------------------- errors

fn error(status: StatusCode, code: &str, message: impl Into<String>) -> Response {
    let confirm = matches!(code, "operator_confirmation_required");
    let mut r = (status, Json(json!({ "error": message.into(), "code": code, "needs_confirmation": confirm }))).into_response();
    r.headers_mut().insert(header::CACHE_CONTROL, header::HeaderValue::from_static("no-store"));
    r
}

/// The broker's refusal as an HTTP answer. The message is the broker's
/// fixed text (it never carries a value).
fn refusal(r: &proto::Response) -> Response {
    let code = r.error.as_deref().unwrap_or("broker_error");
    let status = match code {
        "not_allowed" => StatusCode::FORBIDDEN,
        "bad_unlock" => StatusCode::UNPROCESSABLE_ENTITY,
        "locked" => StatusCode::CONFLICT,
        "store_unreachable" => StatusCode::SERVICE_UNAVAILABLE,
        "step_ended" | "unknown_step" => StatusCode::GONE,
        "bad_request" => StatusCode::BAD_REQUEST,
        _ => StatusCode::BAD_GATEWAY,
    };
    error(status, code, r.message.clone().unwrap_or_else(|| code.to_string()))
}

fn unreachable(e: anyhow::Error) -> Response {
    tracing::warn!(err = %format!("{e:#}"), "broker: not reachable");
    error(StatusCode::SERVICE_UNAVAILABLE, "broker_unavailable", format!("the login broker is not reachable: {e:#}"))
}

fn ok_json<T: Serialize>(v: T) -> Response {
    let mut r = Json(v).into_response();
    r.headers_mut().insert(header::CACHE_CONTROL, header::HeaderValue::from_static("no-store"));
    r
}

// ---------------------------------------------------------------- checks

/// The two checks of every route but `state`: not from a session, then the
/// operator confirmation.
async fn allowed(s: &BrokerRoutes, headers: &HeaderMap, peer: Option<SocketAddr>) -> Result<(), Response> {
    let check = s.peer.clone();
    let session = tokio::task::spawn_blocking(move || check.session_reason(peer))
        .await
        .unwrap_or_else(|_| Some("the peer check failed".into()));
    if let Some(why) = session {
        tracing::warn!(why = %why, "broker: refused a request from a session");
        return Err(error(StatusCode::FORBIDDEN, "session_caller", format!("refused: the request comes from an agent session ({why})")));
    }
    s.gate.check(headers).map_err(|e| {
        let status = match e {
            GateError::Locked(_) => StatusCode::UNAUTHORIZED,
            GateError::Unavailable(_) | GateError::CrossSite(_) => StatusCode::FORBIDDEN,
        };
        error(status, "operator_confirmation_required", e.to_string())
    })
}

fn peer_of(req: &Request) -> Option<SocketAddr> {
    req.extensions().get::<ConnectInfo<SocketAddr>>().map(|c| c.0)
}

/// A JSON body, into a buffer zeroed when dropped. Only a JSON body counts.
async fn body(req: Request) -> Result<zeroize::Zeroizing<Vec<u8>>, Response> {
    let json = req
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.split(';').next().unwrap_or("").trim().eq_ignore_ascii_case("application/json"));
    if !json {
        return Err(error(StatusCode::UNSUPPORTED_MEDIA_TYPE, "bad_request", "send application/json"));
    }
    let bytes = axum::body::to_bytes(req.into_body(), MAX_BODY)
        .await
        .map_err(|_| error(StatusCode::PAYLOAD_TOO_LARGE, "bad_request", "the request body is too large"))?;
    Ok(zeroize::Zeroizing::new(bytes.to_vec()))
}

// ---------------------------------------------------------------- routes

async fn get_state(State(s): State<Arc<BrokerRoutes>>) -> Response {
    let view = match s.broker.send(&OutRequest::Status).await {
        Ok(proto::Response { state: Some(st), .. }) => BrokerView {
            available: true,
            reason: None,
            unlocked: st.unlocked,
            store_reachable: st.store_reachable,
            dashboard: st.dashboard,
            failed_unlocks: st.failed_unlocks,
            failed_in_episode: st.failed_in_episode,
            unlock_blocked_secs: st.unlock_blocked_secs,
            waiting: st.waiting,
            operator_steps: st.operator_steps,
        },
        Ok(r) => unavailable_view(r.message.unwrap_or_else(|| "the broker refused the status request".into())),
        Err(e) => unavailable_view(format!("{e:#}")),
    };
    ok_json(view)
}

fn unavailable_view(reason: String) -> BrokerView {
    BrokerView {
        available: false,
        reason: Some(reason),
        unlocked: false,
        store_reachable: false,
        dashboard: false,
        failed_unlocks: 0,
        failed_in_episode: 0,
        unlock_blocked_secs: 0,
        waiting: 0,
        operator_steps: 0,
    }
}

async fn unlock(State(s): State<Arc<BrokerRoutes>>, req: Request) -> Response {
    let peer = peer_of(&req);
    if let Err(r) = allowed(&s, req.headers(), peer).await {
        return r;
    }
    let raw = match body(req).await {
        Ok(b) => b,
        Err(r) => return r,
    };
    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Unlock {
        master: nucleus_core::broker::secret::Secret,
    }
    // A fixed message: a serde error can quote the body.
    let Ok(parsed) = serde_json::from_slice::<Unlock>(&raw) else {
        return error(StatusCode::BAD_REQUEST, "bad_request", "send {\"master\": \"…\"} and nothing else");
    };
    drop(raw);
    if parsed.master.expose().is_empty() {
        return error(StatusCode::BAD_REQUEST, "bad_request", "the master password is empty");
    }
    let sent = s.broker.send(&OutRequest::Unlock { master: parsed.master.expose() }).await;
    drop(parsed);
    let r = match sent {
        Ok(r) => r,
        Err(e) => return unreachable(e),
    };
    if r.error.as_deref() == Some("bad_unlock") {
        // ADR-045 §4, review M3: the failed unlock becomes the locked
        // period's "what needs you" item and one WhatsApp alert, now rather
        // than at the next minute tick.
        if let Some((ws, socket)) = s.alert.clone() {
            tokio::spawn(async move {
                if let Err(e) = nucleus_core::broker::alert::check(&ws, &socket).await {
                    tracing::warn!(err = %format!("{e:#}"), "broker: failed-unlock alert");
                }
            });
        }
    }
    if !r.ok {
        return refusal(&r);
    }
    get_state(State(s)).await
}

async fn lock(State(s): State<Arc<BrokerRoutes>>, req: Request) -> Response {
    if let Err(r) = allowed(&s, req.headers(), peer_of(&req)).await {
        return r;
    }
    match s.broker.send(&OutRequest::Lock).await {
        Ok(r) if r.ok => get_state(State(s)).await,
        Ok(r) => refusal(&r),
        Err(e) => unreachable(e),
    }
}

async fn steps(State(s): State<Arc<BrokerRoutes>>, req: Request) -> Response {
    if let Err(r) = allowed(&s, req.headers(), peer_of(&req)).await {
        return r;
    }
    match s.broker.send(&OutRequest::Steps).await {
        Ok(r) if r.ok => ok_json(
            r.steps
                .unwrap_or_default()
                .into_iter()
                .map(|st| LoginStep { id: st.id, reference: st.reference, age_secs: st.age_secs, expires_in_secs: st.expires_in_secs })
                .collect::<Vec<_>>(),
        ),
        Ok(r) => refusal(&r),
        Err(e) => unreachable(e),
    }
}

/// A step id as the broker issues it (a UUID); anything else is refused
/// before it is sent.
fn step_id(step: &str) -> Result<(), Response> {
    if step.len() == 36 && step.chars().all(|c| c.is_ascii_hexdigit() || c == '-') {
        Ok(())
    } else {
        Err(error(StatusCode::BAD_REQUEST, "bad_request", "not a step id"))
    }
}

async fn frame(State(s): State<Arc<BrokerRoutes>>, Path(step): Path<String>, Query(q): Query<FrameQuery>, req: Request) -> Response {
    if let Err(r) = allowed(&s, req.headers(), peer_of(&req)).await {
        return r;
    }
    if let Err(r) = step_id(&step) {
        return r;
    }
    match s.broker.send(&OutRequest::StepFrame { step: &step, after: q.after }).await {
        Ok(r) if r.ok => ok_json(LiveFrameResp {
            frame: r.frame.map(|f| LiveFrame { seq: f.seq, jpeg: f.jpeg, width: f.width, height: f.height }),
        }),
        Ok(r) => refusal(&r),
        Err(e) => unreachable(e),
    }
}

async fn input(State(s): State<Arc<BrokerRoutes>>, Path(step): Path<String>, req: Request) -> Response {
    if let Err(r) = allowed(&s, req.headers(), peer_of(&req)).await {
        return r;
    }
    if let Err(r) = step_id(&step) {
        return r;
    }
    let raw = match body(req).await {
        Ok(b) => b,
        Err(r) => return r,
    };
    // Keystrokes can be a code: a fixed message, never the body.
    let Ok(parsed) = serde_json::from_slice::<LiveInputReq>(&raw) else {
        return error(StatusCode::BAD_REQUEST, "bad_request", "not a list of input events");
    };
    drop(raw);
    let events: Vec<InputEvent> = parsed.events.into_iter().map(InputEvent::from).collect();
    if events.is_empty() || events.len() > proto::MAX_INPUT_EVENTS {
        return error(StatusCode::BAD_REQUEST, "bad_request", format!("send 1 to {} input events", proto::MAX_INPUT_EVENTS));
    }
    if let Some(why) = events.iter().find_map(|e| e.check().err()) {
        return error(StatusCode::BAD_REQUEST, "bad_request", why);
    }
    match s.broker.send(&OutRequest::StepInput { step: &step, events: &events }).await {
        Ok(r) if r.ok => ok_json(json!({ "ok": true })),
        Ok(r) => refusal(&r),
        Err(e) => unreachable(e),
    }
}

#[cfg(test)]
mod tests;
