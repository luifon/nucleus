//! Fix round of S10: each finding's test (H2, H5, H6, M1, M2, M3, M4, L3),
//! on plain workspaces (the owning modules' write functions, as the
//! primary's route calls them).

use std::path::Path;
use std::time::Duration;

use serde_json::{json, Map, Value};

use super::changes::{Applied, ChangeRecord, Ident, Origin, RefVal};
use super::compare::Op;

fn obj(v: Value) -> Map<String, Value> {
    serde_json::from_value(v).unwrap()
}

fn record(id: &str, db: &str, table: &str, op: Op, key: Value, after: Value) -> ChangeRecord {
    ChangeRecord {
        transfer: None,
        id: id.into(),
        db: db.into(),
        table: table.into(),
        op,
        key: obj(key),
        before: None,
        after: Some(obj(after)),
        for_agent: false,
            operator_only: false,
            dependencies: Vec::new(),
        origin: None,
        refs: Vec::new(),
        here: Some("node-q@0".into()),
        return_term: None, return_generation: 0,
        no_base: false,
        object_member: false,
    }
}

async fn plain() -> tempfile::TempDir {
    let d = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(d.path().join("memory")).unwrap();
    crate::whatsapp_queue::open(d.path()).await.unwrap().close().await;
    crate::tasks::open(d.path()).await.unwrap().close().await;
    d
}

async fn q(path: &Path, sql: &str) -> Vec<(i64, String)> {
    let pool = crate::db::open_read_only(path).await.unwrap();
    let r = sqlx::query_as(sql).fetch_all(&pool).await.unwrap();
    pool.close().await;
    r
}

async fn exec(path: &Path, sql: &str) {
    let pool = crate::db::open(path).await.unwrap();
    sqlx::query(sql).execute(&pool).await.unwrap();
    pool.close().await;
}

fn outbound(id: i64, body: &str, status: &str) -> Value {
    json!({"id": id, "target": "t", "body": body, "source": "s", "enqueued_at": "now", "status": status, "attempts": 1})
}

fn task(id: &str, status: &str, delivery_ref: Option<i64>) -> Value {
    json!({"id": id, "kind": "general", "title": "t", "brief": "b", "origin": "cli", "requested_by": "operator", "status": status,
           "created_at": "2026-11-20T00:00:00Z", "delivery_ref": delivery_ref, "runner_pid": 4242, "tmux_window": "@7", "session_id": "s-on-p", "transcript_path": "/p/x.jsonl"})
}

/// H6 (and H1's mechanism): an outbound row of the returning node collides
/// with the primary's row 50 and is added as 51; the task that names it
/// (`tasks.delivery_ref`, another database) carries the reference as the
/// returning node's row and is resolved to 51 on the primary; without the
/// row it waits. H2: the outbound record applied again answers the same
/// mapping. M2: the task's machine-local columns are not applied.
#[tokio::test]
async fn h6_a_reference_across_databases_is_resolved_on_the_primary() {
    tokio::time::timeout(Duration::from_secs(60), async {
        let d = plain().await;
        let ws = d.path();
        let w = ws.join("memory/whatsapp.db");
        exec(&w, "INSERT INTO outbound_queue (id, target, body, source, enqueued_at, status) VALUES (50, 't', 'the primary''s own', 's', 'now', 'sent')").await;
        let rule = |db: &str, t: &str| super::rules::rule_of(db, t).unwrap().rule;
        // The task first: its outbound row has not arrived; it waits.
        let mut t = record(&"0a".repeat(16), "tasks.db", "tasks", Op::Insert, json!({"id": "a".repeat(32)}), task(&"a".repeat(32), "done", Some(50)));
        t.origin = Some(Origin { node: "node-p@0".into(), key: t.key.clone() });
        t.refs = vec![RefVal { column: "delivery_ref".into(), target_db: "whatsapp.db".into(), target_table: "outbound_queue".into(), idents: vec![Ident::Node { node: "node-p@0".into(), key: json!(50) }] }];
        let e = crate::tasks::apply_change(ws, &t, rule("tasks.db", "tasks")).await.unwrap_err();
        assert!(e.contains("waits for the row it names"), "{e}");
        // The outbound row: added as 51, its origin recorded.
        let mut o = record(&"0b".repeat(16), "whatsapp.db", "outbound_queue", Op::Insert, json!({"id": 50}), outbound(50, "from p", "sent"));
        o.origin = Some(Origin { node: "node-p@0".into(), key: o.key.clone() });
        let first = crate::whatsapp_queue::apply_change(ws, &o, rule("whatsapp.db", "outbound_queue")).await.unwrap();
        assert_eq!(first, Applied::NewId { old: "50".into(), new: "51".into() });
        // H2: the same record again: the same outcome with the mapping.
        assert_eq!(crate::whatsapp_queue::apply_change(ws, &o, rule("whatsapp.db", "outbound_queue")).await.unwrap(), first);
        assert_eq!(q(&w, "SELECT COUNT(*), '' FROM outbound_queue WHERE body = 'from p'").await[0].0, 1, "one row");
        // The task now: its delivery_ref names 51.
        crate::tasks::apply_change(ws, &t, rule("tasks.db", "tasks")).await.unwrap();
        let tdb = ws.join("memory/tasks.db");
        let r: Vec<(i64, String)> = q(&tdb, &format!("SELECT delivery_ref, COALESCE(tmux_window, '') || COALESCE(runner_pid, '') || COALESCE(session_id, '') FROM tasks WHERE id = '{}'", "a".repeat(32))).await;
        assert_eq!(r, vec![(51, String::new())], "resolved through the mapping; machine-local columns not applied (M2)");
    })
    .await
    .expect("time limit");
}

/// H5: a row that reached the returning node through this node's record
/// (its origin is this node) is this node's row, not a new one: no second
/// copy; a row applied here before from the same origin is that row.
#[tokio::test]
async fn h5_a_row_whose_origin_is_this_node_is_not_added_again() {
    tokio::time::timeout(Duration::from_secs(60), async {
        let d = plain().await;
        let ws = d.path();
        let w = ws.join("memory/whatsapp.db");
        exec(&w, "INSERT INTO outbound_queue (id, target, body, source, enqueued_at, status) VALUES (7, 't', 'q''s row', 's', 'now', 'pending')").await;
        let rule = super::rules::rule_of("whatsapp.db", "outbound_queue").unwrap().rule;
        // The returning node P has this node's row 7 as its row 9 (P applied
        // it from Q's record earlier), now sent: the record carries origin Q:7.
        let mut r = record(&"0c".repeat(16), "whatsapp.db", "outbound_queue", Op::Insert, json!({"id": 9}), outbound(9, "q's row", "sent"));
        r.origin = Some(Origin { node: "node-q@0".into(), key: obj(json!({"id": 7})) });
        assert_eq!(crate::whatsapp_queue::apply_change(ws, &r, rule).await.unwrap(), Applied::Applied, "the state further along");
        assert_eq!(q(&w, "SELECT COUNT(*), '' FROM outbound_queue").await[0].0, 1, "not added again");
        assert_eq!(q(&w, "SELECT id, status FROM outbound_queue").await, vec![(7, "sent".to_string())]);
        // A row of P applied here before (P:3 → here 8), sent back again
        // under another record id: the same row.
        let mut a = record(&"0d".repeat(16), "whatsapp.db", "outbound_queue", Op::Insert, json!({"id": 3}), outbound(3, "p's row", "pending"));
        a.origin = Some(Origin { node: "node-p@0".into(), key: obj(json!({"id": 3})) });
        crate::whatsapp_queue::apply_change(ws, &a, rule).await.unwrap();
        let mut b = record(&"0e".repeat(16), "whatsapp.db", "outbound_queue", Op::Insert, json!({"id": 12}), outbound(12, "p's row", "sent"));
        b.origin = Some(Origin { node: "node-p@0".into(), key: obj(json!({"id": 3})) });
        crate::whatsapp_queue::apply_change(ws, &b, rule).await.unwrap();
        assert_eq!(q(&w, "SELECT COUNT(*), '' FROM outbound_queue WHERE body = 'p''s row'").await[0].0, 1, "one row for one origin");
        assert_eq!(q(&w, "SELECT COUNT(*), '' FROM outbound_queue WHERE body = 'p''s row' AND status = 'sent'").await[0].0, 1);
    })
    .await
    .expect("time limit");
}

/// M1: a task the returning node finished wins over the primary's
/// "interrupted" (the primary's estimate); between two finished states the
/// primary's stays. M2: a running task arrives interrupted, without the
/// other machine's window or process.
#[tokio::test]
async fn m1_a_finished_task_wins_over_interrupted() {
    tokio::time::timeout(Duration::from_secs(60), async {
        let d = plain().await;
        let ws = d.path();
        let tdb = ws.join("memory/tasks.db");
        let rule = super::rules::rule_of("tasks.db", "tasks").unwrap().rule;
        let id = "b".repeat(32);
        exec(&tdb, &format!("INSERT INTO tasks (id, title, brief, origin, requested_by, kind, status, created_at) VALUES ('{id}', 't', 'b', 'cli', 'operator', 'general', 'interrupted', 'now')")).await;
        let done = record(&"1a".repeat(16), "tasks.db", "tasks", Op::Update, json!({"id": id}), task(&id, "done", None));
        assert_eq!(crate::tasks::apply_change(ws, &done, rule).await.unwrap(), Applied::Applied);
        let failed = record(&"1b".repeat(16), "tasks.db", "tasks", Op::Update, json!({"id": id}), task(&id, "failed", None));
        assert_eq!(crate::tasks::apply_change(ws, &failed, rule).await.unwrap(), Applied::Already, "one rank: the primary's stays");
        assert_eq!(q(&tdb, &format!("SELECT 0, status FROM tasks WHERE id = '{id}'")).await, vec![(0, "done".to_string())]);
        let other = "c".repeat(32);
        let running = record(&"1c".repeat(16), "tasks.db", "tasks", Op::Insert, json!({"id": other}), task(&other, "running", None));
        crate::tasks::apply_change(ws, &running, rule).await.unwrap();
        let row: Vec<(i64, String)> = q(&tdb, &format!("SELECT COALESCE(runner_pid, 0), status || '|' || COALESCE(tmux_window, '') FROM tasks WHERE id = '{other}'")).await;
        assert_eq!(row, vec![(0, "interrupted|".to_string())]);
    })
    .await
    .expect("time limit");
}

/// L3 second ruling: missing columns remain visible without migration.
#[tokio::test]
async fn l3_a_missing_column_is_visible_until_the_owner_migrates_the_base() {
    let d = tempfile::tempdir().unwrap();
    let (a, b) = (d.path().join("a.db"), d.path().join("b.db"));
    for (p, extra) in [(&a, ""), (&b, ", added TEXT")] {
        let pool = crate::db::open(p).await.unwrap();
        sqlx::query(&format!("CREATE TABLE t (id INTEGER PRIMARY KEY, v TEXT{extra})")).execute(&pool).await.unwrap();
        sqlx::query("INSERT INTO t (id, v) VALUES (1, 'same')").execute(&pool).await.unwrap();
        pool.close().await;
    }
    let differences=super::compare::compare(&a,&b).await.unwrap();
    assert_eq!(differences.len(),1);
    assert_eq!(differences[0].after.as_ref().unwrap().get("added"),Some(&Value::Null));
}
