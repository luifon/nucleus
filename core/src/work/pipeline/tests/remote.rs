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
    name: String,
    addr: std::net::SocketAddr,
    stop: Option<tokio::sync::oneshot::Sender<()>>,
    server: tokio::task::JoinHandle<()>,
}

async fn node(name: &str, signer: &Arc<Signer>) -> Node {
    node_of(name, signer, true).await
}

async fn node_of(name: &str, signer: &Arc<Signer>, test_instance: bool) -> Node {
    let dir = tempfile::tempdir().unwrap();
    let base = dir.path().canonicalize().unwrap();
    let (root, ws, records) = (base.join("roots"), base.join("ws"), base.join("records"));
    std::fs::create_dir_all(&root).unwrap();
    std::fs::create_dir_all(&ws).unwrap();
    let (r, rec, n) = (root.to_string_lossy().into_owned(), records.to_string_lossy().into_owned(), name.to_string());
    let (state, _host) = crate::node::server::tests::test_node_cfg(&ws, &ws, signer, 1, test_instance, |c| {
        c.name = n;
        c.clone_roots = vec![r];
        c.clone_records_dir = Some(rec);
    });
    let repo: crate::config::WorkRepo = toml::from_str("repo = \"acme/widget\"\ntest_command = \"test -f README.md\"\n").unwrap();
    let state = state.with_repo_commands(vec![repo]);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let (tx, rx) = tokio::sync::oneshot::channel::<()>();
    let server = tokio::spawn(async move {
        let _ = crate::node::server::serve(state, listener, async move {
            let _ = rx.await;
        })
        .await;
    });
    Node { _dir: dir, name: name.to_string(), addr, stop: Some(tx), server }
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
        name: n.name.clone(),
        url: format!("http://{}", n.addr),
        tailscale_node: NODE_ID.into(),
        tailscale_stable_id: None,
        tailscale_login: Some(crate::node::server::tests::OPERATOR_LOGIN.into()),
        tailscale_tag: None,
    };
    NodeClient::new(peer, "mac".into(), Arc::new(LocalKey(signer.clone())), Arc::new(ids)).unwrap().allow_any_address().with_instance(true)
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
    f.ctx.nodes = NodeAccess { cfg, clients: nodes.iter().map(|n| client(n, signer)).collect() };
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
