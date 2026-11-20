//! ADR-049 P3: a test instance with a scratch work repository and the work
//! pipeline on. A separate test binary: entering the test-instance spawn
//! guard is for the whole process. The tick plans a run that `nucleus work
//! start` created, starts no gh, and runs git only against the scratch
//! remote and the work clones folder.

use anyhow::Result;
use nucleus_core::config::{TasksConfig, WorkConfig, WorkRepo};
use nucleus_core::work::pipeline::{self, Ctx, Launcher};
use nucleus_core::work::tools::{self, TestInstanceRefused, Tool};
use nucleus_core::work::{decide, publish, store};
use sqlx::SqlitePool;
use std::path::Path;
use std::sync::Arc;

struct NoLaunch;

#[async_trait::async_trait]
impl Launcher for NoLaunch {
    async fn launch(&self, _: &Path, _: &SqlitePool, _: &str) -> Result<()> {
        Ok(())
    }
}

/// Answers from a script, in order.
#[derive(Default)]
struct Scripted(std::sync::Mutex<std::collections::VecDeque<String>>);

#[async_trait::async_trait]
impl decide::Interpreter for Scripted {
    async fn interpret(&self, _: &decide::Request) -> Result<String> {
        self.0.lock().unwrap().pop_front().ok_or_else(|| anyhow::anyhow!("no scripted answer"))
    }
}

/// A DM message as the bot stores it, after everything queued before it
/// was delivered (both clocks).
async fn dm(wa: &SqlitePool, msg_id: &str, text: &str) {
    let now = chrono::Utc::now();
    let before = (now - chrono::Duration::seconds(1)).to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
    sqlx::query("UPDATE outbound_queue SET status = 'sent', sent_at = ?1, wa_ts = ?2 WHERE status = 'pending'")
        .bind(before)
        .bind(now.timestamp() - 1)
        .execute(wa)
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO work_inbound (item_key, chat_id, wa_msg_id, text, received_at, input_kind, sender, wa_ts)
         VALUES ('dm', 'chat', ?1, ?2, ?3, 'text', 'operator', ?4)",
    )
    .bind(msg_id)
    .bind(text)
    .bind(nucleus_core::timestamp::now())
    .bind(now.timestamp())
    .execute(wa)
    .await
    .unwrap();
}

fn sh(dir: &Path, script: &str) {
    let out = std::process::Command::new("sh").arg("-c").arg(script).current_dir(dir).output().unwrap();
    assert!(out.status.success(), "{script}: {}", String::from_utf8_lossy(&out.stderr));
}

#[tokio::test]
async fn a_test_instance_plans_a_started_run_with_no_gh_and_git_only_on_the_scratch_remote() {
    let d = tempfile::tempdir().unwrap();
    let clones = tempfile::tempdir().unwrap();
    let ws = d.path().canonicalize().unwrap();
    let clones = clones.path().canonicalize().unwrap();
    std::fs::create_dir_all(ws.join("memory")).unwrap();
    sh(&ws, "mkdir -p .nucleus && cd .nucleus && git init -q && git -c user.email=t@example.invalid -c user.name=T commit -q --allow-empty -m init");
    sh(&ws, "mkdir scratch && git init -q --bare -b main scratch/remote.git && git clone -q scratch/remote.git seed 2>/dev/null");
    sh(
        &ws.join("seed"),
        "git config user.email t@example.invalid && git config user.name T && echo one > README.md && git add . \
         && git commit -qm init && git push -q origin HEAD:main",
    );
    // A gh on PATH-free absolute path: if it ever ran, it would leave a file.
    let gh = ws.join("gh");
    std::fs::write(&gh, format!("#!/bin/sh\ntouch '{}'\necho '{{}}'\n", ws.join("gh-ran").display())).unwrap();
    sh(&ws, "chmod +x gh");
    let remote = ws.join("scratch/remote.git").to_string_lossy().into_owned();
    let mut cfg = WorkConfig { enabled: true, clones_dir: clones.to_string_lossy().into_owned(), ..Default::default() };
    cfg.github.remote_url = remote.clone();
    cfg.github.gh_bin = gh.to_string_lossy().into_owned();
    cfg.repos.push(WorkRepo {
        repo: "acme/widget".into(),
        default_branch: None,
        test_command: Some("true".into()),
        build_command: None,
        install_paths: vec![],
        allow_merge: false,
        pr_issue_keyword: "Closes".into(),
        env_pass: vec![],
        live_paths: vec![],
        allow_binary_files: false,
        requires: vec![],
        sandbox_read_paths: vec![],
        sandbox_network: false,
        allow_unsandboxed_commands: false,
        migration_paths: None,
    });

    // A repository whose remote is not a scratch repository: refused before
    // the guard is entered.
    let mut bad = cfg.clone();
    bad.github.remote_url = "https://github.com/{repo}.git".into();
    assert!(pipeline::work_tools(&ws, &bad, true).is_err());
    assert!(tools::test_instance_guard().is_none());

    let (pins, gh_client) = pipeline::work_tools(&ws, &cfg, true).unwrap();
    let interp = Arc::new(Scripted::default());
    assert!(tools::test_instance_guard().is_some());
    let ctx = Ctx {
        ws: ws.clone(),
        cfg,
        tasks_cfg: TasksConfig::default(),
        db: store::open(&ws).await.unwrap(),
        tasks_db: nucleus_core::tasks::open(&ws).await.unwrap(),
        wa: nucleus_core::whatsapp_queue::open(&ws).await.unwrap(),
        gh: gh_client,
        launcher: Arc::new(NoLaunch),
        guard: Arc::new(publish::ScriptGuard { workspace_root: ws.clone() }),
        tools: Arc::new(pins),
        viewer: tokio::sync::OnceCell::new(),
        interpreter: interp.clone(),
        public_url: None,
        approvals: Default::default(),
        agents: Default::default(),
        merge_reviewer: None,
        test_instance: true,
        nodes: Default::default(),
        usage_probe: std::sync::Arc::new(nucleus_core::usage::guard::NoProbe),
    };
    // ADR-049 C5: a reading of the weekly limit, so that the usage guard
    // lets run tasks start (with none, every builder waits; the take-in of
    // the join branch).
    {
        let pool = nucleus_core::usage::open(&ws).await.unwrap();
        let mut c = pool.acquire().await.unwrap();
        let now = chrono::Utc::now();
        let r = nucleus_core::usage::limits::reading_of(0.0, now.timestamp() + 144 * 3600, now);
        nucleus_core::usage::limits::record_reading(&mut c, &r, now).await.unwrap();
    }
    let before = tools::spawn_log().len();
    let run = pipeline::start_run(&ctx, "acme/widget", "Add a health endpoint").await.unwrap();
    let r = pipeline::tick(&ctx, true).await.unwrap();
    assert!(r.errors.is_empty(), "{:?}", r.errors);
    let run = store::run(&ctx.db, run.id).await.unwrap();
    assert_eq!(run.stage, "planning");
    assert!(run.current_task_id.is_some(), "the lead's turn started");

    // A gh call is refused by the spawn function itself, and nothing ran.
    let e = ctx.gh.run(&["api".into(), "user".into()], None).await.unwrap_err();
    assert!(e.downcast_ref::<TestInstanceRefused>().is_some(), "{e:#}");
    assert!(!ws.join("gh-ran").exists());

    // Review P2-01 (a): a held issue run from a copied database, released
    // from the terminal and through the inbound route: the release reads the
    // issue live, and the spawn function refuses the gh start.
    let (ev, _, _) = store::upsert_event(
        &ctx.db,
        &nucleus_core::work::NewEvent {
            source: "github".into(),
            external_id: "acme/widget#7".into(),
            project: Some("acme/widget".into()),
            kind: "issue".into(),
            title: "Copied".into(),
            body: "b".into(),
            author: None,
            labels: vec!["nucleus".into()],
            url: None,
            state: "open".into(),
            created_at: None,
            updated_at: None,
            raw: serde_json::json!({}),
            accepted: true,
        },
    )
    .await
    .unwrap();
    let held = store::create_run(
        &ctx.db,
        &store::NewRun { event: &ev, repo: "acme/widget", rev_title: "Copied", rev_body: "b", gate_event_id: "labeled:7", label_event_id: None, gate_actor: "m", gate_at: "t" },
    )
    .await
    .unwrap()
    .unwrap();
    sqlx::query("UPDATE runs SET stage = 'held', hold_stage = 'queued', hold_hash = 'a1b2c3d4e5f6' WHERE id = ?1").bind(held.id).execute(&ctx.db).await.unwrap();
    assert!(pipeline::release(&ctx, held.id, Some("a1b2c3"), "cli").await.is_err());
    for ddl in [
        "CREATE TABLE IF NOT EXISTS work_inbound (id INTEGER PRIMARY KEY AUTOINCREMENT, item_key TEXT NOT NULL, chat_id TEXT NOT NULL,
            wa_msg_id TEXT NOT NULL, text TEXT NOT NULL, received_at TEXT NOT NULL, input_kind TEXT NOT NULL DEFAULT 'text',
            sender TEXT NOT NULL DEFAULT 'unknown', wa_ts INTEGER)",
        "CREATE TABLE IF NOT EXISTS chat_turns (id TEXT PRIMARY KEY, chat_id TEXT NOT NULL, status TEXT NOT NULL, started_at TEXT NOT NULL)",
        "CREATE TABLE IF NOT EXISTS chat_inbound (ref TEXT PRIMARY KEY, chat_id TEXT NOT NULL, wa_msg_id TEXT, received_at TEXT NOT NULL,
            turn_id TEXT, status TEXT NOT NULL)",
    ] {
        sqlx::query(ddl).execute(&ctx.wa).await.unwrap();
    }
    let n = held.id;
    interp.0.lock().unwrap().push_back(format!(r#"{{"kind":"decision","item":{n},"decision":"release","question":null}}"#));
    dm(&ctx.wa, "w1", &format!("release #{n}")).await;
    pipeline::tick_inbound(&ctx).await.unwrap();
    interp.0.lock().unwrap().push_back(r#"{"kind":"confirm","item":null,"decision":null,"question":null}"#.into());
    dm(&ctx.wa, "w2", "yes").await;
    pipeline::tick_inbound(&ctx).await.unwrap();
    assert!(interp.0.lock().unwrap().is_empty(), "both messages were read");
    assert_eq!(store::run(&ctx.db, n).await.unwrap().stage, "held", "not released");
    assert!(!ws.join("gh-ran").exists());

    // Review P3-10: forbidden git starts through the real start path are
    // refused and logged, and nothing ran.
    for args in [vec!["fetch", "https://github.com/acme/widget.git"], vec!["ls-remote", "/tmp", "HEAD"], vec!["remote", "add", "x", "/tmp"]] {
        let e = nucleus_core::work::git::git(&ws, &args).await.unwrap_err();
        assert!(e.downcast_ref::<TestInstanceRefused>().is_some(), "{args:?}: {e:#}");
        let last = tools::spawn_log().last().cloned().unwrap();
        assert_eq!((last.tool, last.args[0].as_str()), (Tool::Git, args[0]));
        assert!(last.refused.is_some());
    }

    let log = tools::spawn_log();
    let log = &log[before..];
    assert!(log.iter().any(|s| s.tool == Tool::Gh && s.refused.is_some()), "the release tried gh and was refused: {log:?}");
    assert!(log.iter().any(|s| s.tool == Tool::Git && s.refused.is_none()), "git ran for the clone");
    assert!(log.iter().all(|s| s.tool != Tool::Gh || s.refused.is_some()), "no gh start: {log:?}");
    let network = ["fetch", "push", "ls-remote", "clone", "pull"];
    for s in log.iter().filter(|s| s.tool == Tool::Git && s.refused.is_none()) {
        let Some(sub) = s.args.iter().find(|a| !a.starts_with('-')) else { continue };
        if !network.contains(&sub.as_str()) {
            continue;
        }
        let target = s.args.iter().skip_while(|a| *a != sub).skip(1).find(|a| !a.starts_with('-')).unwrap();
        assert!(target == &remote || Path::new(target).starts_with(&clones), "git {sub} talked to {target}");
    }
}
