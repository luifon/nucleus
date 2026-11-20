use super::*;
use crate::agents::profiles::ProfileKind;
use std::time::Duration;

fn owner(name: &str, services: &[&str]) -> crate::agents::profiles::Profile {
    let mut p = crate::agents::worklog::tests_support::engineer(name);
    p.kind = ProfileKind::Area;
    p.engineer = None;
    p.services = services.iter().map(|s| s.to_string()).collect();
    p
}

#[test]
fn the_list_is_checked_against_the_profiles_and_the_rules() {
    let profiles = vec![owner("ops", &["web-a", "db-b"])];
    let ok = parse(
        "[[service]]\nname = \"web-a\"\ncheck = \"http\"\nurl = \"http://localhost:8080/health\"\n\
         [[service]]\nname = \"db-b\"\ncheck = \"tcp\"\nhost = \"127.0.0.1\"\nport = 5432\nfailures = 2\nnode = \"n1\"\n",
        &profiles,
    )
    .unwrap();
    assert_eq!(ok[0].target, Target::Http { url: "http://localhost:8080/health".into(), host: "localhost".into(), expect: 200 });
    assert_eq!((ok[0].interval_secs, ok[0].failures, ok[0].recover, ok[0].owner.as_str()), (60, 3, 3, "ops"));
    assert_eq!((ok[1].failures, ok[1].node.as_deref()), (2, Some("n1")));
    for bad in [
        "[[service]]\nname = \"web-a\"\ncheck = \"http\"\nurl = \"ftp://localhost/x\"\n",
        "[[service]]\nname = \"web-a\"\ncheck = \"http\"\nurl = \"http://user:pw@localhost/x\"\n",
        "[[service]]\nname = \"other\"\ncheck = \"http\"\nurl = \"http://localhost/x\"\n",
        "[[service]]\nname = \"Web A\"\ncheck = \"http\"\nurl = \"http://localhost/x\"\n",
        "[[service]]\nname = \"db-b\"\ncheck = \"tcp\"\nhost = \"localhost\"\n",
        "[[service]]\nname = \"db-b\"\ncheck = \"ping\"\n",
        "[[service]]\nname = \"web-a\"\ncheck = \"http\"\nurl = \"http://localhost/x\"\nsecret = 1\n",
    ] {
        assert!(parse(bad, &profiles).is_err(), "{bad}");
    }
}

#[test]
fn a_test_instance_checks_only_localhost() {
    for h in ["localhost", "127.0.0.1", "::1", "[::1]"] {
        assert!(is_local(h), "{h}");
    }
    for h in ["example.invalid", "10.0.0.1", "192.0.2.1"] {
        assert!(!is_local(h), "{h}");
    }
    let far = Target::Tcp { host: "192.0.2.1".into(), port: 80 };
    assert!(check_allowed(&far, true).is_err());
    assert!(check_allowed(&far, false).is_ok());
}

/// A local HTTP server that answers every request with `response`, until
/// the returned handle is aborted.
async fn serve(response: &'static str) -> (u16, tokio::task::JoinHandle<()>, std::sync::Arc<std::sync::Mutex<Vec<String>>>) {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = l.local_addr().unwrap().port();
    let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let s2 = seen.clone();
    let h = tokio::spawn(async move {
        while let Ok((mut c, _)) = l.accept().await {
            let mut buf = vec![0u8; 4096];
            let n = c.read(&mut buf).await.unwrap_or(0);
            s2.lock().unwrap().push(String::from_utf8_lossy(&buf[..n]).to_string());
            let _ = c.write_all(response.as_bytes()).await;
        }
    });
    (port, h, seen)
}

/// ADR-049 C13: the check's pinned behaviour.
#[tokio::test]
async fn the_http_check_sends_one_plain_get_follows_no_redirect_and_reads_a_bounded_body() {
    tokio::time::timeout(Duration::from_secs(60), async {
        let (port, h, seen) = serve("HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok").await;
        let t = Target::Http { url: format!("http://127.0.0.1:{port}/health"), host: "127.0.0.1".into(), expect: 200 };
        let c = check::run(std::path::Path::new("/nonexistent-ws"), &t, true).await.unwrap();
        assert!(c.up, "{c:?}");
        let req = seen.lock().unwrap()[0].clone();
        assert!(req.starts_with("GET /health HTTP/1.1"), "{req}");
        assert!(!req.to_lowercase().contains("authorization") && !req.to_lowercase().contains("cookie") && !req.to_lowercase().contains("content-length"), "{req}");
        h.abort();
        // A redirect is not followed: the status is the answer.
        let (port, h, seen) = serve("HTTP/1.1 302 Found\r\nLocation: http://127.0.0.1:1/elsewhere\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").await;
        let t = Target::Http { url: format!("http://127.0.0.1:{port}/"), host: "127.0.0.1".into(), expect: 200 };
        let c = check::run(std::path::Path::new("/nonexistent-ws"), &t, true).await.unwrap();
        assert!(!c.up && c.detail.starts_with("status 302"), "{c:?}");
        assert_eq!(seen.lock().unwrap().len(), 1);
        h.abort();
        // A long body is read only up to the bound.
        let body: &'static str = Box::leak(format!("HTTP/1.1 500 Oops\r\nContent-Length: 100000\r\nConnection: close\r\n\r\n{}", "x".repeat(100_000)).into_boxed_str());
        let (port, h, _) = serve(body).await;
        let t = Target::Http { url: format!("http://127.0.0.1:{port}/"), host: "127.0.0.1".into(), expect: 200 };
        let c = check::run(std::path::Path::new("/nonexistent-ws"), &t, true).await.unwrap();
        assert!(!c.up && c.detail.chars().count() <= check::RESULT_CHARS, "{}", c.detail.len());
        h.abort();
        // tcp: a listener is up; a closed port is down.
        let (port, h, _) = serve("").await;
        assert!(check::run(std::path::Path::new("/nonexistent-ws"), &Target::Tcp { host: "127.0.0.1".into(), port }, true).await.unwrap().up);
        h.abort();
        let closed = { let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap(); l.local_addr().unwrap().port() };
        assert!(!check::run(std::path::Path::new("/nonexistent-ws"), &Target::Tcp { host: "127.0.0.1".into(), port: closed }, true).await.unwrap().up);
        // A test instance never connects to a target off this machine.
        let c = check::run(std::path::Path::new("/nonexistent-ws"), &Target::Tcp { host: "192.0.2.1".into(), port: 80 }, true).await.unwrap();
        assert!(!c.up && c.detail.starts_with("services-not-local"), "{c:?}");
    })
    .await
    .unwrap();
}

/// ADR-049 C13: an outage opens at `failures` failures in a row and ends at
/// `recover` passes in a row; a service that goes up and down inside an
/// outage opens no second one; each outage has at most one notice.
#[tokio::test]
async fn an_outage_opens_after_failures_ends_after_passes_and_has_one_notice() {
    let d = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(d.path().join("memory")).unwrap();
    let db = store::open(d.path()).await.unwrap();
    let rec = |up: bool| store::record(&db, "web-a", up, "x", 3, 3);
    assert_eq!(rec(false).await.unwrap(), store::Change::None);
    assert_eq!(rec(false).await.unwrap(), store::Change::None);
    let store::Change::Opened { outage, event_ref } = rec(false).await.unwrap() else { panic!() };
    assert!(event_ref.starts_with("watch:web-a:1:") && event_ref.len() > "watch:web-a:1:".len() + 16, "{event_ref}");
    // Up and down again inside the outage: no new outage.
    for _ in 0..3 {
        assert_eq!(rec(true).await.unwrap(), store::Change::None);
        assert_eq!(rec(false).await.unwrap(), store::Change::None);
    }
    assert!(store::claim_notice(&db, outage).await.unwrap());
    assert!(!store::claim_notice(&db, outage).await.unwrap(), "one notice per outage");
    rec(true).await.unwrap();
    rec(true).await.unwrap();
    assert_eq!(rec(true).await.unwrap(), store::Change::Ended { outage });
    // A second outage is a new one with its own notice.
    rec(false).await.unwrap();
    rec(false).await.unwrap();
    let store::Change::Opened { outage: second, event_ref } = rec(false).await.unwrap() else { panic!() };
    assert!(event_ref.starts_with("watch:web-a:2:"), "{event_ref}");
    assert!(store::claim_notice(&db, second).await.unwrap());
    assert!(sqlx::query("INSERT INTO notices (outage_id, queued_at) VALUES (?1, 't')").bind(second).execute(&db).await.is_err());
}

/// Review C13-01: no environment variable makes a detached process the
/// watch: a detached process, a session and a worker may not start work
/// with an emitted alert, whatever NUCLEUS_JOB says.
#[test]
fn no_caller_may_start_work_with_an_alert_but_the_operators_terminal() {
    use crate::caller::{Caller, Role};
    let me = Caller { role: Role::Operator, agent: None, session_id: None, inbound_hop: 0, in_session: false, forwarded_from: None };
    std::env::set_var("NUCLEUS_JOB", JOB);
    for c in [Caller { role: Role::Detached, ..me.clone() }, Caller { in_session: true, ..me.clone() }, Caller { role: Role::Worker { task_id: None }, ..me.clone() }] {
        assert!(!c.may_start_alert(), "{:?}", c.role);
    }
    std::env::remove_var("NUCLEUS_JOB");
    assert!(me.may_start_alert());
    // The source code reads no job variable anywhere.
    for f in ["src/caller.rs", "src/cmd/events.rs", "src/cmd/services.rs", "src/services/mod.rs"] {
        let text = std::fs::read_to_string(std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join(f)).unwrap();
        assert!(!text.contains("NUCLEUS_JOB") && !text.contains("ENV_JOB"), "{f}");
    }
}

#[test]
fn the_instance_row_allows_only_localhost_in_a_test_instance() {
    use crate::instance::{report, Inputs, State};
    let row = |test: bool, watch: (usize, usize)| {
        let r = report(&Inputs { test, watch: Ok(watch), ..Default::default() });
        r.actions.into_iter().find(|a| a.name == "Service watch").unwrap().state
    };
    assert_eq!(row(true, (0, 0)), State::Off);
    assert_eq!(row(true, (2, 0)), State::Scratch);
    assert_eq!(row(true, (2, 1)), State::On);
    assert_eq!(row(false, (2, 1)), State::On);
}

/// ADR-049 S6: a pass whose control permit ends between two checks stops
/// before the second: one service checked, the other not asked.
#[tokio::test]
async fn a_pass_whose_permit_ends_stops_before_its_next_check() {
    use crate::swarm::{gate::unit_hook, test_support};
    tokio::time::timeout(Duration::from_secs(30), async {
        let _serial = unit_hook::serial();
        let d = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(d.path().join("memory")).unwrap();
        let db = store::open(d.path()).await.unwrap();
        let (pa, ha, seen_a) = serve("HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").await;
        let (pb, hb, seen_b) = serve("HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").await;
        let profiles = vec![owner("ops", &["web-a", "web-b"])];
        let services = parse(
            &format!("[[service]]\nname = \"web-a\"\ncheck = \"http\"\nurl = \"http://127.0.0.1:{pa}/\"\n[[service]]\nname = \"web-b\"\ncheck = \"http\"\nurl = \"http://127.0.0.1:{pb}/\"\n"),
            &profiles,
        )
        .unwrap();
        test_support::set_gate(d.path(), test_support::PRIMARY, "");
        unit_hook::set(d.path(), |ws, n| {
            if n == 1 {
                test_support::set_gate(ws, test_support::Gate::NotPrimary, "");
            }
        });
        let mut r = Report::default();
        let stopped = check_due(d.path(), true, &db, &services, &mut r, |_, _, _| async { Ok(()) }).await;
        unit_hook::clear();
        assert!(stopped.unwrap(), "stopped");
        assert_eq!(r.checked, vec!["web-a".to_string()]);
        assert_eq!((seen_a.lock().unwrap().len(), seen_b.lock().unwrap().len()), (1, 0), "the second service is not asked");
        ha.abort();
        hb.abort();
    })
    .await
    .expect("time limit");
}
