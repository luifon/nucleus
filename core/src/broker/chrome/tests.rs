//! The CDP driver under the login procedure, against the scripted peer.

use super::fake_cdp::{FPage, FakeChrome};
use crate::broker::allowlist::LoginRef;
use crate::broker::browser::LoginBrowser;
use crate::broker::login::{LoginFailure, login};
use crate::broker::origin::HttpsOrigin;
use crate::broker::secret::Secret;
use crate::broker::store::LoginItem;

const LOGIN: &str = "https://login.example.com/signin";
const POST: &str = "https://login.example.com/session";
const HOME: &str = "https://www.example.com/home";
const EVIL: &str = "https://evil.example.net/collect";
const PASS: &str = "S1te-pass-Qx9";
const USER: &str = "agent-user";

fn reference() -> LoginRef {
    LoginRef {
        reference: "site".into(),
        item: "i".into(),
        origins: vec![HttpsOrigin::parse("https://login.example.com").unwrap(), HttpsOrigin::parse("https://www.example.com").unwrap()],
        login_url: url::Url::parse(LOGIN).unwrap(),
    }
}

fn item() -> LoginItem {
    LoginItem { username: Secret::new(USER.into()), password: Secret::new(PASS.into()) }
}

fn form() -> FPage {
    FPage {
        fields: vec![("username", LOGIN.into()), ("password", LOGIN.into())],
        action: Some(POST.into()),
        cookies: vec![("login.example.com".into(), "pre".into())],
        ..Default::default()
    }
}

fn after_login() -> FPage {
    FPage { redirect: Some(HOME.into()), cookies: vec![("login.example.com".into(), "sid".into())], ..Default::default() }
}

fn home() -> FPage {
    FPage {
        cookies: vec![(".example.com".into(), "auth".into()), ("tracker.example.net".into(), "t".into())],
        local_storage: vec![("seen".into(), "1".into())],
        ..Default::default()
    }
}

fn site() -> FakeChrome {
    FakeChrome::default().page(LOGIN, form()).page(POST, after_login()).page(HOME, home())
}

/// No request that carried anything left for another origin.
fn nothing_sent_outside(b: &FakeChrome) {
    for (url, body, blocked) in &b.log().requests {
        let ours = url.starts_with("https://login.example.com/") || url.starts_with("https://www.example.com/");
        assert!(ours || *blocked, "a request left for {url} with {body:?}");
    }
}

#[tokio::test]
async fn logs_in_and_hands_back_only_permitted_state() {
    let b = site();
    let state = login(&b, &reference(), &item()).await.unwrap();
    let names: Vec<_> = state.cookies.iter().map(|c| (c.domain.as_str(), c.name.as_str())).collect();
    assert!(names.contains(&("login.example.com", "sid")) && names.contains(&(".example.com", "auth")), "{names:?}");
    assert!(!names.iter().any(|(d, _)| d.contains("example.net")), "{names:?}");
    assert_eq!(state.origins.iter().map(|o| o.origin.as_str()).collect::<Vec<_>>(), ["https://www.example.com"]);
    let log = b.log();
    assert_eq!(log.fills, [(LOGIN.to_string(), USER.to_string()), (LOGIN.to_string(), PASS.to_string())]);
    // The page was armed before it ran, and the context was closed.
    assert!(log.runs.iter().all(|(_, armed)| *armed) && !log.runs.is_empty(), "{:?}", log.runs);
    assert!(log.closed);
    let posted = log.requests.iter().find(|r| r.0 == POST).unwrap();
    assert_eq!(posted.1, [USER, PASS]);
}

#[tokio::test]
async fn requests_fail_closed_until_the_restriction_is_set() {
    let b = site();
    let mut ctx = b.new_context().await.unwrap();
    let urls = ctx.navigate(&url::Url::parse(LOGIN).unwrap()).await.unwrap();
    assert!(b.log().requests.iter().all(|r| r.2), "a request passed before the restriction");
    assert!(urls.iter().any(|u| u.scheme() == "chrome-error"));
    ctx.restrict_requests(&reference().origins).await.unwrap();
    let urls = ctx.navigate(&url::Url::parse(LOGIN).unwrap()).await.unwrap();
    assert_eq!(urls.last().unwrap().as_str(), LOGIN);
    ctx.close().await;
}

#[tokio::test]
async fn destination_binding_on_the_real_driver() {
    let cases: Vec<(&str, FakeChrome)> = vec![
        // The login URL redirects to another origin: the hop is failed.
        ("redirect", FakeChrome::default().page(LOGIN, FPage { redirect: Some(EVIL.into()), ..Default::default() })),
        // A script on the login page navigates away after the load.
        ("script-redirect", FakeChrome::default().page(LOGIN, FPage { script_redirect: Some(EVIL.into()), ..form() })),
        // The form posts to another origin: nothing typed.
        ("form-elsewhere", FakeChrome::default().page(LOGIN, FPage { action: Some(EVIL.into()), ..form() })),
        // A script rewrites the destination after the fill: nothing sent.
        ("action-after-fill", FakeChrome::default().page(LOGIN, FPage { action_after_fill: Some(EVIL.into()), ..form() }).page(EVIL, after_login())),
        // A 307 from the permitted endpoint re-sends the body elsewhere.
        ("post-307", FakeChrome::default().page(LOGIN, form()).page(POST, FPage { post_redirect: Some(EVIL.into()), ..Default::default() })),
        // The form sits in a frame of another origin (same process).
        (
            "frame",
            FakeChrome::default().page(
                LOGIN,
                FPage {
                    fields: vec![("password", EVIL.into())],
                    frame: Some((EVIL.into(), false)),
                    ..Default::default()
                },
            ),
        ),
        // The form sits in an out-of-process frame of another origin.
        (
            "oopif",
            FakeChrome::default().page(
                LOGIN,
                FPage { fields: vec![("password", EVIL.into())], frame: Some((EVIL.into(), true)), ..Default::default() },
            ),
        ),
    ];
    for (name, b) in cases {
        let r = login(&b, &reference(), &item()).await;
        assert_eq!(r.err(), Some(LoginFailure::Destination), "{name}");
        nothing_sent_outside(&b);
        let log = b.log();
        assert!(log.fills.iter().all(|(f, _)| !f.starts_with("https://evil.")), "{name}: typed into {:?}", log.fills);
        if matches!(name, "form-elsewhere" | "frame" | "oopif") {
            assert!(log.fills.iter().all(|(_, v)| v != PASS), "{name}: password typed");
        }
        // Review T2: the submit function compares the destination in the
        // same call, so a changed destination is never even requested.
        if name == "action-after-fill" {
            assert!(!log.requests.iter().any(|r| r.0 == EVIL), "{name}: the submit went out: {:?}", log.requests);
        }
        assert!(log.runs.iter().all(|(_, armed)| *armed), "{name}: a target ran unarmed");
        assert!(log.closed, "{name}");
    }
}

#[tokio::test]
async fn a_page_script_cannot_send_the_password_out() {
    let b = FakeChrome::default().page(LOGIN, FPage { exfil: Some(EVIL.into()), ..form() }).page(POST, after_login()).page(HOME, home());
    login(&b, &reference(), &item()).await.unwrap();
    let log = b.log();
    let exfil = log.requests.iter().find(|r| r.0 == EVIL).expect("the script tried");
    assert!(exfil.2, "the exfiltration request was not blocked");
}

#[tokio::test]
async fn second_step_and_rejection() {
    let b = FakeChrome::default()
        .page(LOGIN, form())
        .page(POST, FPage { fields: vec![("otp", POST.into())], ..Default::default() });
    assert_eq!(login(&b, &reference(), &item()).await.err(), Some(LoginFailure::NeedsOperator));
    let b = FakeChrome::default().page(LOGIN, form()).page(POST, FPage { fields: vec![("password", POST.into())], ..Default::default() });
    assert_eq!(login(&b, &reference(), &item()).await.err(), Some(LoginFailure::Rejected));
}

#[tokio::test]
async fn username_alone_first_then_password() {
    let b = FakeChrome::default()
        .page(LOGIN, FPage { fields: vec![("username", LOGIN.into())], action: Some("https://login.example.com/next".into()), ..Default::default() })
        .page(
            "https://login.example.com/next",
            FPage { fields: vec![("password", "https://login.example.com/next".into())], action: Some(POST.into()), ..Default::default() },
        )
        .page(POST, after_login())
        .page(HOME, home());
    login(&b, &reference(), &item()).await.unwrap();
    assert_eq!(b.log().fills.len(), 2);
}

/// Review M1: a site that copies the typed password into its storage (an
/// autosave library, an old "remember me" cookie) gets the login refused and
/// nothing is handed back, whatever the encoding.
#[tokio::test]
async fn a_site_that_stores_the_password_hands_back_nothing() {
    use base64::Engine;
    for stored in [PASS.to_string(), base64::engine::general_purpose::STANDARD.encode(format!("{{\"pw\":\"{PASS}\"}}"))] {
        let mut h = home();
        h.local_storage.push(("form-autosave".into(), stored.clone()));
        let b = FakeChrome::default().page(LOGIN, form()).page(POST, after_login()).page(HOME, h);
        assert_eq!(login(&b, &reference(), &item()).await.err(), Some(LoginFailure::SecretInState), "{stored}");
        assert!(b.log().closed);
    }
}

/// Review T2: the frame navigates to another origin between the broker's
/// check and the fill; the fill function's own origin check refuses.
#[tokio::test]
async fn the_fill_refuses_a_frame_that_moved_after_the_check() {
    let frame = "https://login.example.com/frame";
    let b = FakeChrome::default().page(
        LOGIN,
        FPage {
            fields: vec![("password", frame.into())],
            frame: Some((frame.into(), false)),
            action: Some(POST.into()),
            frame_after_check: Some(EVIL.into()),
            ..Default::default()
        },
    );
    assert!(matches!(login(&b, &reference(), &item()).await.err(), Some(LoginFailure::Browser(_))));
    assert!(b.log().fills.is_empty(), "{:?}", b.log().fills);
}

/// Review T4: a target whose interception cannot be turned on is never let
/// run, and the login fails.
#[tokio::test]
async fn a_target_whose_interception_fails_never_runs() {
    let b = FakeChrome { fail_fetch_enable: vec!["s-main".into()], ..site() };
    assert!(matches!(login(&b, &reference(), &item()).await.err(), Some(LoginFailure::Browser(_))));
    let log = b.log();
    assert!(!log.runs.iter().any(|(s, _)| s == "s-main"), "{:?}", log.runs);
    assert!(log.fills.is_empty());
}

/// Review L3 and T4: a worker is armed (interception and its own
/// auto-attach) before it runs; a target of a type that cannot be armed
/// stays paused. A dedicated worker has no `Fetch` domain (as on Chrome):
/// started by the armed page it runs under the page's interception, with
/// its own auto-attach; started by a worker it stays paused.
#[tokio::test]
async fn workers_are_armed_and_other_targets_stay_paused() {
    let b = FakeChrome::default()
        .page(LOGIN, FPage { targets: vec!["worker", "service_worker", "worklet", "other", "nested_worker"], ..form() })
        .page(POST, after_login())
        .page(HOME, home());
    login(&b, &reference(), &item()).await.unwrap();
    let log = b.log();
    assert!(log.runs.iter().any(|(r, armed)| r == "s-t1-service_worker" && *armed), "{:?}", log.runs);
    assert!(log.runs.iter().any(|(r, armed)| r == "s-t0-worker" && !*armed), "{:?}", log.runs);
    for s in ["s-t0-worker", "s-t1-service_worker"] {
        assert!(log.auto_attach.iter().any(|a| a == s), "{s}: {:?}", log.auto_attach);
    }
    for s in ["s-t2-worklet", "s-t3-other", "s-t4-nested_worker"] {
        assert!(!log.runs.iter().any(|(r, _)| r == s), "{s} ran: {:?}", log.runs);
    }
}
