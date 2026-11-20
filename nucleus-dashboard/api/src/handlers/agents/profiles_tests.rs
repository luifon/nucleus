use super::*;
use axum::body::Body;
use axum::http::Request;
use nucleus_core::skill_learner::knowledge::{KnowledgeKind, KnowledgeOrigin, KnowledgeSource, NewKnowledgeEvidence, NewKnowledgeSuggestion};
use tower::ServiceExt;

async fn call(app: &Router, method: &str, path: &str, body: Option<serde_json::Value>) -> (StatusCode, serde_json::Value) {
    let mut req = Request::builder().method(method).uri(path).header("sec-fetch-site", "same-origin");
    if body.is_some() {
        req = req.header("content-type", "application/json");
    }
    let req = req.body(body.map(|b| Body::from(b.to_string())).unwrap_or_else(Body::empty)).unwrap();
    let resp = app.clone().oneshot(req).await.unwrap();
    let status = resp.status();
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX).await.unwrap();
    (status, serde_json::from_slice(&bytes).unwrap_or(serde_json::Value::Null))
}

fn git(dir: &std::path::Path, args: &[&str]) {
    let out = std::process::Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(["-c", "user.name=t", "-c", "user.email=t@example.invalid", "-c", "commit.gpgsign=false"])
        .args(args)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .output()
        .unwrap();
    assert!(out.status.success());
}

async fn state(ws: &std::path::Path, confirmed: bool) -> Arc<AgentsState> {
    let toml_path = ws.join("agents.toml");
    std::fs::write(
        &toml_path,
        "[[agent]]\nname = \"whatsapp\"\nclass = \"conversational\"\nlaunch = \"in-process\"\npersona_venue = \"whatsapp\"\n",
    )
    .unwrap();
    let registry = Registry::load_from(&toml_path).unwrap();
    // Confirmed: an unlocked browser. Otherwise the production default: no
    // confirmation method set up, every accept refused.
    let gate = Arc::new(if confirmed {
        crate::handlers::operator_gate::OperatorGate::open_for_tests()
    } else {
        crate::handlers::operator_gate::OperatorGate::new(Default::default())
    });
    Arc::new(AgentsState {
        workspace_root: ws.to_path_buf(),
        registry,
        identity: Identity { user_name: "op".into(), workspace_root: ws.to_path_buf(), tier2_dir: ws.to_path_buf() },
        pipeline_repos: vec!["acme/widget".into()],
        agents: nucleus_core::config::AgentsConfig::default(),
        gate,
        write_lock: tokio::sync::Mutex::new(()),
    })
}

async fn fixture() -> (tempfile::TempDir, i64) {
    let d = tempfile::tempdir().unwrap();
    let ws = d.path();
    std::fs::create_dir_all(ws.join("memory")).unwrap();
    let private = ws.join(".nucleus");
    std::fs::create_dir_all(&private).unwrap();
    git(&private, &["init", "-q"]);
    git(&private, &["commit", "-q", "--allow-empty", "-m", "init"]);
    let pool = nucleus_core::skill_learner::open(ws).await.unwrap();
    let profiles = nucleus_core::agents::profiles::load(ws, &Registry::default(), &["acme/widget".into()]).unwrap();
    let p = profiles.iter().find(|p| p.name == "widget").unwrap();
    let id = nucleus_core::skill_learner::knowledge::create(
        &pool,
        ws,
        12_000,
        p,
        &NewKnowledgeSuggestion {
            profile: "widget".into(),
            kind: KnowledgeKind::First,
            draft: "Run `make check`.\n".into(),
            rationale: "first".into(),
            origin: KnowledgeOrigin::Manual,
            expected_base: None,
            evidence: vec![NewKnowledgeEvidence { source: KnowledgeSource::Manual, reference: None, note: String::new(), quotes: vec![] }],
        },
    )
    .await
    .unwrap();
    (d, id)
}

#[tokio::test]
async fn the_page_lists_profiles_with_their_track_record() {
    let (d, id) = fixture().await;
    let app = router(state(d.path(), false).await);
    let (code, list) = call(&app, "GET", "/profiles", None).await;
    assert_eq!(code, StatusCode::OK, "{list}");
    let names: Vec<&str> = list.as_array().unwrap().iter().map(|v| v["profile"]["name"].as_str().unwrap()).collect();
    assert_eq!(names, vec!["whatsapp", "widget"]);
    let widget = &list[1];
    assert_eq!(widget["profile"]["kind"], "engineer");
    assert_eq!(widget["pending_knowledge"], id);
    assert_eq!(widget["track"]["knowledge_limit"], 12_000);
    // Reverted pull requests have a source now (ADR-042 §8); without
    // work.db the item counters, reverts included, are named as not counted.
    let not_counted = widget["track"]["not_counted"].as_array().unwrap();
    assert!(!not_counted.iter().any(|n| n.as_str().unwrap().contains("reverted")));
    assert!(not_counted.iter().any(|n| n.as_str().unwrap().contains("work.db")), "{not_counted:?}");
    assert!(widget["track"]["reverted_prs"].is_null());
}

#[tokio::test]
async fn knowledge_accept_and_reject_need_the_adr_040_confirmation() {
    let (d, id) = fixture().await;
    let app = router(state(d.path(), false).await);
    let (code, review) = call(&app, "GET", &format!("/knowledge/detail?id={id}"), None).await;
    assert_eq!(code, StatusCode::OK);
    let hash = review["draft_hash"].clone();
    let (code, err) = call(&app, "POST", "/knowledge/accept", Some(serde_json::json!({"id": id, "draft_hash": hash}))).await;
    assert_eq!(code, StatusCode::FORBIDDEN, "{err}");
    assert!(!d.path().join(".nucleus/agents/widget/knowledge.md").exists());
    // With the operator confirmation (ADR-040 §6) the accept writes.
    let confirmed = router(state(d.path(), true).await);
    let (code, out) = call(&confirmed, "POST", "/knowledge/accept", Some(serde_json::json!({"id": id, "draft_hash": hash}))).await;
    assert_eq!(code, StatusCode::OK, "{out}");
    assert_eq!(std::fs::read_to_string(d.path().join(".nucleus/agents/widget/knowledge.md")).unwrap(), "Run `make check`.\n");
    // Reject needs the confirmation too (the ruling on the dashboard's
    // state-changing routes); with it, a decided item is a conflict.
    let (code, _) = call(&app, "POST", "/knowledge/reject", Some(serde_json::json!({"id": id, "reason": "late"}))).await;
    assert_eq!(code, StatusCode::FORBIDDEN, "no confirmation method set up: refused");
    let (code, _) = call(&confirmed, "POST", "/knowledge/reject", Some(serde_json::json!({"id": id, "reason": "late"}))).await;
    assert_eq!(code, StatusCode::CONFLICT, "already decided");
}

/// ADR-049 C10 fix round: the route needs the operator confirmation and
/// moves the automatic knowledge into the accepted file.
#[tokio::test]
async fn accepting_automatic_knowledge_needs_the_confirmation_and_moves_it() {
    let (d, _) = fixture().await;
    let ws = d.path();
    let pool = nucleus_core::skill_learner::open(ws).await.unwrap();
    let dir = ws.join(".nucleus/agents/widget");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("knowledge-auto.md"), "Run the probe twice.\n").unwrap();
    nucleus_core::agents::trust::record(
        &pool,
        &nucleus_core::agents::trust::auto_knowledge_key("widget"),
        &nucleus_core::agents::trust::sha256_hex(b"Run the probe twice.\n"),
        nucleus_core::agents::trust::BY_AUTO,
    )
    .await
    .unwrap();
    let app = router(state(ws, false).await);
    let (code, _) = call(&app, "POST", "/knowledge/accept-auto", Some(serde_json::json!({"profile": "widget"}))).await;
    assert_eq!(code, StatusCode::FORBIDDEN);
    let confirmed = router(state(ws, true).await);
    let (code, out) = call(&confirmed, "POST", "/knowledge/accept-auto", Some(serde_json::json!({"profile": "widget"}))).await;
    assert_eq!(code, StatusCode::OK, "{out}");
    assert!(out["commit"].is_string(), "{out}");
    assert_eq!(std::fs::read_to_string(dir.join("knowledge.md")).unwrap(), "Run the probe twice.\n");
    assert_eq!(std::fs::read_to_string(dir.join("knowledge-auto.md")).unwrap(), "");
}

#[tokio::test]
async fn the_page_lists_the_newest_automatic_edits() {
    // ADR-046: `/agents?auto_edit=N` points into this list.
    let d = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(d.path().join("memory")).unwrap();
    let app = router(state(d.path(), false).await);
    let (code, list) = call(&app, "GET", "/auto-edits", None).await;
    assert_eq!((code, list), (StatusCode::OK, serde_json::json!([])), "no store: an empty list, none created");
    assert!(!d.path().join("memory/skill_learner.db").exists());
    let pool = nucleus_core::skill_learner::open(d.path()).await.unwrap();
    for (kind, name) in [("knowledge", "widget"), ("skill", "daily-digest")] {
        sqlx::query(
            "INSERT INTO auto_edits (target_kind, name, suggestion_id, path, new_text, reviewer, review_json, local_day, applied_at)
             VALUES (?1, ?2, 3, 'p', 'NEW-TEXT', 'codex', '{}', '2026-11-11', '2026-11-11T09:00:00.000Z')",
        )
        .bind(kind)
        .bind(name)
        .execute(&pool)
        .await
        .unwrap();
    }
    pool.close().await;
    let (code, list) = call(&app, "GET", "/auto-edits", None).await;
    assert_eq!(code, StatusCode::OK, "{list}");
    let rows = list.as_array().unwrap();
    assert_eq!(rows.len(), 2);
    assert_eq!((rows[0]["id"].clone(), rows[0]["kind"].clone(), rows[0]["name"].clone()), (serde_json::json!(2), serde_json::json!("skill"), serde_json::json!("daily-digest")));
    assert!(rows[0].get("new_text").is_none(), "the edit's text is not listed");
}


/// The ruling on the dashboard's routes: the knowledge decisions without
/// this browser's unlock cookie are refused with 401 before their handlers
/// run.
#[tokio::test]
async fn the_knowledge_decisions_without_the_unlock_are_refused() {
    use tower::ServiceExt;
    let (d, _) = fixture().await;
    let mut st = Arc::try_unwrap(state(d.path(), false).await).ok().expect("one owner");
    st.gate = Arc::new(crate::handlers::operator_gate::locked_for_tests(d.path()));
    let st = Arc::new(st);
    let app = crate::handlers::agents::router(st);
    for path in ["/knowledge/accept", "/knowledge/reject", "/knowledge/accept-auto"] {
        let req = axum::http::Request::post(path).header("content-type", "application/json").body(axum::body::Body::from("{}")).unwrap();
        let res = app.clone().oneshot(req).await.unwrap();
        assert_eq!(res.status(), axum::http::StatusCode::UNAUTHORIZED, "{path}");
    }
}
