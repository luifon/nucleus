//! The operator step and the live login view (ADR-045 §6) through the
//! broker's verbs, with the real CDP driver against the scripted protocol
//! peer ([`super::chrome::fake_cdp`]) and the fake secret store.

use super::allowlist::Allowlist;
use super::chrome::fake_cdp::{FPage, FakeChrome};
use super::peer::{Chain, Proc};
use super::protocol::{Request, Response};
use super::service::{Broker, Caller, StepTiming};
use super::testing::FakeStore;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

const CLIENT: u32 = 501;
const OPERATOR: u32 = 502;
const BROKER_UID: u32 = 650;
const MASTER: &str = "op-master-Z7q";
const USER: &str = "agent@example.com";
const PASS: &str = "S1te-pass-Qx9";
const CODE: &str = "481516";

const LOGIN: &str = "https://login.example.com/signin";
const POST: &str = "https://login.example.com/session";
const CODE_PAGE: &str = "https://login.example.com/code";
const HOME: &str = "https://www.example.com/home";

fn root_owned_exe() -> PathBuf {
    std::fs::canonicalize("/bin/sh").unwrap()
}

fn allowlist(dashboard: Option<&std::path::Path>) -> Allowlist {
    let mut text = format!(
        r#"
client_uids = [{CLIENT}]
operator_uid = {OPERATOR}
[[login]]
reference = "two-factor"
item = "item-site"
origins = ["https://login.example.com", "https://www.example.com"]
login_url = "{LOGIN}"
"#
    );
    if let Some(exe) = dashboard {
        text.push_str(&format!("[dashboard]\nuid = {CLIENT}\nexecutable = \"{}\"\n", exe.display()));
    }
    Allowlist::parse(&text).unwrap()
}

/// A site whose login ends at a one-time-code page; Enter there posts the
/// typed code and lands on the home page.
fn site() -> FakeChrome {
    FakeChrome::default()
        .page(
            LOGIN,
            FPage {
                fields: vec![("username", LOGIN.into()), ("password", LOGIN.into())],
                action: Some(POST.into()),
                ..Default::default()
            },
        )
        .page(POST, FPage { redirect: Some(CODE_PAGE.into()), ..Default::default() })
        .page(CODE_PAGE, FPage { fields: vec![("otp", CODE_PAGE.into())], on_code: Some(HOME.into()), ..Default::default() })
        .page(
            HOME,
            FPage {
                cookies: vec![(".example.com".into(), "auth".into()), ("tracker.example.net".into(), "t".into())],
                ..Default::default()
            },
        )
}

fn timing() -> StepTiming {
    StepTiming {
        lifetime: Duration::from_secs(20),
        poll: Duration::from_millis(50),
        frame_wait: Duration::from_millis(300),
        outcome_keep: Duration::from_secs(2),
    }
}

fn broker(chrome: &FakeChrome, dashboard: Option<&std::path::Path>, t: StepTiming) -> Arc<Broker> {
    let store = Arc::new(FakeStore::new(MASTER, "mac").item("item-site", &["mac"], &[("username", USER), ("password", PASS)]));
    Arc::new(Broker::new(Arc::new(store), Arc::new(chrome.clone()), allowlist(dashboard), vec![0, BROKER_UID]).with_step_timing(t))
}

fn proc(pid: i32, exe: &str) -> Proc {
    Proc { pid, exe: Some(PathBuf::from(exe)) }
}

fn caller(uid: u32, exe: &std::path::Path, ancestors: Vec<Proc>) -> Caller {
    Caller { uid, chain: Chain { caller: Proc { pid: 900, exe: Some(exe.to_path_buf()) }, ancestors, complete: true } }
}

fn operator() -> Caller {
    caller(OPERATOR, std::path::Path::new("/usr/local/libexec/nucleus/nucleus"), vec![proc(200, "/bin/zsh"), proc(100, "/usr/bin/login")])
}

/// The dashboard: the workspace user, its registered executable, started
/// by launchd.
fn dashboard() -> Caller {
    caller(CLIENT, &root_owned_exe(), vec![])
}

/// A session of the workspace user.
fn session(exe: &std::path::Path) -> Caller {
    caller(CLIENT, exe, vec![proc(350, "/bin/zsh"), proc(330, "/opt/u/.local/share/claude/versions/2.1.300"), proc(200, "/bin/zsh")])
}

fn req(json: serde_json::Value) -> Request {
    serde_json::from_value(json).unwrap()
}

fn unlock_req(master: &str) -> Request {
    req(serde_json::json!({ "verb": "unlock", "master": master }))
}

fn frame_req(step: &str, after: u64) -> Request {
    req(serde_json::json!({ "verb": "step_frame", "step": step, "after": after }))
}

fn input_req(step: &str, events: serde_json::Value) -> Request {
    req(serde_json::json!({ "verb": "step_input", "step": step, "events": events }))
}

fn no_secret(r: &Response) {
    let json = serde_json::to_string(r).unwrap();
    for v in [PASS, MASTER] {
        assert!(!json.contains(v), "a response holds a secret: {json}");
    }
}

/// Log in until the code page: the broker holds it as a step.
async fn stopped_at_the_code(b: &Broker) -> String {
    assert!(b.handle(&operator(), unlock_req(MASTER)).await.ok);
    let r = b.handle(&session(std::path::Path::new("/usr/local/bin/nucleus")), req(serde_json::json!({"verb": "login", "reference": "two-factor"}))).await;
    assert_eq!(r.error.as_deref(), Some("needs_operator"), "{r:?}");
    assert!(r.storage_state.is_none());
    no_secret(&r);
    r.step.expect("the page is held for the live view")
}

fn decode(f: &super::protocol::Frame) -> String {
    use base64::Engine;
    String::from_utf8(base64::engine::general_purpose::STANDARD.decode(&f.jpeg).unwrap()).unwrap()
}

/// The whole flow: the login stops at the code page, the dashboard sees its
/// screencast and types the code, the page moves on, and the waiting login
/// client receives the storage state of the reference's origins only.
#[tokio::test]
async fn the_operator_finishes_a_second_step_in_the_live_view() {
    let chrome = site();
    let b = broker(&chrome, Some(&root_owned_exe()), timing());
    let step = stopped_at_the_code(&b).await;
    let st = b.handle(&operator(), Request::Status).await.state.unwrap();
    assert_eq!((st.operator_steps, st.dashboard), (1, true));

    // The login client waits for the end of the step.
    let waiter = {
        let (b, step) = (b.clone(), step.clone());
        tokio::spawn(async move {
            b.handle(&session(std::path::Path::new("/usr/local/bin/nucleus")), req(serde_json::json!({"verb": "login_continue", "step": step})))
                .await
        })
    };

    let steps = b.handle(&dashboard(), Request::Steps).await.steps.unwrap();
    assert_eq!(steps.len(), 1);
    assert_eq!((steps[0].id.as_str(), steps[0].reference.as_str()), (step.as_str(), "two-factor"));

    let f = b.handle(&dashboard(), frame_req(&step, 0)).await.frame.expect("a first frame");
    assert!(decode(&f).contains(CODE_PAGE), "{}", decode(&f));
    assert_eq!((f.width, f.height), (1280, 800));
    // Nothing newer yet: the wait ends without a frame.
    let r = b.handle(&dashboard(), frame_req(&step, f.seq + 100)).await;
    assert!(r.ok && r.frame.is_none(), "{r:?}");

    let r = b
        .handle(
            &dashboard(),
            input_req(
                &step,
                serde_json::json!([
                    {"kind": "mouse", "action": "down", "x": 640.0, "y": 300.0, "button": "left", "clicks": 1},
                    {"kind": "mouse", "action": "up", "x": 640.0, "y": 300.0, "button": "left", "clicks": 1},
                    {"kind": "text", "text": CODE},
                    {"kind": "key", "action": "down", "key": "Enter", "code": "Enter"},
                    {"kind": "key", "action": "up", "key": "Enter", "code": "Enter"}
                ]),
            ),
        )
        .await;
    assert!(r.ok, "{r:?}");

    let done = tokio::time::timeout(Duration::from_secs(10), waiter).await.unwrap().unwrap();
    assert!(done.ok, "{done:?}");
    no_secret(&done);
    let state = done.storage_state.unwrap();
    let cookies: Vec<(&str, &str)> = state.cookies.iter().map(|c| (c.domain.as_str(), c.name.as_str())).collect();
    assert_eq!(cookies, vec![(".example.com", "auth")], "only the reference's origins");

    let log = chrome.log();
    // Every input went to the login page's own session, as CDP input.
    assert_eq!(log.inputs.len(), 5);
    assert!(log.inputs.iter().all(|(s, m, _)| s == "s-main" && m.starts_with("Input.")), "{:?}", log.inputs);
    assert_eq!(log.inputs[0].2["type"], "mousePressed");
    assert_eq!(log.inputs[2].1, "Input.insertText");
    assert_eq!(log.inputs[3].2["windowsVirtualKeyCode"], 13);
    // The code was posted to the permitted site; frames were acknowledged;
    // the screencast stopped and the browser closed at the end.
    assert!(log.requests.iter().any(|(u, body, blocked)| u == HOME && body == &vec![CODE.to_string()] && !blocked), "{:?}", log.requests);
    assert!(log.frame_acks >= 1 && log.screencast_started == 1 && log.screencast_stopped == 1 && log.closed);
    drop(log);

    // The step is over: no frame, no input, no second collection.
    assert_eq!(b.handle(&dashboard(), frame_req(&step, 0)).await.error.as_deref(), Some("step_ended"));
    let r = b.handle(&dashboard(), input_req(&step, serde_json::json!([{"kind": "text", "text": "x"}]))).await;
    assert_eq!(r.error.as_deref(), Some("step_ended"));
    assert!(b.handle(&dashboard(), Request::Steps).await.steps.unwrap().is_empty());
    let again = b
        .handle(&session(std::path::Path::new("/usr/local/bin/nucleus")), req(serde_json::json!({"verb": "login_continue", "step": step})))
        .await;
    assert_eq!(again.error.as_deref(), Some("unknown_step"));
}

/// Nothing of the live view is reachable by a session, by the operator's
/// own user, or by a dashboard the allowlist does not name.
#[tokio::test]
async fn only_the_registered_dashboard_reaches_the_live_view() {
    let chrome = site();
    let b = broker(&chrome, Some(&root_owned_exe()), timing());
    let step = stopped_at_the_code(&b).await;
    let typed = serde_json::json!([{"kind": "text", "text": CODE}]);
    let with_claude =
        caller(CLIENT, &root_owned_exe(), vec![proc(330, "/opt/u/.local/share/claude/versions/2.1.300"), proc(200, "/bin/zsh")]);
    let other_exe = caller(CLIENT, std::path::Path::new("/usr/local/bin/nucleus"), vec![]);
    for (who, c) in [
        ("session", session(std::path::Path::new("/usr/local/bin/nucleus"))),
        ("session running the dashboard's executable", session(&root_owned_exe())),
        ("dashboard executable under a claude ancestor", with_claude),
        ("another executable of the workspace user", other_exe),
        ("the operator's own user", operator()),
    ] {
        for r in [Request::Steps, frame_req(&step, 0), input_req(&step, typed.clone())] {
            let resp = b.handle(&c, r).await;
            assert_eq!(resp.error.as_deref(), Some("not_allowed"), "{who}: {resp:?}");
            assert!(resp.frame.is_none() && resp.steps.is_none());
        }
    }
    assert!(chrome.log().inputs.is_empty(), "no input reached the page");

    // Without [dashboard] the broker refuses the dashboard too.
    let chrome = site();
    let b = broker(&chrome, None, timing());
    let step = stopped_at_the_code(&b).await;
    let resp = b.handle(&dashboard(), frame_req(&step, 0)).await;
    assert_eq!(resp.error.as_deref(), Some("not_allowed"));
    assert!(resp.message.unwrap().contains("[dashboard]"));
    assert!(!b.handle(&dashboard(), Request::Status).await.state.unwrap().dashboard);

    // A registered executable the workspace user owns is not accepted.
    let dir = tempfile::tempdir().unwrap();
    let own = dir.path().canonicalize().unwrap().join("nucleus");
    std::fs::write(&own, "#!/bin/sh\n").unwrap();
    let chrome = site();
    let b = broker(&chrome, Some(&own), timing());
    let step = stopped_at_the_code(&b).await;
    let resp = b.handle(&caller(CLIENT, &own, vec![]), frame_req(&step, 0)).await;
    assert_eq!(resp.error.as_deref(), Some("not_allowed"));
    assert!(resp.message.unwrap().contains("not protected"));
}

/// Input outside its bounds is refused whole, before anything reaches the
/// page; unknown fields do not parse.
#[tokio::test]
async fn out_of_bounds_input_reaches_nothing() {
    let chrome = site();
    let b = broker(&chrome, Some(&root_owned_exe()), timing());
    let step = stopped_at_the_code(&b).await;
    let many: Vec<serde_json::Value> = (0..65).map(|_| serde_json::json!({"kind": "text", "text": "1"})).collect();
    for events in [
        serde_json::json!([]),
        serde_json::Value::Array(many),
        serde_json::json!([{"kind": "text", "text": "1"}, {"kind": "mouse", "action": "down", "x": -1.0, "y": 5.0}]),
        serde_json::json!([{"kind": "mouse", "action": "down", "x": 9000.0, "y": 5.0}]),
        serde_json::json!([{"kind": "mouse", "action": "drag", "x": 1.0, "y": 5.0}]),
        serde_json::json!([{"kind": "mouse", "action": "down", "x": 1.0, "y": 5.0, "button": "back"}]),
        serde_json::json!([{"kind": "key", "action": "down", "key": ""}]),
        serde_json::json!([{"kind": "key", "action": "press", "key": "a"}]),
        serde_json::json!([{"kind": "text", "text": "a\u{0}b"}]),
        serde_json::json!([{"kind": "text", "text": "x".repeat(300)}]),
    ] {
        let r = b.handle(&dashboard(), input_req(&step, events.clone())).await;
        assert_eq!(r.error.as_deref(), Some("bad_request"), "{events}: {r:?}");
    }
    // Outside the page's viewport (1280 × 800): refused by the live view.
    let r = b.handle(&dashboard(), input_req(&step, serde_json::json!([{"kind": "mouse", "action": "move", "x": 2000.0, "y": 5.0}]))).await;
    assert_eq!(r.error.as_deref(), Some("browser_error"), "{r:?}");
    assert!(chrome.log().inputs.is_empty(), "{:?}", chrome.log().inputs);
    for bad in [
        r#"{"verb":"step_input","step":"s","events":[{"kind":"text","text":"1","target":"other"}]}"#,
        r#"{"verb":"step_input","step":"s","events":[{"kind":"script","text":"1"}]}"#,
        r#"{"verb":"step_frame","step":"s","after":0,"session":"s-child"}"#,
    ] {
        assert!(serde_json::from_str::<Request>(bad).is_err(), "{bad}");
    }
}

/// A lock ends every step at once; a step nobody finishes ends at its
/// deadline. Either way the browser closes and the waiting client is told.
#[tokio::test]
async fn a_step_ends_on_lock_and_on_expiry() {
    let chrome = site();
    let b = broker(&chrome, Some(&root_owned_exe()), timing());
    let step = stopped_at_the_code(&b).await;
    let waiter = {
        let (b, step) = (b.clone(), step.clone());
        tokio::spawn(async move { b.handle(&session(std::path::Path::new("/bin/sh")), req(serde_json::json!({"verb": "login_continue", "step": step}))).await })
    };
    assert!(b.handle(&dashboard(), Request::Lock).await.ok, "the dashboard may lock");
    let r = tokio::time::timeout(Duration::from_secs(5), waiter).await.unwrap().unwrap();
    assert_eq!(r.error.as_deref(), Some("locked"), "{r:?}");
    assert!(chrome.log().closed && chrome.log().screencast_stopped == 1);

    let chrome = site();
    let b = broker(&chrome, Some(&root_owned_exe()), StepTiming { lifetime: Duration::from_millis(400), ..timing() });
    let step = stopped_at_the_code(&b).await;
    let r = b.handle(&session(std::path::Path::new("/bin/sh")), req(serde_json::json!({"verb": "login_continue", "step": step}))).await;
    assert_eq!(r.error.as_deref(), Some("operator_step_expired"), "{r:?}");
    assert!(chrome.log().closed);
    // Only clients collect a step.
    let r = b.handle(&operator(), req(serde_json::json!({"verb": "login_continue", "step": "x"}))).await;
    assert_eq!(r.error.as_deref(), Some("not_allowed"));
}

/// A code page that sends the operator off the reference's origins ends the
/// step with a refused destination and hands nothing over.
#[tokio::test]
async fn a_step_that_leaves_the_origins_hands_nothing_over() {
    let chrome = site().page(
        CODE_PAGE,
        FPage { fields: vec![("otp", CODE_PAGE.into())], on_code: Some("https://evil.example.net/landing".into()), ..Default::default() },
    );
    let b = broker(&chrome, Some(&root_owned_exe()), timing());
    let step = stopped_at_the_code(&b).await;
    let r = b
        .handle(&dashboard(), input_req(&step, serde_json::json!([{"kind": "key", "action": "down", "key": "Enter", "code": "Enter"}])))
        .await;
    assert!(r.ok, "{r:?}");
    let r = b.handle(&session(std::path::Path::new("/bin/sh")), req(serde_json::json!({"verb": "login_continue", "step": step}))).await;
    assert_eq!(r.error.as_deref(), Some("destination_refused"), "{r:?}");
    assert!(r.storage_state.is_none());
    assert!(chrome.log().requests.iter().any(|(u, _, blocked)| u.starts_with("https://evil.example.net/") && *blocked));
}

/// The dashboard unlocks and locks like the operator's terminal; its failed
/// unlocks count in the locked period's status (the failed-unlock item).
/// From a session, with the dashboard's own executable, it is refused.
#[tokio::test]
async fn the_dashboard_unlocks_and_locks() {
    let chrome = site();
    let b = broker(&chrome, Some(&root_owned_exe()), timing());
    assert_eq!(b.handle(&session(&root_owned_exe()), unlock_req(MASTER)).await.error.as_deref(), Some("not_allowed"));
    assert_eq!(b.handle(&dashboard(), unlock_req("wrong")).await.error.as_deref(), Some("bad_unlock"));
    let st = b.handle(&dashboard(), Request::Status).await.state.unwrap();
    assert_eq!((st.unlocked, st.failed_in_episode, st.failed_unlocks), (false, 1, 1));
    assert!(b.handle(&dashboard(), unlock_req(MASTER)).await.ok);
    let st = b.handle(&dashboard(), Request::Status).await.state.unwrap();
    assert!(st.unlocked && st.failed_in_episode == 0);
    assert!(!b.handle(&session(&root_owned_exe()), Request::Lock).await.ok);
    assert!(b.handle(&dashboard(), Request::Lock).await.ok);
    let st = b.handle(&dashboard(), Request::Status).await.state.unwrap();
    assert!(!st.unlocked && st.failed_in_episode == 0, "a new locked period starts at zero");
    // Without [dashboard], the workspace user never unlocks (review M2).
    let b = broker(&site(), None, timing());
    assert_eq!(b.handle(&dashboard(), unlock_req(MASTER)).await.error.as_deref(), Some("not_allowed"));
}
