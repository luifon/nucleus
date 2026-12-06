//! The broker routes against a fake broker and a fake proxy check (and the
//! production check where the proxy is the subject); the operator gate is
//! the real one, with a TOTP secret in a temporary directory. No test
//! reaches a real broker, secret store or browser.

use super::*;
use axum::http::Request as HttpRequest;
use nucleus_core::config::OperatorAuthConfig;
use std::sync::Mutex;
use tower::ServiceExt;

const MASTER: &str = "op-master-Z7q";
const STEP: &str = "6f1c2a90-0000-4000-8000-00000000abcd";

/// A broker that records every request (the master password included, so
/// the test can count how often it was sent) and answers like the real one.
#[derive(Default)]
struct FakeBroker {
    seen: Mutex<Vec<serde_json::Value>>,
    unlocked: Mutex<bool>,
    failed: Mutex<u64>,
    /// The step is over: frames and input answer `step_ended`.
    ended: Mutex<bool>,
    /// The broker does not accept this dashboard.
    refuses_dashboard: bool,
    /// `[dashboard] unlock` is off (the default).
    unlock_off: bool,
    down: bool,
}

impl FakeBroker {
    fn seen(&self) -> Vec<serde_json::Value> {
        self.seen.lock().unwrap().clone()
    }
    fn verbs(&self) -> Vec<String> {
        self.seen().iter().map(|v| v["verb"].as_str().unwrap_or_default().to_string()).collect()
    }
}

#[async_trait::async_trait]
impl BrokerConn for FakeBroker {
    async fn send(&self, req: &OutRequest<'_>) -> anyhow::Result<proto::Response> {
        if self.down {
            anyhow::bail!("there is no login broker on this machine");
        }
        let v = serde_json::to_value(req).unwrap();
        self.seen.lock().unwrap().push(v.clone());
        let verb = v["verb"].as_str().unwrap_or_default();
        let dashboard_verb = matches!(verb, "unlock" | "lock" | "steps" | "step_frame" | "step_input");
        if self.refuses_dashboard && dashboard_verb {
            return Ok(proto::Response::refuse("not_allowed", "this broker does not accept the dashboard (no [dashboard] in its allowlist)"));
        }
        let ended = *self.ended.lock().unwrap();
        let unlocked = *self.unlocked.lock().unwrap();
        let failed = *self.failed.lock().unwrap();
        Ok(match verb {
            "status" => proto::Response {
                state: Some(proto::BrokerState {
                    unlocked,
                    store_reachable: true,
                    dashboard: !self.refuses_dashboard,
                    dashboard_unlock: !self.refuses_dashboard && !self.unlock_off,
                    failed_unlocks: failed,
                    failed_in_episode: failed,
                    operator_steps: u64::from(!ended),
                    ..Default::default()
                }),
                ..proto::Response::ok()
            },
            "unlock" if v["master"] == MASTER => {
                *self.unlocked.lock().unwrap() = true;
                proto::Response::ok()
            }
            "unlock" => {
                *self.failed.lock().unwrap() += 1;
                proto::Response::refuse("bad_unlock", "the store refused the unlock")
            }
            "lock" => {
                *self.unlocked.lock().unwrap() = false;
                proto::Response::ok()
            }
            "steps" => proto::Response {
                steps: Some(if ended {
                    vec![]
                } else {
                    vec![proto::StepInfo { id: STEP.into(), reference: "jobsite-a".into(), age_secs: 12, expires_in_secs: 888 }]
                }),
                ..proto::Response::ok()
            },
            "step_frame" | "step_input" if ended => proto::Response::refuse("step_ended", "the operator step ended"),
            "step_frame" => {
                let after = v["after"].as_u64().unwrap_or(0);
                proto::Response {
                    frame: (after < 7).then(|| proto::Frame { seq: 7, jpeg: "/9j/AAAA".into(), width: 1280, height: 800 }),
                    ..proto::Response::ok()
                }
            }
            "step_input" => proto::Response::ok(),
            _ => proto::Response::refuse("not_allowed", "not for this caller"),
        })
    }
}

/// The proxy check: `refuse` refuses every request.
struct FakePeer {
    refuse: bool,
    asked: Mutex<Vec<(Option<ProxyConn>, Vec<String>)>>,
}

impl ProxyCheck for FakePeer {
    fn refusal(&self, conn: Option<ProxyConn>, forwarded: &[&str]) -> Option<String> {
        self.asked.lock().unwrap().push((conn, forwarded.iter().map(|s| s.to_string()).collect()));
        self.refuse.then(|| "the request comes from this machine".to_string())
    }
}

/// The phone on the tailnet, through the proxy (root on the socket).
const PHONE: &str = "100.64.0.9";

struct Fixture {
    _tmp: tempfile::TempDir,
    secret_file: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        let tmp = tempfile::tempdir().unwrap();
        let secret_file = tmp.path().join("secret/operator-totp");
        Fixture { _tmp: tmp, secret_file }
    }

    /// A gate with TOTP set up (`confirmation = "totp"`) or none.
    fn gate(&self, totp: bool) -> Arc<OperatorGate> {
        self.gate_for_reads(totp, nucleus_core::config::DashboardReads::Open)
    }

    fn gate_for_reads(&self, totp: bool, reads: nucleus_core::config::DashboardReads) -> Arc<OperatorGate> {
        if totp && !self.secret_file.exists() {
            nucleus_core::operator_auth::totp::write_new_secret(&self.secret_file, false).unwrap();
        }
        Arc::new(OperatorGate::new(OperatorAuthConfig {
            reads,
            confirmation: if totp { "totp".into() } else { "none".into() },
            unlock_minutes: 15,
            totp_secret_file: self.secret_file.to_string_lossy().to_string(),
            secure_cookie: false,
            // Never the operator's real passkey store.
            passkey_file: self.secret_file.with_file_name("operator-passkeys").to_string_lossy().to_string(),
            ..Default::default()
        }))
    }

    /// The cookie of a browser that entered the current TOTP code.
    fn confirmed_cookie(&self, gate: &OperatorGate) -> String {
        let secret = nucleus_core::operator_auth::totp::read_secret(&self.secret_file).unwrap();
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs();
        let code = format!("{:06}", nucleus_core::operator_auth::totp::code_at(&secret, now / 30, 6));
        let mut h = HeaderMap::new();
        h.insert("sec-fetch-site", "same-origin".parse().unwrap());
        let set = gate.unlock(&h, &code, now).unwrap();
        set.to_str().unwrap().split(';').next().unwrap().to_string()
    }
}

fn app(gate: Arc<OperatorGate>, broker: Arc<FakeBroker>, peer: Arc<dyn ProxyCheck>) -> Router {
    router(Arc::new(BrokerRoutes { gate, broker, peer, alert: None }))
}

fn peer(refuse: bool) -> Arc<FakePeer> {
    Arc::new(FakePeer { refuse, asked: Mutex::new(vec![]) })
}

struct Resp {
    status: StatusCode,
    json: serde_json::Value,
    text: String,
}

async fn call(app: &Router, method: &str, path: &str, body: Option<&str>, cookie: Option<&str>, site: &str) -> Resp {
    call_from(app, method, path, body, cookie, site, Some(ProxyConn { uid: Some(0) }), Some(PHONE)).await
}

/// A request as the dashboard receives it: `conn` is the proxy socket's
/// peer (`None`: the loopback TCP listener), `forwarded` the proxy's
/// `X-Forwarded-For`.
#[allow(clippy::too_many_arguments)]
async fn call_from(
    app: &Router,
    method: &str,
    path: &str,
    body: Option<&str>,
    cookie: Option<&str>,
    site: &str,
    conn: Option<ProxyConn>,
    forwarded: Option<&str>,
) -> Resp {
    let mut req = HttpRequest::builder().method(method).uri(path).header("sec-fetch-site", site);
    if let Some(f) = forwarded {
        req = req.header("x-forwarded-for", f);
    }
    if let Some(c) = cookie {
        req = req.header(header::COOKIE, c);
    }
    if body.is_some() {
        req = req.header(header::CONTENT_TYPE, "application/json");
    }
    let mut req = req.body(axum::body::Body::from(body.unwrap_or("").to_string())).unwrap();
    match conn {
        Some(c) => {
            req.extensions_mut().insert(ConnectInfo(ProxyPeer(c)));
        }
        None => {
            req.extensions_mut().insert(ConnectInfo(std::net::SocketAddr::from(([127, 0, 0, 1], 50123))));
        }
    }
    let resp = app.clone().oneshot(req).await.unwrap();
    let status = resp.status();
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX).await.unwrap();
    let text = String::from_utf8_lossy(&bytes).into_owned();
    Resp { status, json: serde_json::from_str(&text).unwrap_or(serde_json::Value::Null), text }
}

fn unlock_body(master: &str) -> String {
    serde_json::json!({ "master": master }).to_string()
}

/// Every covered route, with a body where it takes one.
fn covered() -> Vec<(&'static str, String, Option<String>)> {
    vec![
        ("POST", "/unlock".into(), Some(unlock_body(MASTER))),
        ("POST", "/lock".into(), Some("{}".into())),
        ("GET", "/steps".into(), None),
        ("GET", format!("/live-view/{STEP}/frame?after=0"), None),
        ("POST", format!("/live-view/{STEP}/input"), Some(r#"{"events":[{"kind":"text","text":"424242"}]}"#.into())),
    ]
}

/// ADR-045 Verification, dashboard confirmation: without the ADR-040 §6
/// confirmation every covered route is refused (no method set up: 403; a
/// method but no cookie, a forged cookie or an expired one: 401; another
/// site: 403), and nothing reaches the broker.
#[tokio::test]
async fn covered_routes_refuse_without_the_confirmation() {
    let f = Fixture::new();
    let broker = Arc::new(FakeBroker::default());
    let none = app(f.gate(false), broker.clone(), peer(false));
    let gate = f.gate(true);
    let totp = app(gate.clone(), broker.clone(), peer(false));
    for (method, path, body) in covered() {
        let r = call(&none, method, &path, body.as_deref(), None, "same-origin").await;
        assert_eq!((r.status, r.json["needs_confirmation"].clone()), (StatusCode::FORBIDDEN, json!(true)), "{path}: {}", r.text);
        let r = call(&totp, method, &path, body.as_deref(), None, "same-origin").await;
        assert_eq!(r.status, StatusCode::UNAUTHORIZED, "{path}");
        let r = call(&totp, method, &path, body.as_deref(), Some("nucleus_operator_unlock=forged"), "same-origin").await;
        assert_eq!(r.status, StatusCode::UNAUTHORIZED, "{path}");
    }
    let cookie = f.confirmed_cookie(&gate);
    for (method, path, body) in covered() {
        let r = call(&totp, method, &path, body.as_deref(), Some(&cookie), "cross-site").await;
        assert_eq!(r.status, StatusCode::FORBIDDEN, "{path}: cross-site");
    }
    assert!(broker.seen().is_empty(), "the broker received {:?}", broker.verbs());
    // With the confirmation each route reaches the broker; after the
    // unlock time it is refused again.
    for (method, path, body) in covered() {
        let r = call(&totp, method, &path, body.as_deref(), Some(&cookie), "same-origin").await;
        assert_eq!(r.status, StatusCode::OK, "{path}: {}", r.text);
    }
    gate.expire_all_for_tests();
    for (method, path, body) in covered() {
        let r = call(&totp, method, &path, body.as_deref(), Some(&cookie), "same-origin").await;
        assert_eq!(r.status, StatusCode::UNAUTHORIZED, "{path}: after 15 minutes");
    }
    let r = call(&none, "GET", "/state", None, None, "same-origin").await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text);
    let device_mode = app(f.gate_for_reads(false, nucleus_core::config::DashboardReads::Device), broker.clone(), peer(false));
    let r = call(&device_mode, "GET", "/state", None, None, "same-origin").await;
    assert_eq!(r.status, StatusCode::FORBIDDEN, "{}", r.text);
    for (method, path, body) in covered() {
        let r = call(&device_mode, method, &path, body.as_deref(), None, "same-origin").await;
        assert_eq!(r.status, StatusCode::FORBIDDEN, "{path}: {}", r.text);
        assert_eq!(r.json["needs_confirmation"], true, "{path}: {}", r.text);
    }
    let device = app(Arc::new(OperatorGate::device_for_tests()), broker.clone(), peer(false));
    let r = call(&device, "GET", "/state", None, None, "same-origin").await;
    assert_eq!((r.status, r.json["available"].clone()), (StatusCode::OK, json!(true)));
    assert!(!r.text.contains(MASTER));
}

/// Review M1: with the production check, a request that did not come over
/// the proxy socket (the loopback TCP listener: a `curl` to the port from
/// any process), one whose socket peer is not the proxy's uid, and one the
/// proxy forwarded from this machine (a session going through
/// `$NUCLEUS_PUBLIC_URL`) are refused before the confirmation is read,
/// whatever cookie they carry, and reach nothing.
#[tokio::test]
async fn covered_routes_refuse_what_did_not_come_from_another_device_through_the_proxy() {
    let f = Fixture::new();
    let gate = f.gate(true);
    let cookie = f.confirmed_cookie(&gate);
    let broker = Arc::new(FakeBroker::default());
    let a = app(gate, broker.clone(), Arc::new(SystemProxyCheck { proxy_uids: vec![0] }));
    for (conn, fwd, why) in [
        (None, Some(PHONE), "loopback TCP, not the proxy socket"),
        (Some(ProxyConn { uid: Some(501) }), Some(PHONE), "the workspace user on the socket"),
        (Some(ProxyConn { uid: Some(0) }), Some("127.0.0.1"), "through the proxy from this machine"),
        (Some(ProxyConn { uid: Some(0) }), None, "no forwarded client"),
    ] {
        for (method, path, body) in covered() {
            let r = call_from(&a, method, &path, body.as_deref(), Some(&cookie), "same-origin", conn, fwd).await;
            assert_eq!((r.status, r.json["code"].clone()), (StatusCode::FORBIDDEN, json!("not_through_proxy")), "{why} {path}: {}", r.text);
        }
    }
    // Every local address of this machine counts as "this machine".
    for local in nucleus_core::local_peer::local_addresses() {
        let r = call_from(&a, "POST", "/lock", Some("{}"), Some(&cookie), "same-origin", Some(ProxyConn { uid: Some(0) }), Some(&local.to_string())).await;
        assert_eq!(r.status, StatusCode::FORBIDDEN, "{local}");
    }
    assert!(broker.seen().is_empty(), "the broker received {:?}", broker.verbs());
    // From another device through the proxy, the confirmation decides.
    let r = call_from(&a, "POST", "/lock", Some("{}"), Some(&cookie), "same-origin", Some(ProxyConn { uid: Some(0) }), Some(PHONE)).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text);
}

/// The production wiring: the routes served on a real Unix socket with
/// [`ProxyPeer`] as the connection info see the socket's peer uid (here
/// this test's own uid): refused while it is not a proxy uid, passed to the
/// confirmation (401 without a cookie) when it is.
#[tokio::test]
async fn the_proxy_socket_reports_its_peer_uid() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    // SAFETY: geteuid has no failure mode.
    let me = unsafe { libc::geteuid() };
    let f = Fixture::new();
    let gate = f.gate(true);
    for (uids, want) in [(vec![0u32], "403"), (vec![me], "401")] {
        if me == 0 && want == "403" {
            continue;
        }
        let dir = tempfile::tempdir().unwrap();
        let sock = dir.path().join("proxy.sock");
        let listener = tokio::net::UnixListener::bind(&sock).unwrap();
        let broker = Arc::new(FakeBroker::default());
        let a = Router::new()
            .nest("/broker/api", app(gate.clone(), broker.clone(), Arc::new(SystemProxyCheck { proxy_uids: uids })));
        let server = tokio::spawn(async move {
            axum::serve(listener, a.into_make_service_with_connect_info::<ProxyPeer>()).await.unwrap();
        });
        let mut c = tokio::net::UnixStream::connect(&sock).await.unwrap();
        let req = format!(
            "POST /broker/api/lock HTTP/1.1\r\nhost: x\r\nx-forwarded-for: {PHONE}\r\nsec-fetch-site: same-origin\r\ncontent-type: application/json\r\ncontent-length: 2\r\nconnection: close\r\n\r\n{{}}"
        );
        c.write_all(req.as_bytes()).await.unwrap();
        let mut out = String::new();
        c.read_to_string(&mut out).await.unwrap();
        assert!(out.starts_with(&format!("HTTP/1.1 {want}")), "{want}: {out}");
        assert!(broker.seen().is_empty());
        server.abort();
    }
}

/// The unlock against the fake broker: the master password is sent once
/// per request on the unlock verb and nowhere else, never comes back in a
/// response, and a wrong one is the broker's `bad_unlock` (counted in the
/// state). A body that does not parse is refused with a fixed message.
#[tokio::test]
async fn the_unlock_flow_sends_the_password_once_and_never_echoes_it() {
    let f = Fixture::new();
    let gate = f.gate(true);
    let cookie = f.confirmed_cookie(&gate);
    let broker = Arc::new(FakeBroker::default());
    let a = app(gate.clone(), broker.clone(), peer(false));
    let st = call(&a, "GET", "/state", None, Some(&cookie), "same-origin").await;
    assert_eq!((st.json["unlocked"].clone(), st.json["dashboard"].clone()), (json!(false), json!(true)));
    assert_eq!(st.json["dashboard_unlock"], json!(true));

    let wrong = "wrong-master-Q1";
    let r = call(&a, "POST", "/unlock", Some(&unlock_body(wrong)), Some(&cookie), "same-origin").await;
    assert_eq!((r.status, r.json["code"].clone()), (StatusCode::UNPROCESSABLE_ENTITY, json!("bad_unlock")), "{}", r.text);
    assert!(!r.text.contains(wrong));
    let r = call(&a, "POST", "/unlock", Some(&unlock_body(MASTER)), Some(&cookie), "same-origin").await;
    assert_eq!((r.status, r.json["unlocked"].clone(), r.json["failed_unlocks"].clone()), (StatusCode::OK, json!(true), json!(1)), "{}", r.text);
    assert!(!r.text.contains(MASTER));

    // Malformed bodies: refused here, never sent, never echoed.
    for bad in [
        "not json".to_string(),
        format!(r#"{{"master": "{MASTER}", "extra": 1}}"#),
        format!(r#"{{"password": "{MASTER}"}}"#),
        format!(r#"{{"master": ["{MASTER}"]}}"#),
        r#"{"master": ""}"#.to_string(),
    ] {
        let r = call(&a, "POST", "/unlock", Some(&bad), Some(&cookie), "same-origin").await;
        assert_eq!(r.status, StatusCode::BAD_REQUEST, "{bad}: {}", r.text);
        assert!(!r.text.contains(MASTER), "{}", r.text);
    }
    // Only two unlocks reached the broker, each with its own password once;
    // no other request carried a password.
    let seen = broker.seen();
    let unlocks: Vec<&serde_json::Value> = seen.iter().filter(|v| v["verb"] == "unlock").collect();
    assert_eq!(unlocks.iter().map(|v| v["master"].as_str().unwrap()).collect::<Vec<_>>(), vec![wrong, MASTER]);
    assert!(seen.iter().filter(|v| v["verb"] != "unlock").all(|v| !v.to_string().contains(MASTER)));

    // The lock button.
    let r = call(&a, "POST", "/lock", Some("{}"), Some(&cookie), "same-origin").await;
    assert_eq!((r.status, r.json["unlocked"].clone()), (StatusCode::OK, json!(false)));

    // The default (review H1): the dashboard unlock is off, or the broker
    // does not accept this dashboard at all (the workspace user's). The
    // route refuses before it reads the body: the password never reaches
    // the broker (only the status question does) and is never echoed.
    for fake in [FakeBroker { unlock_off: true, ..Default::default() }, FakeBroker { refuses_dashboard: true, ..Default::default() }] {
        let fake = Arc::new(fake);
        let a = app(gate.clone(), fake.clone(), peer(false));
        let r = call(&a, "POST", "/unlock", Some(&unlock_body(MASTER)), Some(&cookie), "same-origin").await;
        assert_eq!((r.status, r.json["code"].clone()), (StatusCode::FORBIDDEN, json!("not_allowed")), "{}", r.text);
        assert!(r.json["error"].as_str().unwrap().contains("unlock in a terminal"));
        assert!(!r.text.contains(MASTER));
        assert_eq!(fake.verbs(), vec!["status"], "only the status question was sent");
    }
    let a = app(gate, Arc::new(FakeBroker { down: true, ..Default::default() }), peer(false));
    let r = call(&a, "POST", "/unlock", Some(&unlock_body(MASTER)), Some(&cookie), "same-origin").await;
    assert_eq!(r.status, StatusCode::SERVICE_UNAVAILABLE);
    assert!(!r.text.contains(MASTER));
    let st = call(&a, "GET", "/state", None, Some(&cookie), "same-origin").await;
    assert_eq!((st.status, st.json["available"].clone()), (StatusCode::OK, json!(false)));
}

/// The live view's message flow against the fake broker: the steps list,
/// a frame newer than the one shown (and none when nothing is newer), the
/// operator's input forwarded as checked events to that step only, bad
/// input refused here, and an ended step answered as gone.
#[tokio::test]
async fn the_live_view_flow() {
    let f = Fixture::new();
    let gate = f.gate(true);
    let cookie = f.confirmed_cookie(&gate);
    let broker = Arc::new(FakeBroker::default());
    let a = app(gate, broker.clone(), peer(false));

    let r = call(&a, "GET", "/steps", None, Some(&cookie), "same-origin").await;
    assert_eq!(r.json, json!([{ "id": STEP, "reference": "jobsite-a", "age_secs": 12, "expires_in_secs": 888 }]));
    let r = call(&a, "GET", &format!("/live-view/{STEP}/frame?after=0"), None, Some(&cookie), "same-origin").await;
    assert_eq!(r.json["frame"]["seq"], 7);
    assert_eq!((r.json["frame"]["width"].clone(), r.json["frame"]["jpeg"].clone()), (json!(1280), json!("/9j/AAAA")));
    let r = call(&a, "GET", &format!("/live-view/{STEP}/frame?after=7"), None, Some(&cookie), "same-origin").await;
    assert_eq!((r.status, r.json["frame"].clone()), (StatusCode::OK, serde_json::Value::Null));

    let events = json!({ "events": [
        { "kind": "mouse", "action": "down", "x": 120.5, "y": 64.0, "button": "left", "clicks": 1 },
        { "kind": "mouse", "action": "up", "x": 120.5, "y": 64.0, "button": "left", "clicks": 1 },
        { "kind": "text", "text": "424242" },
        { "kind": "key", "action": "down", "key": "Enter", "code": "Enter" }
    ]});
    let r = call(&a, "POST", &format!("/live-view/{STEP}/input"), Some(&events.to_string()), Some(&cookie), "same-origin").await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.text);
    let sent = broker.seen().into_iter().find(|v| v["verb"] == "step_input").unwrap();
    assert_eq!(sent["step"], STEP);
    assert_eq!(sent["events"].as_array().unwrap().len(), 4);
    assert_eq!(sent["events"][2], json!({ "kind": "text", "text": "424242" }));

    let before = broker.seen().len();
    for (path, body) in [
        (format!("/live-view/{STEP}/input"), r#"{"events":[]}"#.to_string()),
        (format!("/live-view/{STEP}/input"), r#"{"events":[{"kind":"mouse","action":"down","x":-4,"y":1}]}"#.to_string()),
        (format!("/live-view/{STEP}/input"), r#"{"events":[{"kind":"text","text":"a\u0000"}]}"#.to_string()),
        (format!("/live-view/{STEP}/input"), r#"{"events":[{"kind":"eval","text":"1"}]}"#.to_string()),
        (format!("/live-view/{STEP}/input"), r#"{"events":[{"kind":"text","text":"1"}],"step":"other"}"#.to_string()),
        ("/live-view/..%2Fx/input".to_string(), r#"{"events":[{"kind":"text","text":"1"}]}"#.to_string()),
    ] {
        let r = call(&a, "POST", &path, Some(&body), Some(&cookie), "same-origin").await;
        assert_eq!(r.status, StatusCode::BAD_REQUEST, "{body}: {}", r.text);
        assert!(!r.text.contains("424242"));
    }
    assert_eq!(broker.seen().len(), before, "bad input reached the broker");

    *broker.ended.lock().unwrap() = true;
    let r = call(&a, "GET", &format!("/live-view/{STEP}/frame?after=7"), None, Some(&cookie), "same-origin").await;
    assert_eq!((r.status, r.json["code"].clone()), (StatusCode::GONE, json!("step_ended")));
    let r = call(&a, "POST", &format!("/live-view/{STEP}/input"), Some(&events.to_string()), Some(&cookie), "same-origin").await;
    assert_eq!(r.status, StatusCode::GONE);
}

/// The production connection checks whose socket it is before sending: a
/// socket the dashboard's own user owns is not the broker's, and nothing,
/// the master password included, reaches it.
#[tokio::test]
async fn the_socket_broker_sends_nothing_to_a_socket_that_is_not_the_brokers() {
    use tokio::io::AsyncReadExt;
    let dir = tempfile::tempdir().unwrap();
    let sock = dir.path().join("broker.sock");
    let listener = tokio::net::UnixListener::bind(&sock).unwrap();
    let reader = tokio::spawn(async move {
        let Ok(Ok((mut st, _))) = tokio::time::timeout(std::time::Duration::from_millis(500), listener.accept()).await else {
            return Vec::new();
        };
        let mut got = Vec::new();
        let _ = st.read_to_end(&mut got).await;
        got
    });
    let conn = SocketBroker { socket: sock.clone() };
    let err = conn.send(&OutRequest::Unlock { master: MASTER }).await.unwrap_err();
    assert!(format!("{err:#}").contains("its own OS user"), "{err:#}");
    assert!(reader.await.unwrap().is_empty(), "bytes reached the socket");
    let missing = SocketBroker { socket: dir.path().join("none.sock") };
    assert!(format!("{:#}", missing.send(&OutRequest::Status).await.unwrap_err()).contains("no login broker"));
}
