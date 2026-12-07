//! Dashboard access (ruled 2026-11-20): the whole app, built on a test
//! workspace exactly as `nucleus dashboard` builds it, answers every route
//! in `route_policy::table()` by its class. Without a cookie an act or read
//! route is refused (401) before its handler runs; with only the device
//! cookie a read route is served and an act route is refused (401); the
//! open routes are exactly the gate's own, `/api/health` and the static
//! page. This file is its own test binary because it sets the working
//! folder and the environment `Settings::load` reads.

use std::collections::BTreeSet;
use std::path::Path;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use nucleus_dashboard::route_policy::{table, Class, Entry, Method};
use tower::ServiceExt;

fn write(p: &Path, text: &str) {
    std::fs::create_dir_all(p.parent().unwrap()).unwrap();
    std::fs::write(p, text).unwrap();
}

/// A concrete path for a route pattern.
fn concrete(path: &str) -> String {
    path.replace("{id}", "x")
        .replace("{step}", "x")
        .replace("{file}", "x.pdf")
        .replace("{page}", "some-page")
        .replace("{scope}", "example")
        .replace("{grant}", "x")
        .replace("{*path}", "index.html")
}

async fn request(app: &axum::Router, e: &Entry, cookie: Option<&str>) -> (StatusCode, String) {
    let mut r = Request::builder()
        .method(e.method.as_str())
        .uri(concrete(&e.path))
        .header("sec-fetch-site", "same-origin")
        .header("host", "localhost");
    if let Some(c) = cookie {
        r = r.header("cookie", c);
    }
    let body = if e.method == Method::Get {
        Body::empty()
    } else {
        r = r.header("content-type", "application/json");
        Body::from("{}")
    };
    let resp = app.clone().oneshot(r.body(body).unwrap()).await.unwrap();
    let status = resp.status();
    let bytes = axum::body::to_bytes(resp.into_body(), 1 << 24).await.unwrap();
    (status, String::from_utf8_lossy(&bytes).into_owned())
}

fn class_refusal(status: StatusCode, body: &str) -> bool {
    status == StatusCode::UNAUTHORIZED && body.contains("\"needs_confirmation\":true")
}

/// The refusal of a grant route without a valid grant (ADR-053): 401, and no
/// unlock asked, since an unlock does not give a grant.
fn grant_refusal(status: StatusCode, body: &str) -> bool {
    status == StatusCode::UNAUTHORIZED && body.contains("\"needs_confirmation\":false")
}

/// The refusal of an act route: the class's, or for the login broker's act
/// routes the proxy-peer check that runs before it (this test does not come
/// through the proxy socket; `handlers::broker::tests` checks the class
/// behind the proxy).
fn act_refusal(e: &Entry, status: StatusCode, body: &str) -> bool {
    class_refusal(status, body)
        || (e.path.starts_with("/broker/api/") && status == StatusCode::FORBIDDEN && body.contains("not_through_proxy"))
}

#[tokio::test(flavor = "multi_thread")]
async fn every_route_answers_by_its_class() {
    let d = tempfile::tempdir().unwrap();
    let root = d.path().canonicalize().unwrap();
    let ws = root.join("ws");
    let secret = root.join("secret/operator-totp");
    write(&ws.join("personas/chat-test.md"), "---\ndisplay_name: Test\n---\nA test persona.\n");
    write(
        &ws.join("agents.toml"),
        "[[agent]]\nname = \"whatsapp\"\nclass = \"conversational\"\nlaunch = \"in-process\"\npersona_venue = \"whatsapp\"\n",
    );
    // The committed template, with the vault and the dashboard confirmation
    // pointed into the test folder.
    let example = std::fs::read_to_string(Path::new(env!("CARGO_MANIFEST_DIR")).join("../../nucleus.toml.example")).unwrap();
    let toml = example
        .replacen("vault_path = \"~/Documents/Obsidian\"", &format!("vault_path = \"{}\"", root.join("vault").display()), 1)
        .replacen(
            "[operator_auth]\n",
            &format!(
                "[operator_auth]\nconfirmation = \"totp\"\ntotp_secret_file = \"{}\"\npasskey_file = \"{}\"\n",
                secret.display(),
                root.join("secret/operator-passkeys").display()
            ),
            1,
        );
    assert!(toml.contains("confirmation = \"totp\"") && toml.contains(&root.join("vault").display().to_string()));
    // One local page (ADR-053) in a made-up folder.
    write(&root.join("pages/example/index.html"), "<!doctype html>example");
    let toml = format!(
        "{toml}\n[[dashboard.local_pages]]\nslug = \"example\"\ntitle = \"Example\"\ndir = \"{}\"\n",
        root.join("pages/example").display()
    );
    write(&ws.join("nucleus.toml"), &toml);
    std::fs::create_dir_all(root.join("vault")).unwrap();
    std::fs::create_dir_all(ws.join("memory/documents")).unwrap();
    {
        let pool = nucleus_core::db::open(&ws.join("memory/documents.db")).await.unwrap();
        sqlx::query("CREATE TABLE documents (id INTEGER PRIMARY KEY)").execute(&pool).await.unwrap();
        pool.close().await;
    }
    nucleus_core::operator_auth::totp::write_new_secret(&secret, false).unwrap();
    std::fs::create_dir_all(root.join("web/assets")).unwrap();
    write(&root.join("web/index.html"), "<html></html>");
    // SAFETY: this test binary has one test; nothing else reads the
    // environment concurrently.
    unsafe {
        std::env::set_var("HOME", root.join("home"));
        std::env::set_var("NUCLEUS_USER_NAME", "op");
        std::env::set_var("NUCLEUS_WORKSPACE_ROOT", &ws);
        std::env::set_var("NUCLEUS_TIER2_DIR", ws.join("t2"));
        std::env::set_var("NUCLEUS_PERSONA_CHAT", "chat-test");
        // The read handlers that ask docker and tmux find nothing.
        std::env::set_var("DOCKER_HOST", format!("unix://{}", root.join("no-docker.sock").display()));
        std::env::set_var("TMUX_TMPDIR", root.join("tmux"));
    }
    std::fs::create_dir_all(root.join("tmux")).unwrap();
    std::env::set_current_dir(&ws).unwrap();
    let mut settings = nucleus_core::config::Settings::load().unwrap();
    use nucleus_core::config::DashboardReads;
    settings.operator_auth.reads = DashboardReads::Device;
    let app = nucleus_dashboard::build_app(&settings, &root.join("web"), false).await.unwrap();

    let routes = table();
    // Every surface is mounted: each prefix appears.
    for prefix in [
        "/api/health", "/news/api", "/usage/api", "/broker/api", "/api/dashboard", "/api/home",
        "/chat/api", "/operator/api", "/needs-you/api", "/diary/api", "/documents/api",
        "/documents/files", "/api/local-pages", "/local-pages",
    ] {
        assert!(routes.iter().any(|e| e.path.starts_with(prefix)), "no route under {prefix}");
    }
    // The open routes are exactly these.
    let open: BTreeSet<(String, &str)> =
        routes.iter().filter(|e| e.class == Class::Open).map(|e| (e.path.clone(), e.method.as_str())).collect();
    let want: BTreeSet<(String, &str)> = [
        ("/api/health", "GET"),
        ("/operator/api/unlock", "GET"),
        ("/operator/api/unlock", "POST"),
        ("/operator/api/lock", "POST"),
        ("/operator/api/passkey/options", "POST"),
        ("/operator/api/passkey/unlock", "POST"),
        ("/operator/api/passkey/register/options", "POST"),
        ("/operator/api/passkey/register", "POST"),
        ("/assets/{file}", "GET"),
        ("/{page}", "GET"),
    ]
    .into_iter()
    .map(|(p, m)| (p.to_string(), m))
    .collect();
    assert_eq!(open, want);
    for e in &routes {
        assert!(!e.reason.is_empty() || e.class != Class::Open, "{}: an open route states why", e.path);
    }

    // The device cookie from an unlock (and the unlock cookie, not used
    // below).
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs();
    let code = format!("{:06}", nucleus_core::operator_auth::totp::code_at(&nucleus_core::operator_auth::totp::read_secret(&secret).unwrap(), now / 30, 6));
    let resp = app
        .clone()
        .oneshot(
            Request::post("/operator/api/unlock")
                .header("sec-fetch-site", "same-origin")
                .header("content-type", "application/json")
                .body(Body::from(format!("{{\"code\":\"{code}\"}}")))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let device = resp
        .headers()
        .get_all("set-cookie")
        .iter()
        .map(|v| v.to_str().unwrap().split(';').next().unwrap().to_string())
        .find(|c| c.starts_with("nucleus_device="))
        .expect("an unlock gives the device cookie");

    let mut counts = [0usize; 4];
    for e in &routes {
        counts[e.class as usize] += 1;
        let (status, body) = request(&app, e, None).await;
        match e.class {
            Class::Act => assert!(act_refusal(e, status, &body), "{} {} without a cookie: {status} {body}", e.method.as_str(), e.path),
            Class::Read => assert!(class_refusal(status, &body), "{} {} without a cookie: {status} {body}", e.method.as_str(), e.path),
            Class::Open => assert!(!body.contains("no such API route"), "{}: {status} {body}", e.path),
            Class::Grant => assert!(grant_refusal(status, &body), "{} without a grant: {status} {body}", e.path),
        }
        // `/vault/api/search` starts the current executable to reindex: its
        // handler is not run here.
        if e.path == "/vault/api/search" {
            continue;
        }
        let (status, body) = request(&app, e, Some(&device)).await;
        match e.class {
            Class::Act => assert!(act_refusal(e, status, &body), "{} {} with only the device cookie: {status} {body}", e.method.as_str(), e.path),
            Class::Read => {
                assert!(!class_refusal(status, &body) && status != StatusCode::FORBIDDEN, "{} {} with the device cookie: {status} {body}", e.method.as_str(), e.path);
                assert!(!body.contains("no such API route"), "{} is mounted at its prefix: {body}", e.path);
            }
            Class::Open => {}
            // The device cookie does not replace the grant.
            Class::Grant => assert!(grant_refusal(status, &body), "{} with only the device cookie: {status} {body}", e.path),
        }
    }
    // The list (class read) gives a grant in the frame URL; the file route
    // serves that page with it, and only that page.
    let r = app
        .clone()
        .oneshot(
            Request::get("/api/local-pages")
                .header("sec-fetch-site", "same-origin")
                .header("cookie", &device)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::OK);
    let list: serde_json::Value = serde_json::from_slice(&axum::body::to_bytes(r.into_body(), 1 << 20).await.unwrap()).unwrap();
    assert_eq!((list[0]["slug"].as_str(), list[0]["available"].as_bool()), (Some("example"), Some(true)), "{list}");
    let frame = list[0]["frame_url"].as_str().unwrap().to_string();
    // The frame's requests are cross-site and carry no cookie.
    let frame_get = |uri: String| {
        app.clone().oneshot(Request::get(uri).header("sec-fetch-site", "cross-site").body(Body::empty()).unwrap())
    };
    let r = frame_get(frame.clone()).await.unwrap();
    assert_eq!(r.status(), StatusCode::OK);
    assert_eq!(r.headers()["content-security-policy"], nucleus_dashboard::LOCAL_PAGE_CSP);
    assert_eq!(&axum::body::to_bytes(r.into_body(), 1 << 20).await.unwrap()[..], b"<!doctype html>example");
    assert_eq!(frame_get(frame.replace("/example/", "/other/")).await.unwrap().status(), StatusCode::UNAUTHORIZED);
    let grant = frame.split('/').nth(3).unwrap();
    let r = app
        .clone()
        .oneshot(
            Request::get("/api/local-pages")
                .header("authorization", format!("Bearer {grant}"))
                .header("sec-fetch-site", "same-origin")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::UNAUTHORIZED);
    assert!(!r.headers().contains_key("access-control-allow-origin"));
    for mode in [DashboardReads::Open, DashboardReads::Device] {
        settings.operator_auth.reads = mode;
        settings.operator_auth.confirmation = "none".into();
        let app = nucleus_dashboard::build_app(&settings, &root.join("web"), false).await.unwrap();
        for e in &routes {
            let (status, body) = request(&app, e, None).await;
            match e.class {
                Class::Read if mode == DashboardReads::Open => {
                    assert_ne!(status, StatusCode::FORBIDDEN, "{}: {body}", e.path);
                    assert!(!class_refusal(status, &body) && !body.contains("no such API route"), "{}: {status} {body}", e.path);
                }
                Class::Read => assert_eq!(status, StatusCode::FORBIDDEN, "{}: {body}", e.path),
                Class::Act => {
                    assert_eq!(status, StatusCode::FORBIDDEN, "{} {}: {body}", e.method.as_str(), e.path);
                    assert!(body.contains("\"needs_confirmation\":true") || body.contains("not_through_proxy"), "{}: {body}", e.path);
                }
                Class::Open => {}
                Class::Grant => assert!(grant_refusal(status, &body), "{}: {status} {body}", e.path),
            }
        }
    }

    // ADR-053: every answer of every route outside the static local-page
    // route, refusals included, forbids every frame; the local-page route
    // keeps its own policy (`frame-ancestors 'self'`).
    for e in &routes {
        let path = concrete(&e.path);
        let resp = app
            .clone()
            .oneshot(Request::builder().method(e.method.as_str()).uri(&path).header("host", "localhost").body(Body::empty()).unwrap())
            .await
            .unwrap();
        let h = resp.headers();
        let policies: Vec<&str> = h.get_all("content-security-policy").iter().map(|v| v.to_str().unwrap()).collect();
        if path.starts_with("/local-pages/") {
            assert!(!h.contains_key("x-frame-options"), "{path}");
            assert_eq!(policies.first().copied(), Some(nucleus_dashboard::LOCAL_PAGE_CSP), "{path}");
        } else {
            assert_eq!(h.get("x-frame-options").map(|v| v.to_str().unwrap()), Some("DENY"), "{} {path}", e.method.as_str());
            assert!(!policies.is_empty() && policies.iter().all(|p| p.ends_with("frame-ancestors 'none'")), "{path}: {policies:?}");
        }
    }

    eprintln!("routes by class: act {}, read {}, open {}, grant {}", counts[0], counts[1], counts[2], counts[3]);
    for e in &routes {
        eprintln!("{:5} {:6} {}", format!("{:?}", e.class).to_lowercase(), e.method.as_str(), e.path);
    }
    // S3 fix round, DG-11: the class of every route is fixed by a committed
    // list (`route_classes.snapshot`), written by hand from the notes'
    // table; a route that changes class, appears or goes fails here. A
    // route that is not a GET is an act unless it is one of the open routes.
    let mut lines: Vec<String> =
        routes.iter().map(|e| format!("{} {} {}", format!("{:?}", e.class).to_lowercase(), e.method.as_str(), e.path)).collect();
    lines.sort();
    lines.dedup();
    let snap_path = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/route_classes.snapshot");
    if std::env::var_os("NUCLEUS_WRITE_ROUTE_SNAPSHOT").is_some() {
        std::fs::write(&snap_path, lines.join("\n") + "\n").unwrap();
    }
    let snap = std::fs::read_to_string(&snap_path).unwrap();
    let want: Vec<&str> = snap.lines().filter(|l| !l.is_empty()).collect();
    let got: Vec<&str> = lines.iter().map(String::as_str).collect();
    assert_eq!(got, want, "a route's class differs from tests/route_classes.snapshot");
    for e in &routes {
        if e.method.as_str() != "GET" {
            assert!(e.class != Class::Read, "{} {}: a route that is not a GET is not a read", e.method.as_str(), e.path);
        }
    }
}
