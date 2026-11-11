//! Broker routes of the dashboard (ADR-045 §4 and §6).
//!
//!   POST /broker/api/unlock            unlock the machine's broker
//!   POST /broker/api/live-view/input   input into the live login view
//!
//! Both are behind the ADR-040 §6 operator confirmation
//! ([`nucleus_core::operator_confirmation`]). That check refuses every
//! request until ADR-040 is built, so these routes answer 403 and never
//! reach the broker. The operator unlocks from a terminal on the machine
//! (`nucleus broker unlock`).

use axum::Json;
use axum::Router;
use axum::http::{HeaderMap, StatusCode, header};
use axum::routing::post;
use nucleus_core::operator_confirmation::{ConfirmedRoute, require_operator_confirmation};
use serde_json::{Value, json};

pub fn router() -> Router {
    Router::new()
        .route("/unlock", post(unlock))
        .route("/live-view/input", post(live_view_input))
}

fn confirmed(route: ConfirmedRoute, headers: &HeaderMap) -> Result<(), (StatusCode, Json<Value>)> {
    let cookie = headers.get(header::COOKIE).and_then(|v| v.to_str().ok());
    require_operator_confirmation(route, cookie).map_err(|e| {
        (StatusCode::FORBIDDEN, Json(json!({"error": "operator_confirmation_required", "message": e.to_string()})))
    })
}

async fn unlock(headers: HeaderMap) -> (StatusCode, Json<Value>) {
    if let Err(r) = confirmed(ConfirmedRoute::BrokerUnlock, &headers) {
        return r;
    }
    // Reached only once ADR-040 is built; the unlock path from the
    // dashboard to the broker is part of that change.
    (StatusCode::NOT_IMPLEMENTED, Json(json!({"error": "not_built"})))
}

async fn live_view_input(headers: HeaderMap) -> (StatusCode, Json<Value>) {
    if let Err(r) = confirmed(ConfirmedRoute::LiveLoginInput, &headers) {
        return r;
    }
    (StatusCode::NOT_IMPLEMENTED, Json(json!({"error": "not_built"})))
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Body;
    use axum::http::Request;
    use tower::ServiceExt;

    #[tokio::test]
    async fn both_routes_refuse_without_the_confirmation() {
        for path in ["/unlock", "/live-view/input"] {
            for cookie in [None, Some("nucleus_confirm=forged")] {
                let mut req = Request::post(path);
                if let Some(c) = cookie {
                    req = req.header(header::COOKIE, c);
                }
                let resp = router().oneshot(req.body(Body::from("{}")).unwrap()).await.unwrap();
                assert_eq!(resp.status(), StatusCode::FORBIDDEN, "{path}");
            }
        }
    }
}
