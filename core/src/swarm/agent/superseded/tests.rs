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
        return_term: term, no_base: false, object_member: false,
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
    // One dated file with the other node's records not applied, not this node's own.
    let files: Vec<_> = std::fs::read_dir(ws.join(STALE_DIR)).unwrap().map(|e| e.unwrap().path()).collect();
    assert_eq!(files.len(), 1, "{files:?}");
    let doc: serde_json::Value = serde_json::from_slice(&std::fs::read(&files[0]).unwrap()).unwrap();
    let kept: Vec<String> = doc["returns"].as_array().unwrap().iter().flat_map(|r| r["records"].as_array().unwrap().iter().map(|x| x["id"].as_str().unwrap().to_string())).collect();
    assert_eq!(kept, ["b1", "b2"]);
    assert_eq!(doc["returns"][0]["return"].as_i64(), Some(other));
    // One notice is owed, naming the count and the file.
    let owed = pending(ws);
    assert_eq!(owed.len(), 1);
    assert_eq!((owed[0].records, owed[0].returns), (2, 1));
    let local = role::Local::load(ws).unwrap();
    let mut due = Vec::new();
    crate::swarm::notices::superseded_problems(ws, &local, "/swarm", &mut due);
    assert_eq!(due.len(), 1);
    assert!(due[0].text.contains("2 record(s) of 1 return(s) interrupted by a later serving term were not applied on node-a") && due[0].text.contains("memory/swarm/stale-returns/superseded-"), "{}", due[0].text);
    // `return list` and `close-stale` never meet an unreachable row.
    assert!(super::super::stale::list(ws, &pool).await.unwrap().is_empty());
    let _ = own;
    // A record the returning node sends again reopens the return and waits.
    pool.close().await;
    let held = super::super::hold(ws, "node-b", &record("b1", Some(0))).await.unwrap();
    assert!(matches!(held, super::super::Held::Waiting), "{held:?}");
    let pool = crate::swarm::store::open(ws).await.unwrap();
    let (closed, active): (Option<i64>, i64) = sqlx::query_as("SELECT closed_at, active_here FROM returns WHERE id = ?1").bind(other).fetch_one(&pool).await.unwrap();
    assert_eq!((closed, active), (None, 1), "reopened and active");
    let state: String = sqlx::query_scalar("SELECT state FROM held_records WHERE id = 'b1'").fetch_one(&pool).await.unwrap();
    assert_eq!(state, "operator");
    pool.close().await;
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
    assert_eq!(pending(ws).len(), 1);
    // Again: nothing left to close, nothing new owed.
    assert!(close_at_start(ws).await.unwrap().returns.is_empty());
    assert_eq!(pending(ws).len(), 1);
    // Only this node's own records: no file, no notice.
    let d2 = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(d2.path().join("memory/swarm")).unwrap();
    set_gate(d2.path(), crate::swarm::test_support::Gate::NotPrimary, "");
    let pool = crate::swarm::store::open(d2.path()).await.unwrap();
    open_return(&pool, "node-a", 11, &[("a2", "operator")]).await;
    sqlx::query("UPDATE returns SET active_here = 0").execute(&pool).await.unwrap();
    pool.close().await;
    let c = close_at_start(d2.path()).await.unwrap();
    assert_eq!((c.returns.len(), c.kept, c.file.is_none()), (1, 0, true));
    assert!(pending(d2.path()).is_empty());
}

/// The owed notice is dropped once its message was sent.
#[test]
fn f7b_an_owed_notice_is_dropped_once_sent() {
    let d = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(d.path().join("memory/swarm")).unwrap();
    let closed = Closed { returns: vec![(1, "node-b".into(), Some(3))], file: Some(d.path().join("memory/swarm/stale-returns/x.json")), kept: 4 };
    owe_notice(d.path(), "node-a", &closed, 9);
    let owed = pending(d.path());
    assert_eq!(owed[0].file, "memory/swarm/stale-returns/x.json");
    sent(d.path(), &[owed[0].key.clone()]).unwrap();
    assert!(pending(d.path()).is_empty() && !d.path().join(MARKER).exists());
}
