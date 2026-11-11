use super::*;
use crate::approvals::{epoch, store, ActionKind};

const TASK: &str = "0123456789abcdef0123456789abcdef";
const SID: &str = "11111111-2222-3333-4444-555555555555";

fn side() -> TaskSide<'static> {
    TaskSide { task_id: TASK, session_id: SID, node: "homelab", agent: crate::tasks::TASKS_AGENT_LABEL }
}

/// What the daemon forwards for the session's hook: its identity with the
/// node's note.
fn forwarded() -> ActionIdentity {
    let mut id = crate::node::server::tests::push_identity(SID);
    id.notes.push(node_note("homelab"));
    id
}

fn action(identity: ActionIdentity) -> RemoteAsk {
    RemoteAsk::Action { identity, manifest: None, carried: None }
}

fn workspace() -> tempfile::TempDir {
    let d = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(d.path().join("memory")).unwrap();
    d
}

async fn allow(ws: &Path, n: i64) {
    let pool = store::open(ws).await.unwrap();
    let ep = epoch::current(ws).unwrap();
    let d = store::Decision { allow: true, expected_hash: None, via: "terminal", cause: "t", notify: true, chat_session: None };
    store::decide(&pool, &ep.token, &ApprovalsConfig::default(), n, &d).await.unwrap().unwrap();
    pool.close().await;
}

#[test]
fn the_task_delivery_round_trips_and_needs_a_task_id() {
    let d = Delivery::Task(TASK.into());
    assert_eq!(d.to_column().as_deref(), Some(format!("task:{TASK}").as_str()));
    assert_eq!(Delivery::from_column(d.to_column().as_deref()), d);
    assert_eq!(Delivery::from_column(Some("task:../x")), Delivery::None);
    assert_eq!(Delivery::from_column(Some("task:")), Delivery::None);
}

#[test]
fn only_the_node_daemon_may_serve_the_socket() {
    use crate::proc_tree::{NucleusSession, Origin};
    assert!(check_daemon_origin(&Origin::Detached).is_ok());
    assert!(check_daemon_origin(&Origin::Terminal).is_ok());
    assert!(check_daemon_origin(&Origin::OperatorSession { session_id: None }).is_err());
    assert!(check_daemon_origin(&Origin::Unknown("x".into())).is_err());
    let worker = Origin::Nucleus(NucleusSession {
        pid: 9,
        kind: "worker".into(),
        agent: None,
        scope: None,
        worker: Some(TASK.into()),
        session_id: Some(SID.into()),
        automation: None,
        node: Some("homelab".into()),
    });
    assert!(check_daemon_origin(&worker).is_err(), "a listener the worker started");
}

#[test]
fn answers_map_to_store_outcomes() {
    let a = RemoteAnswer { outcome: "pending".into(), request: Some(3), message: "m".into(), action_hash: None, manifest_hash: None };
    assert_eq!(a.outcome(), Outcome::Pending { request: 3, created: false });
    let g = RemoteAnswer { outcome: "granted".into(), ..a.clone() };
    assert_eq!(g.outcome(), Outcome::Granted { request: Some(3), rule: None });
    // A pending answer without a number, or anything unknown, refuses.
    let odd = RemoteAnswer { outcome: "pending".into(), request: None, ..a.clone() };
    assert!(matches!(odd.outcome(), Outcome::Refused { .. }));
    let odd = RemoteAnswer { outcome: "maybe".into(), ..a };
    assert!(matches!(odd.outcome(), Outcome::Refused { .. }));
}

/// The node's request is recorded in the control plane's store as a
/// background request of the task, decided by the operator, and its grant
/// is used once.
#[tokio::test]
async fn a_node_request_is_recorded_here_and_its_grant_used_once() {
    let ws = workspace();
    let cfg = ApprovalsConfig::default();
    let ask = action(forwarded());

    let a = decide(ws.path(), &cfg, None, &side(), &ask).await;
    assert_eq!(a.outcome, "pending", "{a:?}");
    assert_eq!(a.request, Some(1));
    assert!(a.message.contains("waiting for approval #1"), "{}", a.message);
    assert_eq!(a.action_hash, ask_hashes(&ask).0);
    let pool = store::open(ws.path()).await.unwrap();
    let r = store::get(&pool, 1).await.unwrap().unwrap();
    assert_eq!(r.state, "pending");
    assert_eq!(r.route, "background");
    assert_eq!(r.session_id, SID);
    assert_eq!(r.delivery(), Delivery::Task(TASK.into()));
    assert!(r.identity_json.contains("runs on node homelab"), "the operator sees where it runs");
    assert!(r.expires_at.is_some(), "a background request expires");
    assert!(store::request_valid(&r).unwrap());
    // Background route: the WhatsApp notice was queued at once.
    assert!(r.whatsapp_at.is_some());
    // The same ask again: the same request waits.
    assert_eq!(decide(ws.path(), &cfg, None, &side(), &ask).await.request, Some(1));

    // The operator allows #1; the task's worker has its decision message to
    // type, another task's worker has none.
    allow(ws.path(), 1).await;
    let due = due_messages(ws.path(), &cfg, TASK).await.unwrap();
    assert_eq!(due.len(), 1);
    assert!(due[0].1.starts_with(super::super::route::TYPED_PREFIX) && due[0].1.contains("approved request #1"));
    assert!(due_messages(ws.path(), &cfg, &"f".repeat(32)).await.unwrap().is_empty());
    mark_typed(ws.path(), 1, None).await.unwrap();
    assert!(due_messages(ws.path(), &cfg, TASK).await.unwrap().is_empty());

    // The session runs the same action again: granted, once.
    let g = decide(ws.path(), &cfg, None, &side(), &ask).await;
    assert_eq!((g.outcome.as_str(), g.request), ("granted", Some(1)));
    assert_eq!(g.action_hash, ask_hashes(&ask).0);
    assert_eq!(store::get(&pool, 1).await.unwrap().unwrap().state, "used");
    // A replay of the same ask asks again (a new request), it is not run.
    let again = decide(ws.path(), &cfg, None, &side(), &ask).await;
    assert_eq!((again.outcome.as_str(), again.request), ("pending", Some(2)));
    pool.close().await;
}

#[tokio::test]
async fn a_request_that_is_not_the_tasks_is_refused_and_not_recorded() {
    let ws = workspace();
    let cfg = ApprovalsConfig::default();
    let mut other_session = forwarded();
    other_session.session_id = "99999999-2222-3333-4444-555555555555".into();
    let mut no_note = forwarded();
    no_note.notes.clear();
    let mut other_node = forwarded();
    other_node.notes = vec![node_note("elsewhere")];
    let mut agent = forwarded();
    agent.agent = "main".into();
    let mut automation = forwarded();
    automation.automation = Some("reminder:4".into());
    for (what, id) in [
        ("another session", other_session),
        ("not forwarded by the node", no_note),
        ("forwarded by another node", other_node),
        ("another agent", agent),
        ("an automation", automation),
    ] {
        let a = decide(ws.path(), &cfg, None, &side(), &action(id)).await;
        assert_eq!(a.outcome, "refused", "{what}");
        assert_eq!(a.request, None, "{what}");
    }
    let pool = store::open(ws.path()).await.unwrap();
    assert!(store::recent(&pool, 10).await.unwrap().is_empty());
    pool.close().await;
}

#[tokio::test]
async fn approvals_off_on_the_control_plane_refuse_the_node() {
    let ws = workspace();
    let cfg = ApprovalsConfig { enabled: false, ..ApprovalsConfig::default() };
    let a = decide(ws.path(), &cfg, None, &side(), &action(forwarded())).await;
    assert_eq!(a.outcome, "refused");
    assert!(!ws.path().join(super::super::APPROVALS_DB_PATH).exists());
}

/// A delete the node's guard escalates carries its manifest; the answer
/// binds it.
#[tokio::test]
async fn a_delete_binds_its_manifest() {
    let ws = workspace();
    let cfg = ApprovalsConfig::default();
    let mut id = forwarded();
    id.kind = ActionKind::Delete;
    id.input = serde_json::json!({"command": "rm -r /srv/work/old"});
    let ask = RemoteAsk::Action { identity: id, manifest: Some(vec!["/srv/work/old/a".into()]), carried: None };
    let a = decide(ws.path(), &cfg, None, &side(), &ask).await;
    assert_eq!(a.outcome, "pending");
    assert!(a.manifest_hash.is_some());
    assert_eq!((a.action_hash.clone(), a.manifest_hash.clone()), ask_hashes(&ask));
}

/// git's pre-push check on the node: a push the hook's grant covers passes
/// once; any other push asks, here.
#[tokio::test]
async fn the_pre_push_check_of_a_node_is_decided_here() {
    let ws = workspace();
    let cfg = ApprovalsConfig::default();
    let sha = "a".repeat(40);
    let url = "https://example.invalid/acme/widget.git";
    let push = RemoteAsk::PrePush {
        remote: "origin".into(),
        url: url.into(),
        repo: "/srv/work/widget".into(),
        updates: vec![format!("refs/heads/main {sha} refs/heads/main {}", super::super::prepush::ZERO)],
    };
    // Not covered by any used grant: a request of its own.
    let a = decide(ws.path(), &cfg, None, &side(), &push).await;
    assert_eq!((a.outcome.as_str(), a.request), ("pending", Some(1)), "{a:?}");
    let pool = store::open(ws.path()).await.unwrap();
    let r = store::get(&pool, 1).await.unwrap().unwrap();
    assert_eq!(r.delivery(), Delivery::Task(TASK.into()));
    assert!(r.identity_json.contains("runs on node homelab"));
    pool.close().await;
    // Approved: exactly that push passes, once.
    allow(ws.path(), 1).await;
    assert_eq!(decide(ws.path(), &cfg, None, &side(), &push).await.outcome, "granted");
    let again = decide(ws.path(), &cfg, None, &side(), &push).await;
    assert_eq!(again.outcome, "pending");
}

/// The tick never types into a node's session; once the task's worker is
/// gone, the message is given up.
#[tokio::test]
async fn the_tick_leaves_a_node_sessions_message_to_its_worker() {
    let ws = workspace();
    let cfg = ApprovalsConfig::default();
    decide(ws.path(), &cfg, None, &side(), &action(forwarded())).await;
    allow(ws.path(), 1).await;
    // No tasks.db: the task's worker is not running.
    let r = super::super::route::tick(ws.path(), &cfg, None).await.unwrap();
    assert!(r.delivered.is_empty());
    let pool = store::open(ws.path()).await.unwrap();
    let row = store::get(&pool, 1).await.unwrap().unwrap();
    assert_eq!(row.notify_attempts, 1);
    assert_eq!(row.notify_error.as_deref(), Some("the task's worker is not running"));
    pool.close().await;
}
