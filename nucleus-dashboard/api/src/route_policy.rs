//! Every route of the dashboard has one of three classes (dashboard access,
//! ruled 2026-11-20), and the class decides the check that runs before the
//! handler:
//!
//! - [`Class::Act`]: the route changes state or returns secret material (the
//!   documents' files, the approvals' full request, the login broker's steps
//!   and frames, anything with a token, key or OTP secret). It needs this
//!   browser's short unlock (ADR-040 §6: a one-time code or a passkey,
//!   `[operator_auth] unlock_minutes`).
//! - [`Class::Read`]: every other route that returns private or operational
//!   content. Device mode needs the device cookie (`nucleus_core::operator_auth::device`,
//!   given with every unlock, lasting `device_days`) or the short unlock. The
//!   device cookie never allows an act.
//! - [`Class::Open`]: the gate's own routes, the health route and the static
//!   page. No check; each one states why.
//! - [`Class::Grant`]: a route whose path carries a grant ([`Grants`]) that a
//!   read route gave to a browser that passed the read check. The local
//!   pages' files (ADR-053) use it: a sandboxed frame has an opaque origin,
//!   so the browser sends its requests as cross-site and without the
//!   dashboard's cookies, and the read check cannot pass for them. Neither
//!   cookie replaces the grant.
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

use crate::handlers::operator_gate::{require, require_device, OperatorGate};

/// The check a route has.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Class {
    /// The short unlock of this browser.
    Act,
    /// Tailnet access, optionally with a device cookie or short unlock.
    Read,
    /// No check (the gate's own routes, health, the static page).
    Open,
    /// A grant in the path, given by a read route ([`Grants`]).
    Grant,
}

/// Grants for [`Class::Grant`] routes: an expiry and an HMAC-SHA256 over the
/// route's prefix, the grant's scope (one path segment, for the local pages
/// the slug) and the expiry, under a random key made when the process starts.
/// A restart of the dashboard ends every grant; the page asks for new ones
/// when it opens a local page.
pub struct Grants {
    key: ring::hmac::Key,
    lifetime_secs: u64,
}

impl Grants {
    /// Grants that last `lifetime`.
    pub fn new(lifetime: std::time::Duration) -> anyhow::Result<Grants> {
        let key = nucleus_core::operator_auth::random_hex(32)?;
        Ok(Grants { key: ring::hmac::Key::new(ring::hmac::HMAC_SHA256, key.as_bytes()), lifetime_secs: lifetime.as_secs() })
    }

    fn now() -> u64 {
        std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
    }

    fn message(prefix: &str, scope: &str, expiry: u64) -> String {
        format!("nucleus-route-grant\n{prefix}\n{scope}\n{expiry}")
    }

    /// A grant for `scope` under `prefix`, valid from now for the lifetime.
    pub fn issue(&self, prefix: &str, scope: &str) -> String {
        self.issue_at(prefix, scope, Self::now())
    }

    fn issue_at(&self, prefix: &str, scope: &str, now: u64) -> String {
        let expiry = now + self.lifetime_secs;
        let tag = ring::hmac::sign(&self.key, Self::message(prefix, scope, expiry).as_bytes());
        let hex: String = tag.as_ref().iter().map(|b| format!("{b:02x}")).collect();
        format!("{expiry}-{hex}")
    }

    /// Whether `grant` is a grant of this process for `scope` under
    /// `prefix` that has not expired.
    pub fn verify(&self, prefix: &str, scope: &str, grant: &str) -> bool {
        self.verify_at(prefix, scope, grant, Self::now())
    }

    fn verify_at(&self, prefix: &str, scope: &str, grant: &str, now: u64) -> bool {
        let Some((expiry, hex)) = grant.split_once('-') else { return false };
        let Ok(expiry) = expiry.parse::<u64>() else { return false };
        if expiry < now || expiry > now.saturating_add(self.lifetime_secs) || hex.len() != 64 {
            return false;
        }
        let Some(tag) = (0..hex.len())
            .step_by(2)
            .map(|i| hex.get(i..i + 2).and_then(|h| u8::from_str_radix(h, 16).ok()))
            .collect::<Option<Vec<u8>>>()
        else {
            return false;
        };
        ring::hmac::verify(&self.key, Self::message(prefix, scope, expiry).as_bytes(), &tag).is_ok()
    }
}

/// The layer of a [`Class::Grant`] route: the path parameters `scope` and
/// `grant` must hold a valid grant for this route's prefix. A refusal is 401
/// without `needs_confirmation` (an unlock does not help; the page that
/// opened the frame asks for a new grant).
async fn require_grant(
    axum::extract::State((grants, prefix)): axum::extract::State<(Arc<Grants>, &'static str)>,
    params: axum::extract::RawPathParams,
    req: axum::extract::Request,
    next: axum::middleware::Next,
) -> axum::response::Response {
    use axum::response::IntoResponse;
    let get = |name: &str| params.iter().find(|(k, _)| *k == name).map(|(_, v)| v.to_string());
    match (get("scope"), get("grant")) {
        (Some(scope), Some(grant)) if grants.verify(prefix, &scope, &grant) => next.run(req).await,
        _ => (
            axum::http::StatusCode::UNAUTHORIZED,
            axum::Json(serde_json::json!({
                "error": "this link has no valid grant (expired, from before a restart, or for another page); open the page again from the dashboard",
                "needs_confirmation": false,
            })),
        )
            .into_response(),
    }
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

    /// A route checked by a grant from `grants` ([`Class::Grant`]). `path`
    /// has the parameters `{scope}` (what the grant was issued for) and
    /// `{grant}`.
    pub fn grant<H, T>(self, method: Method, path: &str, grants: Arc<Grants>, h: H) -> Self
    where
        H: Handler<T, S>,
        T: 'static,
    {
        assert!(path.contains("{scope}") && path.contains("{grant}"), "a grant route names {{scope}} and {{grant}}: {path}");
        let layer = axum::middleware::from_fn_with_state((grants, self.prefix), require_grant);
        self.add(method, path, Class::Grant, "", on(method.filter(), h).route_layer(layer))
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
        record(Entry { path: format!("{}{path}/{{file}}", self.prefix), method: Method::Get, class: Class::Act, reason: "" });
        self.router = self.router.nest_service(path, tower::ServiceBuilder::new().layer(layer).service(svc));
        self
    }

    fn add(mut self, method: Method, path: &str, class: Class, reason: &'static str, mr: MethodRouter<S>) -> Self {
        let mr = match class {
            // ADR-049 S7: on a worker an act is refused (inner layer); the
            // class's unlock check runs first (the outer layer).
            Class::Act => mr
                .route_layer(axum::middleware::from_fn_with_state(self.gate.clone(), require)),
            Class::Read => mr.route_layer(axum::middleware::from_fn_with_state(self.gate.clone(), require_device)),
            // `Routes::grant` added the grant layer.
            Class::Open | Class::Grant => mr,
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

    /// A grant holds for its own prefix and scope until it expires, and for
    /// nothing else; another process's key does not make it.
    #[test]
    fn a_grant_is_bound_to_its_scope_prefix_key_and_time() {
        let g = Grants::new(std::time::Duration::from_secs(100)).unwrap();
        let now = 1_000_000;
        let grant = g.issue_at("/p", "alpha", now);
        assert!(g.verify_at("/p", "alpha", &grant, now));
        assert!(g.verify_at("/p", "alpha", &grant, now + 100));
        assert!(!g.verify_at("/p", "alpha", &grant, now + 101), "expired");
        assert!(!g.verify_at("/p", "beta", &grant, now), "another scope");
        assert!(!g.verify_at("/q", "alpha", &grant, now), "another prefix");
        let other = Grants::new(std::time::Duration::from_secs(100)).unwrap();
        assert!(!other.verify_at("/p", "alpha", &grant, now), "another key");
        // A changed expiry breaks the tag; an expiry beyond the lifetime is refused.
        let (_, tag) = grant.split_once('-').unwrap();
        assert!(!g.verify_at("/p", "alpha", &format!("{}-{tag}", now + 50), now));
        assert!(!g.verify_at("/p", "alpha", &g.issue_at("/p", "alpha", now + 10), now), "beyond the lifetime");
        for bad in ["", "x", "1-", "-ab", &format!("{}-zz", now + 10), &format!("{}-{}", now + 10, "é".repeat(32))] {
            assert!(!g.verify_at("/p", "alpha", bad, now), "{bad}");
        }
    }

    /// A grant route refuses a request without a valid grant (401, no
    /// unlock asked) and serves one with it.
    #[tokio::test]
    async fn a_grant_route_needs_its_grant() {
        let dir = tempfile::tempdir().unwrap();
        let gate = Arc::new(crate::handlers::operator_gate::locked_for_tests(dir.path()));
        let grants = Arc::new(Grants::new(std::time::Duration::from_secs(60)).unwrap());
        let app: Router = Router::new().nest(
            "/g",
            Routes::new("/g", gate).grant(Method::Get, "/{scope}/{grant}/{*path}", grants.clone(), || async { "file" }).finish(),
        );
        let get = |p: String| app.clone().oneshot(axum::http::Request::get(p).body(axum::body::Body::empty()).unwrap());
        let ok = grants.issue("/g", "a");
        assert_eq!(get(format!("/g/a/{ok}/index.html")).await.unwrap().status(), 200);
        let refused = get(format!("/g/b/{ok}/index.html")).await.unwrap();
        assert_eq!(refused.status(), 401);
        let body = axum::body::to_bytes(refused.into_body(), 1 << 16).await.unwrap();
        assert!(String::from_utf8_lossy(&body).contains("\"needs_confirmation\":false"));
        assert_eq!(get("/g/a/1-00/index.html".into()).await.unwrap().status(), 401);
        assert!(table().iter().any(|e| e.path == "/g/{scope}/{grant}/{*path}" && e.class == Class::Grant));
    }
}
