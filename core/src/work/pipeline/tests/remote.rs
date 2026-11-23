//! Items on nodes (ADR-049 P8): two in-process node daemons of a test
//! instance, a test control plane whose own machine has no free slot, and
//! the same run built on the control plane for comparison.

use super::*;
use crate::config::NodePeer;
use crate::node::client::NodeClient;
use crate::node::identity::{Fixed, PeerIdentity};
use crate::node::sign::Signer;
use crate::node::signer::LocalKey;
use crate::work::run_state::{ItemState, RunState as RS};
use std::sync::Arc;

const NODE_ID: &str = "nodes.example-tailnet.ts.net";
/// Every wait for the run in these tests.
const LIMIT: Duration = Duration::from_secs(120);

/// One node daemon (test instance) with its clone root and records folder.
struct Node {
    _dir: tempfile::TempDir,
    base: PathBuf,
    name: String,
    addr: std::net::SocketAddr,
    test_instance: bool,
    repos: Vec<crate::config::WorkRepo>,
    signer: Arc<Signer>,
    stop: Option<tokio::sync::oneshot::Sender<()>>,
    server: tokio::task::JoinHandle<()>,
}

fn repo_with(test: &str, build: Option<&str>) -> crate::config::WorkRepo {
    let mut t = format!("repo = \"acme/widget\"\ntest_command = {test:?}\n");
    if let Some(b) = build {
        t.push_str(&format!("build_command = {b:?}\n"));
    }
    toml::from_str(&t).unwrap()
}

async fn node(name: &str, signer: &Arc<Signer>) -> Node {
    node_of(name, signer, true).await
}

async fn node_of(name: &str, signer: &Arc<Signer>, test_instance: bool) -> Node {
    node_with_repos(name, signer, test_instance, vec![repo_with("test -f README.md", None)]).await
}

async fn node_with_repos(name: &str, signer: &Arc<Signer>, test_instance: bool, repos: Vec<crate::config::WorkRepo>) -> Node {
    let dir = tempfile::tempdir().unwrap();
    let base = dir.path().canonicalize().unwrap();
    for d in ["roots", "ws"] {
        std::fs::create_dir_all(base.join(d)).unwrap();
    }
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let mut n = Node {
        _dir: dir,
        base,
        name: name.to_string(),
        addr,
        test_instance,
        repos,
        signer: signer.clone(),
        stop: None,
        server: tokio::spawn(async {}),
    };
    n.serve(listener);
    n
}

impl Node {
    fn serve(&mut self, listener: tokio::net::TcpListener) {
        let ws = self.base.join("ws");
        let (r, rec, n) = (self.base.join("roots").to_string_lossy().into_owned(), self.base.join("records").to_string_lossy().into_owned(), self.name.clone());
        let (state, _host) = crate::node::server::tests::test_node_cfg(&ws, &ws, &self.signer, 1, self.test_instance, |c| {
            c.name = n;
            c.clone_roots = vec![r];
            c.clone_records_dir = Some(rec);
        });
        let state = state.with_repo_commands(self.repos.clone());
        let (tx, rx) = tokio::sync::oneshot::channel::<()>();
        self.stop = Some(tx);
        self.server = tokio::spawn(async move {
            let _ = crate::node::server::serve(state, listener, async move {
                let _ = rx.await;
            })
            .await;
        });
    }

    /// Start the daemon again on the same address, with the same folders.
    async fn restart(&mut self) {
        let listener = tokio::net::TcpListener::bind(self.addr).await.unwrap();
        self.serve(listener);
    }
}

impl Node {
    /// Stop the daemon and wait (bounded) until it no longer serves.
    async fn stop(&mut self) {
        if let Some(tx) = self.stop.take() {
            let _ = tx.send(());
        }
        let _ = tokio::time::timeout(Duration::from_secs(30), &mut self.server).await;
    }
}

fn client(n: &Node, signer: &Arc<Signer>) -> NodeClient {
    let mut ids = Fixed::default();
    ids.peers.insert(
        n.addr.ip(),
        PeerIdentity { node: NODE_ID.into(), stable_id: String::new(), host: "nodes".into(), login: Some(crate::node::server::tests::OPERATOR_LOGIN.into()), tags: vec![] },
    );
    let peer = NodePeer {
        dashboard_url: None,
        name: n.name.clone(),
        url: format!("http://{}", n.addr),
        tailscale_node: NODE_ID.into(),
        tailscale_stable_id: None,
        tailscale_login: Some(crate::node::server::tests::OPERATOR_LOGIN.into()),
        tailscale_tag: None,
    };
    NodeClient::new(std::path::PathBuf::from("/nonexistent-ws"), peer, "mac".into(), Arc::new(LocalKey(signer.clone())), Arc::new(ids)).unwrap().allow_any_address().with_instance(true)
}

/// A fixture whose work context places items on `nodes`; the control plane
/// itself has no free slot, so every item goes to a node or waits.
async fn with_nodes(nodes: &[&Node], signer: &Arc<Signer>) -> Fixture {
    let mut f = fixture().await;
    let mut cfg = crate::config::NodesConfig::default();
    cfg.enabled = true;
    cfg.name = "mac".into();
    cfg.max_sessions = 0;
    cfg.test_instance = true;
    f.ctx.nodes = NodeAccess { cfg, clients: nodes.iter().map(|n| client(n, signer)).collect(), ..Default::default() };
    f
}

fn two_items() -> String {
    run_plan(&[("a", "hard", &[]), ("b", "hard", &[])])
}

fn run_plan(items: &[(&str, &str, &[&str])]) -> String {
    let items: Vec<String> = items
        .iter()
        .map(|(k, level, deps)| {
            let deps: Vec<String> = deps.iter().map(|d| format!("\"{d}\"")).collect();
            format!(r#"{{"key":"{k}","title":"T-{k}","goal":"G-{k}","level":"{level}","depends_on":[{}]}}"#, deps.join(","))
        })
        .collect();
    format!(
        "Plan.\n===PLAN===\n{{\"result_mode\":\"branch\",\"criteria\":{{\"change_size\":\"small\",\"schema_impact\":false,\
         \"security_impact\":false,\"public_api_impact\":false,\"confidence\":0.9}},\"items\":[{}]}}\n===END PLAN===",
        items.join(",")
    )
}

async fn approved_run(f: &Fixture) {
    start_run(&f.ctx, "acme/widget", "Add two files").await.unwrap();
    tick(f).await;
    finish_current(f, TaskStatus::Done, Some(&two_items()), None).await;
    tick(f).await;
    approve_plan(&f.ctx, 1, Some(1), "cli").await.unwrap();
}

async fn run_items(f: &Fixture) -> Vec<store::Item> {
    store::items(&f.ctx.db, 1).await.unwrap()
}

/// Play item `key`'s builder: write its file into its clone (wherever that
/// is), end its task as done.
async fn play(f: &Fixture, key: &str) {
    let it = run_items(f).await.into_iter().find(|i| i.key == key).unwrap();
    std::fs::write(Path::new(it.clone_path.as_deref().unwrap()).join(format!("{key}.txt")), format!("{key}\n")).unwrap();
    tasks::finish_for_tests(&f.ctx.tasks_db, it.current_task_id.as_deref().unwrap(), TaskStatus::Done, Some("done"), None).await.unwrap();
}

/// Tick until `done` holds for the items, at most [`LIMIT`].
async fn tick_until(f: &Fixture, what: &str, done: impl Fn(&[store::Item]) -> bool) {
    let deadline = std::time::Instant::now() + LIMIT;
    loop {
        tick(f).await;
        if done(&run_items(f).await) {
            return;
        }
        assert!(std::time::Instant::now() < deadline, "{what}: {:?}", run_items(f).await.iter().map(|i| (&i.key, &i.state, &i.host, &i.error)).collect::<Vec<_>>());
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

fn in_state(items: &[store::Item], s: ItemState) -> bool {
    !items.is_empty() && items.iter().all(|i| i.state == s.as_str())
}

async fn integration_tree(f: &Fixture) -> String {
    let integ = store::integration(&f.ctx.db, 1).await.unwrap().integration_sha.unwrap();
    let mirror = git::mirror_path(&f.ctx.cfg.clones_dir_path(), "acme/widget");
    let o = std::process::Command::new("git").args(["--git-dir=.", "rev-parse", &format!("{integ}^{{tree}}")]).current_dir(&mirror).output().unwrap();
    String::from_utf8_lossy(&o.stdout).trim().to_string()
}

/// Acceptance: a two-item run builds one item on each node at the same
/// time; the joined tree equals the tree of the same run built on the
/// control plane; the node clones are deleted after the join; no gh starts.
#[tokio::test]
async fn a_two_item_run_builds_one_item_on_each_node_and_joins_as_built_locally() {
    tokio::time::timeout(Duration::from_secs(600), async {
        let signer = Arc::new(Signer::from_pkcs8(&Signer::generate().unwrap()).unwrap());
        let (na, nb) = (node("nodea", &signer).await, node("nodeb", &signer).await);
        let f = with_nodes(&[&na, &nb], &signer).await;
        approved_run(&f).await;
        let gh_before = f.gh.calls.lock().unwrap().len();
        tick_until(&f, "both items building", |its| in_state(its, ItemState::Building)).await;
        let its = run_items(&f).await;
        let mut hosts: Vec<String> = its.iter().map(|i| i.host.clone().expect("on a node")).collect();
        hosts.sort();
        assert_eq!(hosts, vec!["nodea".to_string(), "nodeb".to_string()], "one item on each node");
        // The builder tasks run on their node, in the clone there.
        for it in &its {
            let t = tasks::get(&f.ctx.tasks_db, it.current_task_id.as_deref().unwrap(), &Scope::Operator).await.unwrap();
            assert_eq!(t.host.as_deref(), it.host.as_deref());
            assert_eq!(t.workdir.as_deref(), it.clone_path.as_deref());
            assert!(it.clone_path.as_deref().unwrap().contains("/roots/acme__widget/clone-"));
        }
        // The signer rule, on the task rows the pipeline wrote (read as the
        // broker reads them): a queued builder on its node may prepare; once
        // done it may collect and no longer prepare; another node is refused.
        let ledger = crate::node::signer::SqliteLedger { path: f.ctx.ws.join("memory/tasks.db") };
        let it = &its[0];
        let task = it.current_task_id.clone().unwrap();
        let cid = Path::new(it.clone_path.as_deref().unwrap()).file_name().unwrap().to_string_lossy().trim_start_matches("clone-").to_string();
        let req = |m: &str, p: String, target: &str| crate::node::signer::SignRequest {
            target: target.into(),
            caller: "mac".into(),
            method: m.into(),
            path: p,
            body: "{}".into(),
            task_id: Some(task.clone()),
            test_instance: true,
            role_proof: None,
        };
        let host = it.host.clone().unwrap();
        let decide = |r: &crate::node::signer::SignRequest, facts: &Option<crate::node::signer::TaskFacts>| {
            let route = crate::node::signer::route(&r.method, &r.path).unwrap();
            crate::node::signer::decide_clone(&route, r, facts.as_ref(), chrono::Utc::now(), crate::node::signer::CLONE_COLLECT_WINDOW_MIN)
        };
        use crate::node::signer::TaskLedger;
        let facts = ledger.task(&task).await.unwrap();
        assert!(decide(&req("POST", format!("/v1/clones/{cid}/prepare"), &host), &facts).is_ok());
        let other = if host == "nodea" { "nodeb" } else { "nodea" };
        assert!(decide(&req("POST", format!("/v1/clones/{cid}/prepare"), other), &facts).is_err());
        play(&f, "a").await;
        play(&f, "b").await;
        let facts = ledger.task(&task).await.unwrap();
        assert!(decide(&req("POST", format!("/v1/clones/{cid}/collect"), &host), &facts).is_ok());
        assert!(decide(&req("POST", format!("/v1/clones/{cid}/prepare"), &host), &facts).is_err());
        tick_until(&f, "both items joined", |its| in_state(its, ItemState::Joined)).await;
        let remote_tree = integration_tree(&f).await;
        // P9-01's fact: a build check on a node is recorded as the node
        // stated it (package "sandboxed commands"): true when the node's own
        // wrapper started the sandbox, saw it apply, and that sandbox counts
        // for a merge (review S-05: not on macOS).
        let expect = crate::sandbox::command::mechanism().is_some_and(|m| m.counts_for_merge(&Default::default())) as i64;
        let sandboxed: Vec<i64> = sqlx::query_scalar("SELECT COALESCE(build_sandboxed, 0) FROM items WHERE run_id = 1").fetch_all(&f.ctx.db).await.unwrap();
        assert_eq!(sandboxed, vec![expect, expect]);
        // The node clones are deleted after the join.
        for it in run_items(&f).await {
            assert!(!Path::new(it.clone_path.as_deref().unwrap()).exists(), "the clone of {} is still on its node", it.key);
        }
        assert!(super::super::remote::clones_of(&f.ctx, 1).await.unwrap().is_empty());
        assert_eq!(f.gh.calls.lock().unwrap().len(), gh_before, "gh was started while the items built on nodes");

        // The same run, built on the control plane.
        let local = fixture().await;
        approved_run(&local).await;
        tick_until(&local, "both items building here", |its| in_state(its, ItemState::Building)).await;
        assert!(run_items(&local).await.iter().all(|i| i.host.is_none()));
        play(&local, "a").await;
        play(&local, "b").await;
        tick_until(&local, "both items joined here", |its| in_state(its, ItemState::Joined)).await;
        assert_eq!(integration_tree(&local).await, remote_tree, "the joined tree differs from the run built locally");
        let run = store::run(&f.ctx.db, 1).await.unwrap();
        assert_ne!(run.run_state(), Some(RS::Building));
    })
    .await
    .expect("the test took longer than its time limit");
}

/// A node that stops during an item: its collection fails within the time
/// limits, the item takes one more attempt by the P5 rule on the other
/// node, in a fresh clone, and the dead node's clone stays recorded for the
/// clean-up.
#[tokio::test]
async fn a_node_that_disappears_mid_item_moves_the_item_to_another_node() {
    tokio::time::timeout(Duration::from_secs(600), async {
        let signer = Arc::new(Signer::from_pkcs8(&Signer::generate().unwrap()).unwrap());
        let (na, mut nb) = (node("nodea", &signer).await, node("nodeb", &signer).await);
        let f = with_nodes(&[&na, &nb], &signer).await;
        approved_run(&f).await;
        tick_until(&f, "both items building", |its| in_state(its, ItemState::Building)).await;
        let on_b = run_items(&f).await.into_iter().find(|i| i.host.as_deref() == Some("nodeb")).unwrap();
        let on_a = run_items(&f).await.into_iter().find(|i| i.host.as_deref() == Some("nodea")).unwrap();
        // Node b stops after its builder wrote its work.
        play(&f, &on_b.key).await;
        nb.stop().await;
        play(&f, &on_a.key).await;
        tick_until(&f, "the item of node b back to ready on another place", |its| {
            its.iter().any(|i| i.key == on_b.key && (i.state == ItemState::Building.as_str() || i.state == ItemState::Ready.as_str()) && i.attempts == 1)
        })
        .await;
        let moved = run_items(&f).await.into_iter().find(|i| i.key == on_b.key).unwrap();
        assert!(moved.error.as_deref().unwrap_or("").contains("nodeb"), "{:?}", moved.error);
        assert_eq!(super::super::remote::avoided(&f.ctx, moved.id).await.unwrap(), vec!["nodeb".to_string()]);
        tick_until(&f, "the item started on node a", |its| its.iter().any(|i| i.key == on_b.key && i.state == ItemState::Building.as_str() && i.host.as_deref() == Some("nodea"))).await;
        play(&f, &on_b.key).await;
        tick_until(&f, "both items joined", |its| in_state(its, ItemState::Joined)).await;
        // The clone on the stopped node is still recorded, for the clean-up.
        let left = super::super::remote::clones_of(&f.ctx, 1).await.unwrap();
        assert_eq!(left.len(), 1, "{left:?}");
        assert_eq!(left[0].1.node, "nodeb");
        drop(na);
    })
    .await
    .expect("the test took longer than its time limit");
}

/// The run-level clean-up reaches the nodes: a cancelled run's node clones
/// are deleted; a node that does not answer leaves its clone as left over.
#[tokio::test]
async fn the_clean_up_of_a_cancelled_run_deletes_its_node_clones() {
    tokio::time::timeout(Duration::from_secs(600), async {
        let signer = Arc::new(Signer::from_pkcs8(&Signer::generate().unwrap()).unwrap());
        let (na, mut nb) = (node("nodea", &signer).await, node("nodeb", &signer).await);
        let f = with_nodes(&[&na, &nb], &signer).await;
        approved_run(&f).await;
        tick_until(&f, "both items building", |its| in_state(its, ItemState::Building)).await;
        let paths: Vec<(String, String)> = run_items(&f).await.iter().map(|i| (i.host.clone().unwrap(), i.clone_path.clone().unwrap())).collect();
        nb.stop().await;
        cancel(&f.ctx, 1, "cli").await.unwrap();
        tick(&f).await;
        for (host, path) in &paths {
            match host.as_str() {
                "nodea" => assert!(!Path::new(path).exists(), "the clone on node a was not deleted"),
                _ => assert!(Path::new(path).exists(), "the stopped node's folder cannot be deleted"),
            }
        }
        let left = super::super::remote::clones_of(&f.ctx, 1).await.unwrap();
        assert_eq!(left.iter().map(|(_, r)| r.node.as_str()).collect::<Vec<_>>(), vec!["nodeb"]);
        assert_eq!(store::cleanup_state(&f.ctx.db, 1).await.unwrap().0, None, "the clean-up is not done while a node clone is left");
    })
    .await
    .expect("the test took longer than its time limit");
}

/// A node of the other instance kind is never chosen: with only such a node
/// and no free slot here, the item waits (stays ready) and no clone is made.
#[tokio::test]
async fn a_node_of_the_other_instance_kind_is_never_chosen() {
    tokio::time::timeout(Duration::from_secs(300), async {
        let signer = Arc::new(Signer::from_pkcs8(&Signer::generate().unwrap()).unwrap());
        let live = node_of("nodea", &signer, false).await;
        let f = with_nodes(&[&live], &signer).await;
        approved_run(&f).await;
        for _ in 0..3 {
            tick(&f).await;
        }
        let its = run_items(&f).await;
        assert!(its.iter().all(|i| i.state == ItemState::Ready.as_str() && i.host.is_none() && i.current_task_id.is_none()), "{its:?}");
        assert!(super::super::remote::clones_of(&f.ctx, 1).await.unwrap().is_empty());
        let built: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM tasks WHERE kind = 'work-build'").fetch_one(&f.ctx.tasks_db).await.unwrap();
        assert_eq!(built, 0);
    })
    .await
    .expect("the test took longer than its time limit");
}

// ── fix round of P8 ──────────────────────────────────────────────────────

/// Play item `key`'s builder with these files (relative path, content).
async fn play_files(f: &Fixture, key: &str, files: &[(&str, &str)]) {
    let it = run_items(f).await.into_iter().find(|i| i.key == key).unwrap();
    let clone = PathBuf::from(it.clone_path.as_deref().unwrap());
    for (p, c) in files {
        std::fs::write(clone.join(p), c).unwrap();
    }
    tasks::finish_for_tests(&f.ctx.tasks_db, it.current_task_id.as_deref().unwrap(), TaskStatus::Done, Some("done"), None).await.unwrap();
}

/// H1, the review's probe: the builder writes a file in an ignored path
/// that the build needs; the commit lacks it. The build check fails on a
/// node as it fails on the control plane (the node checks a fresh checkout
/// of the collected commit, never the builder's clone), and the next turn
/// gets a fresh clone.
#[tokio::test]
async fn a_file_the_commit_lacks_fails_the_build_check_on_a_node_as_locally() {
    tokio::time::timeout(Duration::from_secs(600), async {
        let signer = Arc::new(Signer::from_pkcs8(&Signer::generate().unwrap()).unwrap());
        let build = "test -f needed.local";
        let repos = vec![repo_with("test -f README.md", Some(build))];
        let (na, nb) = (node_with_repos("nodea", &signer, true, repos.clone()).await, node_with_repos("nodeb", &signer, true, repos).await);
        let files: &[(&str, &str)] = &[(".gitignore", "*.local\n"), ("needed.local", "x\n"), ("tracked.txt", "t\n")];
        let mut results = Vec::new();
        for on_nodes in [true, false] {
            let mut f = if on_nodes { with_nodes(&[&na, &nb], &signer).await } else { fixture().await };
            f.ctx.cfg.repos[0].build_command = Some(build.into());
            approved_run(&f).await;
            tick_until(&f, "both items building", |its| in_state(its, ItemState::Building)).await;
            let first_clones: Vec<Option<String>> = run_items(&f).await.iter().map(|i| i.clone_path.clone()).collect();
            play_files(&f, "a", files).await;
            play_files(&f, "b", files).await;
            tick_until(&f, "both build checks ran", |its| its.iter().all(|i| i.build_status.is_some())).await;
            let its = run_items(&f).await;
            for it in &its {
                assert_eq!(it.build_status.as_deref(), Some("failed"), "on nodes = {on_nodes}: item {} passed with a file its commit lacks", it.key);
                assert_eq!(it.attempts, 1);
            }
            if on_nodes {
                // The check never ran in the builder's clone: nothing new there.
                for it in &its {
                    let clone = PathBuf::from(it.clone_path.as_deref().unwrap());
                    assert!(!clone.join("check-output").exists());
                }
                // The next turn gets a fresh clone (one per builder task).
                tick_until(&f, "the next turns started", |its| its.iter().all(|i| i.state == ItemState::Building.as_str())).await;
                let next: Vec<Option<String>> = run_items(&f).await.iter().map(|i| i.clone_path.clone()).collect();
                for (a, b) in first_clones.iter().zip(&next) {
                    assert_ne!(a, b, "a further turn on a node must not reuse another task's clone");
                }
            }
            results.push(its.iter().map(|i| (i.key.clone(), i.build_status.clone(), i.attempts)).collect::<Vec<_>>());
        }
        assert_eq!(results[0], results[1], "a node and the control plane decided the build check differently");
    })
    .await
    .expect("the test took longer than its time limit");
}

/// M1 at the node: a task gets one clone, named from the task id.
#[tokio::test]
async fn a_task_gets_one_clone_named_from_its_id() {
    tokio::time::timeout(Duration::from_secs(120), async {
        let signer = Arc::new(Signer::from_pkcs8(&Signer::generate().unwrap()).unwrap());
        let na = node("nodea", &signer).await;
        let c = client(&na, &signer);
        let task = "0123456789abcdef0123456789abcdef";
        let req = crate::node::CloneCreate { task_id: task.into(), repo: "acme/widget".into(), base_sha: "a".repeat(40), candidates: vec![] };
        let made = c.create_clone(&req).await.unwrap();
        assert_eq!(Some(made.clone_id.clone()), crate::node::clone_id_for_task(task));
        let e = c.create_clone(&req).await.unwrap_err();
        assert_eq!(crate::node::client::node_answer(&e).map(|a| a.status), Some(409), "{e:#}");
        let bad = crate::node::CloneCreate { task_id: "x".into(), ..req };
        assert!(c.create_clone(&bad).await.is_err());
    })
    .await
    .expect("time limit");
}

/// M2: a node that does not answer keeps the clone's record, also when the
/// error text contains "404" (here: in the node's name and the clone id).
#[tokio::test]
async fn an_unanswered_delete_keeps_the_record_whatever_its_text() {
    tokio::time::timeout(Duration::from_secs(120), async {
        let signer = Arc::new(Signer::from_pkcs8(&Signer::generate().unwrap()).unwrap());
        // The node's name puts "404" into every error text about it.
        let mut na = node("node404", &signer).await;
        let f = with_nodes(&[&na], &signer).await;
        na.stop().await;
        let rec = super::super::remote::CloneRecord {
            node: "node404".into(),
            clone_id: "4040404040404040404040404040404a".into(),
            path: "/x/clone-4040404040404040404040404040404a".into(),
            base_sha: "a".repeat(40),
            task: "0123456789abcdef0123456789abcdef".into(),
            item_id: 1,
        };
        let run = start_run(&f.ctx, "acme/widget", "x").await.unwrap();
        store::set_meta(&f.ctx.db, &format!("nodeclone:{}:1:4040404040404040404040404040404a", run.id), &serde_json::to_string(&rec).unwrap()).await.unwrap();
        let left = super::super::remote::drop_all(&f.ctx, &run).await.unwrap();
        assert_eq!(left.len(), 1, "{left:?}");
        assert_eq!(super::super::remote::clones_of(&f.ctx, run.id).await.unwrap().len(), 1, "the record was dropped");
    })
    .await
    .expect("time limit");
}

/// M3: an item that no machine can take blocks the run after the wait
/// limit, with the reason; the operator's retry returns the run.
#[tokio::test]
async fn an_item_no_machine_takes_blocks_the_run_with_the_reason() {
    tokio::time::timeout(Duration::from_secs(300), async {
        let signer = Arc::new(Signer::from_pkcs8(&Signer::generate().unwrap()).unwrap());
        let live = node_of("nodea", &signer, false).await;
        let mut f = with_nodes(&[&live], &signer).await;
        f.ctx.cfg.placement_wait_minutes = 0;
        approved_run(&f).await;
        for _ in 0..3 {
            tick(&f).await;
        }
        let run = store::run(&f.ctx.db, 1).await.unwrap();
        assert_eq!(run.run_state(), Some(RS::Blocked), "{:?}", run.stage);
        let why = run.error.clone().unwrap_or_default();
        assert!(why.contains("no machine can take it"), "{why}");
        retry(&f.ctx, 1, "cli").await.unwrap();
        assert_eq!(store::run(&f.ctx.db, 1).await.unwrap().run_state(), Some(RS::Building));
    })
    .await
    .expect("time limit");
}

/// M4: a node without the control plane's build command for the repository
/// is never chosen; the item goes to the node that has it, or waits.
#[tokio::test]
async fn a_node_without_the_build_command_is_not_chosen() {
    tokio::time::timeout(Duration::from_secs(300), async {
        let signer = Arc::new(Signer::from_pkcs8(&Signer::generate().unwrap()).unwrap());
        let none = node_with_repos("nodea", &signer, true, vec![]).await;
        let other = node_with_repos("nodec", &signer, true, vec![repo_with("make test", None)]).await;
        let good = node("nodeb", &signer).await;
        let f = with_nodes(&[&none, &other, &good], &signer).await;
        approved_run(&f).await;
        for _ in 0..3 {
            tick(&f).await;
        }
        let its = run_items(&f).await;
        let hosts: Vec<Option<String>> = its.iter().map(|i| i.host.clone()).collect();
        assert!(hosts.contains(&Some("nodeb".into())), "{hosts:?}");
        assert!(!hosts.contains(&Some("nodea".into())) && !hosts.contains(&Some("nodec".into())), "{hosts:?}");
    })
    .await
    .expect("time limit");
}

/// M5: a node that does not answer is not asked again during its back-off,
/// and a tick stops asking nodes once its budget is spent.
#[tokio::test]
async fn a_down_node_is_backed_off_and_a_tick_bounds_its_node_calls() {
    tokio::time::timeout(Duration::from_secs(120), async {
        let signer = Arc::new(Signer::from_pkcs8(&Signer::generate().unwrap()).unwrap());
        let mut na = node("nodea", &signer).await;
        let f = with_nodes(&[&na], &signer).await;
        na.stop().await;
        let c = f.ctx.nodes.client("nodea").unwrap().clone();
        let first = super::super::remote::node_call(&f.ctx, "nodea", Duration::from_secs(5), c.capabilities()).await.unwrap();
        assert!(matches!(first, Some(Err(_))));
        assert!(super::super::remote::backing_off(&f.ctx, "nodea").await.unwrap());
        let again = super::super::remote::node_call(&f.ctx, "nodea", Duration::from_secs(5), c.capabilities()).await.unwrap();
        assert!(again.is_none(), "a node in its back-off was asked again");
        // The budget: once spent, nothing is asked.
        store::delete_meta(&f.ctx.db, "nodedown:nodea").await.unwrap();
        *f.ctx.nodes.spent.lock().unwrap() = super::super::remote::TICK_NODE_BUDGET;
        let spent = super::super::remote::node_call(&f.ctx, "nodea", Duration::from_secs(5), c.capabilities()).await.unwrap();
        assert!(spent.is_none(), "a node was asked after the tick's budget was spent");
    })
    .await
    .expect("time limit");
}

/// L4 and L6: the clean-up counts a clone left on a node, ends incomplete
/// after its last pass with the clone named, and deletes it once the node
/// answers again.
#[tokio::test]
async fn node_clones_left_by_an_incomplete_clean_up_are_deleted_later() {
    tokio::time::timeout(Duration::from_secs(600), async {
        let signer = Arc::new(Signer::from_pkcs8(&Signer::generate().unwrap()).unwrap());
        let (mut na, mut nb) = (node("nodea", &signer).await, node("nodeb", &signer).await);
        let f = with_nodes(&[&na, &nb], &signer).await;
        approved_run(&f).await;
        tick_until(&f, "both items building", |its| in_state(its, ItemState::Building)).await;
        let paths: Vec<String> = run_items(&f).await.iter().map(|i| i.clone_path.clone().unwrap()).collect();
        na.stop().await;
        nb.stop().await;
        cancel(&f.ctx, 1, "cli").await.unwrap();
        tick(&f).await;
        let (_, passes) = store::cleanup_state(&f.ctx.db, 1).await.unwrap();
        assert!(passes >= 1, "a pass with clones left on nodes found nothing");
        // The last pass.
        store::cleanup_progress(&f.ctx.db, 1, false, None).await.unwrap();
        sqlx::query("UPDATE runs SET cleanup_passes = ?2 WHERE id = ?1").bind(1).bind(super::super::run::CLEANUP_MAX_PASSES - 1).execute(&f.ctx.db).await.unwrap();
        for k in ["nodea", "nodeb"] {
            store::delete_meta(&f.ctx.db, &format!("nodedown:{k}")).await.unwrap();
        }
        tick(&f).await;
        assert_eq!(store::cleanup_state(&f.ctx.db, 1).await.unwrap().0.as_deref(), Some("incomplete"));
        let notes: Vec<String> = sqlx::query_scalar("SELECT body FROM run_messages WHERE run_id = 1").fetch_all(&f.ctx.db).await.unwrap();
        assert!(notes.iter().any(|n| n.contains("Clean-up incomplete") && n.contains("on node")), "{notes:?}");
        // The nodes answer again: the next ticks delete what was left.
        na.restart().await;
        nb.restart().await;
        for k in ["nodea", "nodeb"] {
            store::delete_meta(&f.ctx.db, &format!("nodedown:{k}")).await.unwrap();
        }
        tick(&f).await;
        for p in &paths {
            assert!(!Path::new(p).exists(), "{p} is still on its node");
        }
        assert!(super::super::remote::clones_of(&f.ctx, 1).await.unwrap().is_empty());
    })
    .await
    .expect("the test took longer than its time limit");
}

/// Review P11-03: a node's statement counts only under the current sandbox
/// proof; an older node's build (no version) does not count.
#[test]
fn a_node_statement_counts_only_under_the_current_proof_version() {
    let ran = |sandboxed: bool, rule: Option<i64>| crate::node::CloneRan {
        status: "passed".into(),
        output: String::new(),
        commit: None,
        sandboxed,
        sandbox_rule: rule,
    };
    let v = crate::work::gates::SANDBOX_PROOF_VERSION;
    assert!(super::super::remote::statement_counts(&ran(true, Some(v))));
    assert!(!super::super::remote::statement_counts(&ran(true, None)), "an older node");
    assert!(!super::super::remote::statement_counts(&ran(true, Some(v - 1))));
    assert!(!super::super::remote::statement_counts(&ran(false, Some(v))));
    // The field is absent in an older node's answer.
    let old: crate::node::CloneRan = serde_json::from_str(r#"{"status":"passed","output":"","sandboxed":true}"#).unwrap();
    assert!(!super::super::remote::statement_counts(&old));
}

/// A table whose hard level is one pinned entry of `runner`.
fn pinned_table(f: &Fixture, runner: &str) {
    std::fs::write(
        f.ctx.ws.join("nucleus.toml"),
        format!(
            "[models]\n[[models.provider]]\nname = \"main\"\nrunner = \"{runner}\"\nmain_vendor = true\nallow_default = true\n\
             no_training = {{ checked_on = \"2026-11-20\", source = \"https://example.com/terms\" }}\nallowed = [\"m-hard\"]\n\
             [[models.provider]]\nname = \"cc\"\nrunner = \"claude-code\"\nmain_vendor = true\nallow_default = true\n\
             no_training = {{ checked_on = \"2026-11-20\", source = \"https://example.com/terms\" }}\n\
             [[models.level]]\nlevel = \"lead\"\nuse = [{{ provider = \"cc\" }}]\n\
             [[models.level]]\nlevel = \"hard\"\nuse = [{{ provider = \"main\", model = \"m-hard\", reason = \"t\", review_on = \"2027-01-01\" }}]\n\
             [[models.level]]\nlevel = \"simple\"\nuse = [{{ provider = \"cc\" }}]\n"
        ),
    )
    .unwrap();
}

/// Review C2-04 and ADR-049 C3: a recorded choice goes to a node only when
/// the node reports the choice's runner. The fake nodes report Claude Code:
/// a pinned Claude Code model is built on them; a Codex choice stays on the
/// control plane. No attempt is lost either way.
#[tokio::test]
async fn a_recorded_choice_goes_only_to_a_node_that_reports_its_runner() {
    tokio::time::timeout(Duration::from_secs(600), async {
        for (runner, on_node) in [("claude-code", true), ("codex", false)] {
            let signer = Arc::new(Signer::from_pkcs8(&Signer::generate().unwrap()).unwrap());
            let (na, nb) = (node("nodea", &signer).await, node("nodeb", &signer).await);
            let f = with_nodes(&[&na, &nb], &signer).await;
            pinned_table(&f, runner);
            approved_run(&f).await;
            if on_node {
                tick_until(&f, "both items building", |its| in_state(its, ItemState::Building)).await;
            } else {
                // No node reports Codex, and this fixture's control plane
                // has no session slot: the items wait unplaced.
                for _ in 0..3 {
                    tick(&f).await;
                }
            }
            for it in run_items(&f).await {
                assert_eq!((it.host.is_some(), it.attempts), (on_node, 0), "{runner}: item {}", it.key);
                if !on_node {
                    assert_eq!((it.state.as_str(), it.current_task_id.as_deref()), ("ready", None));
                }
            }
        }
    })
    .await
    .unwrap();
}
