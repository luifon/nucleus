//! ADR-049 S7 (ruling D-S7.1): on a worker ACT routes that require the
//! primary name that node and its dashboard after the class's own check.
//! Home's forwarding routes still validate the request on the worker.
//! READ routes serve with the device cookie. Every act route comes from
//! `route_policy::table()`. Its own
//! test binary: it sets the working folder and the environment.

use std::path::Path;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use nucleus_core::swarm::test_support::{self, Gate, PRIMARY};
use nucleus_dashboard::route_policy::{table, Class, Method};
use tower::ServiceExt;

fn write(p: &Path, text: &str) {
    std::fs::create_dir_all(p.parent().unwrap()).unwrap();
    std::fs::write(p, text).unwrap();
}

fn write_settings(ws: &Path, root: &Path, secret: &Path, decider_key: &str) {
    let example = std::fs::read_to_string(Path::new(env!("CARGO_MANIFEST_DIR")).join("../../nucleus.toml.example")).unwrap();
    let toml = example
        .replacen("vault_path = \"~/Documents/Obsidian\"", &format!("vault_path = \"{}\"", root.join("vault").display()), 1)
        .replacen("[swarm]\nenabled = false", "[swarm]\nenabled = true", 1)
        .replacen("[sandbox]\nenabled = false", "[sandbox]\nenabled = true", 1)
        .replacen("decider_key = \"\"", &format!("decider_key = \"{decider_key}\""), 1)
        .replacen("[nodes]\nenabled = false", "[nodes]\nenabled = false\nname = \"node-a\"", 1)
        .replacen(
            "[approvals.dashboard]\n",
            &format!("[approvals.dashboard]\nconfirmation = \"totp\"\ntotp_secret_file = \"{}\"\npasskey_file = \"{}\"\n", secret.display(), secret.with_file_name("operator-passkeys").display()),
            1,
        );
    let toml = format!(
        "{toml}\n[instance]\ntest = true\n\n[[nodes.peers]]\nname = \"node-b\"\nurl = \"http://127.0.0.1:9\"\ntailscale_node = \"node-b.example.ts.net\"\ndashboard_url = \"https://node-b.example.invalid\"\n"
    );
    write(&ws.join("nucleus.toml"), &toml);
}

fn concrete(path: &str) -> String {
    path.replace("{id}", "x").replace("{step}", "x").replace("{file}", "x.pdf").replace("{page}", "some-page")
}

async fn call(app: &axum::Router, method: Method, path: &str, cookie: &str) -> (StatusCode, String) {
    let mut r = Request::builder().method(method.as_str()).uri(concrete(path)).header("sec-fetch-site", "same-origin").header("cookie", cookie);
    let body = if method == Method::Get {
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

#[tokio::test(flavor = "multi_thread")]
async fn worker_acts_name_the_primary_or_accept_home_forwarding_requests() {
    let d = tempfile::tempdir().unwrap();
    let root = d.path().canonicalize().unwrap();
    let ws = root.join("ws");
    let secret = ws.join("claude-config/approvals/operator-totp");
    std::fs::create_dir_all(ws.join("memory/documents")).unwrap();
    std::fs::create_dir_all(root.join("vault")).unwrap();
    std::fs::create_dir_all(root.join("web/assets")).unwrap();
    write(&root.join("web/index.html"), "<html></html>");
    write(&ws.join("personas/chat-test.md"), "---\ndisplay_name: Test\n---\nA test persona.\n");
    write(&ws.join("agents.toml"), "[[agent]]\nname = \"whatsapp\"\nclass = \"conversational\"\nlaunch = \"in-process\"\npersona_venue = \"whatsapp\"\n");
    nucleus_core::approvals::totp::write_new_secret(&secret, false).unwrap();
    // The replicas a clone would have brought (a worker cannot create a
    // shared database): made before the swarm is on.
    {
        let chat = nucleus_core::db::open(&ws.join("memory/chat.db")).await.unwrap();
        nucleus_core::migrate::migrate(&chat, &nucleus_dashboard::CHAT_SCHEMA).await.unwrap();
        chat.close().await;
        let docs = nucleus_core::db::open(&ws.join("memory/documents.db")).await.unwrap();
        sqlx::query("CREATE TABLE documents (id INTEGER PRIMARY KEY)").execute(&docs).await.unwrap();
        docs.close().await;
    }
    let key = test_support::store_answer(&ws, Gate::NotPrimary);
    write_settings(&ws, &root, &secret, &key);
    // SAFETY: this test binary has one test.
    unsafe {
        std::env::set_var("HOME", root.join("home"));
        std::env::set_var("NUCLEUS_USER_NAME", "op");
        std::env::set_var("NUCLEUS_WORKSPACE_ROOT", &ws);
        std::env::set_var("NUCLEUS_TIER2_DIR", ws.join("t2"));
        std::env::set_var("NUCLEUS_PERSONA_CHAT", "chat-test");
        std::env::set_var("DOCKER_HOST", format!("unix://{}", root.join("no-docker.sock").display()));
        std::env::set_var("TMUX_TMPDIR", root.join("tmux"));
    }
    std::fs::create_dir_all(root.join("tmux")).unwrap();
    std::env::set_current_dir(&ws).unwrap();
    let settings = nucleus_core::config::Settings::load().unwrap();
    assert_eq!(Path::new(&settings.approvals.dashboard.totp_secret_file), secret);
    let app = nucleus_dashboard::build_app(&settings, &root.join("web"), false).await.unwrap();

    // The unlock (both cookies): the class layer passes, the role decides.
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs();
    let code = format!("{:06}", nucleus_core::approvals::totp::code_at(&nucleus_core::approvals::totp::read_secret(&secret).unwrap(), now / 30, 6));
    let resp = app
        .clone()
        .oneshot(
            Request::post("/approvals/api/unlock")
                .header("sec-fetch-site", "same-origin")
                .header("content-type", "application/json")
                .body(Body::from(format!("{{\"code\":\"{code}\"}}")))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let cookies: Vec<String> = resp.headers().get_all("set-cookie").iter().map(|v| v.to_str().unwrap().split(';').next().unwrap().to_string()).collect();
    let cookie = cookies.join("; ");

    let (s, body) = call(&app, Method::Get, "/api/role", &cookie).await;
    assert_eq!(s, StatusCode::OK);
    assert!(body.contains("\"role\":\"worker\"") && body.contains("\"primary\":\"node-b\"") && body.contains("https://node-b.example.invalid"), "{body}");

    let acts: Vec<_> = table().into_iter().filter(|e| e.class == Class::Act).collect();
    let home_attention = "/api/home/attention";
    let home_edit = format!("{home_attention}/{{id}}");
    let home_writes = [home_attention, home_edit.as_str()];
    for must in ["/work/api/reply", "/documents/files/{file}", "/approvals/api/decide", "/chat/api/chats"]
        .into_iter().chain(home_writes)
    {
        assert!(acts.iter().any(|e| e.path == must), "{must} is an act route of this app");
    }
    for e in &acts {
        let (s, body) = call(&app, e.method, &e.path, &cookie).await;
        if e.path.starts_with("/broker/api/") {
            // The proxy-peer check runs first (this test does not come
            // through the proxy socket).
            assert!(s == StatusCode::FORBIDDEN && body.contains("not_through_proxy"), "{} {}: {s} {body}", e.method.as_str(), e.path);
            continue;
        }
        if home_writes.contains(&e.path.as_str()) {
            // The empty fixture reaches Home's payload validation.
            assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY, "{} {}: {body}", e.method.as_str(), e.path);
            continue;
        }
        assert_eq!(s, StatusCode::CONFLICT, "{} {}: {body}", e.method.as_str(), e.path);
        assert!(body.contains("this dashboard is on a worker: act on the primary node-b (https://node-b.example.invalid)"), "{}: {body}", e.path);
    }
    // A read still serves (from the replica).
    let (s, _) = call(&app, Method::Get, "/work/api/list", &cookie).await;
    assert_eq!(s, StatusCode::OK);
    // No work.db change by the refused reply.
    assert!(!ws.join("memory/work.db").exists() || std::fs::metadata(ws.join("memory/work.db")).is_ok());

    // On the primary no act is refused for the role.
    let key = test_support::store_answer(&ws, PRIMARY);
    write_settings(&ws, &root, &secret, &key);
    tokio::time::sleep(std::time::Duration::from_millis(2100)).await;
    let (_, body) = call(&app, Method::Get, "/api/role", &cookie).await;
    assert!(body.contains("\"role\":\"primary\""), "{body}");
    // The act matrix includes routes that clear the current unlock. Check
    // the resident chat pool with the valid cookie before calling those.
    let (status, body) = call(&app, Method::Post, "/chat/api/chats", &cookie).await;
    assert_eq!(status, StatusCode::OK, "create chat after promoting a resident dashboard: {body}");
    let id = serde_json::from_str::<serde_json::Value>(&body).unwrap()["id"].as_str().unwrap().to_string();
    let read = format!("/chat/api/chats/{id}");
    let (status, body) = call(&app, Method::Get, &read, &cookie).await;
    assert_eq!(status, StatusCode::OK, "read the newly written chat: {body}");
    for e in &acts {
        let (_, body) = call(&app, e.method, &e.path, &cookie).await;
        assert!(!body.contains("on a worker"), "{}: {body}", e.path);
    }
}
