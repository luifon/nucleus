//! F-7b after the third upgrade.
use super::*;
use crate::swarm::compare::Op;
use crate::swarm::test_support::{set_gate, PRIMARY};
use sqlx::SqlitePool;

fn record(id: &str, term: Option<u64>) -> super::super::ChangeRecord {
    let mut key = serde_json::Map::new();
    key.insert("id".into(), serde_json::Value::from(7));
    super::super::ChangeRecord {
        transfer: None, id: id.into(), db: "reminders.db".into(), table: "reminders".into(), op: Op::Insert, key, before: None,
        after: Some(serde_json::from_value(serde_json::json!({"id": 7, "body": "written on the returning node"})).unwrap()),
        for_agent: false, operator_only: true, dependencies: Vec::new(), origin: None, refs: Vec::new(), here: None,
        return_term: term, return_generation: 0, no_base: false, object_member: false,
    }
}

async fn open_return(pool: &SqlitePool, node: &str, term: i64, held: &[(&str, &str)]) -> i64 {
    let id = super::super::stable_return_id(node, term);
    sqlx::query("INSERT INTO returns (id, node, opened_at, term) VALUES (?1, ?2, 1, ?3)").bind(id).bind(node).bind(term).execute(pool).await.unwrap();
    for (rid, state) in held {
        sqlx::query("INSERT INTO held_records (id, return_id, node, db, tbl, op, record, state, at_wall) VALUES (?1, ?2, ?3, 'reminders.db', 'reminders', 'insert', ?4, ?5, 1)")
            .bind(rid).bind(id).bind(node).bind(serde_json::to_string(&record(rid, Some(term as u64))).unwrap()).bind(state)
            .execute(pool).await.unwrap();
    }
    id
}

async fn hidden(pool: &SqlitePool) -> i64 {
    sqlx::query_scalar("SELECT COUNT(*) FROM returns WHERE closed_at IS NULL AND active_here = 0").fetch_one(pool).await.unwrap()
}

/// A return interrupted by a takeover: the node starts to serve a new term
/// while another node's return and its own earlier return are open, with
/// records held for the operator and none in the shared holds table.
#[tokio::test]
async fn f7b_a_return_interrupted_by_a_takeover_is_closed_and_nothing_stays_open_and_hidden() {
    let d = tempfile::tempdir().unwrap();
    let ws = d.path();
    std::fs::create_dir_all(ws.join("memory/swarm")).unwrap();
    set_gate(ws, PRIMARY, "");
    crate::db::open(&ws.join("memory/reminders.db")).await.unwrap().close().await;
    let pool = crate::swarm::store::open(ws).await.unwrap();
    let other = open_return(&pool, "node-b", 0, &[("b1", "operator"), ("b2", "pending"), ("b3", "applied")]).await;
    let own = open_return(&pool, "node-a", 0, &[("a1", "operator")]).await;
    // The takeover: this node serves term 1; the projection runs.
    super::super::return_state::refresh(ws, &pool).await.unwrap();
    assert_eq!(hidden(&pool).await, 0, "no open return stays inactive");
    let rows: Vec<(i64, Option<i64>, Option<String>)> = sqlx::query_as("SELECT id, closed_at, closed_reason FROM returns ORDER BY id").fetch_all(&pool).await.unwrap();
    assert!(rows.iter().all(|(_, c, r)| c.is_some() && r.as_deref().is_some_and(|r| r.contains("interrupted by serving term 1"))), "{rows:?}");
    let open: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM held_records WHERE state <> 'applied'").fetch_one(&pool).await.unwrap();
    assert_eq!(open, 0, "every held record is in its terminal state");
    let decided: Option<String> = sqlx::query_scalar("SELECT decided_by FROM held_records WHERE id = 'b1'").fetch_one(&pool).await.unwrap();
    assert_eq!(decided, None, "the code closed it, nobody decided it");
    // One dated file with the records not applied: the other node's, and
    // (L9) this node's own, marked as its own.
    let files: Vec<_> = std::fs::read_dir(ws.join(STALE_DIR)).unwrap().map(|e| e.unwrap().path()).collect();
    assert_eq!(files.len(), 1, "{files:?}");
    let doc: serde_json::Value = serde_json::from_slice(&std::fs::read(&files[0]).unwrap()).unwrap();
    let kept: Vec<String> = doc["returns"].as_array().unwrap().iter().flat_map(|r| r["records"].as_array().unwrap().iter().map(|x| x["id"].as_str().unwrap().to_string())).collect();
    assert_eq!(kept, ["b1", "b2", "a1"]);
    assert_eq!(doc["returns"][0]["return"].as_i64(), Some(other));
    assert_eq!(doc["returns"][1]["own_return"].as_bool(), Some(true), "{doc}");
    // One notice is owed (the other node's return), naming the count and the file.
    let owed = owed(ws).await.unwrap();
    assert_eq!(owed.len(), 1);
    assert_eq!((owed[0].kept, owed[0].return_node.as_str()), (2, "node-b"));
    assert_eq!(owed[0].key, key_for("node-a", other));
    let local = role::Local::load(ws).unwrap();
    let mut due = Vec::new();
    crate::swarm::notices::superseded_problems(ws, &local, None, "/swarm", &mut due).await;
    assert_eq!(due.len(), 1);
    assert!(due[0].text.contains("2 record(s) of node-b's return, interrupted by a later serving term, were not applied on node-a") && due[0].text.contains("memory/swarm/stale-returns/superseded-"), "{}", due[0].text);
    // `return list` and `close-stale` never meet an unreachable row.
    assert!(super::super::stale::list(ws, &pool).await.unwrap().is_empty());
    let _ = own;
    // The next reporter step publishes terminal closures before the return resumes.
    super::super::return_state::publish_closed(ws, &pool).await.unwrap();
    // A record this primary never held reopens the return and waits.
    pool.close().await;
    let held = super::super::hold(ws, "node-b", &record("b4", Some(0))).await.unwrap();
    assert!(matches!(held, super::super::Held::Waiting), "{held:?}");
    let pool = crate::swarm::store::open(ws).await.unwrap();
    let (closed, active): (Option<i64>, i64) = sqlx::query_as("SELECT closed_at, active_here FROM returns WHERE id = ?1").bind(other).fetch_one(&pool).await.unwrap();
    assert_eq!((closed, active), (None, 1), "reopened and active");
    let state: String = sqlx::query_scalar("SELECT state FROM held_records WHERE id = 'b4'").fetch_one(&pool).await.unwrap();
    assert_eq!(state, "operator");
    pool.close().await;
    // M6: the reopened return no longer owes the notice of its closing (its
    // own notice covers it): one notice per closed return in total.
    assert!(super::owed(ws).await.unwrap().is_empty(), "the reopened return's closing notice is dropped");
}

#[tokio::test]
async fn startup_archives_a_removed_nodes_legacy_open_projection() {
    let d = tempfile::tempdir().unwrap();
    let ws = d.path();
    std::fs::create_dir_all(ws.join("memory/swarm")).unwrap();
    set_gate(ws, PRIMARY, "");
    let pool = crate::swarm::store::open(ws).await.unwrap();
    let removed = open_return(&pool, "node-removed", 0, &[("removed-row", "operator")]).await;
    sqlx::query("UPDATE returns SET active_here = 1, closed_reason = 'superseded: earlier closing' WHERE id = ?1")
        .bind(removed).execute(&pool).await.unwrap();
    sqlx::query("INSERT INTO return_projection VALUES (1, 1)").execute(&pool).await.unwrap();
    super::close_at_start(ws).await.unwrap();
    let reason: String = sqlx::query_scalar("SELECT closed_reason FROM returns WHERE id = ?1 AND closed_at IS NOT NULL")
        .bind(removed).fetch_one(&pool).await.unwrap();
    assert_eq!(reason, "return author removed from the decider list");
    let owed = owed(ws).await.unwrap();
    assert_eq!(owed.len(), 1);
    assert_eq!(owed[0].kept, 1);
}

#[tokio::test]
async fn a_published_terminal_end_does_not_reopen_on_a_replay() {
    let d = tempfile::tempdir().unwrap();
    let ws = d.path();
    set_gate(ws, PRIMARY, "");
    let pool = crate::swarm::store::open(ws).await.unwrap();
    let id = open_return(&pool, "node-b", 0, &[("replayed", "applied")]).await;
    sqlx::query("UPDATE returns SET closed_at = 7, closed_reason = 'closed as stale by operator' WHERE id = ?1")
        .bind(id).execute(&pool).await.unwrap();
    super::super::return_state::publish_closed(ws, &pool).await.unwrap();
    let replay = super::super::hold(ws, "node-b", &record("replayed", Some(0))).await.unwrap();
    assert!(matches!(replay, super::super::Held::KeptPrimary), "{replay:?}");
    let closed: Option<i64> = sqlx::query_scalar("SELECT closed_at FROM returns WHERE id = ?1")
        .bind(id).fetch_one(&pool).await.unwrap();
    assert_eq!(closed, Some(7));
}

#[tokio::test]
async fn waits_from_a_previous_serving_projection_stay_hidden() {
    let d = tempfile::tempdir().unwrap();
    let ws = d.path();
    set_gate(ws, PRIMARY, "");
    let pool = crate::swarm::store::open(ws).await.unwrap();
    open_return(&pool, "node-b", 0, &[("waiting", "operator")]).await;
    sqlx::query("INSERT INTO return_projection VALUES (1, 0)").execute(&pool).await.unwrap();
    assert!(crate::swarm::notices::return_waits(ws).await.unwrap().is_empty());
    sqlx::query("UPDATE return_projection SET term = 1").execute(&pool).await.unwrap();
    assert!(crate::swarm::notices::return_waits(ws).await.unwrap().contains_key(&("node-b".into(), 0)));
}

/// Rows an earlier build left open and inactive (the test instances' four)
/// are closed at the reporter's start; a closing with nothing another node
/// wrote keeps no file and owes no notice.
#[tokio::test]
async fn f7b_open_inactive_rows_of_an_earlier_build_are_closed_at_start() {
    let d = tempfile::tempdir().unwrap();
    let ws = d.path();
    std::fs::create_dir_all(ws.join("memory/swarm")).unwrap();
    set_gate(ws, crate::swarm::test_support::Gate::NotPrimary, "");
    let pool = crate::swarm::store::open(ws).await.unwrap();
    // This node's own return (its rows are the current data) and another
    // node's with records held for the operator; both inactive.
    open_return(&pool, "node-a", 11, &[("a1", "applied"), ("a2", "operator")]).await;
    open_return(&pool, "node-b", 12, &[("b1", "operator")]).await;
    open_return(&pool, "node-b", 6, &[("c1", "applied")]).await;
    sqlx::query("UPDATE returns SET active_here = 0").execute(&pool).await.unwrap();
    assert_eq!(hidden(&pool).await, 3);
    assert!(super::super::stale::list(ws, &pool).await.unwrap().is_empty(), "before the fix: not listed, not closable");
    pool.close().await;
    let c = close_at_start(ws).await.unwrap();
    assert_eq!((c.returns.len(), c.kept), (3, 1));
    let pool = crate::swarm::store::open(ws).await.unwrap();
    assert_eq!(hidden(&pool).await, 0);
    let reasons: Vec<Option<String>> = sqlx::query_scalar("SELECT closed_reason FROM returns").fetch_all(&pool).await.unwrap();
    assert!(reasons.iter().all(|r| r.as_deref() == Some(AT_START)));
    pool.close().await;
    assert_eq!(owed(ws).await.unwrap().len(), 1);
    // Again: nothing left to close, nothing new owed.
    assert!(close_at_start(ws).await.unwrap().returns.is_empty());
    assert_eq!(owed(ws).await.unwrap().len(), 1);
    // Only this node's own records: no file, no notice.
    let d2 = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(d2.path().join("memory/swarm")).unwrap();
    set_gate(d2.path(), crate::swarm::test_support::Gate::NotPrimary, "");
    let pool = crate::swarm::store::open(d2.path()).await.unwrap();
    open_return(&pool, "node-a", 11, &[("a2", "operator")]).await;
    sqlx::query("UPDATE returns SET active_here = 0").execute(&pool).await.unwrap();
    pool.close().await;
    let c = close_at_start(d2.path()).await.unwrap();
    // L9: this node's own records are kept in the file too, with no notice.
    assert_eq!((c.returns.len(), c.kept, c.file.is_some()), (1, 0, true));
    assert!(owed(d2.path()).await.unwrap().is_empty());
}

/// M3 (review after the acceptance): the owed notice is written in the
/// transaction that closes the return. A closing that committed owes it
/// with nothing run after the commit (a crash there loses nothing); one
/// that rolled back owes nothing.
#[tokio::test]
async fn m3_the_owed_notice_is_written_in_the_closing_transaction() {
    let d = tempfile::tempdir().unwrap();
    let ws = d.path();
    std::fs::create_dir_all(ws.join("memory/swarm")).unwrap();
    set_gate(ws, crate::swarm::test_support::Gate::NotPrimary, "");
    let pool = crate::swarm::store::open(ws).await.unwrap();
    open_return(&pool, "node-b", 4, &[("b1", "operator")]).await;
    sqlx::query("UPDATE returns SET active_here = 0").execute(&pool).await.unwrap();
    use sqlx::Connection as _;
    {
        let mut conn = pool.acquire().await.unwrap();
        let mut txn = conn.begin_with("BEGIN IMMEDIATE").await.unwrap();
        close_inactive(&mut txn, ws, "node-a", AT_START, 5).await.unwrap();
        txn.rollback().await.unwrap();
    }
    assert!(owed(ws).await.unwrap().is_empty(), "a rolled-back closing owes nothing");
    {
        let mut conn = pool.acquire().await.unwrap();
        let mut txn = conn.begin_with("BEGIN IMMEDIATE").await.unwrap();
        close_inactive(&mut txn, ws, "node-a", AT_START, 6).await.unwrap();
        txn.commit().await.unwrap();
        // Nothing runs after the commit (as after a crash).
    }
    let owed = owed(ws).await.unwrap();
    assert_eq!(owed.len(), 1, "a committed closing always owes its notice");
    pool.close().await;
    sent(ws, &[owed[0].key.clone()]).await.unwrap();
    assert!(super::owed(ws).await.unwrap().is_empty());
}

/// M6: a record that carries the operator's decision, not yet applied when
/// the return is closed, is not closed with it: the serving node applies
/// it as a normal apply does, and one that cannot be applied any more is
/// kept in a dated file with the reason. The one notice counts them.
#[tokio::test]
async fn m6_the_operators_decisions_in_a_closed_return_are_applied_or_kept() {
    let d = tempfile::tempdir().unwrap();
    let ws = d.path();
    std::fs::create_dir_all(ws.join("memory/swarm")).unwrap();
    set_gate(ws, PRIMARY, "");
    let pool = crate::swarm::store::open(ws).await.unwrap();
    let ret = open_return(&pool, "node-b", 0, &[("k1", "decided"), ("u1", "decided"), ("o1", "operator")]).await;
    // k1: he decided "keep the primary's row" (nothing to write); u1: he
    // decided "apply the update", which cannot be applied any more (its
    // table is gone on this node).
    sqlx::query("UPDATE held_records SET action = 'keep-primary', decided_by = 'operator' WHERE id = 'k1'").execute(&pool).await.unwrap();
    let fwd = serde_json::to_string(&record("u1", Some(0))).unwrap();
    sqlx::query("UPDATE held_records SET action = 'apply-update', decided_by = 'operator', forward = ?1 WHERE id = 'u1'").bind(fwd).execute(&pool).await.unwrap();
    super::super::return_state::refresh(ws, &pool).await.unwrap();
    let states: Vec<(String, String)> = sqlx::query_as("SELECT id, state FROM held_records ORDER BY id").fetch_all(&pool).await.unwrap();
    assert_eq!(states, [("k1".into(), "decided".into()), ("o1".into(), "applied".into()), ("u1".into(), "decided".into())], "his decisions are not closed as keep-primary");
    assert!(owed(ws).await.unwrap().is_empty(), "the serving node applies his decisions before the one notice goes");
    settle(ws, "node-a", &pool).await.unwrap();
    let k1: (String, Option<String>) = sqlx::query_as("SELECT state, decided_by FROM held_records WHERE id = 'k1'").fetch_one(&pool).await.unwrap();
    assert_eq!(k1, ("applied".into(), Some("operator".into())), "applied as decided");
    let u1: (String, Option<String>) = sqlx::query_as("SELECT state, error FROM held_records WHERE id = 'u1'").fetch_one(&pool).await.unwrap();
    assert_eq!(u1.0, "applied");
    assert!(u1.1.as_deref().is_some_and(|e| e.contains("could not be applied")), "{u1:?}");
    let owed = owed(ws).await.unwrap();
    assert_eq!(owed.len(), 1, "one notice per closed return");
    assert_eq!((owed[0].kept, owed[0].applied, owed[0].failed, owed[0].waiting), (1, 1, 1, 0));
    let file = owed[0].decided_file.clone().expect("the decision that could not be applied is kept in a file");
    let doc: serde_json::Value = serde_json::from_slice(&std::fs::read(ws.join(&file)).unwrap()).unwrap();
    assert_eq!(doc["records"][0]["id"], "u1");
    assert!(doc["records"][0]["reason"].as_str().is_some(), "{doc}");
    let t = text(&owed[0]).unwrap();
    assert!(t.contains("1 were applied") && t.contains("1 could not be applied and are kept in") && t.contains(&file), "{t}");
    let _ = ret;
    pool.close().await;
}

/// M4: a worker cannot send. Its owed notice travels in its report, the
/// primary sends it under the worker's key, and the worker drops it once
/// its clone of the primary's queue shows it sent.
#[tokio::test]
async fn m4_a_workers_owed_notice_is_sent_by_the_primary() {
    use crate::swarm::wire::SupersededOwed;
    let d = tempfile::tempdir().unwrap();
    let ws = d.path();
    std::fs::create_dir_all(ws.join("memory/swarm")).unwrap();
    set_gate(ws, crate::swarm::test_support::Gate::NotPrimary, "");
    let pool = crate::swarm::store::open(ws).await.unwrap();
    open_return(&pool, "node-c", 6, &[("c1", "operator")]).await;
    sqlx::query("UPDATE returns SET active_here = 0").execute(&pool).await.unwrap();
    pool.close().await;
    close_at_start(ws).await.unwrap();
    // The worker's report carries it.
    let local = role::Local::load(ws).unwrap();
    let state = crate::swarm::wire::NodeState { working: true, may_be_primary: true, why: vec![], copy: None };
    let status = crate::swarm::notices::local_status(ws, &local, &state).await.unwrap();
    assert_eq!(status.superseded.len(), 1, "{status:?}");
    let carried: SupersededOwed = status.superseded[0].clone();
    assert!(carried.key.starts_with("swarm:superseded:node-a:"));
    // On the primary (node-p), the report's notice becomes its own pending
    // notice, keyed by the worker's key, with the worker's name.
    let p = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(p.path().join("memory/swarm")).unwrap();
    crate::swarm::test_support::set_named_gate(p.path(), PRIMARY, "node-p", "", "");
    let plocal = role::Local::load(p.path()).unwrap();
    let mut a = crate::swarm::role::verified(&plocal, &crate::swarm::role::load(p.path()).unwrap().unwrap()).unwrap();
    {
        use crate::swarm::wire::*;
        let report = Report {
            operator: OperatorStatus { superseded: vec![carried.clone()], ..Default::default() },
            node: "node-a".into(), instance_kind: InstanceKind::Test, seq: 1, sent_at_wall: 1,
            self_check: SelfCheck { internet: Check::Ok, disk: Check::Ok, jobs: Check::Ok, ticks: Check::Ok, whatsapp: Check::Ok },
            state: NodeState { working: true, may_be_primary: true, why: vec![], copy: None },
            term_seen: 1, list_version: None, clone: Default::default(), want_validity_ms: None, reconciling: None, broker_nonce: None,
        };
        a.observations.push(Observation { report, received_wall: 1, problems: vec![], down_since_wall: None, return_since_wall: None });
    }
    if !a.nodes.iter().any(|n| n.name == "node-a") {
        a.nodes.push(crate::swarm::wire::NodeKey { name: "node-a".into(), public_key: "a".into() });
    }
    let mut due = Vec::new();
    crate::swarm::notices::superseded_problems(p.path(), &plocal, Some(&a), "/swarm", &mut due).await;
    assert_eq!(due.len(), 1, "{due:?}");
    assert_eq!((due[0].key.as_str(), due[0].node.as_str()), (carried.key.as_str(), "node-a"));
    assert!(due[0].text.contains("1 record(s) of node-c's return") && due[0].text.contains("on node-a"), "{}", due[0].text);
    // A key of another node in this report is not taken.
    let mut forged = a.clone();
    forged.observations.last_mut().unwrap().report.operator.superseded[0].key = "swarm:superseded:node-p:1".into();
    let mut none = Vec::new();
    crate::swarm::notices::superseded_problems(p.path(), &plocal, Some(&forged), "/swarm", &mut none).await;
    assert!(none.is_empty(), "{none:?}");
    // The primary queues it; while it is not sent the worker keeps it.
    let q = crate::whatsapp_queue::open(p.path()).await.unwrap();
    crate::whatsapp_queue::enqueue_text_once(&q, crate::whatsapp_queue::INBOX_CHAT_OPERATOR_DM, "x", "swarm", &carried.key).await.unwrap();
    q.close().await;
    let clone_queue = || {
        let q = p.path().join(crate::whatsapp_queue::WHATSAPP_DB_PATH);
        let c = rusqlite::Connection::open(&q).unwrap();
        c.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);").unwrap();
        drop(c);
        std::fs::copy(&q, ws.join(crate::whatsapp_queue::WHATSAPP_DB_PATH)).unwrap();
    };
    clone_queue();
    let clock = swarm_proto::clock::SystemClock;
    let _ = crate::swarm::notices::step(ws, &local, &clock).await;
    assert_eq!(owed(ws).await.unwrap().len(), 1, "not sent yet: still owed");
    // The worker's clone of the primary's queue shows it sent: dropped.
    let q = crate::whatsapp_queue::open(p.path()).await.unwrap();
    sqlx::query("UPDATE outbound_queue SET status='sent' WHERE dedup_key=?").bind(&carried.key).execute(&q).await.unwrap();
    q.close().await;
    clone_queue();
    let _ = crate::swarm::notices::step(ws, &local, &clock).await;
    assert!(owed(ws).await.unwrap().is_empty(), "dropped once the queue shows it sent");
}
