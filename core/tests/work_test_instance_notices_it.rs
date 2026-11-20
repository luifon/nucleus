//! ADR-049 P13 acceptance on a test instance with a scratch bare remote:
//! the WhatsApp notices of a run. A branch-mode run that goes plan → build →
//! join → tests → review → branch sends exactly two notices (plan ready,
//! finished); a run blocked once on its way sends three (blocked, plan
//! ready, finished). Merge by code is not reachable on macOS (the command
//! sandbox does not count for a merge, sandbox fix round S-05), so the runs
//! publish a branch.
//!
//! The bot's drain of a test instance writes one line of
//! `memory/whatsapp-outbound.jsonl` per queued row and never two for the
//! same row (`messaging/whatsapp/src/file_transport.ts`, its own tests); the
//! drain is TypeScript and does not run here, so the test counts the run's
//! rows of the outbound queue, which are the file's lines. A separate test
//! binary: the test-instance spawn guard is for the whole process.

use anyhow::Result;
use nucleus_core::config::{TasksConfig, WorkConfig, WorkRepo};
use nucleus_core::work::pipeline::{self, Ctx, Launcher};
use nucleus_core::work::tools::{self, Tool};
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

struct NoInterpreter;

#[async_trait::async_trait]
impl decide::Interpreter for NoInterpreter {
    async fn interpret(&self, _: &decide::Request) -> Result<String> {
        anyhow::bail!("not used")
    }
}

fn sh(dir: &Path, script: &str) {
    let out = std::process::Command::new("sh").arg("-c").arg(script).current_dir(dir).output().unwrap();
    assert!(out.status.success(), "{script}: {}", String::from_utf8_lossy(&out.stderr));
}

/// The reviewer of another vendor (review P9-04), answering with an empty
/// review.
struct FakeMergeReviewer;

#[async_trait::async_trait]
impl nucleus_core::skill_learner::auto_edit::Reviewer for FakeMergeReviewer {
    fn name(&self) -> &'static str {
        "codex"
    }
    async fn review(&self, _system: &str, _prompt: &str) -> nucleus_core::skill_learner::auto_edit::ReviewerResult {
        nucleus_core::skill_learner::auto_edit::ReviewerResult::Reply("Fine.\n===REVIEW===\n{\"findings\":[]}\n===END REVIEW===".into())
    }
}


/// The run's WhatsApp notices: the rows the drain writes to the file.
async fn notices(ctx: &Ctx, n: i64) -> Vec<String> {
    sqlx::query_scalar("SELECT body FROM outbound_queue WHERE source = ?1 ORDER BY id")
        .bind(format!("work:{n}"))
        .fetch_all(&ctx.wa)
        .await
        .unwrap()
}

#[tokio::test]
async fn two_notices_for_a_branch_run_and_three_when_blocked_once_merge_by_code_unreachable_here() {
    let d = tempfile::tempdir().unwrap();
    let clones = tempfile::tempdir().unwrap();
    let ws = d.path().canonicalize().unwrap();
    let clones = clones.path().canonicalize().unwrap();
    std::fs::create_dir_all(ws.join("memory")).unwrap();
    let repo_root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap();
    std::fs::create_dir_all(ws.join("tools/deploy")).unwrap();
    std::fs::copy(repo_root.join("tools/check-secrets.sh"), ws.join("tools/check-secrets.sh")).unwrap();
    std::fs::copy(repo_root.join("tools/deploy/instance-names.sh"), ws.join("tools/deploy/instance-names.sh")).unwrap();
    sh(&ws, "mkdir -p .nucleus && cd .nucleus && git init -q && git -c user.email=t@example.invalid -c user.name=T commit -q --allow-empty -m init");
    sh(&ws, "mkdir scratch && git init -q --bare -b main scratch/remote.git && git clone -q scratch/remote.git seed 2>/dev/null");
    sh(
        &ws.join("seed"),
        "git config user.email t@example.invalid && git config user.name T && echo one > README.md && mkdir tools && echo '[jobs]' > tools/jobs.toml \
         && git add . && git commit -qm init && git push -q origin HEAD:main",
    );
    let gh = ws.join("gh");
    std::fs::write(&gh, format!("#!/bin/sh\ntouch '{}'\necho '{{}}'\n", ws.join("gh-ran").display())).unwrap();
    sh(&ws, "chmod +x gh");
    let remote = ws.join("scratch/remote.git");
    let remote_s = remote.to_string_lossy().into_owned();
    let mut cfg = WorkConfig { enabled: true, clones_dir: clones.to_string_lossy().into_owned(), ..Default::default() };
    cfg.github.remote_url = remote_s.clone();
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
    let (pins, gh_client) = pipeline::work_tools(&ws, &cfg, true).unwrap();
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
        interpreter: Arc::new(NoInterpreter),
        public_url: None,
        approvals: Default::default(),
        agents: Default::default(),
        merge_reviewer: Some(Arc::new(FakeMergeReviewer)),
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
    pipeline::register_live_folders(&ws, &ws.join("generations"), &ctx.cfg);
    let before = tools::spawn_log().len();
    let finish = |id: String, result: String| {
        let pool = ctx.tasks_db.clone();
        async move {
            // As the worker does: the session's runner is recorded (P9-06).
            sqlx::query("UPDATE tasks SET status = 'done', result = ?2, finished_at = ?3, runner = COALESCE(runner, 'claude_code') WHERE id = ?1")
                .bind(id)
                .bind(result)
                .bind(nucleus_core::timestamp::now())
                .execute(&pool)
                .await
                .unwrap();
        }
    };
    let tick = || async { let r = pipeline::tick(&ctx, true).await.unwrap(); assert!(r.errors.is_empty(), "{:?}", r.errors); };
    let review = "Fine.\n===REVIEW===\n{\"findings\":[]}\n===END REVIEW===";
    let plan = r#"One item.
===PLAN===
{"result_mode":"branch","criteria":{"change_size":"small","schema_impact":false,"security_impact":false,"public_api_impact":false,"confidence":0.9},
 "items":[{"key":"a","title":"A","goal":"Change it","level":"hard","depends_on":[]}]}
===END PLAN==="#;
    let current = |n: i64| {
        let db = ctx.db.clone();
        async move { store::run(&db, n).await.unwrap().current_task_id.expect("a task runs") }
    };
    // From the plan to the finished branch: approve, build one item, review.
    let plan_to_branch = |n: i64, file: &'static str| {
        let ctx = &ctx;
        let finish = &finish;
        let tick = &tick;
        let current = &current;
        async move {
            finish(current(n).await, plan.to_string()).await;
            tick().await;
            assert_eq!(store::run(&ctx.db, n).await.unwrap().stage, "planning", "the plan waits for the operator");
            pipeline::approve_plan(ctx, n, Some(1), "cli").await.unwrap();
            tick().await;
            let it = store::items(&ctx.db, n).await.unwrap().remove(0);
            std::fs::write(std::path::Path::new(it.clone_path.as_deref().unwrap()).join(file), "x\n").unwrap();
            finish(it.current_task_id.clone().unwrap(), "done".into()).await;
            tick().await;
            assert_eq!(store::run(&ctx.db, n).await.unwrap().stage, "reviewing");
            finish(current(n).await, review.into()).await;
            tick().await;
            let r = store::run(&ctx.db, n).await.unwrap();
            assert_eq!(r.stage, "finished", "{:?}", r.error);
            assert_eq!(store::integration(&ctx.db, n).await.unwrap().result_applied.as_deref(), Some("branch"));
            // Further ticks add nothing.
            tick().await;
        }
    };

    // 1. plan → build → join → tests → review → branch: two notices.
    let a = pipeline::start_run(&ctx, "acme/widget", "Add a.txt").await.unwrap().id;
    tick().await;
    plan_to_branch(a, "a.txt").await;
    let out = notices(&ctx, a).await;
    assert_eq!(out.len(), 2, "{out:?}");
    assert!(out[0].starts_with(&format!("📋 Run #{a} waits for you: a plan is ready to approve.")), "{out:?}");
    assert!(out[1].starts_with(&format!("✅ Run #{a} is done: its branch is pushed.")), "{out:?}");

    // 2. Blocked once (the lead's plan refused until no retry is left),
    // retried, then the same way to a branch: three notices.
    let b = pipeline::start_run(&ctx, "acme/widget", "Add b.txt").await.unwrap().id;
    tick().await;
    for _ in 0..3 {
        finish(current(b).await, "Plan.\n===PLAN===\n{not json}\n===END PLAN===".into()).await;
        tick().await;
    }
    assert_eq!(store::run(&ctx.db, b).await.unwrap().stage, "blocked");
    tick().await;
    assert_eq!(notices(&ctx, b).await.len(), 1, "one notice for the stop, none for the refusals before it");
    pipeline::retry(&ctx, b, "cli").await.unwrap();
    tick().await;
    plan_to_branch(b, "b.txt").await;
    let out = notices(&ctx, b).await;
    assert_eq!(out.len(), 3, "{out:?}");
    assert!(out[0].starts_with(&format!("🛑 Run #{b} stopped (blocked in planning):")), "{out:?}");
    assert!(out[1].starts_with(&format!("📋 Run #{b} waits for you: a plan")), "{out:?}");
    assert!(out[2].starts_with(&format!("✅ Run #{b} is done: its branch is pushed.")), "{out:?}");
    // No notice carries plan, lead or issue text.
    for body in notices(&ctx, a).await.into_iter().chain(notices(&ctx, b).await) {
        assert!(!body.contains("Change it") && !body.contains("One item") && !body.contains("not json"), "{body}");
    }
    assert!(tools::spawn_log()[before..].iter().all(|s| s.tool != Tool::Gh), "no gh start at all");
}
