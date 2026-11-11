//! Broker routes of the dashboard (ADR-045 §4 and §6).
//!
//!   POST /broker/api/unlock            unlock the machine's broker
//!   POST /broker/api/live-view/input   input into the live login view
//!
//! Both are behind ADR-040 §6's operator confirmation: the dashboard's one
//! [`OperatorGate`], the same check as Allow/Deny on the approvals page and
//! the accept routes. Without a browser unlocked by a TOTP code the routes
//! answer 401 (locked) or 403 (no confirmation method set up, or a
//! cross-site request) and never reach the broker.
//!
//! Past the gate both answer 501: the broker accepts an unlock only from the
//! operator's own OS user on the machine (`nucleus broker unlock`), not from
//! the dashboard's workspace user, and the live login view is not built
//! (ADR-045 implementation notes, "Not built in this change").

use super::operator_gate::{GateError, OperatorGate};
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::routing::post;
use axum::{Json, Router};
use serde_json::{json, Value};
use std::sync::Arc;

pub fn router(gate: Arc<OperatorGate>) -> Router {
    Router::new()
        .route("/unlock", post(unlock))
        .route("/live-view/input", post(live_view_input))
        .with_state(gate)
}

fn confirmed(gate: &OperatorGate, headers: &HeaderMap) -> Result<(), (StatusCode, Json<Value>)> {
    gate.check(headers).map_err(|e| {
        let code = match e {
            GateError::Locked(_) => StatusCode::UNAUTHORIZED,
            GateError::Unavailable(_) | GateError::CrossSite(_) => StatusCode::FORBIDDEN,
        };
        (code, Json(json!({"error": "operator_confirmation_required", "message": e.to_string()})))
    })
}

async fn unlock(State(gate): State<Arc<OperatorGate>>, headers: HeaderMap) -> (StatusCode, Json<Value>) {
    if let Err(r) = confirmed(&gate, &headers) {
        return r;
    }
    (
        StatusCode::NOT_IMPLEMENTED,
        Json(json!({
            "error": "not_built",
            "message": "the broker accepts an unlock only from the operator's own account on this machine: run `nucleus broker unlock` there",
        })),
    )
}

async fn live_view_input(State(gate): State<Arc<OperatorGate>>, headers: HeaderMap) -> (StatusCode, Json<Value>) {
    if let Err(r) = confirmed(&gate, &headers) {
        return r;
    }
    (StatusCode::NOT_IMPLEMENTED, Json(json!({"error": "not_built", "message": "the live login view is not built"})))
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Body;
    use axum::http::{header, Request};
    use tower::ServiceExt;

    async fn post(app: &Router, path: &str, headers: &[(&str, &str)]) -> StatusCode {
        let mut req = Request::post(path);
        for (k, v) in headers {
            req = req.header(*k, *v);
        }
        app.clone().oneshot(req.body(Body::from("{}")).unwrap()).await.unwrap().status()
    }

    /// The production default: no confirmation method set up. Every request
    /// is refused, a forged cookie included.
    #[tokio::test]
    async fn both_routes_refuse_without_the_operator_confirmation() {
        let app = router(Arc::new(OperatorGate::new(Default::default())));
        for path in ["/unlock", "/live-view/input"] {
            assert_eq!(post(&app, path, &[]).await, StatusCode::FORBIDDEN, "{path}");
            assert_eq!(
                post(&app, path, &[(header::COOKIE.as_str(), "nucleus_operator_unlock=forged")]).await,
                StatusCode::FORBIDDEN,
                "{path}"
            );
        }
    }

    /// An unlocked browser passes the gate and reaches the route; a
    /// cross-site request does not, whatever its cookie.
    #[tokio::test]
    async fn an_unlocked_browser_passes_the_gate_and_cross_site_is_refused() {
        let app = router(Arc::new(OperatorGate::open_for_tests()));
        for path in ["/unlock", "/live-view/input"] {
            assert_eq!(post(&app, path, &[]).await, StatusCode::NOT_IMPLEMENTED, "{path}");
            assert_eq!(post(&app, path, &[("sec-fetch-site", "cross-site")]).await, StatusCode::FORBIDDEN, "{path}");
        }
    }
}
