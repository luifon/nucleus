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
    });

    // A repository whose remote is not a scratch repository: refused before
    // the guard is entered.
    let mut bad = cfg.clone();
    bad.github.remote_url = "https://github.com/{repo}.git".into();
    assert!(pipeline::work_tools(&ws, &bad, true).is_err());
    assert!(tools::test_instance_guard().is_none());

    let (pins, gh_client) = pipeline::work_tools(&ws, &cfg, true).unwrap();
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
        interpreter: Arc::new(NoInterpreter),
        public_url: None,
        approvals: Default::default(),
        agents: Default::default(),
        test_instance: true,
    };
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

    let log = tools::spawn_log();
    let log = &log[before..];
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
