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
