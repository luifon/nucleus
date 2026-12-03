use super::*;
use axum::body::Body;
use axum::http::Request;
use nucleus_core::approvals::{hook::CallerContext, ActionIdentity, ActionKind, Delivery, Outcome, Route};
use nucleus_core::config::ApprovalsDashboardConfig;
use tower::ServiceExt;

const PASSKEY_ORIGIN: &str = "https://dash.example.test";
const PASSKEY_RP: &str = "dash.example.test";

struct Fixture {
    _tmp: tempfile::TempDir,
    ws: PathBuf,
    secret_file: PathBuf,
}

impl Fixture {
    fn new() -> Fixture {
        // Never the operator's real approvals key.
        nucleus_core::approvals::seal::use_key_for_tests(b"dashboard test key, never used outside tests");
        let tmp = tempfile::tempdir().unwrap();
        let ws = tmp.path().join("ws");
        std::fs::create_dir_all(ws.join("memory")).unwrap();
        let secret_file = tmp.path().join("secret/operator-totp");
        Fixture { _tmp: tmp, ws, secret_file }
    }

    fn dashboard_cfg(&self, confirmation: &str, minutes: u32) -> ApprovalsDashboardConfig {
        ApprovalsDashboardConfig {
            reads: nucleus_core::config::DashboardReads::Device,
            device_days: 30,
            confirmation: confirmation.into(),
            unlock_minutes: minutes,
            totp_secret_file: self.secret_file.to_string_lossy().to_string(),
            secure_cookie: false,
            // Never the operator's real passkey store.
            passkey_file: self.passkey_file().to_string_lossy().to_string(),
            passkey_origin: PASSKEY_ORIGIN.into(),
            passkey_rp_id: PASSKEY_RP.into(),
        }
    }

    fn passkey_file(&self) -> PathBuf {
        self.secret_file.with_file_name("operator-passkeys")
    }

    fn app(&self, dash: ApprovalsDashboardConfig) -> (Router, Arc<OperatorGate>) {
        self.app_with(dash.clone(), OperatorGate::new(dash))
    }

    /// A device that holds its device cookie (every read passes) and no
    /// unlock.
    fn app_device(&self, dash: ApprovalsDashboardConfig) -> (Router, Arc<OperatorGate>) {
        self.app_with(dash.clone(), OperatorGate::new(dash).with_device_for_tests())
    }

    fn app_with(&self, dash: ApprovalsDashboardConfig, gate: OperatorGate) -> (Router, Arc<OperatorGate>) {
        let gate = Arc::new(gate);
        let cfg = ApprovalsConfig { dashboard: dash, ..Default::default() };
        (router(Arc::new(ApprovalsState { workspace_root: self.ws.clone(), cfg, gate: gate.clone() })), gate)
    }

    async fn request(&self, command: &str) -> i64 {
        let id = ActionIdentity {
            kind: ActionKind::GitPush,
            tool: "Bash".into(),
            input: serde_json::json!({ "command": command }),
            destinations: vec!["remote origin".into()],
            payload: vec![],
            cwd: "/w".into(),
            session_id: "s".into(),
            agent: "tasks".into(),
            site: None,
            fields_hash: None,
            notes: vec![],
            automation: None,
        };
        let ctx = CallerContext { route: Route::Background, agent: "tasks".into(), delivery: Delivery::None, operator: false, automation: None, tree_session: None, terminal: false };
        match nucleus_core::approvals::hook::submit(&self.ws, &ApprovalsConfig::default(), &id, None, None, &ctx).await.unwrap() {
            Outcome::Pending { request, .. } => request,
            o => panic!("{o:?}"),
        }
    }
}

struct Resp {
    status: StatusCode,
    json: serde_json::Value,
    set_cookie: Option<String>,
    /// Every `Set-Cookie` value.
    set_cookies: Vec<String>,
}

async fn call(app: &Router, method: &str, path: &str, body: Option<serde_json::Value>, cookie: Option<&str>, site: &str) -> Resp {
    call_with(app, method, path, body, cookie, &[("sec-fetch-site", site)]).await
}

async fn call_with(
    app: &Router,
    method: &str,
    path: &str,
    body: Option<serde_json::Value>,
    cookie: Option<&str>,
    headers: &[(&str, &str)],
) -> Resp {
    let mut req = Request::builder().method(method).uri(path);
    for (k, v) in headers {
        req = req.header(*k, *v);
    }
    if body.is_some() {
        req = req.header("content-type", "application/json");
    }
    if let Some(c) = cookie {
        req = req.header("cookie", c);
    }
    let req = req.body(body.map(|b| Body::from(b.to_string())).unwrap_or_else(Body::empty)).unwrap();
    let resp = app.clone().oneshot(req).await.unwrap();
    let status = resp.status();
    let set_cookie = resp.headers().get("set-cookie").map(|v| v.to_str().unwrap().to_string());
    let set_cookies = resp.headers().get_all("set-cookie").iter().map(|v| v.to_str().unwrap().to_string()).collect();
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX).await.unwrap();
    Resp { status, json: serde_json::from_slice(&bytes).unwrap_or(serde_json::Value::Null), set_cookie, set_cookies }
}

fn code_now(secret_file: &std::path::Path) -> String {
    let secret = nucleus_core::approvals::totp::read_secret(secret_file).unwrap();
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs();
    format!("{:06}", nucleus_core::approvals::totp::code_at(&secret, now / 30, 6))
}

fn cookie_pair(set_cookie: &str) -> String {
    set_cookie.split(';').next().unwrap().to_string()
}

#[tokio::test]
async fn reading_needs_the_device_cookie_and_lists_open_requests() {
    let f = Fixture::new();
    // No device cookie: the list is refused (dashboard access, ruled
    // 2026-11-20).
    let (app, _) = f.app(f.dashboard_cfg("none", 15));
    let r = call(&app, "GET", "/list", None, None, "same-origin").await;
    assert_eq!((r.status, r.json["needs_confirmation"].clone()), (StatusCode::FORBIDDEN, serde_json::json!(true)));
    let (app, _) = f.app_device(f.dashboard_cfg("none", 15));
    let r = call(&app, "GET", "/list", None, None, "same-origin").await;
    assert_eq!((r.status, r.json["open"].clone()), (StatusCode::OK, serde_json::json!(0)));
    let n = f.request("git push").await;
    let r = call(&app, "GET", "/list", None, None, "same-origin").await;
    assert_eq!(r.json["requests"][0]["id"], n);
    let r = call(&app, "GET", &format!("/detail?id={n}"), None, None, "same-origin").await;
    assert_eq!(r.json["request"]["what"], "run git push");
    // Review M7: without the unlock the contents are hidden.
    assert_eq!(r.json["redacted"], true);
    assert_eq!(r.json["request"]["identity_json"], "");
    assert_eq!(r.json["request"]["cwd"], "");
    let l = call(&app, "GET", "/list", None, None, "same-origin").await;
    assert_eq!((l.json["redacted"].clone(), l.json["requests"][0]["identity_json"].clone()), (serde_json::json!(true), serde_json::json!("")));
}

#[tokio::test]
async fn without_a_confirmation_method_every_decision_is_refused() {
    let f = Fixture::new();
    let (app, _) = f.app_device(f.dashboard_cfg("none", 15));
    let n = f.request("git push").await;
    let hash = call(&app, "GET", &format!("/detail?id={n}"), None, None, "same-origin").await.json["request"]["action_hash"].clone();
    let r = call(&app, "POST", "/decide", Some(serde_json::json!({"id": n, "allow": true, "action_hash": hash})), None, "same-origin").await;
    assert_eq!(r.status, StatusCode::FORBIDDEN, "{}", r.json);
    assert_eq!(r.json["needs_confirmation"], true);
    // Passkeys configured but none registered: also closed.
    let (app, _) = f.app(f.dashboard_cfg("passkey", 15));
    let r = call(&app, "POST", "/decide", Some(serde_json::json!({"id": n, "allow": true, "action_hash": hash})), None, "same-origin").await;
    assert_eq!(r.status, StatusCode::FORBIDDEN);
    let st = call(&app, "GET", "/unlock", None, None, "same-origin").await;
    assert_eq!((st.json["unlocked"].clone(), st.json["method"].clone()), (serde_json::json!(false), serde_json::Value::Null));
}

#[tokio::test]
async fn a_totp_code_unlocks_this_browser_for_the_configured_time() {
    let f = Fixture::new();
    nucleus_core::approvals::totp::write_new_secret(&f.secret_file, false).unwrap();
    let (app, gate) = f.app(f.dashboard_cfg("totp", 15));
    let n = f.request("git push").await;
    // No cookie: the request cannot be read, a decision is refused and asks
    // for a confirmation.
    assert_eq!(call(&app, "GET", &format!("/detail?id={n}"), None, None, "same-origin").await.status, StatusCode::UNAUTHORIZED);
    let r = call(&app, "POST", "/decide", Some(serde_json::json!({"id": n, "allow": true, "action_hash": "0".repeat(64)})), None, "same-origin").await;
    assert_eq!((r.status, r.json["needs_confirmation"].clone()), (StatusCode::UNAUTHORIZED, serde_json::json!(true)));
    // A wrong code, then a cross-site unlock: refused.
    assert_eq!(call(&app, "POST", "/unlock", Some(serde_json::json!({"code": "000000x"})), None, "same-origin").await.status, StatusCode::UNAUTHORIZED);
    let code = code_now(&f.secret_file);
    assert_eq!(call(&app, "POST", "/unlock", Some(serde_json::json!({"code": code})), None, "cross-site").await.status, StatusCode::FORBIDDEN);
    // The right code: an HttpOnly, same-site cookie for 15 minutes.
    let r = call(&app, "POST", "/unlock", Some(serde_json::json!({"code": code})), None, "same-origin").await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.json);
    let set = r.set_cookie.unwrap();
    assert!(set.contains("HttpOnly") && set.contains("SameSite=Strict") && set.contains("Max-Age=900"), "{set}");
    let cookie = cookie_pair(&set);
    let hash = call(&app, "GET", &format!("/detail?id={n}"), None, Some(&cookie), "same-origin").await.json["request"]["action_hash"].clone();
    let body = serde_json::json!({"id": n, "allow": true, "action_hash": hash});
    // The same code again does not unlock another browser.
    assert_eq!(call(&app, "POST", "/unlock", Some(serde_json::json!({"code": code})), None, "same-origin").await.status, StatusCode::UNAUTHORIZED);
    // A forged cookie, and the real one from another site: refused.
    assert_eq!(call(&app, "POST", "/decide", Some(body.clone()), Some("nucleus_operator_unlock=abc"), "same-origin").await.status, StatusCode::UNAUTHORIZED);
    assert_eq!(call(&app, "POST", "/decide", Some(body.clone()), Some(&cookie), "cross-site").await.status, StatusCode::FORBIDDEN);
    // With the cookie: the decision runs, bound to the hash shown.
    let wrong = serde_json::json!({"id": n, "allow": true, "action_hash": "0".repeat(64)});
    assert_eq!(call(&app, "POST", "/decide", Some(wrong), Some(&cookie), "same-origin").await.status, StatusCode::CONFLICT);
    let r = call(&app, "POST", "/decide", Some(body.clone()), Some(&cookie), "same-origin").await;
    assert_eq!((r.status, r.json["state"].clone()), (StatusCode::OK, serde_json::json!("granted")), "{}", r.json);
    // After the unlock time the cookie no longer passes.
    let m = f.request("git push other").await;
    let hash2 = call(&app, "GET", &format!("/detail?id={m}"), None, Some(&cookie), "same-origin").await.json["request"]["action_hash"].clone();
    gate.expire_all_for_tests();
    let r = call(&app, "POST", "/decide", Some(serde_json::json!({"id": m, "allow": false, "action_hash": hash2})), Some(&cookie), "same-origin").await;
    assert_eq!(r.status, StatusCode::UNAUTHORIZED);
}

/// Dashboard access (ruled 2026-11-20): an unlock also gives the device
/// cookie (HttpOnly, SameSite strict, `device_days`); it reads but never
/// acts, it is bound to this instance, and locking all devices voids it.
#[tokio::test]
async fn an_unlock_gives_a_device_cookie_that_reads_and_never_acts() {
    let f = Fixture::new();
    nucleus_core::approvals::totp::write_new_secret(&f.secret_file, false).unwrap();
    let mut dash = f.dashboard_cfg("totp", 15);
    dash.device_days = 30;
    let (app, _) = f.app(dash.clone());
    let n = f.request("git push").await;
    let r = call(&app, "POST", "/unlock", Some(serde_json::json!({"code": code_now(&f.secret_file)})), None, "same-origin").await;
    assert_eq!(r.status, StatusCode::OK);
    let device_set = r.set_cookies.iter().find(|c| c.starts_with("nucleus_device=")).expect("a device cookie").clone();
    assert!(
        device_set.contains("HttpOnly") && device_set.contains("SameSite=Strict") && device_set.contains(&format!("Max-Age={}", 30 * 86_400)),
        "{device_set}"
    );
    let unlock = cookie_pair(r.set_cookie.as_ref().unwrap());
    assert!(unlock.starts_with("nucleus_operator_unlock="));
    let device = cookie_pair(&device_set);
    // Reads with the device cookie alone; the request stays redacted.
    let d = call(&app, "GET", &format!("/detail?id={n}"), None, Some(&device), "same-origin").await;
    assert_eq!((d.status, d.json["redacted"].clone()), (StatusCode::OK, serde_json::json!(true)));
    let hash = d.json["request"]["action_hash"].clone();
    // Never acts.
    let body = serde_json::json!({"id": n, "allow": true, "action_hash": hash});
    let r = call(&app, "POST", "/decide", Some(body.clone()), Some(&device), "same-origin").await;
    assert_eq!((r.status, r.json["needs_confirmation"].clone()), (StatusCode::UNAUTHORIZED, serde_json::json!(true)));
    // Another instance (another workspace with the same key) refuses it.
    let other = Arc::new(OperatorGate::new(dash.clone()).with_workspace(f.ws.join("other")));
    let mut h = axum::http::HeaderMap::new();
    h.insert("cookie", device.parse().unwrap());
    assert!(other.check_device(&h).is_err(), "bound to its instance");
    // Lock all devices (an act): the device cookie no longer reads.
    let r = call(&app, "POST", "/lock-devices", None, Some(&format!("{unlock}; {device}")), "same-origin").await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.json);
    assert!(r.set_cookies.iter().any(|c| c.starts_with("nucleus_device=;")), "{:?}", r.set_cookies);
    assert_eq!(call(&app, "GET", "/list", None, Some(&device), "same-origin").await.status, StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn the_unlock_time_is_the_configured_value() {
    let f = Fixture::new();
    nucleus_core::approvals::totp::write_new_secret(&f.secret_file, false).unwrap();
    let (app, _) = f.app(f.dashboard_cfg("totp", 3));
    let r = call(&app, "POST", "/unlock", Some(serde_json::json!({"code": code_now(&f.secret_file)})), None, "same-origin").await;
    assert!(r.set_cookie.unwrap().contains("Max-Age=180"));
    assert_eq!(r.json["remaining_secs"], 180);
}

#[tokio::test]
async fn an_unlocked_browser_reads_the_full_request() {
    let f = Fixture::new();
    nucleus_core::approvals::totp::write_new_secret(&f.secret_file, false).unwrap();
    let (app, _) = f.app(f.dashboard_cfg("totp", 15));
    let n = f.request("git push origin main").await;
    let r = call(&app, "POST", "/unlock", Some(serde_json::json!({"code": code_now(&f.secret_file)})), None, "same-origin").await;
    let cookie = cookie_pair(&r.set_cookie.unwrap());
    let d = call(&app, "GET", &format!("/detail?id={n}"), None, Some(&cookie), "same-origin").await;
    assert_eq!(d.json["redacted"], false);
    assert!(d.json["request"]["identity_json"].as_str().unwrap().contains("git push origin main"));
}

#[tokio::test]
async fn an_origin_of_another_host_is_refused_and_lock_is_same_site_only() {
    // Review T6 (the Origin branch) and L1.
    let f = Fixture::new();
    nucleus_core::approvals::totp::write_new_secret(&f.secret_file, false).unwrap();
    let (app, _) = f.app(f.dashboard_cfg("totp", 15));
    let code = code_now(&f.secret_file);
    let r = call_with(
        &app,
        "POST",
        "/unlock",
        Some(serde_json::json!({"code": code})),
        None,
        &[("origin", "https://evil.example.invalid"), ("host", "dash.example.invalid")],
    )
    .await;
    assert_eq!(r.status, StatusCode::FORBIDDEN, "{}", r.json);
    let r = call(&app, "POST", "/lock", None, None, "cross-site").await;
    assert_eq!(r.status, StatusCode::FORBIDDEN);
    let r = call_with(&app, "POST", "/lock", None, None, &[("origin", "https://evil.example.invalid"), ("host", "dash.example.invalid")]).await;
    assert_eq!(r.status, StatusCode::FORBIDDEN);
    assert_eq!(call(&app, "POST", "/lock", None, None, "same-origin").await.status, StatusCode::OK);
}

#[tokio::test]
async fn wrong_codes_lock_out_with_growing_delays_and_the_right_code_waits() {
    // Review M6 and T6 (the lockout).
    let f = Fixture::new();
    nucleus_core::approvals::totp::write_new_secret(&f.secret_file, false).unwrap();
    let (app, _) = f.app(f.dashboard_cfg("totp", 15));
    for _ in 0..nucleus_core::approvals::totp::MAX_FAILURES {
        let r = call(&app, "POST", "/unlock", Some(serde_json::json!({"code": "123456x"})), None, "same-origin").await;
        assert_eq!(r.status, StatusCode::UNAUTHORIZED);
    }
    // Locked: even the right code is not checked now.
    let r = call(&app, "POST", "/unlock", Some(serde_json::json!({"code": code_now(&f.secret_file)})), None, "same-origin").await;
    assert_eq!(r.status, StatusCode::UNAUTHORIZED);
    assert!(r.json["error"].as_str().unwrap().contains("locked"), "{}", r.json);
    // The state is shared with the terminal and persists (a file next to
    // the secret), so a dashboard restart does not reset it.
    let state = nucleus_core::approvals::totp::sidecar(&f.secret_file, "state");
    let st: nucleus_core::approvals::totp::CheckState = serde_json::from_str(&std::fs::read_to_string(state).unwrap()).unwrap();
    assert_eq!(st.lockouts, 1);
    assert!(st.locked_until.is_some());
    // The terminal clears it.
    nucleus_core::approvals::totp::clear_lock(&f.secret_file).unwrap();
}

// ── passkeys (ADR-040 §6) ───────────────────────────────────────────────

use nucleus_core::approvals::passkey::{self, soft::{Alg, SoftAuthenticator}};

fn unix_now() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs()
}

/// The ceremony cookie an options response set (review M1).
fn ceremony(r: &Resp) -> String {
    let set = r.set_cookie.as_deref().expect("the options set the ceremony cookie");
    assert!(set.starts_with(super::super::operator_gate::CEREMONY_COOKIE), "{set}");
    assert!(set.contains("HttpOnly") && set.contains("SameSite=Strict") && set.contains("Path=/approvals/api/passkey"), "{set}");
    cookie_pair(set)
}

impl Fixture {
    /// The TOTP secret passkeys need (review H1).
    fn totp(&self) {
        nucleus_core::approvals::totp::write_new_secret(&self.secret_file, false).unwrap();
    }

    /// The terminal's `passkey-enroll`, then the page's registration with a
    /// software authenticator.
    async fn register_passkey(&self, app: &Router, a: &mut SoftAuthenticator) -> Resp {
        let code = passkey::start_enrollment(&passkey::Store::new(self.passkey_file()), unix_now()).unwrap();
        let opts = call(app, "POST", "/passkey/register/options", Some(serde_json::json!({"code": code})), None, "same-origin").await;
        assert_eq!(opts.status, StatusCode::OK, "{}", opts.json);
        let c = ceremony(&opts);
        let cred = a.register(PASSKEY_ORIGIN, &opts.json);
        call(
            app,
            "POST",
            "/passkey/register",
            Some(serde_json::json!({"code": code, "label": "laptop", "credential": cred})),
            Some(&c),
            "same-origin",
        )
        .await
    }

    async fn passkey_unlock(&self, app: &Router, a: &mut SoftAuthenticator) -> Resp {
        let opts = call(app, "POST", "/passkey/options", None, None, "same-origin").await;
        assert_eq!(opts.status, StatusCode::OK, "{}", opts.json);
        let c = ceremony(&opts);
        let assertion = a.assert(PASSKEY_ORIGIN, &opts.json);
        call(app, "POST", "/passkey/unlock", Some(serde_json::to_value(&assertion).unwrap()), Some(&c), "same-origin").await
    }
}

#[tokio::test]
async fn a_passkey_unlocks_this_browser_like_a_code_and_totp_stays() {
    let f = Fixture::new();
    nucleus_core::approvals::totp::write_new_secret(&f.secret_file, false).unwrap();
    let (app, gate) = f.app(f.dashboard_cfg("totp,passkey", 15));
    // Before a registration: TOTP works, a passkey can be registered.
    let st = call(&app, "GET", "/unlock", None, None, "same-origin").await;
    assert_eq!(st.json["methods"], serde_json::json!(["totp"]));
    assert_eq!(st.json["passkey_registration"], true);
    assert_eq!(call(&app, "POST", "/passkey/options", None, None, "same-origin").await.status, StatusCode::FORBIDDEN);

    let mut a = SoftAuthenticator::new(Alg::Es256, PASSKEY_RP);
    let r = f.register_passkey(&app, &mut a).await;
    assert_eq!((r.status, r.json["label"].clone()), (StatusCode::OK, serde_json::json!("laptop")), "{}", r.json);
    assert!(r.set_cookie.is_none(), "registering does not unlock");
    let st = call(&app, "GET", "/unlock", None, None, "same-origin").await;
    assert_eq!(st.json["methods"], serde_json::json!(["totp", "passkey"]));

    let n = f.request("git push").await;
    let dummy = serde_json::json!({"id": n, "allow": true, "action_hash": "0".repeat(64)});
    assert_eq!(call(&app, "POST", "/decide", Some(dummy), None, "same-origin").await.status, StatusCode::UNAUTHORIZED);

    // The passkey: the same HttpOnly, same-site cookie for 15 minutes.
    let r = f.passkey_unlock(&app, &mut a).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.json);
    let set = r.set_cookie.unwrap();
    assert!(set.contains("HttpOnly") && set.contains("SameSite=Strict") && set.contains("Max-Age=900"), "{set}");
    assert_eq!(r.json["remaining_secs"], 900);
    let cookie = cookie_pair(&set);
    let hash = call(&app, "GET", &format!("/detail?id={n}"), None, Some(&cookie), "same-origin").await.json["request"]["action_hash"].clone();
    let body = serde_json::json!({"id": n, "allow": true, "action_hash": hash});
    let r = call(&app, "POST", "/decide", Some(body), Some(&cookie), "same-origin").await;
    assert_eq!((r.status, r.json["state"].clone()), (StatusCode::OK, serde_json::json!("granted")), "{}", r.json);
    let m = f.request("git push other").await;
    let hash2 = call(&app, "GET", &format!("/detail?id={m}"), None, Some(&cookie), "same-origin").await.json["request"]["action_hash"].clone();
    gate.expire_all_for_tests();
    let body2 = serde_json::json!({"id": m, "allow": false, "action_hash": hash2});
    assert_eq!(call(&app, "POST", "/decide", Some(body2.clone()), Some(&cookie), "same-origin").await.status, StatusCode::UNAUTHORIZED);

    // TOTP still unlocks next to the passkey.
    let r = call(&app, "POST", "/unlock", Some(serde_json::json!({"code": code_now(&f.secret_file)})), None, "same-origin").await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.json);
    let cookie = cookie_pair(&r.set_cookie.unwrap());
    assert_eq!(call(&app, "POST", "/decide", Some(body2), Some(&cookie), "same-origin").await.status, StatusCode::OK);

    // A replayed assertion and a cross-site one are refused.
    let opts = call(&app, "POST", "/passkey/options", None, None, "same-origin").await;
    let c = ceremony(&opts);
    let assertion = serde_json::to_value(a.assert(PASSKEY_ORIGIN, &opts.json)).unwrap();
    assert_eq!(call(&app, "POST", "/passkey/unlock", Some(assertion.clone()), Some(&c), "cross-site").await.status, StatusCode::FORBIDDEN);
    assert_eq!(call(&app, "POST", "/passkey/unlock", Some(assertion.clone()), Some(&c), "same-origin").await.status, StatusCode::OK);
    let r = call(&app, "POST", "/passkey/unlock", Some(assertion), Some(&c), "same-origin").await;
    assert_eq!((r.status, r.set_cookie.is_none()), (StatusCode::UNAUTHORIZED, true));
}

#[tokio::test]
async fn a_passkey_alone_confirms_and_its_options_name_the_relying_party() {
    let f = Fixture::new();
    f.totp();
    let (app, _) = f.app(f.dashboard_cfg("passkey", 15));
    let st = call(&app, "GET", "/unlock", None, None, "same-origin").await;
    assert_eq!((st.json["method"].clone(), st.json["passkey_registration"].clone()), (serde_json::Value::Null, serde_json::json!(true)));
    assert!(st.json["reason"].as_str().unwrap().contains("passkey-enroll"), "{}", st.json);
    let mut a = SoftAuthenticator::new(Alg::Ed25519, PASSKEY_RP);
    assert_eq!(f.register_passkey(&app, &mut a).await.status, StatusCode::OK);
    let opts = call(&app, "POST", "/passkey/options", None, None, "same-origin").await;
    assert_eq!(opts.json["rpId"], PASSKEY_RP);
    assert_eq!(opts.json["userVerification"], "required");
    assert_eq!(opts.json["allowCredentials"].as_array().unwrap().len(), 1);
    // TOTP is not a method here (its secret only guards enrollment): the
    // code route is refused.
    assert_eq!(call(&app, "POST", "/unlock", Some(serde_json::json!({"code": "123456"})), None, "same-origin").await.status, StatusCode::FORBIDDEN);
    let r = f.passkey_unlock(&app, &mut a).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.json);
    assert_eq!(r.json["method"], "passkey");
}

#[tokio::test]
async fn registration_needs_the_enrollment_code_the_configured_origin_and_the_same_site() {
    let f = Fixture::new();
    f.totp();
    let (app, _) = f.app(f.dashboard_cfg("passkey", 15));
    let store = passkey::Store::new(f.passkey_file());
    // No enrollment open.
    let r = call(&app, "POST", "/passkey/register/options", Some(serde_json::json!({"code": "AAAA-BBBB"})), None, "same-origin").await;
    assert_eq!((r.status, r.json["needs_confirmation"].clone()), (StatusCode::UNAUTHORIZED, serde_json::json!(true)));
    let code = passkey::start_enrollment(&store, unix_now()).unwrap();
    // A wrong code counts; cross-site is refused before the code is read.
    assert_eq!(
        call(&app, "POST", "/passkey/register/options", Some(serde_json::json!({"code": "WRONG"})), None, "same-origin").await.status,
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(store.read().unwrap().enrollment.unwrap().failures, 1);
    assert_eq!(
        call(&app, "POST", "/passkey/register/options", Some(serde_json::json!({"code": code})), None, "cross-site").await.status,
        StatusCode::FORBIDDEN
    );
    assert_eq!(store.read().unwrap().enrollment.unwrap().failures, 1);
    // A ceremony from another origin: refused, nothing stored, the code stays.
    let opts = call(&app, "POST", "/passkey/register/options", Some(serde_json::json!({"code": code})), None, "same-origin").await;
    let c = ceremony(&opts);
    let mut a = SoftAuthenticator::new(Alg::Es256, PASSKEY_RP);
    let cred = a.register("https://evil.example.test", &opts.json);
    let r = call(&app, "POST", "/passkey/register", Some(serde_json::json!({"code": code, "label": "x", "credential": cred})), Some(&c), "same-origin").await;
    assert_eq!(r.status, StatusCode::UNAUTHORIZED, "{}", r.json);
    assert!(store.read().unwrap().credentials.is_empty());
    assert!(store.read().unwrap().enrollment.is_some());
    // Without a relying party (no origin): passkeys cannot be registered.
    let mut no_rp = f.dashboard_cfg("passkey", 15);
    no_rp.passkey_origin.clear();
    no_rp.passkey_rp_id.clear();
    let (app2, _) = f.app(no_rp);
    let r = call(&app2, "POST", "/passkey/register/options", Some(serde_json::json!({"code": code})), None, "same-origin").await;
    assert_eq!(r.status, StatusCode::FORBIDDEN, "{}", r.json);
    assert_eq!(call(&app2, "GET", "/unlock", None, None, "same-origin").await.json["passkey_registration"], false);
    // TOTP only: no passkey routes.
    let (app3, _) = f.app(f.dashboard_cfg("totp", 15));
    assert_eq!(
        call(&app3, "POST", "/passkey/register/options", Some(serde_json::json!({"code": code})), None, "same-origin").await.status,
        StatusCode::FORBIDDEN
    );
}

#[tokio::test]
async fn a_new_passkey_and_a_counter_that_went_back_are_reported_on_whatsapp() {
    let f = Fixture::new();
    f.totp();
    // The bot's queue exists on a machine that runs it.
    nucleus_core::whatsapp_queue::open(&f.ws).await.unwrap().close().await;
    let gate = Arc::new(OperatorGate::new(f.dashboard_cfg("passkey", 15)).with_workspace(f.ws.clone()));
    let cfg = ApprovalsConfig { dashboard: f.dashboard_cfg("passkey", 15), ..Default::default() };
    let app = router(Arc::new(ApprovalsState { workspace_root: f.ws.clone(), cfg, gate }));
    let mut a = SoftAuthenticator::new(Alg::Es256, PASSKEY_RP);
    assert_eq!(f.register_passkey(&app, &mut a).await.status, StatusCode::OK);
    assert_eq!(f.passkey_unlock(&app, &mut a).await.status, StatusCode::OK);
    assert_eq!(f.passkey_unlock(&app, &mut a).await.status, StatusCode::OK);
    // A copy of the key with an older counter.
    a.sign_count = 0;
    let r = f.passkey_unlock(&app, &mut a).await;
    assert_eq!((r.status, r.set_cookie.is_none()), (StatusCode::UNAUTHORIZED, true));
    assert!(r.json["error"].as_str().unwrap().contains("copied"), "{}", r.json);
    // Both notices reach the outbound queue (queued by a spawned task).
    let mut bodies: Vec<String> = Vec::new();
    for _ in 0..500 {
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        if let Ok(wa) = nucleus_core::whatsapp_queue::open(&f.ws).await {
            bodies = sqlx::query_scalar("SELECT body FROM outbound_queue ORDER BY id").fetch_all(&wa).await.unwrap_or_default();
            wa.close().await;
        }
        if bodies.len() >= 2 {
            break;
        }
    }
    // Each notice is queued by its own spawned task, so their order is not fixed.
    bodies.sort();
    let mut want = vec![super::super::operator_gate::PASSKEY_REGISTERED_TEXT.to_string(), super::super::operator_gate::PASSKEY_COUNTER_TEXT.to_string()];
    want.sort();
    assert_eq!(bodies, want);
}

/// Review H1: without a TOTP secret, passkeys are refused (no trust on first
/// use), and the page says to run `totp-setup` first.
#[tokio::test]
async fn passkeys_are_refused_without_a_totp_secret() {
    let f = Fixture::new();
    let (app, _) = f.app(f.dashboard_cfg("passkey", 15));
    let st = call(&app, "GET", "/unlock", None, None, "same-origin").await;
    assert_eq!((st.json["method"].clone(), st.json["passkey_registration"].clone()), (serde_json::Value::Null, serde_json::json!(false)));
    assert!(st.json["reason"].as_str().unwrap().contains("totp-setup"), "{}", st.json);
    // An enrollment written straight into the store does not help.
    let code = passkey::start_enrollment(&passkey::Store::new(f.passkey_file()), unix_now()).unwrap();
    let r = call(&app, "POST", "/passkey/register/options", Some(serde_json::json!({"code": code})), None, "same-origin").await;
    assert_eq!(r.status, StatusCode::FORBIDDEN, "{}", r.json);
    assert!(r.json["error"].as_str().unwrap_or_default().contains("totp-setup"), "{}", r.json);
    // A passkey registered before (or written into the store) does not
    // confirm while the secret is missing.
    f.totp();
    let (app, _) = f.app(f.dashboard_cfg("passkey", 15));
    let mut a = SoftAuthenticator::new(Alg::Es256, PASSKEY_RP);
    assert_eq!(f.register_passkey(&app, &mut a).await.status, StatusCode::OK);
    std::fs::remove_file(&f.secret_file).unwrap();
    assert_eq!(call(&app, "POST", "/passkey/options", None, None, "same-origin").await.status, StatusCode::FORBIDDEN);
}

/// Review M1 and L1: a visitor flooding the options route evicts nothing,
/// and a challenge is accepted only with the ceremony cookie it was issued
/// to.
#[tokio::test]
async fn a_flood_of_options_requests_does_not_stop_the_operators_passkey() {
    let f = Fixture::new();
    f.totp();
    let (app, _) = f.app(f.dashboard_cfg("passkey", 15));
    let mut a = SoftAuthenticator::new(Alg::Es256, PASSKEY_RP);
    assert_eq!(f.register_passkey(&app, &mut a).await.status, StatusCode::OK);
    // The operator's page asks for a challenge, then a local process loops
    // on the options route (no cookie, no fetch headers).
    let mine = call(&app, "POST", "/passkey/options", None, None, "same-origin").await;
    let my_cookie = ceremony(&mine);
    for _ in 0..200 {
        let r = call_with(&app, "POST", "/passkey/options", None, None, &[]).await;
        assert_eq!(r.status, StatusCode::OK);
    }
    let assertion = serde_json::to_value(a.assert(PASSKEY_ORIGIN, &mine.json)).unwrap();
    // Posted without the cookie or with another browser's: refused, and
    // the operator's ceremony is still usable.
    let other = ceremony(&call(&app, "POST", "/passkey/options", None, None, "same-origin").await);
    for cookie in [None, Some(other.as_str())] {
        let r = call(&app, "POST", "/passkey/unlock", Some(assertion.clone()), cookie, "same-origin").await;
        assert_eq!((r.status, r.set_cookie.is_none()), (StatusCode::UNAUTHORIZED, true), "{}", r.json);
    }
    let r = call(&app, "POST", "/passkey/unlock", Some(assertion), Some(&my_cookie), "same-origin").await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.json);
    // A browser that has the cookie keeps it (no new Set-Cookie).
    let again = call(&app, "POST", "/passkey/options", None, Some(&my_cookie), "same-origin").await;
    assert_eq!((again.status, again.set_cookie), (StatusCode::OK, None));
}

/// Review M2: an enrollment cancelled by wrong codes is reported on
/// WhatsApp.
#[tokio::test]
async fn an_enrollment_cancelled_by_wrong_codes_is_reported_on_whatsapp() {
    let f = Fixture::new();
    f.totp();
    nucleus_core::whatsapp_queue::open(&f.ws).await.unwrap().close().await;
    let gate = Arc::new(OperatorGate::new(f.dashboard_cfg("passkey", 15)).with_workspace(f.ws.clone()));
    let cfg = ApprovalsConfig { dashboard: f.dashboard_cfg("passkey", 15), ..Default::default() };
    let app = router(Arc::new(ApprovalsState { workspace_root: f.ws.clone(), cfg, gate }));
    passkey::start_enrollment(&passkey::Store::new(f.passkey_file()), unix_now()).unwrap();
    for _ in 0..passkey::ENROLL_MAX_FAILURES {
        let r = call(&app, "POST", "/passkey/register/options", Some(serde_json::json!({"code": "WRONG"})), None, "same-origin").await;
        assert_eq!(r.status, StatusCode::UNAUTHORIZED);
    }
    assert!(passkey::Store::new(f.passkey_file()).read().unwrap().enrollment.is_none());
    let mut bodies: Vec<String> = Vec::new();
    for _ in 0..500 {
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        if let Ok(wa) = nucleus_core::whatsapp_queue::open(&f.ws).await {
            bodies = sqlx::query_scalar("SELECT body FROM outbound_queue ORDER BY id").fetch_all(&wa).await.unwrap_or_default();
            wa.close().await;
        }
        if !bodies.is_empty() {
            break;
        }
    }
    assert_eq!(bodies, vec![passkey::ENROLL_CANCELLED_TEXT.to_string()]);
}
