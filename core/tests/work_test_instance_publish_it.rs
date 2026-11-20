//! ADR-049 P10 acceptance on a test instance with a scratch bare remote:
//! mode merge moves the scratch default branch to exactly the tested commit;
//! when the default is moved by hand between the gates and the push, nothing
//! is pushed and the run rejoins and tests again; a change to
//! tools/jobs.toml in a merge-mode run ends as branch with the reason shown.
//! No gh starts. A separate test binary: the test-instance spawn guard is
//! for the whole process.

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

fn git_out(dir: &Path, args: &[&str]) -> String {
    let o = std::process::Command::new("git").args(args).current_dir(dir).output().unwrap();
    String::from_utf8_lossy(&o.stdout).trim().to_string()
}

#[tokio::test]
async fn result_modes_on_a_test_instance() {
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
        install_paths: vec!["tools/jobs.toml".into()],
        allow_merge: true,
        pr_issue_keyword: "Closes".into(),
        env_pass: vec![],
        live_paths: vec![],
        allow_binary_files: false,
        requires: vec![],
        sandbox_read_paths: vec![],
        sandbox_network: false,
        allow_unsandboxed_commands: false,
        migration_paths: Some(vec![]),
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
    // One merge-mode run with one item writing `files`, up to its reviewer.
    let to_review = |goal: &'static str, files: Vec<(&'static str, &'static str)>| {
        let ctx = &ctx;
        let finish = &finish;
        async move {
            let run = pipeline::start_run(ctx, "acme/widget", goal).await.unwrap();
            let t = || async { let r = pipeline::tick(ctx, true).await.unwrap(); assert!(r.errors.is_empty(), "{:?}", r.errors); };
            t().await;
            let lead = store::run(&ctx.db, run.id).await.unwrap().current_task_id.unwrap();
            let plan = r#"One item.
===PLAN===
{"result_mode":"merge","criteria":{"change_size":"small","schema_impact":false,"security_impact":false,"public_api_impact":false,"confidence":0.9},
 "items":[{"key":"a","title":"A","goal":"Change it","level":"hard","depends_on":[]}]}
===END PLAN==="#;
            finish(lead, plan.to_string()).await;
            t().await;
            pipeline::approve_plan(ctx, run.id, Some(1), "cli").await.unwrap();
            t().await;
            let it = store::items(&ctx.db, run.id).await.unwrap().remove(0);
            for (path, content) in files {
                let p = std::path::Path::new(it.clone_path.as_deref().unwrap()).join(path);
                std::fs::create_dir_all(p.parent().unwrap()).unwrap();
                std::fs::write(p, content).unwrap();
            }
            finish(it.current_task_id.clone().unwrap(), "done".into()).await;
            t().await;
            let r = store::run(&ctx.db, run.id).await.unwrap();
            assert_eq!(r.stage, "reviewing", "{:?}", r.error);
            run.id
        }
    };
    let main_of = || git_out(&remote, &["--git-dir=.", "rev-parse", "refs/heads/main"]);

    // The sandbox facts as a machine whose sandbox counts for a merge
    // records them (Linux; review S-05: macOS does not count).
    let counted = |n: i64| {
        let db = ctx.db.clone();
        async move {
            sqlx::query("UPDATE runs SET tests_sandboxed = 1 WHERE id = ?1").bind(n).execute(&db).await.unwrap();
            sqlx::query("UPDATE items SET build_sandboxed = 1 WHERE run_id = ?1").bind(n).execute(&db).await.unwrap();
        }
    };

    // 0. On macOS the commands run inside the sandbox but do not count as
    // sandboxed for a merge (review S-05): a merge run is published as a
    // branch with the reason, and the default branch does not move.
    if cfg!(target_os = "macos") {
        let before = main_of();
        let n = to_review("Add m.txt", vec![("m.txt", "m\n")]).await;
        finish(store::run(&ctx.db, n).await.unwrap().current_task_id.unwrap(), review.into()).await;
        tick().await;
        let r = store::run(&ctx.db, n).await.unwrap();
        assert_eq!(r.stage, "finished", "{:?}", r.error);
        let integ = store::integration(&ctx.db, n).await.unwrap();
        assert!(integ.forced_reason.as_deref().unwrap().contains("did not run sandboxed"), "{:?}", integ.forced_reason);
        assert_eq!(main_of(), before, "nothing was merged");
    }

    // 1. Merge: the default branch moves to exactly the tested commit.
    let n = to_review("Add a.txt", vec![("a.txt", "a\n")]).await;
    if cfg!(target_os = "macos") {
        counted(n).await;
    }
    finish(store::run(&ctx.db, n).await.unwrap().current_task_id.unwrap(), review.into()).await;
    tick().await;
    let r = store::run(&ctx.db, n).await.unwrap();
    let facts = store::gate_facts(&ctx.db, n).await.unwrap();
    // A merge by code needs every command recorded as sandboxed (review
    // P9-01): where the sandbox did not apply, the run is a branch.
    let sandboxed = facts.tests_sandboxed && facts.builds_sandboxed;
    if !sandboxed {
        assert_eq!(r.stage, "finished", "{:?}", r.error);
        let integ = store::integration(&ctx.db, n).await.unwrap();
        assert!(integ.forced_reason.as_deref().unwrap().contains("did not run sandboxed"), "{:?}", integ.forced_reason);
        assert_ne!(Some(main_of()), facts.tested_sha, "nothing was merged");
    } else {
        assert_eq!(r.stage, "merged", "{:?}", r.error);
        assert_eq!(Some(main_of()), facts.tested_sha, "main is exactly the tested commit");
        assert_eq!(store::integration(&ctx.db, n).await.unwrap().merged_sha, facts.tested_sha);
    }

    // 2. The default moved by hand between the gates and the push: nothing
    // is pushed; the run rejoins onto the new tip and tests again.
    if sandboxed {
    let n = to_review("Add b.txt", vec![("b.txt", "b\n")]).await;
    sh(&ws.join("seed"), "git pull -q origin main && echo hand > hand.txt && git add . && git commit -qm hand && git push -q origin HEAD:main");
    let hand = main_of();
    let old_integ = store::integration(&ctx.db, n).await.unwrap().integration_sha.unwrap();
    if cfg!(target_os = "macos") {
        counted(n).await;
    }
    finish(store::run(&ctx.db, n).await.unwrap().current_task_id.unwrap(), review.into()).await;
    tick().await;
    assert_eq!(main_of(), hand, "nothing was pushed");
    let r = store::run(&ctx.db, n).await.unwrap();
    assert_eq!(r.stage, "reviewing", "rejoined, tested again, in review again: {:?}", r.error);
    assert_eq!(r.base_sha.as_deref(), Some(hand.as_str()));
    let facts = store::gate_facts(&ctx.db, n).await.unwrap();
    let new_integ = facts.integration_sha.clone().unwrap();
    assert_ne!(new_integ, old_integ);
    assert_eq!(facts.tested_sha.as_deref(), Some(new_integ.as_str()), "the tests ran again on the rejoined work");
    assert_eq!(git_out(&remote, &["--git-dir=.", "rev-parse", "-q", "--verify", &format!("{new_integ}^{{commit}}")]), "", "the rejoined commit is not at the remote yet");
    // The tick took its four steps; the next one starts the new reviewer.
    tick().await;
    if cfg!(target_os = "macos") {
        counted(n).await;
    }
    finish(store::run(&ctx.db, n).await.unwrap().current_task_id.unwrap(), review.into()).await;
    tick().await;
    let r = store::run(&ctx.db, n).await.unwrap();
    assert_eq!(r.stage, "merged", "{:?}", r.error);
    assert_eq!(main_of(), new_integ);
    assert_eq!(git_out(&remote, &["--git-dir=.", "rev-parse", "refs/heads/main^"]), hand, "a fast-forward of the hand commit");
    }

    // 3. A change to tools/jobs.toml in a merge-mode run ends as branch,
    // with the reason shown.
    let main_before = main_of();
    let n = to_review("Change the jobs", vec![("tools/jobs.toml", "[jobs]\nx = 1\n")]).await;
    finish(store::run(&ctx.db, n).await.unwrap().current_task_id.unwrap(), review.into()).await;
    tick().await;
    let r = store::run(&ctx.db, n).await.unwrap();
    assert_eq!(r.stage, "finished", "{:?}", r.error);
    let integ = store::integration(&ctx.db, n).await.unwrap();
    assert_eq!(integ.result_applied.as_deref(), Some("branch"));
    assert!(integ.forced_reason.as_deref().unwrap().contains("tools/jobs.toml"), "{:?}", integ.forced_reason);
    assert_eq!(main_of(), main_before, "the default branch is unchanged");
    assert_eq!(git_out(&remote, &["--git-dir=.", "rev-parse", &format!("refs/heads/nucleus/run-{n}")]), integ.integration_sha.unwrap());

    let log = tools::spawn_log();
    assert!(log[before..].iter().all(|s| s.tool != Tool::Gh), "no gh start at all");
    assert!(!ws.join("gh-ran").exists());
}
