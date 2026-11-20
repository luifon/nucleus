//! ADR-049 P5 and P7: a test instance with a scratch work repository
//! dispatches the items of an approved plan: the two independent builders
//! run at the same time, are collected, pass the build check and are joined;
//! the dependent item is built on the integration commit and joined; the
//! run's tests, review (a fake reviewer) and gates pass and it is published
//! as mode branch (only nucleus/run-<r> is created); no gh starts, and git talks only to the scratch remote and the clones
//! folder. A separate test binary: the test-instance spawn guard is for the
//! whole process.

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

/// Every ref of a bare repository, sorted.
fn remote_refs(repo: &Path) -> Vec<(String, String)> {
    let out = std::process::Command::new("git").args(["--git-dir=.", "for-each-ref", "--format=%(refname) %(objectname)"]).current_dir(repo).output().unwrap();
    let mut v: Vec<(String, String)> =
        String::from_utf8_lossy(&out.stdout).lines().filter_map(|l| l.split_once(' ').map(|(a, b)| (a.to_string(), b.to_string()))).collect();
    v.sort();
    v
}

#[tokio::test]
async fn a_test_instance_dispatches_the_items_of_an_approved_plan_with_no_gh() {
    let d = tempfile::tempdir().unwrap();
    let clones = tempfile::tempdir().unwrap();
    let ws = d.path().canonicalize().unwrap();
    let clones = clones.path().canonicalize().unwrap();
    std::fs::create_dir_all(ws.join("memory")).unwrap();
    // The secret guard the publishing gate runs (P9).
    let repo_root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap();
    std::fs::create_dir_all(ws.join("tools/deploy")).unwrap();
    std::fs::copy(repo_root.join("tools/check-secrets.sh"), ws.join("tools/check-secrets.sh")).unwrap();
    std::fs::copy(repo_root.join("tools/deploy/instance-names.sh"), ws.join("tools/deploy/instance-names.sh")).unwrap();
    sh(&ws, "mkdir -p .nucleus && cd .nucleus && git init -q && git -c user.email=t@example.invalid -c user.name=T commit -q --allow-empty -m init");
    sh(&ws, "mkdir scratch && git init -q --bare -b main scratch/remote.git && git clone -q scratch/remote.git seed 2>/dev/null");
    sh(
        &ws.join("seed"),
        "git config user.email t@example.invalid && git config user.name T && echo one > README.md && git add . \
         && git commit -qm init && git push -q origin HEAD:main",
    );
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
    // The live folders, as the production context registers them (P10).
    pipeline::register_live_folders(&ws, &ws.join("generations"), &ctx.cfg);
    let before = tools::spawn_log().len();
    let refs_before = remote_refs(std::path::Path::new(&remote));
    // The worker's part, played through the ledger: end a task with a result.
    let finish = |id: String, result: String| {
        let pool = ctx.tasks_db.clone();
        async move {
            sqlx::query("UPDATE tasks SET status = 'done', result = ?2, finished_at = ?3 WHERE id = ?1")
                .bind(id)
                .bind(result)
                .bind(nucleus_core::timestamp::now())
                .execute(&pool)
                .await
                .unwrap();
        }
    };
    let tick = || async { let r = pipeline::tick(&ctx, true).await.unwrap(); assert!(r.errors.is_empty(), "{:?}", r.errors); };

    // work start, the lead's plan (two independent items, one on both), the terminal approval.
    let run = pipeline::start_run(&ctx, "acme/widget", "Add a health endpoint").await.unwrap();
    tick().await;
    let lead = store::run(&ctx.db, run.id).await.unwrap().current_task_id.unwrap();
    let plan = r#"Three items.
===PLAN===
{"result_mode":"branch","criteria":{"change_size":"small","schema_impact":false,"security_impact":false,"public_api_impact":false,"confidence":0.9},
 "items":[{"key":"a","title":"A","goal":"Write a.txt","level":"hard","depends_on":[]},
          {"key":"b","title":"B","goal":"Write b.txt","level":"simple","depends_on":[]},
          {"key":"c","title":"C","goal":"Use both","level":"hard","depends_on":["a","b"]}]}
===END PLAN==="#;
    finish(lead, plan.to_string()).await;
    tick().await;
    pipeline::approve_plan(&ctx, run.id, Some(1), "cli").await.unwrap();
    tick().await;
    let items = store::items(&ctx.db, run.id).await.unwrap();
    let st: Vec<(&str, &str)> = items.iter().map(|i| (i.key.as_str(), i.state.as_str())).collect();
    assert_eq!(st, [("a", "building"), ("b", "building"), ("c", "waiting")], "the two independent builders run at the same time");
    for it in &items[..2] {
        std::fs::write(std::path::Path::new(it.clone_path.as_deref().unwrap()).join(format!("{}.txt", it.key)), &it.key).unwrap();
        finish(it.current_task_id.clone().unwrap(), "done".into()).await;
    }
    tick().await;
    let items = store::items(&ctx.db, run.id).await.unwrap();
    let st: Vec<(&str, &str)> = items.iter().map(|i| (i.key.as_str(), i.state.as_str())).collect();
    // Both pass the build check (the test command) and are joined (P7); the
    // third, which depends on both, starts on the integration commit.
    assert_eq!(st, [("a", "joined"), ("b", "joined"), ("c", "building")], "both independent items are built and joined");
    let mirror = nucleus_core::work::git::mirror_path(&clones, "acme/widget");
    let git_in_mirror = |args: &[&str]| {
        let out = std::process::Command::new("git").arg("--git-dir=.").args(args).current_dir(&mirror).output().unwrap();
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    };
    for it in &items[..2] {
        assert_eq!(git_in_mirror(&["rev-parse", it.commit_ref.as_deref().unwrap()]), it.head_sha.as_deref().unwrap(), "each commit is in the mirror under its ref");
    }
    let integ = store::integration(&ctx.db, run.id).await.unwrap().integration_sha.unwrap();
    assert_eq!(items[2].base_sha.as_deref(), Some(integ.as_str()), "the dependent item starts on the integration commit");
    let c_clone = std::path::Path::new(items[2].clone_path.as_deref().unwrap()).to_path_buf();
    assert!(c_clone.join("a.txt").exists() && c_clone.join("b.txt").exists());
    std::fs::write(c_clone.join("c.txt"), "c").unwrap();
    finish(items[2].current_task_id.clone().unwrap(), "done".into()).await;
    tick().await;
    let items = store::items(&ctx.db, run.id).await.unwrap();
    assert!(items.iter().all(|i| i.state == "joined"), "{:?}", items.iter().map(|i| &i.state).collect::<Vec<_>>());
    // Every item joined: the tests passed in a Nucleus checkout (P9) and the
    // reviewer runs. The fake reviewer session ends with an empty review.
    let r = store::run(&ctx.db, run.id).await.unwrap();
    assert_eq!(r.stage, "reviewing", "every item joined and the tests passed: the reviewer runs");
    let reviewer = r.current_task_id.clone().unwrap();
    let kind: String = sqlx::query_scalar("SELECT kind FROM tasks WHERE id = ?1").bind(&reviewer).fetch_one(&ctx.tasks_db).await.unwrap();
    assert_eq!(kind, "work-review");
    finish(reviewer, "No problems found.\n===REVIEW===\n{\"findings\":[]}\n===END REVIEW===".into()).await;
    tick().await;
    let r = store::run(&ctx.db, run.id).await.unwrap();
    // P10 acceptance, mode branch: nucleus/run-<r> is created at the tested
    // commit and nothing else changes at the remote.
    assert_eq!(r.stage, "finished", "tests, review and secrets passed; published as branch: {:?}", r.error);
    let facts = store::gate_facts(&ctx.db, run.id).await.unwrap();
    assert!(nucleus_core::work::gates::evaluate(&facts).publishable(false), "{facts:?}");
    let refs_after = remote_refs(std::path::Path::new(&remote));
    let mut expected = refs_before.clone();
    expected.push((format!("refs/heads/nucleus/run-{}", run.id), facts.integration_sha.clone().unwrap()));
    expected.sort();
    assert_eq!(refs_after, expected, "only the run branch was created");
    let head = store::integration(&ctx.db, run.id).await.unwrap().integration_sha.unwrap();
    assert_eq!(git_in_mirror(&["rev-parse", &format!("refs/nucleus/run-{}", run.id)]), head);
    let base = r.base_sha.unwrap();
    let parents = git_in_mirror(&["log", "--format=%P", &format!("{base}..{head}")]);
    assert_eq!(parents.lines().count(), 3, "one join commit per item");
    assert!(parents.lines().all(|l| l.split(' ').count() == 1), "single parents: {parents}");
    let files = git_in_mirror(&["ls-tree", "--name-only", &head]);
    for f in ["a.txt", "b.txt", "c.txt"] {
        assert!(files.lines().any(|l| l == f), "{f} in {files}");
    }

    let log = tools::spawn_log();
    let log = &log[before..];
    assert!(log.iter().all(|s| s.tool != Tool::Gh), "no gh start at all: {log:?}");
    assert!(!ws.join("gh-ran").exists());
    let network = ["fetch", "push", "ls-remote", "clone", "pull"];
    for s in log.iter().filter(|s| s.tool == Tool::Git) {
        assert!(s.refused.is_none(), "{s:?}");
        let Some(sub) = s.args.iter().find(|a| !a.starts_with('-')) else { continue };
        if network.contains(&sub.as_str()) {
            let target = s.args.iter().skip_while(|a| *a != sub).skip(1).find(|a| !a.starts_with('-')).unwrap();
            assert!(target == &remote || std::path::Path::new(target).starts_with(&clones), "git {sub} talked to {target}");
        }
    }
}
