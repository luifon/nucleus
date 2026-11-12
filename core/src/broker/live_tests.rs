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
/// The dashboard's own OS user (review H2: never the workspace user).
const DASH: u32 = 281;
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

fn allowlist(dashboard: Option<&std::path::Path>, unlock: bool) -> Allowlist {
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
        text.push_str(&format!("[dashboard]\nuid = {DASH}\nexecutable = \"{}\"\nunlock = {unlock}\n", exe.display()));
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
    broker_with(chrome, dashboard, false, t)
}

/// `unlock`: `[dashboard] unlock = true`.
fn broker_with(chrome: &FakeChrome, dashboard: Option<&std::path::Path>, unlock: bool, t: StepTiming) -> Arc<Broker> {
    let store = Arc::new(FakeStore::new(MASTER, "mac").item("item-site", &["mac"], &[("username", USER), ("password", PASS)]));
    Arc::new(Broker::new(Arc::new(store), Arc::new(chrome.clone()), allowlist(dashboard, unlock), vec![0, BROKER_UID]).with_step_timing(t))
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

/// The dashboard: its own OS user, its registered executable, started by
/// launchd.
fn dashboard() -> Caller {
    caller(DASH, &root_owned_exe(), vec![])
}

/// Review H2: a process of the workspace user that left the session's
/// ancestry (a `tmux` window, a reminder condition) and runs the
/// dashboard's registered executable. Before the fix it passed as the
/// dashboard.
fn detached_workspace_process() -> Caller {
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
    let st = b.handle(&dashboard(), Request::Status).await.state.unwrap();
    assert_eq!((st.operator_steps, st.dashboard), (1, true));
    assert!(!b.handle(&operator(), Request::Status).await.state.unwrap().dashboard, "the flag is the caller's");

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
        caller(DASH, &root_owned_exe(), vec![proc(330, "/opt/u/.local/share/claude/versions/2.1.300"), proc(200, "/bin/zsh")]);
    let other_exe = caller(DASH, std::path::Path::new("/usr/local/bin/nucleus"), vec![]);
    for (who, c) in [
        ("session", session(std::path::Path::new("/usr/local/bin/nucleus"))),
        ("session running the dashboard's executable", session(&root_owned_exe())),
        ("detached workspace-user process running the dashboard's executable", detached_workspace_process()),
        ("the dashboard user under a claude ancestor", with_claude),
        ("another executable of the dashboard user", other_exe),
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
    assert!(resp.message.unwrap().contains("may not use the broker"), "its uid is unknown to this broker");
    assert_eq!(b.handle(&dashboard(), Request::Status).await.error.as_deref(), Some("not_allowed"));

    // A registered executable an untrusted user owns is not accepted.
    let dir = tempfile::tempdir().unwrap();
    let own = dir.path().canonicalize().unwrap().join("nucleus");
    std::fs::write(&own, "#!/bin/sh\n").unwrap();
    let chrome = site();
    let b = broker(&chrome, Some(&own), timing());
    let step = stopped_at_the_code(&b).await;
    let resp = b.handle(&caller(DASH, &own, vec![]), frame_req(&step, 0)).await;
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

/// With `unlock = true` the dashboard unlocks and locks like the operator's
/// terminal; its failed unlocks count in the locked period's status (the
/// failed-unlock item). From a session, with the dashboard's own
/// executable, it is refused.
#[tokio::test]
async fn the_dashboard_unlocks_and_locks_when_its_unlock_is_on() {
    let chrome = site();
    let b = broker_with(&chrome, Some(&root_owned_exe()), true, timing());
    let st = b.handle(&dashboard(), Request::Status).await.state.unwrap();
    assert!(st.dashboard && st.dashboard_unlock);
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
    // Without [dashboard], no dashboard unlocks (review M2).
    let b = broker(&site(), None, timing());
    assert_eq!(b.handle(&dashboard(), unlock_req(MASTER)).await.error.as_deref(), Some("not_allowed"));
}

/// The default (review H1): `[dashboard]` without `unlock` lets the
/// dashboard lock and use the live view, never unlock; the terminal of the
/// operator's OS user unlocks. The workspace user's dashboard is not the
/// dashboard at all.
#[tokio::test]
async fn the_dashboard_unlock_is_off_by_default() {
    let b = broker(&site(), Some(&root_owned_exe()), timing());
    let st = b.handle(&dashboard(), Request::Status).await.state.unwrap();
    assert!(st.dashboard && !st.dashboard_unlock, "{st:?}");
    let r = b.handle(&dashboard(), unlock_req(MASTER)).await;
    assert_eq!(r.error.as_deref(), Some("not_allowed"), "{r:?}");
    assert!(r.message.unwrap().contains("unlock = false"));
    assert_eq!(b.handle(&dashboard(), Request::Status).await.state.unwrap().failed_unlocks, 0, "nothing was tried");
    assert!(b.handle(&operator(), unlock_req(MASTER)).await.ok, "the operator's terminal unlocks");
    // The workspace user's own dashboard (a client) sees no dashboard
    // rights in its status.
    let st = b.handle(&detached_workspace_process(), Request::Status).await.state.unwrap();
    assert!(!st.dashboard && !st.dashboard_unlock);
}

/// Review H2: a detached process of the workspace user running the
/// registered dashboard executable gets none of the dashboard verbs: no
/// lock, no unlock, no steps, frames or input, and no unlock attempt that
/// could count toward a back-off.
#[tokio::test]
async fn a_detached_workspace_process_gets_no_dashboard_verb() {
    let chrome = site();
    let b = broker_with(&chrome, Some(&root_owned_exe()), true, timing());
    let step = stopped_at_the_code(&b).await;
    let attacker = detached_workspace_process();
    for r in [
        Request::Lock,
        unlock_req("guess"),
        Request::Steps,
        frame_req(&step, 0),
        input_req(&step, serde_json::json!([{"kind": "text", "text": "1"}])),
    ] {
        let verb = r.verb();
        let resp = b.handle(&attacker, r).await;
        assert_eq!(resp.error.as_deref(), Some("not_allowed"), "{verb}: {resp:?}");
        assert!(resp.frame.is_none() && resp.steps.is_none());
    }
    let st = b.handle(&operator(), Request::Status).await.state.unwrap();
    assert!(st.unlocked, "the lock was refused");
    assert_eq!(st.failed_unlocks, 0, "no guess reached the store");
    assert!(chrome.log().inputs.is_empty());
}

/// Review H2/M6: the dashboard's failed unlocks have their own back-off,
/// so they cannot block the operator's terminal; and no unlock is tried
/// while the broker is unlocked (a guess there would never be alerted).
#[tokio::test]
async fn dashboard_failures_never_block_the_terminal_and_no_unlock_while_unlocked() {
    let b = broker_with(&site(), Some(&root_owned_exe()), true, timing());
    for _ in 0..super::service::MAX_FAILED_UNLOCKS {
        assert_eq!(b.handle(&dashboard(), unlock_req("wrong")).await.error.as_deref(), Some("bad_unlock"));
    }
    let r = b.handle(&dashboard(), unlock_req(MASTER)).await;
    assert!(r.message.as_deref().unwrap_or_default().contains("too many failed unlocks"), "{r:?}");
    assert!(b.handle(&dashboard(), Request::Status).await.state.unwrap().unlock_blocked_secs > 0);
    assert_eq!(b.handle(&operator(), Request::Status).await.state.unwrap().unlock_blocked_secs, 0, "the terminal is not blocked");
    assert!(b.handle(&operator(), unlock_req(MASTER)).await.ok, "the terminal still unlocks");
    let before = b.handle(&operator(), Request::Status).await.state.unwrap().failed_unlocks;
    for who in [operator(), dashboard()] {
        let r = b.handle(&who, unlock_req("guess-while-unlocked")).await;
        assert_eq!(r.error.as_deref(), Some("already_unlocked"), "{r:?}");
    }
    assert_eq!(b.handle(&operator(), Request::Status).await.state.unwrap().failed_unlocks, before);
}

/// Review M4: the moment a lock is answered, frames and input of every
/// step are refused, before the step's watch task has run.
#[tokio::test]
async fn a_lock_closes_frames_and_input_at_once() {
    let chrome = site();
    let b = broker(&chrome, Some(&root_owned_exe()), StepTiming { poll: Duration::from_secs(30), ..timing() });
    let step = stopped_at_the_code(&b).await;
    assert!(b.handle(&dashboard(), frame_req(&step, 0)).await.frame.is_some());
    assert!(b.handle(&operator(), Request::Lock).await.ok);
    assert_eq!(b.handle(&dashboard(), frame_req(&step, 0)).await.error.as_deref(), Some("step_ended"));
    let r = b.handle(&dashboard(), input_req(&step, serde_json::json!([{"kind": "text", "text": CODE}]))).await;
    assert_eq!(r.error.as_deref(), Some("step_ended"));
    assert!(b.handle(&dashboard(), Request::Steps).await.steps.unwrap().is_empty());
    assert!(chrome.log().inputs.is_empty());
}

/// Review M4: once the page navigated away from the held login page, no
/// input reaches it: not the logged-in page before the step's check runs,
/// and not another page of the permitted origins that asks for a code.
#[tokio::test]
async fn input_stops_when_the_page_leaves_the_held_login_page() {
    let enter = serde_json::json!([{"kind": "key", "action": "down", "key": "Enter", "code": "Enter"}]);
    // The logged-in page, before the (slow) check notices the end.
    let chrome = site();
    let b = broker(&chrome, Some(&root_owned_exe()), StepTiming { poll: Duration::from_secs(30), ..timing() });
    let step = stopped_at_the_code(&b).await;
    assert!(b.handle(&dashboard(), input_req(&step, serde_json::json!([{"kind": "text", "text": CODE}]))).await.ok);
    assert!(b.handle(&dashboard(), input_req(&step, enter.clone())).await.ok);
    tokio::time::sleep(Duration::from_millis(200)).await;
    let r = b.handle(&dashboard(), input_req(&step, serde_json::json!([{"kind": "mouse", "action": "down", "x": 5.0, "y": 5.0}]))).await;
    assert_eq!(r.error.as_deref(), Some("step_ended"), "{r:?}");
    assert_eq!(chrome.log().inputs.len(), 2, "nothing after the navigation reached the page");

    // Another code page of the permitted origins ("add a phone"): the step
    // keeps waiting, but input is closed.
    const OTHER: &str = "https://www.example.com/settings/add-phone";
    let chrome = site()
        .page(CODE_PAGE, FPage { fields: vec![("otp", CODE_PAGE.into())], on_code: Some(OTHER.into()), ..Default::default() })
        .page(OTHER, FPage { fields: vec![("otp", OTHER.into())], ..Default::default() });
    let b = broker(&chrome, Some(&root_owned_exe()), timing());
    let step = stopped_at_the_code(&b).await;
    assert!(b.handle(&dashboard(), input_req(&step, enter.clone())).await.ok);
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(b.handle(&dashboard(), Request::Steps).await.steps.unwrap().len(), 1, "the step still waits");
    let r = b.handle(&dashboard(), input_req(&step, serde_json::json!([{"kind": "text", "text": "5"}]))).await;
    assert_eq!(r.error.as_deref(), Some("step_ended"), "{r:?}");
    assert_eq!(chrome.log().inputs.len(), 1);
}

/// Review M3: a single-page login whose code field appears under the
/// password field the broker filled. The password field is emptied before
/// the live view starts, so no frame shows the store's password, even with
/// "show password" pressed; a page that puts the password back is not
/// shown at all (no step, the browser closes).
#[tokio::test]
async fn the_live_view_never_shows_the_filled_password() {
    const SPA: &str = "https://login.example.com/spa";
    const SPA_POST: &str = "https://login.example.com/spa/step";
    let spa = |refills: bool| {
        FakeChrome::default()
            .page(SPA, FPage { fields: vec![("username", SPA.into()), ("password", SPA.into())], action: Some(SPA_POST.into()), ..Default::default() })
            .page(
                SPA_POST,
                FPage {
                    fields: vec![("password", SPA_POST.into()), ("otp", SPA_POST.into())],
                    keeps_filled: true,
                    shows_password: true,
                    refills_password: refills,
                    ..Default::default()
                },
            )
    };
    let allow = |exe: &std::path::Path| {
        Allowlist::parse(&format!(
            "client_uids = [{CLIENT}]\noperator_uid = {OPERATOR}\n[[login]]\nreference = \"two-factor\"\nitem = \"item-site\"\norigins = [\"https://login.example.com\"]\nlogin_url = \"{SPA}\"\n[dashboard]\nuid = {DASH}\nexecutable = \"{}\"\n",
            exe.display()
        ))
        .unwrap()
    };
    let make = |chrome: &FakeChrome| {
        let store = Arc::new(FakeStore::new(MASTER, "mac").item("item-site", &["mac"], &[("username", USER), ("password", PASS)]));
        Arc::new(Broker::new(Arc::new(store), Arc::new(chrome.clone()), allow(&root_owned_exe()), vec![0, BROKER_UID]).with_step_timing(timing()))
    };

    let chrome = spa(false);
    let b = make(&chrome);
    let step = stopped_at_the_code(&b).await;
    let mut after = 0;
    for _ in 0..3 {
        let f = b.handle(&dashboard(), frame_req(&step, after)).await.frame.expect("a frame");
        after = f.seq;
        let pixels = decode(&f);
        assert!(pixels.contains(SPA_POST) && !pixels.contains(PASS), "{pixels}");
        assert!(b.handle(&dashboard(), input_req(&step, serde_json::json!([{"kind": "mouse", "action": "down", "x": 9.0, "y": 9.0}]))).await.ok);
    }
    assert_eq!(chrome.log().cleared, 1);

    let chrome = spa(true);
    let b = make(&chrome);
    assert!(b.handle(&operator(), unlock_req(MASTER)).await.ok);
    let r = b.handle(&session(std::path::Path::new("/usr/local/bin/nucleus")), req(serde_json::json!({"verb": "login", "reference": "two-factor"}))).await;
    assert_eq!(r.error.as_deref(), Some("needs_operator"));
    assert!(r.step.is_none(), "a page that keeps the password filled is not shown");
    assert!(chrome.log().closed && chrome.log().screencast_started == 0);
}

/// Review H2: the page keeps the password in its own state and writes it
/// back into its shown field on the render that the operator's first input
/// causes. No frame taken after that is sent: the check before each frame
/// finds the password, the live view stops, takes no more input, and the
/// step ends with `password_shown`.
#[tokio::test]
async fn the_live_view_stops_when_the_page_shows_the_password_again() {
    const SPA: &str = "https://login.example.com/spa";
    const SPA_POST: &str = "https://login.example.com/spa/step";
    let chrome = FakeChrome::default()
        .page(SPA, FPage { fields: vec![("username", SPA.into()), ("password", SPA.into())], action: Some(SPA_POST.into()), ..Default::default() })
        .page(
            SPA_POST,
            FPage {
                fields: vec![("password", SPA_POST.into()), ("otp", SPA_POST.into())],
                keeps_filled: true,
                shows_password: true,
                refills_on_input: true,
                ..Default::default()
            },
        );
    let allow = Allowlist::parse(&format!(
        "client_uids = [{CLIENT}]\noperator_uid = {OPERATOR}\n[[login]]\nreference = \"two-factor\"\nitem = \"item-site\"\norigins = [\"https://login.example.com\"]\nlogin_url = \"{SPA}\"\n[dashboard]\nuid = {DASH}\nexecutable = \"{}\"\n",
        root_owned_exe().display()
    ))
    .unwrap();
    let store = Arc::new(FakeStore::new(MASTER, "mac").item("item-site", &["mac"], &[("username", USER), ("password", PASS)]));
    let b = Arc::new(Broker::new(Arc::new(store), Arc::new(chrome.clone()), allow, vec![0, BROKER_UID]).with_step_timing(timing()));
    let step = stopped_at_the_code(&b).await;
    let f = b.handle(&dashboard(), frame_req(&step, 0)).await.frame.expect("a first frame");
    assert!(!decode(&f).contains(PASS));
    assert!(b.handle(&dashboard(), input_req(&step, serde_json::json!([{"kind": "mouse", "action": "down", "x": 9.0, "y": 9.0}]))).await.ok);
    // The page re-rendered with the password: no frame shows it.
    for _ in 0..3 {
        let r = b.handle(&dashboard(), frame_req(&step, f.seq)).await;
        if let Some(f) = &r.frame {
            assert!(!decode(f).contains(PASS), "a frame showed the password: {}", decode(f));
        }
    }
    assert!(chrome.log().screencast_stopped >= 1, "the screencast was not stopped");
    let r = b.handle(&dashboard(), input_req(&step, serde_json::json!([{"kind": "text", "text": "1"}]))).await;
    assert_eq!(r.error.as_deref(), Some("step_ended"), "{r:?}");
    let r = b.handle(&session(std::path::Path::new("/usr/local/bin/nucleus")), req(serde_json::json!({"verb": "login_continue", "step": step}))).await;
    assert_eq!(r.error.as_deref(), Some("password_shown"), "{r:?}");
    no_secret(&r);
    assert!(chrome.log().closed);
}
