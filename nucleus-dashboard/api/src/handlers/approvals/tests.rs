use super::*;
use axum::body::Body;
use axum::http::Request;
use nucleus_core::approvals::{hook::CallerContext, ActionIdentity, ActionKind, Delivery, Outcome, Route};
use nucleus_core::config::ApprovalsDashboardConfig;
use tower::ServiceExt;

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
            confirmation: confirmation.into(),
            unlock_minutes: minutes,
            totp_secret_file: self.secret_file.to_string_lossy().to_string(),
            secure_cookie: false,
        }
    }

    fn app(&self, dash: ApprovalsDashboardConfig) -> (Router, Arc<OperatorGate>) {
        let gate = Arc::new(OperatorGate::new(dash.clone()));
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
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX).await.unwrap();
    Resp { status, json: serde_json::from_slice(&bytes).unwrap_or(serde_json::Value::Null), set_cookie }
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
async fn reading_needs_no_confirmation_and_lists_open_requests() {
    let f = Fixture::new();
    let (app, _) = f.app(f.dashboard_cfg("none", 15));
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
    let r = call(&app, "GET", "/needs-you", None, None, "same-origin").await;
    assert_eq!(r.json[0]["recommendation"], format!("approve or deny #{n}"));
}

#[tokio::test]
async fn without_a_confirmation_method_every_decision_is_refused() {
    let f = Fixture::new();
    let (app, _) = f.app(f.dashboard_cfg("none", 15));
    let n = f.request("git push").await;
    let hash = call(&app, "GET", &format!("/detail?id={n}"), None, None, "same-origin").await.json["request"]["action_hash"].clone();
    let r = call(&app, "POST", "/decide", Some(serde_json::json!({"id": n, "allow": true, "action_hash": hash})), None, "same-origin").await;
    assert_eq!(r.status, StatusCode::FORBIDDEN, "{}", r.json);
    assert_eq!(r.json["needs_confirmation"], true);
    // A passkey is not available in this build: also closed.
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
    let hash = call(&app, "GET", &format!("/detail?id={n}"), None, None, "same-origin").await.json["request"]["action_hash"].clone();
    let body = serde_json::json!({"id": n, "allow": true, "action_hash": hash});
    // No cookie: refused, asks for a confirmation.
    let r = call(&app, "POST", "/decide", Some(body.clone()), None, "same-origin").await;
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
    let hash2 = call(&app, "GET", &format!("/detail?id={m}"), None, None, "same-origin").await.json["request"]["action_hash"].clone();
    gate.expire_all_for_tests();
    let r = call(&app, "POST", "/decide", Some(serde_json::json!({"id": m, "allow": false, "action_hash": hash2})), Some(&cookie), "same-origin").await;
    assert_eq!(r.status, StatusCode::UNAUTHORIZED);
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
