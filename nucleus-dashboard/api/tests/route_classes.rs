//! The dashboard's routes by class: the whole app, built on a test
//! workspace exactly as `nucleus dashboard` builds it, answers every route
//! in `route_policy::table()` by its class. A read route (whatever its
//! method) is served to a same-origin request and refuses a cross-site one
//! (403) before its handler runs; a grant route is refused without its
//! grant; the open routes are exactly `/api/health` and the static page.
//! The browser unlock and its `/operator/api` routes were removed (ADR-052,
//! ninth round): those paths reach no handler, and `/operator` is an
//! unknown page. This file is its own test binary because it sets the
//! working folder and the environment `Settings::load` reads.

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

/// `method path` with `Sec-Fetch-Site: site`, no cookie.
async fn send(app: &axum::Router, method: &str, path: &str, site: &str) -> (StatusCode, String) {
    let mut r = Request::builder().method(method).uri(path).header("sec-fetch-site", site).header("host", "localhost");
    let body = if method == "GET" {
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

async fn request(app: &axum::Router, e: &Entry, site: &str) -> (StatusCode, String) {
    send(app, e.method.as_str(), &concrete(&e.path), site).await
}

/// The refusal of a grant route without a valid grant (ADR-053): 401.
fn grant_refusal(status: StatusCode, body: &str) -> bool {
    status == StatusCode::UNAUTHORIZED && body.contains("no valid grant")
}

/// The routes of the removed browser unlock (ADR-052, ninth round).
const REMOVED_GATE_ROUTES: [(&str, &str); 9] = [
    ("GET", "/operator/api/unlock"),
    ("POST", "/operator/api/unlock"),
    ("POST", "/operator/api/lock"),
    ("POST", "/operator/api/lock-devices"),
    ("POST", "/operator/api/passkey/options"),
    ("POST", "/operator/api/passkey/unlock"),
    ("POST", "/operator/api/passkey/register/options"),
    ("POST", "/operator/api/passkey/register"),
    ("GET", "/operator/api"),
];

#[tokio::test(flavor = "multi_thread")]
async fn every_route_answers_by_its_class() {
    let d = tempfile::tempdir().unwrap();
    let root = d.path().canonicalize().unwrap();
    let ws = root.join("ws");
    write(
        &ws.join("agents.toml"),
        "[[agent]]\nname = \"whatsapp\"\nclass = \"conversational\"\nlaunch = \"in-process\"\npersona_venue = \"whatsapp\"\n",
    );
    // The committed template, with the vault pointed into the test folder.
    let example = std::fs::read_to_string(Path::new(env!("CARGO_MANIFEST_DIR")).join("../../nucleus.toml.example")).unwrap();
    let toml = example.replacen("vault_path = \"~/Documents/Obsidian\"", &format!("vault_path = \"{}\"", root.join("vault").display()), 1);
    assert!(toml.contains(&root.join("vault").display().to_string()));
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
    std::fs::create_dir_all(root.join("web/assets")).unwrap();
    write(&root.join("web/index.html"), "<html></html>");
    // SAFETY: this test binary has one test; nothing else reads the
    // environment concurrently.
    unsafe {
        std::env::set_var("HOME", root.join("home"));
        std::env::set_var("NUCLEUS_USER_NAME", "op");
        std::env::set_var("NUCLEUS_WORKSPACE_ROOT", &ws);
        std::env::set_var("NUCLEUS_TIER2_DIR", ws.join("t2"));
        // The read handlers that ask docker and tmux find nothing.
        std::env::set_var("DOCKER_HOST", format!("unix://{}", root.join("no-docker.sock").display()));
        std::env::set_var("TMUX_TMPDIR", root.join("tmux"));
    }
    std::fs::create_dir_all(root.join("tmux")).unwrap();
    std::env::set_current_dir(&ws).unwrap();
    let settings = nucleus_core::config::Settings::load().unwrap();
    let app = nucleus_dashboard::build_app(&settings, &root.join("web")).await.unwrap();

    let routes = table();
    // Every surface is mounted: each prefix appears.
    for prefix in [
        "/api/health", "/usage/api", "/api/home",
        "/documents/api",
        "/documents/files", "/api/local-pages", "/local-pages",
    ] {
        assert!(routes.iter().any(|e| e.path.starts_with(prefix)), "no route under {prefix}");
    }
    assert!(!routes.iter().any(|e| e.path.starts_with("/operator")), "the unlock routes are gone");
    assert!(!routes.iter().any(|e| e.path.starts_with("/diary")), "the diary API is gone");
    assert!(!routes.iter().any(|e| e.path.starts_with("/api/dashboard")), "the status page's API is gone");
    // The open routes are exactly these.
    let open: BTreeSet<(String, &str)> =
        routes.iter().filter(|e| e.class == Class::Open).map(|e| (e.path.clone(), e.method.as_str())).collect();
    let want: BTreeSet<(String, &str)> = [("/api/health", "GET"), ("/assets/{file}", "GET"), ("/{page}", "GET")]
        .into_iter()
        .map(|(p, m)| (p.to_string(), m))
        .collect();
    assert_eq!(open, want);
    for e in &routes {
        assert!(!e.reason.is_empty() || e.class != Class::Open, "{}: an open route states why", e.path);
    }

    let mut counts = [0usize; 3];
    for e in &routes {
        counts[e.class as usize] += 1;
        // Cross-site: every read route is refused before its handler (the
        // former act routes included); a grant route still needs its grant.
        let (status, body) = request(&app, e, "cross-site").await;
        match e.class {
            Class::Read => assert_eq!(status, StatusCode::FORBIDDEN, "{} {} cross-site: {body}", e.method.as_str(), e.path),
            Class::Open => assert!(!body.contains("no such API route"), "{}: {status} {body}", e.path),
            Class::Grant => assert!(grant_refusal(status, &body), "{} without a grant: {status} {body}", e.path),
        }
        // `/usage/api/refresh` starts the current executable (here the test
        // binary) as its child: its handler is not run here. Its same-origin
        // answer (202) is checked in `handlers::usage`'s tests.
        if e.path == "/usage/api/refresh" {
            continue;
        }
        // Same-origin, no cookie: every read route reaches its handler.
        let (status, body) = request(&app, e, "same-origin").await;
        match e.class {
            Class::Read => {
                assert!(
                    status != StatusCode::UNAUTHORIZED && status != StatusCode::FORBIDDEN,
                    "{} {} same-origin without a cookie: {status} {body}",
                    e.method.as_str(),
                    e.path
                );
                assert!(!body.contains("no such API route"), "{} is mounted at its prefix: {body}", e.path);
            }
            Class::Open => {}
            Class::Grant => assert!(grant_refusal(status, &body), "{} without a grant: {status} {body}", e.path),
        }
    }

    // The removed unlock routes reach no handler: the JSON 404 of an unknown
    // API path.
    for (method, path) in REMOVED_GATE_ROUTES {
        let (status, body) = send(&app, method, path, "same-origin").await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{method} {path}: {body}");
        assert!(body.contains("no such API route"), "{method} {path}: {body}");
    }
    // So do the removed diary API routes (ADR-052, ninth round), the
    // status page's glances (tenth round) and the status page's health and
    // tunnel routes (fourteenth round, second part).
    for path in [
        "/diary/api/agents",
        "/diary/api/recent",
        "/diary/api/entry?path=x.md",
        "/api/dashboard/glances",
        "/api/dashboard/health",
        "/api/dashboard/tunnel",
    ] {
        let (status, body) = send(&app, "GET", path, "same-origin").await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{path}: {body}");
        assert!(body.contains("no such API route"), "{path}: {body}");
    }
    // `/operator`, `/diary` and `/status` are unknown pages: the same answer
    // as any other.
    let unknown = send(&app, "GET", "/no-such-page", "same-origin").await;
    assert_eq!(unknown.0, StatusCode::OK);
    for page in ["/operator", "/diary", "/status"] {
        assert_eq!(send(&app, "GET", page, "same-origin").await, unknown, "{page}");
    }
    // The list (class read) gives a grant in the frame URL; the file route
    // serves that page with it, and only that page.
    let r = app
        .clone()
        .oneshot(
            Request::get("/api/local-pages")
                .header("sec-fetch-site", "same-origin")
                .header("host", "localhost")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::OK);
    assert!(!r.headers().contains_key("access-control-allow-origin"));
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

    // ADR-053: every answer of every route outside the static local-page
    // route, refusals included, forbids every frame; the local-page route
    // keeps its own policy (`frame-ancestors 'self'`).
    for e in &routes {
        let path = concrete(&e.path);
        let mut req = Request::builder().method(e.method.as_str()).uri(&path).header("host", "localhost");
        // A request without either origin header reaches a read route's
        // handler, and the usage refresh's handler starts the current
        // executable (here the test binary) and writes
        // `memory/usage-refresh.log`. Sent cross-site, it is refused before
        // the handler, and the refusal's frame headers are checked. The
        // accepted refresh's (202) are checked with a stub refresh command
        // in `handlers::usage`'s test `the_accepted_refresh_forbids_every_frame`.
        let refresh = e.path == "/usage/api/refresh";
        if refresh {
            req = req.header("sec-fetch-site", "cross-site");
        }
        let resp = app.clone().oneshot(req.body(Body::empty()).unwrap()).await.unwrap();
        if refresh {
            assert_eq!(resp.status(), StatusCode::FORBIDDEN, "{} {path}", e.method.as_str());
        }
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
    // No request of this test ran the usage refresh's handler: it opens
    // this log before it starts its child.
    let refresh_log = ws.join("memory/usage-refresh.log");
    assert!(!refresh_log.exists(), "the usage refresh ran: {} was written", refresh_log.display());

    eprintln!("routes by class: read {}, open {}, grant {}", counts[0], counts[1], counts[2]);
    for e in &routes {
        eprintln!("{:5} {:6} {}", format!("{:?}", e.class).to_lowercase(), e.method.as_str(), e.path);
    }
    // S3 fix round, DG-11: the class of every route is fixed by a committed
    // list (`route_classes.snapshot`); a route that changes class, appears
    // or goes fails here.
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
    // A route that is not a GET changes state: it is a read route, so its
    // cross-site request is refused; it is never open or granted.
    for e in &routes {
        if e.method != Method::Get {
            assert_eq!(e.class, Class::Read, "{} {}: a route that is not a GET has the same-site check", e.method.as_str(), e.path);
        }
    }
}
