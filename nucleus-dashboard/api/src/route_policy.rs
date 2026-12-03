//! Every route of the dashboard has one of three classes (dashboard access,
//! ruled 2026-11-20), and the class decides the check that runs before the
//! handler:
//!
//! - [`Class::Act`]: the route changes state or returns secret material (the
//!   documents' files, the approvals' full request, the login broker's steps
//!   and frames, anything with a token, key or OTP secret). It needs this
//!   browser's short unlock (ADR-040 §6: a one-time code or a passkey,
//!   `[approvals.dashboard] unlock_minutes`).
//! - [`Class::Read`]: every other route that returns private or operational
//!   content. Device mode needs the device cookie (`nucleus_core::approvals::device`,
//!   given with every unlock, lasting `device_days`) or the short unlock. The
//!   device cookie never allows an act.
//! - [`Class::Open`]: the gate's own routes, the health route and the static
//!   page. No check; each one states why.
//!
//! Axum 0.8 has no public way to list the routes of a built router, so the
//! list is not read from the router. Instead every route is added through
//! [`Routes`], which adds the class's layer and records the route in one
//! table ([`table`]). `tests/route_classes.rs` builds the whole app on a
//! test workspace and requests every recorded route without a cookie and
//! with only the device cookie; `tests/route_checks.rs` fails for a route
//! added to a router in any other way.

use std::collections::BTreeSet;
use std::sync::{Arc, Mutex};

use axum::handler::Handler;
use axum::routing::{on, MethodFilter, MethodRouter};
use axum::Router;

use crate::handlers::operator_gate::{primary_only, require, require_device, OperatorGate};

/// The check a route has.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Class {
    /// The short unlock of this browser.
    Act,
    /// Tailnet access, optionally with a device cookie or short unlock.
    Read,
    /// No check (the gate's own routes, health, the static page).
    Open,
}

/// The method of a route.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Method {
    Get,
    Post,
    Delete,
}

impl Method {
    pub fn as_str(self) -> &'static str {
        match self {
            Method::Get => "GET",
            Method::Post => "POST",
            Method::Delete => "DELETE",
        }
    }

    fn filter(self) -> MethodFilter {
        match self {
            Method::Get => MethodFilter::GET,
            Method::Post => MethodFilter::POST,
            Method::Delete => MethodFilter::DELETE,
        }
    }
}

/// One route in the table: its full path (with the mount prefix), method,
/// class and, for an open route, why it is open.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct Entry {
    pub path: String,
    pub method: Method,
    pub class: Class,
    pub reason: &'static str,
}

static TABLE: Mutex<BTreeSet<Entry>> = Mutex::new(BTreeSet::new());

fn record(e: Entry) {
    TABLE.lock().unwrap_or_else(|p| p.into_inner()).insert(e);
}

/// Every route added so far through [`Routes`] in this process (each once).
pub fn table() -> Vec<Entry> {
    TABLE.lock().unwrap_or_else(|p| p.into_inner()).iter().cloned().collect()
}

/// Record a route served outside a router's routes (the static page and its
/// fallback): always [`Class::Open`].
pub fn record_static(path: &str, reason: &'static str) {
    record(Entry { path: path.to_string(), method: Method::Get, class: Class::Open, reason });
}

/// A router whose every route has a class.
pub struct Routes<S> {
    prefix: &'static str,
    gate: Arc<OperatorGate>,
    router: Router<S>,
}

impl<S: Clone + Send + Sync + 'static> Routes<S> {
    /// Routes mounted at `prefix` (the path the caller nests them at),
    /// checked by `gate`.
    pub fn new(prefix: &'static str, gate: Arc<OperatorGate>) -> Routes<S> {
        Routes { prefix, gate, router: Router::new() }
    }

    /// A route that changes state or returns secret material.
    pub fn act<H, T>(self, method: Method, path: &str, h: H) -> Self
    where
        H: Handler<T, S>,
        T: 'static,
    {
        self.add(method, path, Class::Act, "", on(method.filter(), h))
    }

    /// An unlocked action whose handler forwards writes on a worker.
    pub fn forwarded_act<H, T>(mut self, method: Method, path: &str, h: H) -> Self
    where
        H: Handler<T, S>,
        T: 'static,
    {
        let handler = on(method.filter(), h)
            .route_layer(axum::middleware::from_fn_with_state(self.gate.clone(), require));
        record(Entry { path: format!("{}{path}", self.prefix), method, class: Class::Act, reason: "" });
        self.router = self.router.route(path, handler);
        self
    }

    /// A route that returns private or operational content.
    pub fn read<H, T>(self, method: Method, path: &str, h: H) -> Self
    where
        H: Handler<T, S>,
        T: 'static,
    {
        self.add(method, path, Class::Read, "", on(method.filter(), h))
    }

    /// A route with no check, and why.
    pub fn open<H, T>(self, method: Method, path: &str, reason: &'static str, h: H) -> Self
    where
        H: Handler<T, S>,
        T: 'static,
    {
        self.add(method, path, Class::Open, reason, on(method.filter(), h))
    }

    /// A service under `path` (every path below it, GET) that returns secret
    /// material: the documents' files.
    pub fn act_service<T>(mut self, path: &str, svc: T) -> Self
    where
        T: tower::Service<axum::extract::Request, Error = std::convert::Infallible> + Clone + Send + Sync + 'static,
        T::Response: axum::response::IntoResponse,
        T::Future: Send + 'static,
    {
        let layer = axum::middleware::from_fn_with_state(self.gate.clone(), require);
        let worker = axum::middleware::from_fn_with_state(self.gate.clone(), primary_only);
        record(Entry { path: format!("{}{path}/{{file}}", self.prefix), method: Method::Get, class: Class::Act, reason: "" });
        self.router = self.router.nest_service(path, tower::ServiceBuilder::new().layer(layer).layer(worker).service(svc));
        self
    }

    fn add(mut self, method: Method, path: &str, class: Class, reason: &'static str, mr: MethodRouter<S>) -> Self {
        let mr = match class {
            // ADR-049 S7: on a worker an act is refused (inner layer); the
            // class's unlock check runs first (the outer layer).
            Class::Act => mr
                .route_layer(axum::middleware::from_fn_with_state(self.gate.clone(), primary_only))
                .route_layer(axum::middleware::from_fn_with_state(self.gate.clone(), require)),
            Class::Read => mr.route_layer(axum::middleware::from_fn_with_state(self.gate.clone(), require_device)),
            Class::Open => mr,
        };
        record(Entry { path: format!("{}{path}", self.prefix), method, class, reason });
        self.router = self.router.route(path, mr);
        self
    }

    /// A static JSON response for unmatched paths under this router.
    pub fn finish_with_not_found(self, message: &'static str) -> Router<S> {
        self.router.fallback(move || async move {
            (axum::http::StatusCode::NOT_FOUND, axum::Json(serde_json::json!({ "error": message })))
        })
    }

    /// The router (to give its state and nest at the prefix).
    pub fn finish(self) -> Router<S> {
        self.router
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tower::ServiceExt;

    /// One path with an act method and a read method: each method keeps its
    /// own class's layer.
    #[tokio::test]
    async fn each_method_keeps_its_class() {
        let dir = tempfile::tempdir().unwrap();
        let gate = Arc::new(crate::handlers::operator_gate::locked_for_tests(dir.path()));
        let app: Router = Routes::new("/t", gate)
            .act(Method::Post, "/x", || async { "posted" })
            .read(Method::Get, "/x", || async { "read" })
            .open(Method::Get, "/o", "test", || async { "open" })
            .finish();
        let req = |m: &str, p: &str| axum::http::Request::builder().method(m).uri(p).body(axum::body::Body::empty()).unwrap();
        assert_eq!(app.clone().oneshot(req("POST", "/x")).await.unwrap().status(), 401);
        assert_eq!(app.clone().oneshot(req("GET", "/x")).await.unwrap().status(), 200);
        assert_eq!(app.oneshot(req("GET", "/o")).await.unwrap().status(), 200);
        let t = table();
        assert!(t.iter().any(|e| e.path == "/t/x" && e.method == Method::Post && e.class == Class::Act));
        assert!(t.iter().any(|e| e.path == "/t/x" && e.method == Method::Get && e.class == Class::Read));
    }
}
