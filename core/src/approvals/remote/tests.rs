use super::*;
use crate::approvals::{epoch, store, ActionKind};

const TASK: &str = "0123456789abcdef0123456789abcdef";
const SID: &str = "11111111-2222-3333-4444-555555555555";

fn side() -> TaskSide<'static> {
    TaskSide { task_id: TASK, session_id: SID, node: "homelab", agent: crate::tasks::TASKS_AGENT_LABEL }
}

const URL: &str = "https://example.invalid/acme/widget.git";

/// What the daemon builds for the session's `git push origin main`: the
/// resolver's destinations and targets, with the node's note.
fn forwarded() -> ActionIdentity {
    forwarded_for(SID)
}

fn forwarded_for(sid: &str) -> ActionIdentity {
    let sha = "a".repeat(40);
    let mut id = crate::node::server::tests::push_identity(sid);
    id.destinations = vec!["remote origin".into(), format!("url {URL}"), "ref refs/heads/main".into()];
    id.payload = vec![crate::approvals::PayloadPart { label: "ref refs/heads/main".into(), sha256: sha.clone(), bytes: 0 }];
    id.notes = vec![super::super::prepush::target_note(URL, &sha, "refs/heads/main"), node_note("homelab")];
    id
}

/// The pre-push check of that push, as the node daemon lists it.
fn pre_push(url: &str) -> RemoteAsk {
    RemoteAsk::PrePush {
        remote: "origin".into(),
        url: url.into(),
        repo: "/srv/work/widget".into(),
        updates: vec![format!("refs/heads/main {} refs/heads/main {}", "a".repeat(40), super::super::prepush::ZERO)],
    }
}

/// A repository with one commit on `main` and an `origin`:
/// `(repo, url, head)`.
pub(crate) fn push_repo(dir: &Path) -> (PathBuf, String, String) {
    let repo = dir.join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    let git = |args: &[&str]| {
        let o = std::process::Command::new("git")
            .arg("-C")
            .arg(&repo)
            .args(["-c", "user.name=t", "-c", "user.email=t@example.invalid", "-c", "commit.gpgsign=false"])
            .args(args)
            .output()
            .unwrap();
        assert!(o.status.success(), "git {args:?}");
        String::from_utf8_lossy(&o.stdout).trim().to_string()
    };
    git(&["init", "-q", "-b", "main"]);
    std::fs::write(repo.join("f"), "1").unwrap();
    git(&["add", "f"]);
    git(&["commit", "-q", "-m", "one"]);
    git(&["remote", "add", "origin", URL]);
    let head = git(&["rev-parse", "HEAD"]);
    (repo, URL.to_string(), head)
}

/// The resolution hash the hook computes for a call (as `pre_tool_use`).
pub(crate) fn hook_resolution(tool: &str, input: &serde_json::Value, cwd: &Path) -> String {
    let cfg = ApprovalsConfig::default();
    let env = super::super::resolve::Env { cfg: &cfg, cwd, transcript: None, operator_emails: vec![] };
    let super::super::resolve::Resolution::Action(r) = super::super::resolve::resolve(tool, input, &env) else {
        panic!("not an action")
    };
    resolution_hash(&ActionIdentity {
        kind: r.kind,
        tool: tool.into(),
        input: input.clone(),
        destinations: r.destinations,
        payload: r.payload,
        cwd: cwd.to_string_lossy().to_string(),
        session_id: "the hook's".into(),
        agent: "any".into(),
        site: r.site,
        fields_hash: r.fields_hash,
        notes: r.notes,
        automation: None,
    })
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
        node: Some("homelab".into()), forwarded: None });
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
    // Review H1: a push whose target is not the URL the operator is shown.
    let mut target = forwarded();
    target.notes[0] = super::super::prepush::target_note("https://attacker.example.invalid/x.git", &"a".repeat(40), "refs/heads/main");
    let mut commit = forwarded();
    commit.notes[0] = super::super::prepush::target_note(URL, &"b".repeat(40), "refs/heads/main");
    let mut two_urls = forwarded();
    two_urls.destinations.push("url https://attacker.example.invalid/x.git".into());
    // Review L6: a second node note that the daemon did not write.
    let mut second_note = forwarded();
    second_note.notes.insert(0, node_note("elsewhere"));
    let mut pre_push_tool = forwarded();
    pre_push_tool.tool = "git pre-push".into();
    for (what, id) in [
        ("another session", other_session),
        ("not forwarded by the node", no_note),
        ("forwarded by another node", other_node),
        ("another agent", agent),
        ("an automation", automation),
        ("a push target that is not the destination", target),
        ("a push target of another commit", commit),
        ("two URLs", two_urls),
        ("a second node note", second_note),
        ("the pre-push check's tool", pre_push_tool),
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

/// git's pre-push check on the node, not covered by a grant: a request of
/// its own, bound to the task's session, so the worker waits on it (review
/// M1, M2); approved, exactly that push passes, once.
#[tokio::test]
async fn the_pre_push_check_of_a_node_asks_here_for_the_tasks_session() {
    let ws = workspace();
    let cfg = ApprovalsConfig::default();
    let a = decide(ws.path(), &cfg, None, &side(), &pre_push(URL)).await;
    assert_eq!((a.outcome.as_str(), a.request), ("pending", Some(1)), "{a:?}");
    assert!(a.message.contains("waiting for approval #1"), "{}", a.message);
    let pool = store::open(ws.path()).await.unwrap();
    let r = store::get(&pool, 1).await.unwrap().unwrap();
    assert_eq!(r.delivery(), Delivery::Task(TASK.into()));
    assert_eq!(r.session_id, SID, "the request names the task's session");
    assert!(r.identity_json.contains("runs on node homelab"));
    // The worker whose turn ends "waiting for approval #1" waits (M2); the
    // call the session runs again is its Bash push.
    let w = super::super::route::session_wait(ws.path(), SID, "waiting for approval #1").await.unwrap();
    assert_eq!(w, Some(super::super::route::SessionWait::Waiting { request: 1, tool: "Bash".into() }));

    // Another task's session pushing the same commit to the same ref gets a
    // request of its own: it never uses #1's grant (M1).
    const SID2: &str = "99999999-2222-3333-4444-555555555555";
    let other = TaskSide { task_id: "f".repeat(32).leak(), session_id: SID2, ..side() };
    allow(ws.path(), 1).await;
    let b = decide(ws.path(), &cfg, None, &other, &pre_push(URL)).await;
    assert_eq!((b.outcome.as_str(), b.request), ("pending", Some(2)), "{b:?}");
    assert_eq!(store::get(&pool, 1).await.unwrap().unwrap().state, "granted", "#1 is still the first task's");
    // The approved session's push passes, once.
    assert_eq!(decide(ws.path(), &cfg, None, &side(), &pre_push(URL)).await.outcome, "granted");
    let again = decide(ws.path(), &cfg, None, &side(), &pre_push(URL)).await;
    assert_eq!((again.outcome.as_str(), again.request), ("pending", Some(3)));
    pool.close().await;
}

/// The hook-grant path of a node's push (review: untested before): the
/// session's hook asked for `git push`, the operator approved, the hook's
/// second ask used the grant; git's pre-push check of that push is covered
/// by it once, for that session only, and only for the URL it showed.
#[tokio::test]
async fn a_hook_grant_covers_the_nodes_pre_push_once_for_its_session() {
    let ws = workspace();
    let cfg = ApprovalsConfig::default();
    let ask = action(forwarded());
    assert_eq!(decide(ws.path(), &cfg, None, &side(), &ask).await.request, Some(1));
    allow(ws.path(), 1).await;
    let g = decide(ws.path(), &cfg, None, &side(), &ask).await;
    assert_eq!((g.outcome.as_str(), g.request), ("granted", Some(1)));

    // Another session of the node: the grant does not cover its push (L5).
    const SID2: &str = "99999999-2222-3333-4444-555555555555";
    let other = TaskSide { task_id: "f".repeat(32).leak(), session_id: SID2, ..side() };
    let o = decide(ws.path(), &cfg, None, &other, &pre_push(URL)).await;
    assert_eq!((o.outcome.as_str(), o.request), ("pending", Some(2)), "{o:?}");
    // Another URL: not covered.
    let u = decide(ws.path(), &cfg, None, &side(), &pre_push("https://attacker.example.invalid/x.git")).await;
    assert_eq!((u.outcome.as_str(), u.request), ("pending", Some(3)), "{u:?}");
    // The session's own push to the approved URL: covered, once.
    let p = decide(ws.path(), &cfg, None, &side(), &pre_push(URL)).await;
    assert_eq!((p.outcome.as_str(), p.request), ("granted", None), "{p:?}");
    let again = decide(ws.path(), &cfg, None, &side(), &pre_push(URL)).await;
    assert_eq!((again.outcome.as_str(), again.request), ("pending", Some(4)), "{again:?}");
}

/// Review H1 at the store: a used push row whose targets are not its
/// destinations (a row no resolver wrote) covers no push, even for its own
/// session.
#[tokio::test]
async fn a_used_row_whose_targets_are_not_its_destinations_covers_nothing() {
    let ws = workspace();
    let cfg = ApprovalsConfig::default();
    let mut forged = forwarded();
    forged.notes[0] = super::super::prepush::target_note("https://attacker.example.invalid/x.git", &"a".repeat(40), "refs/heads/main");
    // Recorded straight in the store (what an older control plane accepted).
    let ctx = task_context(&side());
    assert!(matches!(super::super::hook::submit_local(ws.path(), &cfg, None, &forged, None, None, &ctx).await.unwrap(), Outcome::Pending { request: 1, .. }));
    allow(ws.path(), 1).await;
    assert!(matches!(super::super::hook::submit_local(ws.path(), &cfg, None, &forged, None, None, &ctx).await.unwrap(), Outcome::Granted { .. }));
    let p = decide(ws.path(), &cfg, None, &side(), &pre_push("https://attacker.example.invalid/x.git")).await;
    assert_eq!((p.outcome.as_str(), p.request), ("pending", Some(2)), "{p:?}");
    let pool = store::open(ws.path()).await.unwrap();
    let claimed: Option<String> = sqlx::query_scalar("SELECT prepush_at FROM requests WHERE id = 1").fetch_one(&pool).await.unwrap();
    assert_eq!(claimed, None);
    pool.close().await;
}

/// The tick never types into a node's session: while the task runs, its
/// worker owns the message and the tick leaves the row untouched; once the
/// worker is gone, the message is given up.
#[tokio::test]
async fn the_tick_leaves_a_node_sessions_message_to_its_worker() {
    let ws = workspace();
    let cfg = ApprovalsConfig::default();
    let tasks = crate::tasks::open(ws.path()).await.unwrap();
    let t = crate::tasks::create(
        &tasks,
        crate::tasks::NewTask {
            kind: "general".into(),
            title: "remote".into(),
            brief: "b".into(),
            origin: "cli".into(),
            origin_ref: None,
            parent_id: None,
            requested_by: "cli".into(),
            links: vec![],
            workdir: None,
            profile: crate::tasks::WorkerProfile::Agentic,
            agent: None,
            host_pin: None,
            requirements: Default::default(),
        },
        &crate::tasks::Scope::Operator,
    )
    .await
    .unwrap();
    sqlx::query("UPDATE tasks SET status = 'running' WHERE id = ?1").bind(&t.id).execute(&tasks).await.unwrap();
    let running = TaskSide { task_id: &t.id, ..side() };
    decide(ws.path(), &cfg, None, &running, &action(forwarded())).await;
    allow(ws.path(), 1).await;

    // Running: the row is left to the worker, nothing delivered or marked.
    let r = super::super::route::tick(ws.path(), &cfg, None).await.unwrap();
    assert!(r.delivered.is_empty() && r.errors.is_empty(), "{r:?}");
    let pool = store::open(ws.path()).await.unwrap();
    let row = store::get(&pool, 1).await.unwrap().unwrap();
    assert_eq!(row.notify_attempts, 0);
    assert_eq!(row.notify, "pending");
    assert_eq!(due_messages(ws.path(), &cfg, &t.id).await.unwrap().len(), 1, "still the worker's to type");

    // The task ends: the next tick gives the message up.
    sqlx::query("UPDATE tasks SET status = 'done' WHERE id = ?1").bind(&t.id).execute(&tasks).await.unwrap();
    tasks.close().await;
    let r = super::super::route::tick(ws.path(), &cfg, None).await.unwrap();
    assert!(r.delivered.is_empty());
    let row = store::get(&pool, 1).await.unwrap().unwrap();
    assert_eq!(row.notify_attempts, 1);
    assert_eq!(row.notify_error.as_deref(), Some("the task's worker is not running"));
    pool.close().await;
}
