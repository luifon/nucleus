//! The adapter against the fake server (never a real store).

use super::fake::{self, EMAIL, FakeServer, Item, ORG, OTHER_ORG, PASSWORD};
use super::*;

fn cfg(org: &str) -> StoreConfig {
    StoreConfig {
        url: Url::parse("https://store.example.invalid/").unwrap(),
        email: EMAIL.to_uppercase(),
        organization_id: org.into(),
        device_id: Some("33333333-3333-3333-3333-333333333333".into()),
        ca_file: None,
        kdf: "pbkdf2".into(),
        kdf_iterations: fake::ITERATIONS,
        kdf_memory_mib: None,
        kdf_parallelism: None,
    }
}

async fn server() -> FakeServer {
    let s = FakeServer::start().await;
    let item = |id, org, visible, item_key| Item {
        id,
        org,
        username: "agent-user",
        password: "site pw 9f3c1a",
        fields: &[("api_token", "tok-77aa-value")],
        item_key,
        visible,
    };
    s.add(item("aaaaaaaa-0000-0000-0000-000000000001", Some(ORG), true, false));
    s.add(item("aaaaaaaa-0000-0000-0000-000000000002", Some(ORG), true, true));
    // In the organization but not shared to this machine's collection.
    s.add(item("aaaaaaaa-0000-0000-0000-000000000003", Some(ORG), false, false));
    // Readable by the account, but in another organization or personal.
    s.add(item("aaaaaaaa-0000-0000-0000-000000000004", Some(OTHER_ORG), true, false));
    s.add(item("aaaaaaaa-0000-0000-0000-000000000005", None, true, false));
    s
}

/// Request bodies and headers only (review T3: what the adapter keeps in
/// memory is not observable here).
#[tokio::test]
async fn unlocks_fetches_by_reference_and_never_sends_the_master_password() {
    let s = server().await;
    let vw = Vaultwarden::for_test(s.url(), &cfg(ORG));
    vw.ping().await.unwrap();
    let u = vw.unlock(&Secret::new(PASSWORD.into())).await.unwrap();

    let l = u.login("aaaaaaaa-0000-0000-0000-000000000001").await.unwrap();
    assert_eq!((l.username.expose(), l.password.expose()), ("agent-user", "site pw 9f3c1a"));
    // An item with its own key.
    let l = u.login("aaaaaaaa-0000-0000-0000-000000000002").await.unwrap();
    assert_eq!(l.password.expose(), "site pw 9f3c1a");
    assert_eq!(u.field("aaaaaaaa-0000-0000-0000-000000000002", "api_token").await.unwrap().expose(), "tok-77aa-value");
    assert_eq!(u.field("aaaaaaaa-0000-0000-0000-000000000001", "password").await.unwrap().expose(), "site pw 9f3c1a");
    assert_eq!(u.field("aaaaaaaa-0000-0000-0000-000000000001", "nope").await.unwrap_err(), StoreError::NotFound);

    // Each fetch went to the server: no cache.
    let n = |s: &FakeServer| s.requests().iter().filter(|r| r.path.starts_with("/api/ciphers/")).count();
    let before = n(&s);
    u.login("aaaaaaaa-0000-0000-0000-000000000001").await.unwrap();
    assert_eq!(n(&s), before + 1);

    // The master password never left the process; the e-mail went
    // lowercase; no proxy or cookie headers.
    for r in s.requests() {
        assert!(!r.body.contains(PASSWORD) && !r.body.contains(&url::form_urlencoded::byte_serialize(PASSWORD.as_bytes()).collect::<String>()));
        assert!(!r.headers.to_ascii_lowercase().contains("cookie"));
    }
    let token = s.requests().into_iter().find(|r| r.path == "/identity/connect/token").unwrap();
    assert!(token.body.contains("grant_type=password") && token.body.contains(&url::form_urlencoded::byte_serialize(EMAIL.as_bytes()).collect::<String>()));
}

/// Review T3: the collection limit is the server's (the fake answers 404
/// for an item outside the machine's collection); the organization check
/// and the id check are the adapter's own.
#[tokio::test]
async fn the_server_limits_collections_and_the_adapter_organizations() {
    let s = server().await;
    let u = Vaultwarden::for_test(s.url(), &cfg(ORG)).unlock(&Secret::new(PASSWORD.into())).await.unwrap();
    for id in [
        "aaaaaaaa-0000-0000-0000-000000000003", // not in this machine's collection
        "aaaaaaaa-0000-0000-0000-000000000004", // another organization
        "aaaaaaaa-0000-0000-0000-000000000005", // the account's own item
        "aaaaaaaa-0000-0000-0000-00000000ffff", // no such item
        "../accounts/profile",                  // not an id
    ] {
        assert_eq!(u.login(id).await.err(), Some(StoreError::NotFound), "{id}");
    }
}

#[tokio::test]
async fn wrong_password_wrong_org_and_outage() {
    let s = server().await;
    let vw = Vaultwarden::for_test(s.url(), &cfg(ORG));
    assert_eq!(vw.unlock(&Secret::new("wrong".into())).await.err(), Some(StoreError::BadUnlock));
    // An organization the account is not a member of.
    let other = Vaultwarden::for_test(s.url(), &cfg(OTHER_ORG));
    assert!(matches!(other.unlock(&Secret::new(PASSWORD.into())).await.err(), Some(StoreError::Other(_))));
    // Nothing listens: unreachable, for ping and unlock.
    let dead = {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let p = l.local_addr().unwrap().port();
        drop(l);
        Url::parse(&format!("http://127.0.0.1:{p}/")).unwrap()
    };
    let vw = Vaultwarden::for_test(dead, &cfg(ORG));
    assert_eq!(vw.ping().await.unwrap_err(), StoreError::Unreachable);
    assert_eq!(vw.unlock(&Secret::new(PASSWORD.into())).await.err(), Some(StoreError::Unreachable));
}

#[tokio::test]
async fn an_expiring_token_is_renewed_with_the_refresh_token() {
    let s = server().await;
    s.state.lock().unwrap().short_tokens = true;
    let u = Vaultwarden::for_test(s.url(), &cfg(ORG)).unlock(&Secret::new(PASSWORD.into())).await.unwrap();
    u.login("aaaaaaaa-0000-0000-0000-000000000001").await.unwrap();
    u.login("aaaaaaaa-0000-0000-0000-000000000001").await.unwrap();
    let renewals = s.requests().iter().filter(|r| r.body.contains("grant_type=refresh_token")).count();
    assert_eq!(renewals, 2);
}

/// The broker end to end with the adapter: locked start, operator unlock,
/// login fetch through the store (the browser is not built here, so the
/// login fails after the fetch), all against the fake server.
#[tokio::test]
async fn the_broker_runs_on_the_adapter() {
    use crate::broker::allowlist::Allowlist;
    use crate::broker::peer::{Chain, Proc};
    use crate::broker::protocol::Request;
    use crate::broker::service::{Broker, Caller};
    let s = server().await;
    let list = Allowlist::parse(
        "client_uids = [501]\noperator_uid = 502\n[[login]]\nreference = \"site\"\nitem = \"aaaaaaaa-0000-0000-0000-000000000001\"\norigins = [\"https://login.example.com\"]\nlogin_url = \"https://login.example.com/in\"\n",
    )
    .unwrap();
    let b = Broker::new(
        std::sync::Arc::new(Vaultwarden::for_test(s.url(), &cfg(ORG))),
        std::sync::Arc::new(crate::broker::browser::NotBuiltBrowser),
        list,
        vec![0],
    );
    let p = |pid, exe: &str| Proc { pid, exe: Some(std::path::PathBuf::from(exe)) };
    let operator = Caller { uid: 502, chain: Chain { caller: p(30, "/usr/local/libexec/nucleus/nucleus"), ancestors: vec![p(20, "/bin/zsh")], complete: true } };
    let client = Caller { uid: 501, ..operator.clone() };
    let st = b.handle(&operator, Request::Status).await.state.unwrap();
    assert!(!st.unlocked && st.store_reachable);
    assert_eq!(b.handle(&client, serde_json::from_str(r#"{"verb":"login","reference":"site"}"#).unwrap()).await.error.as_deref(), Some("locked"));
    let wrong = b.handle(&operator, serde_json::from_str(r#"{"verb":"unlock","master":"nope"}"#).unwrap()).await;
    assert_eq!(wrong.error.as_deref(), Some("bad_unlock"));
    let ok = b.handle(&operator, serde_json::from_str(&format!(r#"{{"verb":"unlock","master":"{PASSWORD}"}}"#)).unwrap()).await;
    assert!(ok.ok, "{ok:?}");
    let before = s.requests().iter().filter(|r| r.path.starts_with("/api/ciphers/")).count();
    let r = b.handle(&client, serde_json::from_str(r#"{"verb":"login","reference":"site"}"#).unwrap()).await;
    assert_eq!(r.error.as_deref(), Some("browser_error"));
    assert_eq!(s.requests().iter().filter(|r| r.path.starts_with("/api/ciphers/")).count(), before + 1);
    let _ = fake::ORG;
}

#[test]
fn the_store_section_is_validated() {
    use crate::broker::allowlist::Allowlist;
    let base = "client_uids = [501]\noperator_uid = 502\n";
    let ok = format!(
        "{base}[store]\nurl = \"https://store.example.invalid\"\nemail = \"m@example.com\"\norganization_id = \"{ORG}\"\nkdf = \"pbkdf2\"\nkdf_iterations = 600000\n"
    );
    assert!(Allowlist::parse(&ok).unwrap().store.is_some());
    for bad in [
        ok.replace("https://store", "http://store"),
        ok.replace("https://store", "https://u:p@store"),
        ok.replace("organization_id", "organisation"),
        format!("{ok}ca_file = \"relative.pem\"\n"),
        format!("{base}[browser]\nexecutable = \"chrome\"\n"),
    ] {
        assert!(Allowlist::parse(&bad).is_err(), "{bad}");
    }
}

/// Review M2 and T4: a prelogin answer weaker than the pin, or of another
/// kind, or below the built-in floor, is refused before anything is derived:
/// no token request (which would carry the server hash) is made.
#[tokio::test]
async fn a_prelogin_downgrade_is_refused_before_the_hash_is_sent() {
    let s = server().await;
    let mut strict = cfg(ORG);
    strict.kdf_iterations = 800_000;
    let answers = [
        (cfg(ORG), serde_json::json!({ "kdf": 0, "kdfIterations": 5000 })),
        (strict, serde_json::json!({ "kdf": 0, "kdfIterations": fake::ITERATIONS })),
        (cfg(ORG), serde_json::json!({ "kdf": 1, "kdfIterations": 2, "kdfMemory": 15, "kdfParallelism": 1 })),
    ];
    for (c, answer) in answers {
        s.state.lock().unwrap().prelogin = Some(answer.clone());
        let r = Vaultwarden::for_test(s.url(), &c).unlock(&Secret::new(PASSWORD.into())).await;
        assert!(matches!(r.err(), Some(StoreError::Other(_))), "{answer}");
        assert!(!s.requests().iter().any(|q| q.path == "/identity/connect/token"), "a hash was sent after {answer}");
    }
    // The account's own KDF still works.
    s.state.lock().unwrap().prelogin = None;
    assert!(Vaultwarden::for_test(s.url(), &cfg(ORG)).unlock(&Secret::new(PASSWORD.into())).await.is_ok());
}

/// Review L6: an answer past the size limit is refused, not read whole.
#[tokio::test]
async fn an_oversized_answer_is_refused() {
    let s = server().await;
    let pad = "x".repeat(100 * 1024);
    s.state.lock().unwrap().prelogin = Some(serde_json::json!({ "kdf": 0, "kdfIterations": fake::ITERATIONS, "pad": pad }));
    let r = Vaultwarden::for_test(s.url(), &cfg(ORG)).unlock(&Secret::new(PASSWORD.into())).await;
    assert!(matches!(&r.as_ref().err(), Some(StoreError::Other(m)) if m.contains("larger than")), "{:?}", r.err());
    assert!(!s.requests().iter().any(|q| q.path == "/identity/connect/token"));
}
