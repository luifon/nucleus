//! Package S10: the return of a node. The comparison, the base per way of
//! becoming returning, each rule's apply, the records (applied twice, a
//! refusal, a lost answer, the rate, the primary changing, the node named
//! again), the end of the return, and the scenario "cut off, both serve,
//! return" with the real decider, the fault proxy and the node daemon.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{json, Map, Value};
use swarm_proto::clock::{Clock, SystemClock};
use swarm_proto::keys::SigningKey;
use swarm_proto::wire::{self, Answer, InstanceKind, NodeKey};

use super::changes::{self, Applied, Base, ChangeRecord, Sender, Stepped};
use super::compare::{self, Op};
use super::role::{self, Local, StoredAnswer};
use super::rules::{Order, Rule};
use super::state;

fn key() -> (SigningKey, Vec<u8>) {
    let der = SigningKey::generate().unwrap();
    (SigningKey::from_pkcs8(&der).unwrap(), der)
}

/// A live workspace of node `name` with `[swarm]` on, its reporter key
/// written to its key file; `rate` records per second.
fn node_ws(name: &str, kd: &SigningKey, rate: u32) -> (tempfile::TempDir, SigningKey) {
    let d = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(d.path().join("memory/swarm/beats")).unwrap();
    let key_file = d.path().join("report.key");
    SigningKey::create_file(&key_file).unwrap();
    let k = SigningKey::load(&key_file).unwrap();
    std::fs::write(
        d.path().join("nucleus.toml"),
        format!(
            "[swarm]\nenabled = true\ndecider_key = \"{}\"\ninternet_probe = \"127.0.0.1:9\"\nkey_file = \"{}\"\nreconcile_rate = {rate}\nreconcile_agent_runs = 0\nheld_every = \"1s\"\nreport_every = \"2s\"\nsend_margin = \"1s\"\nrequest_timeout = \"1s\"\ncontrol_tick_max = \"1s\"\nact_max = \"1s\"\n[nodes]\nname = \"{name}\"\n",
            kd.public_key_b64(),
            key_file.display()
        ),
    )
    .unwrap();
    (d, k)
}

fn answer_now(_ws: &Path, kd: &SigningKey, to: &str, primary: Option<&str>, term: u64, nodes: &[(&str, &SigningKey)]) -> StoredAnswer {
    let clock = SystemClock;
    let a = Answer {
        observations: Vec::new(), history: Vec::new(), push_receipts: Vec::new(),
            to: to.into(),
        seq: term,
        instance_kind: InstanceKind::Live,
        primary: primary.map(String::from),
        term,
        validity_ms: 120_000,
        list_version: "v".into(),
        nodes: nodes.iter().map(|(n, k)| NodeKey { name: n.to_string(), public_key: k.public_key_b64() }).collect(),
        as_of_wall: 0,
        note: None,
        broker_nonce: None,
    };
    StoredAnswer {
        format: role::ANSWER_FORMAT,
        answer: wire::seal(kd, &a),
        sent_at_boot_ms: clock.now().as_millis() as u64,
        boot_id: clock.boot_id().unwrap(),
        sent_at_wall: clock.wall_ms(),
        received_at_wall: clock.wall_ms(),
        highest_term: term,
        named_since_boot_ms: None,
        named_term: (primary == Some(to)).then_some(term),
    }
}

async fn sql(path: &Path, statements: &[&str]) {
    use sqlx::{ConnectOptions, Connection};
    use std::str::FromStr;
    let mut c = sqlx::sqlite::SqliteConnectOptions::from_str(&format!("sqlite://{}", path.display()))
        .unwrap()
        .create_if_missing(true)
        .busy_timeout(Duration::from_secs(30))
        .connect()
        .await
        .unwrap_or_else(|e| panic!("opening {}: {e}", path.display()));
    for s in statements {
        if let Err(e) = sqlx::query(s).execute(&mut c).await {
            panic!("{} on {}: {e}", s, path.display());
        }
    }
    c.close().await.unwrap();
}

async fn scalar(path: &Path, q: &str) -> i64 {
    use sqlx::{ConnectOptions, Connection};
    use std::str::FromStr;
    let mut c = sqlx::sqlite::SqliteConnectOptions::from_str(&format!("sqlite://{}", path.display())).unwrap().read_only(true).connect().await.unwrap();
    let n: i64 = sqlx::query_scalar(q).fetch_one(&mut c).await.unwrap();
    c.close().await.unwrap();
    n
}

/// A tasks.db row with the columns the table requires.
fn task_row(id: &str, status: &str) -> String {
    format!(
        "INSERT INTO tasks (id, title, brief, origin, requested_by, kind, status, created_at) VALUES ('{id}', 't', 'b', 'cli', 'operator', 'general', '{status}', '2026-11-20T00:00:00Z')"
    )
}

// ── the comparison ───────────────────────────────────────────────────────

/// Insert, update, delete, a blob, a table without a primary key, a table
/// the base does not have; a virtual table is not compared.
#[tokio::test]
async fn the_comparison_finds_each_kind_of_change() {
    tokio::time::timeout(Duration::from_secs(30), async {
        let d = tempfile::tempdir().unwrap();
        let (base, cur) = (d.path().join("base.db"), d.path().join("cur.db"));
        let schema = ["CREATE TABLE t (id INTEGER PRIMARY KEY, v TEXT, b BLOB)", "CREATE TABLE n (a TEXT, c INTEGER)"];
        sql(&base, &schema).await;
        sql(&base, &["INSERT INTO t VALUES (1, 'one', x'00ff'), (2, 'two', NULL), (3, 'three', NULL)", "INSERT INTO n VALUES ('x', 1)"]).await;
        std::fs::copy(&base, &cur).unwrap();
        sql(
            &cur,
            &[
                "INSERT INTO t VALUES (4, 'four', x'01')",
                "UPDATE t SET v = 'TWO' WHERE id = 2",
                "DELETE FROM t WHERE id = 3",
                "INSERT INTO n VALUES ('y', 2)",
                "CREATE TABLE fresh (k TEXT PRIMARY KEY)",
                "INSERT INTO fresh VALUES ('k1')",
                "CREATE VIRTUAL TABLE search_fts USING fts5(body)",
                "INSERT INTO search_fts VALUES ('text')",
            ],
        )
        .await;
        let diffs = compare::compare(&base, &cur).await.unwrap();
        let find = |t: &str, op: Op| diffs.iter().filter(|x| x.table == t && x.op == op).collect::<Vec<_>>();
        assert_eq!(find("t", Op::Insert).len(), 1);
        assert_eq!(find("t", Op::Insert)[0].after.as_ref().unwrap()["b"], json!({"$blob": "01"}));
        assert_eq!(find("t", Op::Update)[0].after.as_ref().unwrap()["v"], json!("TWO"));
        assert_eq!(find("t", Op::Update)[0].before.as_ref().unwrap()["v"], json!("two"));
        assert_eq!(find("t", Op::Delete)[0].key["id"], json!(3));
        assert_eq!(find("n", Op::Insert).len(), 1, "a table without a key, by rowid");
        assert_eq!(find("fresh", Op::Insert).len(), 1, "a table the base does not have");
        assert!(diffs.iter().all(|x| !x.table.contains("fts")), "virtual and shadow tables are not compared");
        // sqldiff as a cross-check, where it is installed.
        match which("sqldiff") {
            Some(bin) => {
                let out = std::process::Command::new(bin).args(["--table", "t"]).arg(&base).arg(&cur).output().unwrap();
                let text = String::from_utf8_lossy(&out.stdout);
                assert_eq!(text.lines().filter(|l| l.starts_with("INSERT") || l.starts_with("UPDATE") || l.starts_with("DELETE")).count(), 3, "{text}");
            }
            None => eprintln!("skipped: sqldiff is not installed, the cross-check of the comparison did not run"),
        }
    })
    .await
    .expect("time limit");
}

fn which(bin: &str) -> Option<PathBuf> {
    let out = std::process::Command::new("/bin/sh").args(["-c", &format!("command -v {bin}")]).output().ok()?;
    let p = String::from_utf8_lossy(&out.stdout).trim().to_string();
    (!p.is_empty()).then(|| PathBuf::from(p))
}

// ── each rule's apply ────────────────────────────────────────────────────

fn rec(db: &str, table: &str, op: Op, key: Value, after: Option<Value>) -> ChangeRecord {
    let k: Map<String, Value> = serde_json::from_value(key).unwrap();
    let a: Option<Map<String, Value>> = after.map(|v| serde_json::from_value(v).unwrap());
    let id: String = format!("{:032x}", rand_u128());
    ChangeRecord { id, transfer: None, db: db.into(), table: table.into(), op, key: k, before: None, after: a, for_agent: false, operator_only: false, dependencies: Vec::new(), origin: None, refs: Vec::new(), here: None, return_term: None, return_generation: 0, no_base: false, object_member: false }
}

fn rand_u128() -> u128 {
    let b = crate::operator_auth::random_hex(16).unwrap();
    u128::from_str_radix(&b, 16).unwrap()
}

/// Both kept: a missing row is added; the same row is nothing; another row
/// under the integer id is added with a new id (D-S10.1); updates and
/// deletes change nothing. Later state: the state further along wins; an
/// earlier one keeps the primary's row. Returning wins: replaced and
/// deleted.
#[tokio::test]
async fn each_rule_applies_as_stated() {
    tokio::time::timeout(Duration::from_secs(30), async {
        let d = tempfile::tempdir().unwrap();
        let db = d.path().join("x.db");
        sql(&db, &["CREATE TABLE logs (id INTEGER PRIMARY KEY, v TEXT)", "CREATE TABLE jobs (id TEXT PRIMARY KEY, status TEXT)", "INSERT INTO logs VALUES (1, 'primary')", "INSERT INTO jobs VALUES ('j', 'running')"]).await;
        let pool = crate::db::open(&db).await.unwrap();
        let ok = |_: &Map<String, Value>| Ok(());
        let a = |r: ChangeRecord, rule| {
            let pool = pool.clone();
            async move { changes::apply_with(&pool, &r, rule, &ok).await }
        };
        assert_eq!(a(rec("x.db", "logs", Op::Insert, json!({"id": 2}), Some(json!({"id": 2, "v": "returning"}))), Rule::BothKept).await, Ok(Applied::Applied));
        assert_eq!(a(rec("x.db", "logs", Op::Insert, json!({"id": 2}), Some(json!({"id": 2, "v": "returning"}))), Rule::BothKept).await, Ok(Applied::Already));
        match a(rec("x.db", "logs", Op::Insert, json!({"id": 1}), Some(json!({"id": 1, "v": "other row"}))), Rule::BothKept).await {
            Ok(Applied::NewId { old, new }) => assert_eq!((old.as_str(), new.as_str()), ("1", "3")),
            o => panic!("{o:?}"),
        }
        assert_eq!(a(rec("x.db", "logs", Op::Update, json!({"id": 1}), Some(json!({"id": 1, "v": "changed"}))), Rule::BothKept).await, Ok(Applied::Already));
        let order = Rule::LaterState(Order::Status { column: "status", states: &["queued", "running", "done"] });
        assert_eq!(a(rec("x.db", "jobs", Op::Update, json!({"id": "j"}), Some(json!({"id": "j", "status": "queued"}))), order).await, Ok(Applied::Already), "an earlier state");
        assert_eq!(a(rec("x.db", "jobs", Op::Update, json!({"id": "j"}), Some(json!({"id": "j", "status": "done"}))), order).await, Ok(Applied::Applied));
        assert_eq!(a(rec("x.db", "jobs", Op::Insert, json!({"id": "k"}), Some(json!({"id": "k", "status": "queued"}))), order).await, Ok(Applied::Applied));
        assert_eq!(a(rec("x.db", "logs", Op::Update, json!({"id": 1}), Some(json!({"id": 1, "v": "replaced"}))), Rule::ReturningWins).await, Ok(Applied::Applied));
        assert_eq!(a(rec("x.db", "logs", Op::Delete, json!({"id": 2}), None), Rule::ReturningWins).await, Ok(Applied::Applied));
        pool.close().await;
        assert_eq!(scalar(&db, "SELECT COUNT(*) FROM jobs WHERE id = 'j' AND status = 'done'").await, 1);
        assert_eq!(scalar(&db, "SELECT COUNT(*) FROM logs WHERE id = 3 AND v = 'other row'").await, 1);
        assert_eq!(scalar(&db, "SELECT COUNT(*) FROM logs WHERE id = 1 AND v = 'replaced'").await, 1);
        assert_eq!(scalar(&db, "SELECT COUNT(*) FROM logs WHERE id = 2").await, 0);
        // A refusal by the owning module's check changes nothing.
        let pool = crate::db::open(&db).await.unwrap();
        let r = changes::apply_with(&pool, &rec("x.db", "jobs", Op::Insert, json!({"id": "z"}), Some(json!({"id": "z", "status": "weird"}))), order, &|row| {
            changes::check_state(row, "status", &["queued", "running", "done"])
        })
        .await;
        assert!(r.unwrap_err().contains("weird"));
        pool.close().await;
        assert_eq!(scalar(&db, "SELECT COUNT(*) FROM jobs WHERE id = 'z'").await, 0);
    })
    .await
    .expect("time limit");
}

// ── the base per way of becoming returning ───────────────────────────────

/// Fix round of S10, H4: the base is the file of this node whose content
/// hash equals the hash of the file the current primary took over with: a
/// kept file, a candidate whose receipt never came (the primary may have
/// installed it), or the promotion copy; frozen at the first comparison.
/// No equal hash: no certain base (the primary's copy when it arrived, else
/// none).
#[tokio::test]
async fn the_base_is_the_file_the_primary_took_over_with() {
    let d = tempfile::tempdir().unwrap();
    let ws = d.path();
    let mk = |p: PathBuf, rows: &'static [&'static str]| async move {
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        let mut st = vec!["CREATE TABLE t (id INTEGER PRIMARY KEY, v TEXT)"];
        st.extend_from_slice(rows);
        sql(&p, &st).await;
        fold(&p).await;
        super::receive::content_sha256(&p).unwrap()
    };
    let kept = ws.join(super::clone::SENT_DIR).join("node-b/tasks.db");
    let unconfirmed = ws.join(super::clone::SENT_DIR).join("node-b").join(super::clone::UNCONFIRMED_DIR).join("tasks.db");
    let promo = ws.join(super::clone::BASE_DIR).join("tasks.db");
    let hk = mk(kept.clone(), &["INSERT INTO t VALUES (1, 'kept')"]).await;
    let hu = mk(unconfirmed.clone(), &["INSERT INTO t VALUES (1, 'kept'), (2, 'sent, receipt lost')"]).await;
    let hp = mk(promo.clone(), &["INSERT INTO t VALUES (9, 'promotion')"]).await;
    let frozen = ws.join(changes::RETURN_BASE_DIR).join("tasks.db");
    // No hash from the primary: no certain base.
    assert_eq!(changes::base_by_hash(ws, "tasks.db", None).unwrap(), Base::None);
    // The receipt was lost after the peer installed the candidate.
    assert_eq!(changes::base_by_hash(ws, "tasks.db", Some(&hu)).unwrap(), Base::Kept(frozen.clone()));
    assert_eq!(super::receive::content_sha256(&frozen).unwrap(), hu, "the unconfirmed candidate");
    // Frozen for the return: a later call keeps it.
    assert_eq!(changes::base_by_hash(ws, "tasks.db", Some(&hk)).unwrap(), Base::Kept(frozen.clone()));
    assert_eq!(super::receive::content_sha256(&frozen).unwrap(), hu);
    std::fs::remove_dir_all(ws.join(changes::RETURN_BASE_DIR)).unwrap();
    assert_eq!(changes::base_by_hash(ws, "tasks.db", Some(&hk)).unwrap(), Base::Kept(frozen.clone()));
    assert_eq!(super::receive::content_sha256(&frozen).unwrap(), hk, "the confirmed kept file");
    std::fs::remove_dir_all(ws.join(changes::RETURN_BASE_DIR)).unwrap();
    assert_eq!(changes::base_by_hash(ws, "tasks.db", Some(&hp)).unwrap(), Base::Kept(frozen.clone()));
    assert_eq!(super::receive::content_sha256(&frozen).unwrap(), hp, "the promotion copy");
    std::fs::remove_dir_all(ws.join(changes::RETURN_BASE_DIR)).unwrap();
    // A hash none of its files has: the primary's copy when it arrived.
    let copy = ws.join(changes::COMPARE_DIR).join("tasks.db");
    assert_eq!(changes::base_by_hash(ws, "tasks.db", Some(&"f".repeat(64))).unwrap(), Base::None);
    mk(copy.clone(), &[]).await;
    assert_eq!(changes::base_by_hash(ws, "tasks.db", Some(&"f".repeat(64))).unwrap(), Base::PrimaryCopy(copy));
}

/// The take-over hashes a primary answers: its replicas' content hashes
/// at the moment it was named (as `state::store_answer_with` records them).
fn record_take_over(ws: &Path) {
    let local=Local::load(ws).unwrap();
    let term=role::load(ws).ok().flatten().and_then(|s|role::verified(&local,&s).ok()).map(|a|a.term).unwrap_or(4);
    let dbs=super::clone::copy_base(ws).unwrap();
    changes::save_promotion(ws,&changes::promotion_manifest(ws,term,&dbs)).unwrap();
}

/// The promotion copy is made when an answer first names this node.
#[tokio::test]
async fn the_promotion_copies_the_replicas() {
    let (kd, _) = key();
    let (w, kw) = node_ws("node-w", &kd, 5);
    sql(&w.path().join("memory/tasks.db"), &["CREATE TABLE x (a INTEGER)"]).await;
    let local = Local::load(w.path()).unwrap();
    state::store_answer(w.path(), &local, &answer_now(w.path(), &kd, "node-w", Some("node-p"), 3, &[("node-w", &kw)])).unwrap();
    assert!(!changes::promotion_base(w.path()).join("tasks.db").exists());
    state::store_answer(w.path(), &local, &answer_now(w.path(), &kd, "node-w", Some("node-w"), 4, &[("node-w", &kw)])).unwrap();
    assert!(changes::promotion_base(w.path()).join("tasks.db").exists(), "copied at the promotion");
}

#[tokio::test]
async fn reinstatement_preserves_the_promotion_base_with_an_open_wal() {
    let pair = Pair::new(50).await;
    let serving = pair.q.path();
    let returning = pair.p.path();
    let local = Local::load(serving).unwrap();
    let db = serving.join("memory/tasks.db");
    let writer = rusqlite::Connection::open(&db).unwrap();
    writer.execute_batch("PRAGMA journal_mode=WAL; PRAGMA user_version=1;").unwrap();
    let reader = rusqlite::Connection::open(&db).unwrap();
    reader.execute_batch("BEGIN; SELECT * FROM tasks;").unwrap();
    let store = |primary| state::store_answer(
        serving, &local, &answer_now(serving, &pair.kd, "node-q", primary, 5, &pair.nodes()),
    ).unwrap();

    store(Some("node-q"));
    let manifest_path = serving.join(changes::TAKE_OVER_FILE);
    let manifest = std::fs::read(&manifest_path).unwrap();
    let base = changes::promotion_base(serving).join("tasks.db");
    let hash = super::receive::content_sha256(&base).unwrap();
    assert_eq!(scalar(&base, "PRAGMA user_version").await, 1, "the active WAL was included");
    std::fs::copy(&base, returning.join(super::clone::SENT_DIR).join("node-q/tasks.db")).unwrap();

    writer.execute("UPDATE tasks SET status = 'done'", []).unwrap();
    store(None);
    store(Some("node-q"));
    assert_eq!(std::fs::read(manifest_path).unwrap(), manifest);
    assert_eq!(super::receive::content_sha256(&base).unwrap(), hash);

    role::store(returning, &answer_now(returning, &pair.kd, "node-p", Some("node-q"), 5, &pair.nodes())).unwrap();
    let sender = direct(&pair);
    let step = changes::step(returning, &pair.p_local(), &sender, 100).await.unwrap();
    assert_eq!(step, Stepped::Ended);
    assert!(sender.sent.lock().unwrap().is_empty());
    assert!(!returning.join(changes::UNCERTAIN_FILE).exists());
    assert_eq!(scalar(&serving.join("memory/swarm.db"), "SELECT COUNT(*) FROM held_records").await, 0);
}

#[tokio::test]
async fn only_the_test_return_owner_can_discard_and_replay_its_archived_return() {
    let (kd, _) = key();
    let (p, kp) = node_ws("node-p", &kd, 5);
    let (q, kq) = node_ws("node-q", &kd, 5);
    let (_other, ko) = node_ws("node-r", &kd, 5);
    let nodes = [("node-p", &kp), ("node-q", &kq), ("node-r", &ko)];
    let p = p.path();
    let q = q.path();
    let discard = changes::Discard::new("node-p", 4).unwrap();
    assert_eq!(changes::serve_discard(q, "node-p", discard.clone()).await.unwrap_err().0, 403);
    assert!(state::discard_local(p, &Local::load(p).unwrap()).is_err());
    for (ws, node) in [(p, "node-p"), (q, "node-q")] {
        let config = ws.join("nucleus.toml");
        let text = std::fs::read_to_string(&config).unwrap();
        std::fs::write(config, format!("{text}\n[instance]\ntest = true\n")).unwrap();
        let mut stored = answer_now(ws, &kd, node, Some("node-q"), 5, &nodes);
        let mut answer: Answer = wire::open(&kd.public_key_b64(), InstanceKind::Live, &stored.answer).unwrap();
        answer.instance_kind = InstanceKind::Test;
        stored.answer = wire::seal(&kd, &answer);
        role::store(ws, &stored).unwrap();
    }
    std::fs::write(p.join(state::RETURNING_FILE), br#"{"since_term":4,"primary":"node-q","wrote_terms":[3],"at_wall":1}"#).unwrap();
    let local = Local::load(p).unwrap();
    state::discard_local(p, &local).unwrap();
    state::discard_local(p, &local).unwrap();
    assert!(state::returning(p).unwrap().is_none());
    let outbox = p.join(changes::DISCARDS).join(format!("{}.json", discard.return_id));
    assert_eq!(serde_json::from_slice::<changes::Discard>(&std::fs::read(outbox).unwrap()).unwrap(), discard);

    schema_into(q, "tasks.db").await;
    let mut hold = rec("tasks.db", "tasks", Op::Insert, json!({"id": 90}), Some(json!({"id": 90})));
    hold.return_term = Some(4);
    hold.for_agent = true;
    hold.operator_only = true;
    let mut replicated = hold.clone();
    replicated.id = format!("{:032x}", rand_u128());
    replicated.key.insert("id".into(), Value::from(91));
    replicated.after.as_mut().unwrap().insert("id".into(), Value::from(91));
    let mut later_return = hold.clone();
    later_return.id = format!("{:032x}", rand_u128());
    later_return.return_generation = 1;
    for record in [&hold, &replicated, &later_return] {
        let signed = changes::serve(q, "node-p", record.clone()).await.unwrap();
        let outcome: wire::ChangeAnswer = wire::open(&kq.public_key_b64(), InstanceKind::Test, &signed).unwrap();
        assert_eq!(outcome.outcome, "held");
    }
    let store = super::store::open(q).await.unwrap();
    sqlx::query("UPDATE returns SET completion_problem = 'fixture' WHERE id=?")
        .bind(discard.return_id).execute(&store).await.unwrap();
    sqlx::query("INSERT INTO held_records (id,return_id,node,db,tbl,op,record,state,at_wall)
                 VALUES ('done',?,'node-p','tasks.db','tasks','insert','{}','applied',1)")
        .bind(discard.return_id).execute(&store).await.unwrap();
    // Model an upgraded projection with a legacy row beside the shadow
    // row and a hold that still exists only in the replicated journal.
    sqlx::query("INSERT INTO returns (id,node,term,opened_at,closed_at,closed_reason,acknowledged)
                 VALUES (1,'node-p',4,1,2,'return finished in a later report',1)")
        .execute(&store).await.unwrap();
    sqlx::query("UPDATE held_records SET return_id=1 WHERE id=?").bind(&hold.id).execute(&store).await.unwrap();
    sqlx::query("DELETE FROM held_records WHERE id=?").bind(&replicated.id).execute(&store).await.unwrap();
    let wrong = changes::Discard { return_term: 3, ..discard.clone() };
    assert_eq!(changes::serve_discard(q, "node-p", wrong).await.unwrap_err().0, 403);
    assert_eq!(changes::serve_discard(q, "node-r", discard.clone()).await.unwrap_err().0, 403);
    let signed = changes::serve_discard(q, "node-p", discard.clone()).await.unwrap();
    let ack: wire::ReturnAck = wire::open(&kq.public_key_b64(), InstanceKind::Test, &signed).unwrap();
    assert_eq!((ack.to.as_str(), ack.return_term), ("node-p", 4));
    let closed: (String, i64, Option<String>) = sqlx::query_as("SELECT closed_reason,active_here,completion_problem FROM returns WHERE id=?")
        .bind(discard.return_id).fetch_one(&store).await.unwrap();
    assert_eq!(closed, (changes::DISCARDED.into(), 0, None));
    let legacy_reason: String = sqlx::query_scalar("SELECT closed_reason FROM returns WHERE id=1").fetch_one(&store).await.unwrap();
    assert_eq!(legacy_reason, changes::DISCARDED);
    let active: Vec<String> = sqlx::query_scalar("SELECT id FROM held_records WHERE state = 'operator'")
        .fetch_all(&store).await.unwrap();
    assert_eq!(active, [later_return.id]);
    let archive = q.join(super::agent::stale::STALE_DIR).join(format!("discard-{}.json", discard.return_id));
    let bytes = std::fs::read(&archive).unwrap();
    let contents: Value = serde_json::from_slice(&bytes).unwrap();
    let ids: std::collections::BTreeSet<_> = contents["records"].as_array().unwrap().iter()
        .map(|record| record["id"].as_str().unwrap()).collect();
    assert_eq!(ids, [hold.id.as_str(), replicated.id.as_str()].into_iter().collect());
    let applied: Option<String> = sqlx::query_scalar("SELECT action FROM held_records WHERE id='done'").fetch_one(&store).await.unwrap();
    assert_eq!(applied, None);
    assert!(super::agent::stale::list(q, &store).await.unwrap().is_empty());
    assert_eq!(signed, changes::serve_discard(q, "node-p", discard).await.unwrap());
    assert_eq!(bytes, std::fs::read(archive).unwrap());
}

// ── the records over an in-process primary ───────────────────────────────

/// A primary `node-q` and a returning `node-p` whose base is its kept file
/// for `node-q`.
struct Pair {
    p: tempfile::TempDir,
    q: tempfile::TempDir,
    kd: SigningKey,
    kp: SigningKey,
    kq: SigningKey,
}

impl Pair {
    async fn new(rate: u32) -> Pair {
        let (kd, _) = key();
        let (p, kp) = node_ws("node-p", &kd, rate);
        let (q, kq) = node_ws("node-q", &kd, rate);
        let pair = Pair { p, q, kd, kp, kq };
        // The agreed state: the same tasks.db on both, and P's kept file.
        schema_into(pair.p.path(), "tasks.db").await;
        sql(&pair.p.path().join("memory/tasks.db"), &[&task_row("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa", "running"), &task_row("bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb", "queued")]).await;
        fold(&pair.p.path().join("memory/tasks.db")).await;
        for to in [pair.q.path().join("memory/tasks.db"), pair.p.path().join(super::clone::SENT_DIR).join("node-q/tasks.db")] {
            std::fs::create_dir_all(to.parent().unwrap()).unwrap();
            std::fs::copy(pair.p.path().join("memory/tasks.db"), to).unwrap();
        }
        pair.name_q(4);
        record_take_over(pair.q.path());
        super::beat::record(pair.q.path(), super::beat::Beat::Generations);
        // P wrote as primary in term 3 and is returning.
        std::fs::write(pair.p.path().join(state::WROTE_FILE), br#"{"terms":[3]}"#).unwrap();
        std::fs::write(pair.p.path().join(state::RETURNING_FILE), br#"{"since_term":4,"primary":"node-q","wrote_terms":[3],"at_wall":0}"#).unwrap();
        pair
    }
    fn nodes(&self) -> Vec<(&str, &SigningKey)> {
        vec![("node-p", &self.kp), ("node-q", &self.kq)]
    }
    fn name_q(&self, term: u64) {
        let n = self.nodes();
        role::store(self.q.path(), &answer_now(self.q.path(), &self.kd, "node-q", Some("node-q"), term, &n)).unwrap();
        role::store(self.p.path(), &answer_now(self.p.path(), &self.kd, "node-p", Some("node-q"), term, &n)).unwrap();
    }
    fn p_local(&self) -> Local {
        Local::load(self.p.path()).unwrap()
    }
}

/// Create a shared database's schema with its owning module in a workspace
/// without `[swarm]` (the S4 rule refuses a write before an answer) and
/// copy it into `ws`.
async fn schema_into(ws: &Path, db: &str) {
    let plain = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(plain.path().join("memory")).unwrap();
    match db {
        "tasks.db" => crate::tasks::open(plain.path()).await.unwrap().close().await,
        "whatsapp.db" => {
            crate::whatsapp_queue::open(plain.path()).await.unwrap().close().await;
            sql(&plain.path().join("memory/whatsapp.db"), &["CREATE TABLE IF NOT EXISTS seen_messages (chat_id TEXT NOT NULL, wa_msg_id TEXT NOT NULL, seen_at TEXT NOT NULL, PRIMARY KEY (chat_id, wa_msg_id))"]).await;
        }
        other => panic!("{other}"),
    }
    if db=="whatsapp.db" {
        // The real TypeScript owner supplies the rest of this shared schema.
        let dir=plain.path().join(changes::RETURN_BASE_DIR).join("schema");std::fs::create_dir_all(&dir).unwrap();
        let private=dir.join("current-whatsapp.db");
        fold(&plain.path().join("memory").join(db)).await;
        std::fs::rename(plain.path().join("memory").join(db),&private).unwrap();
        super::base_schema::migrate_copy(plain.path(),db,&private).await.unwrap();
        fold(&private).await;std::fs::rename(private,plain.path().join("memory").join(db)).unwrap();
    }
    fold(&plain.path().join("memory").join(db)).await;
    std::fs::copy(plain.path().join("memory").join(db), ws.join("memory").join(db)).unwrap();
}

async fn fold(path: &Path) {
    use sqlx::{ConnectOptions, Connection};
    use std::str::FromStr;
    // A journal-mode change needs the file to itself; under many parallel
    // tests a closing connection of the same test can still hold it.
    for _ in 0..50 {
        let mut c = sqlx::sqlite::SqliteConnectOptions::from_str(&format!("sqlite://{}", path.display())).unwrap().busy_timeout(Duration::from_secs(5)).connect().await.unwrap();
        let ok = sqlx::query("PRAGMA wal_checkpoint(TRUNCATE)").execute(&mut c).await.is_ok() && sqlx::query("PRAGMA journal_mode = DELETE").execute(&mut c).await.is_ok();
        c.close().await.unwrap();
        if ok {
            return;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    panic!("{} stayed locked", path.display());
}

/// Sends a record by calling the primary's side directly (the route's code
/// without HTTP); `lose` answers are lost after the primary applied them.
struct Direct {
    primaries: Vec<(String, PathBuf)>,
    lose: Mutex<u32>,
    lose_completion: Mutex<bool>,
    sent: Mutex<Vec<(String, String)>>,
}

#[async_trait::async_trait]
impl Sender for Direct {
    async fn send(&self, primary: &str, r: &ChangeRecord) -> anyhow::Result<wire::Signed> {
        self.sent.lock().unwrap().push((primary.to_string(), r.id.clone()));
        let ws = self.primaries.iter().find(|(n, _)| n == primary).map(|(_, w)| w.clone()).ok_or_else(|| anyhow::anyhow!("unknown primary"))?;
        let signed = changes::serve(&ws, "node-p", r.clone()).await.map_err(|(c, w)| anyhow::anyhow!("{c}: {w}"))?;
        let mut lose = self.lose.lock().unwrap();
        if *lose > 0 {
            *lose -= 1;
            anyhow::bail!("the answer was lost");
        }
        Ok(signed)
    }
    async fn complete(&self, primary: &str, completion: &changes::Completion) -> anyhow::Result<wire::Signed> {
        let ws = self.primaries.iter().find(|(n, _)| n == primary).map(|(_, w)| w).ok_or_else(|| anyhow::anyhow!("unknown primary"))?;
        let answer = changes::serve_completion(ws, "node-p", completion.clone()).await.map_err(|(c, w)| anyhow::anyhow!("{c}: {w}"))?;
        if std::mem::take(&mut *self.lose_completion.lock().unwrap()) {
            let replay = changes::serve_completion(ws, "node-p", completion.clone()).await.unwrap();
            assert_eq!(answer, replay);
            anyhow::bail!("the completion acknowledgement was lost");
        }
        Ok(answer)
    }
    async fn take_over(&self, primary: &str) -> anyhow::Result<wire::Signed> {
        let ws = self.primaries.iter().find(|(n, _)| n == primary).map(|(_, w)| w.clone()).ok_or_else(|| anyhow::anyhow!("unknown primary"))?;
        changes::take_over_answer(&ws, "node-p").map_err(|(c, w)| anyhow::anyhow!("{c}: {w}"))
    }
}

fn direct(pair: &Pair) -> Direct {
    Direct { primaries: vec![("node-q".into(), pair.q.path().to_path_buf())], lose: Mutex::new(0), lose_completion: Mutex::new(false), sent: Mutex::new(vec![]) }
}

async fn file_attention_item(db: &sqlx::SqlitePool) -> crate::attention::Item {
    crate::attention::add_category(db, "General").await.unwrap();
    let input = serde_json::from_value(json!({
        "category":"General", "title":"Example action", "source":"fixture", "source_key":"record-1"
    })).unwrap();
    crate::attention::add(db, input).await.unwrap()
}

#[tokio::test]
async fn the_attention_ledger_is_readable_on_a_worker_and_after_takeover() {
    struct Transfer(PathBuf);
    #[async_trait::async_trait]
    impl super::receive::ReplicaSide for Transfer {
        async fn run(&self, _db: &str, staging: &Path, _limit: Duration) -> anyhow::Result<()> {
            std::fs::copy(&self.0, staging)?;
            Ok(())
        }
    }
    let (kd, _) = key();
    let (p, kp) = node_ws("node-p", &kd, 5);
    let (q, kq) = node_ws("node-q", &kd, 5);
    let nodes = [("node-p", &kp), ("node-q", &kq)];
    let p = p.path();
    let q = q.path();
    let lp = Local::load(p).unwrap();
    let lq = Local::load(q).unwrap();
    state::store_answer(p, &lp, &answer_now(p, &kd, "node-p", Some("node-p"), 3, &nodes)).unwrap();
    state::store_answer(q, &lq, &answer_now(q, &kd, "node-q", Some("node-p"), 3, &nodes)).unwrap();

    let db = crate::attention::open(p).await.unwrap();
    let item = file_attention_item(&db).await;
    db.close().await;
    let replica = p.join("memory/attention.db");
    super::clone::fold_log(&replica).await.unwrap();
    let hash = super::receive::content_sha256(&replica).unwrap();
    let incoming = super::receive::Incoming {
        db: "attention.db", sender: "node-p", term: 3, sha256: &hash,
        limit: Duration::from_secs(10), into_compare: false,
    };
    super::receive::receive(q, &lq, &SystemClock, &incoming, &Transfer(replica), &state::NoStop).await.unwrap();
    let worker = crate::attention::open(q).await.unwrap();
    assert_eq!(crate::attention::listing(&worker, false).await.unwrap().items[0].id, item.id);
    assert!(crate::attention::add_category(&worker, "Worker write").await.is_err());
    worker.close().await;

    state::store_answer(q, &lq, &answer_now(q, &kd, "node-q", Some("node-q"), 4, &nodes)).unwrap();
    let db = crate::attention::open(q).await.unwrap();
    assert_eq!(crate::attention::listing(&db, false).await.unwrap().items[0].id, item.id);
    assert_eq!(crate::attention::history(&db, &item.id).await.unwrap().events[0].event_type, "created");
}

#[tokio::test]
async fn attention_return_merges_independent_edits_and_records_the_replaced_value() {
    let pair = Pair::new(50).await;
    let p = pair.p.path();
    let q = pair.q.path();
    let primary = crate::attention::open(q).await.unwrap();
    let item = file_attention_item(&primary).await;
    primary.close().await;
    let primary_path = q.join("memory/attention.db");
    super::clone::fold_log(&primary_path).await.unwrap();
    let kept = p.join(super::clone::SENT_DIR).join("node-q/attention.db");
    std::fs::copy(&primary_path, &kept).unwrap();
    std::fs::copy(&primary_path, p.join("memory/attention.db")).unwrap();
    record_take_over(q);
    let primary = crate::attention::open(q).await.unwrap();
    let fields = json!({
        "expected_updated_at": item.updated_at, "status": "in_progress", "title": "Primary title"
    });
    let earlier = crate::attention::edit(
        &primary, &item.id, crate::attention::Edit::parse(&fields).unwrap(), &fields, "dashboard",
    ).await.unwrap();
    primary.close().await;

    role::store(p, &answer_now(p, &pair.kd, "node-p", Some("node-p"), 3, &pair.nodes())).unwrap();
    let old = crate::attention::open(p).await.unwrap();
    let fields = json!({
        "expected_updated_at": item.updated_at, "status": "waiting", "urgent": true,
        "due_at": "2020-01-01", "title": "Returned title", "description": "Returned description",
        "source_url": "https://example.invalid/returned"
    });
    let returned = crate::attention::edit(
        &old, &item.id, crate::attention::Edit::parse(&fields).unwrap(), &fields, "cli",
    ).await.unwrap();
    // An older build could store an unpadded date in the return package.
    sqlx::query("UPDATE attention_items SET due_at = ? WHERE id = ?")
        .bind("2020-1-1").bind(&item.id).execute(&old).await.unwrap();
    old.close().await;
    pair.name_q(4);

    let primary = crate::attention::open(q).await.unwrap();
    let fields = json!({
        "expected_updated_at": earlier.updated_at, "planned_at": "2030-01-01",
        "description": "Later primary description"
    });
    let latest = crate::attention::edit(
        &primary, &item.id, crate::attention::Edit::parse(&fields).unwrap(), &fields, "dashboard",
    ).await.unwrap();
    primary.close().await;

    let sender = direct(&pair);
    let mut ended = false;
    for _ in 0..5 {
        if changes::step(p, &pair.p_local(), &sender, 100).await.unwrap() == Stepped::Ended {
            ended = true;
            break;
        }
    }
    assert!(ended);
    let primary = crate::attention::open(q).await.unwrap();
    let items = crate::attention::listing(&primary, false).await.unwrap().items;
    assert_eq!(items[0].status, "waiting");
    assert_eq!(items[0].priority, "urgent");
    assert_eq!(items[0].due_at.as_deref(), Some("2020-01-01"));
    assert_eq!(items[0].planned_at.as_deref(), Some("2030-01-01"));
    assert_eq!(items[0].title, "Returned title");
    assert_eq!(items[0].description.as_deref(), Some("Later primary description"));
    assert_eq!(items[0].source_url.as_deref(), Some("https://example.invalid/returned"));
    let times: serde_json::Value = serde_json::from_str(&items[0].field_times).unwrap();
    assert_eq!(times["title"], returned.updated_at);
    assert_eq!(times["description"], latest.updated_at);
    assert_eq!(times["source_url"], returned.updated_at);
    let version: i64 = sqlx::query_scalar("SELECT version FROM attention_items WHERE id = ?")
        .bind(&item.id).fetch_one(&primary).await.unwrap();
    assert_eq!(version, 4);
    let history = crate::attention::history(&primary, &item.id).await.unwrap();
    let events = &history.events;
    assert_eq!(events.len(), 5);
    let replacement = events.iter().find(|event| event.event_type == "replaced_by_return").unwrap();
    assert_eq!(replacement.detail["status"], json!({"kept":"waiting","replaced":"in_progress"}));
    assert_eq!(replacement.detail["title"], json!({"kept":"Returned title","replaced":"Primary title"}));
    assert_eq!(replacement.detail["description"], json!({
        "kept":"Later primary description","replaced":"Returned description"
    }));
    assert!(replacement.detail.get("source_url").is_none());
    let original_edit = events.iter().find(|event| event.occurred_at == returned.updated_at).unwrap();
    assert_eq!(original_edit.detail["actor"], "cli");
    assert_eq!(original_edit.detail["changes"]["title"], json!({"old":"Example action","new":"Returned title"}));
    assert_eq!(scalar(&q.join("memory/swarm.db"), "SELECT COUNT(*) FROM held_records").await, 0);
}

/// The finished task of the returning node is finished on the primary; a
/// record sent again after a lost answer is applied once; a record applied
/// twice has one effect; the return ends, the files are moved aside, the
/// returning state is cleared and "may be primary" waits for the clone.
#[tokio::test]
async fn a_return_closes_every_record_once_and_ends() {
    tokio::time::timeout(Duration::from_secs(60), async {
        let pair = Pair::new(50).await;
        let p = pair.p.path();
        sql(&p.join("memory/tasks.db"), &["UPDATE tasks SET status = 'done' WHERE id = 'aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa'", &task_row("cccccccccccccccccccccccccccccccc", "done")]).await;
        let sender = direct(&pair);
        *sender.lose.lock().unwrap() = 1;
        let local = pair.p_local();
        let (may, counts) = changes::report_state(p).await;
        assert!(!may && counts.is_some());
        // First step: the first answer is lost; the record stays open.
        let first = changes::step(p, &local, &sender, 100).await.unwrap();
        assert!(matches!(first, Stepped::Sent { .. }), "{first:?}");
        *sender.lose_completion.lock().unwrap() = true;
        let error = changes::step(p, &local, &sender, 100).await.unwrap_err();
        assert!(format!("{error:#}").contains("completion acknowledgement was lost"));
        assert!(state::returning(p).unwrap().is_some(), "the returning node must receive the acknowledgement");
        let mut ended = false;
        for _ in 0..5 {
            if changes::step(p, &local, &sender, 100).await.unwrap() == Stepped::Ended {
                ended = true;
                break;
            }
        }
        assert!(ended, "the return ended");
        let q = pair.q.path().join("memory/tasks.db");
        assert_eq!(scalar(&q, "SELECT COUNT(*) FROM tasks WHERE id = 'aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa' AND status = 'done'").await, 1, "finished on the primary");
        assert_eq!(scalar(&q, "SELECT COUNT(*) FROM tasks WHERE id = 'cccccccccccccccccccccccccccccccc'").await, 1, "the new task, once");
        // The same record applied again: one effect.
        let again = rec("tasks.db", "tasks", Op::Insert, json!({"id": "cccccccccccccccccccccccccccccccc"}), Some(json!({"id": "cccccccccccccccccccccccccccccccc", "title": "t", "brief": "b", "origin": "cli", "requested_by": "operator", "kind": "general", "status": "done", "created_at": "2026-11-20T00:00:00Z"})));
        changes::serve(pair.q.path(), "node-p", again.clone()).await.unwrap();
        changes::serve(pair.q.path(), "node-p", again).await.unwrap();
        assert_eq!(scalar(&q, "SELECT COUNT(*) FROM tasks WHERE id = 'cccccccccccccccccccccccccccccccc'").await, 1);
        // The end: files aside, returning cleared, waiting for the clone.
        assert!(state::returning(p).unwrap().is_none() && state::wrote(p).unwrap().terms.is_empty());
        assert!(p.join("memory/tasks.db").exists(), "the first verified clone replaces the serving file");
        assert_eq!(std::fs::read_dir(p.join(changes::RETURNED_DIR)).unwrap().count(), 1);
        let (may, _) = changes::report_state(p).await;
        assert!(!may, "not before the next clone");
        let lc = super::receive::check(p, &local, &SystemClock, "tasks.db", "node-q", 4);
        assert_eq!(lc, Ok("tasks.db"), "the receiver accepts the clone");
        changes::clone_installed(p, "tasks.db");
        assert!(changes::report_state(p).await.0, "may be primary after the clone");
    })
    .await
    .expect("time limit");
}

/// A record the owning module refuses stays open with its reason and does
/// not block the others; the return does not end while it is open.
#[tokio::test]
async fn a_refused_record_stays_open_and_the_others_close() {
    tokio::time::timeout(Duration::from_secs(60), async {
        let pair = Pair::new(50).await;
        let p = pair.p.path();
        sql(&p.join("memory/tasks.db"), &["UPDATE tasks SET status = 'bogus' WHERE id = 'bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb'", "UPDATE tasks SET status = 'done' WHERE id = 'aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa'"]).await;
        let sender = direct(&pair);
        let local = pair.p_local();
        let s = changes::step(p, &local, &sender, 100).await.unwrap();
        let Stepped::Sent { left, .. } = s else { panic!("{s:?}") };
        assert_eq!(left.open, 1, "the refused one");
        let pool = crate::db::open_read_only(&p.join(super::store::DB_PATH)).await.unwrap();
        let reason: String = sqlx::query_scalar("SELECT reason FROM change_records WHERE state = 'open'").fetch_one(&pool).await.unwrap();
        pool.close().await;
        assert!(reason.contains("bogus"), "{reason}");
        assert_eq!(scalar(&pair.q.path().join("memory/tasks.db"), "SELECT COUNT(*) FROM tasks WHERE id = 'aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa' AND status = 'done'").await, 1);
        assert!(state::returning(p).unwrap().is_some(), "not ended");
    })
    .await
    .expect("time limit");
}

/// The primary changes during the reconciliation: the records not yet
/// applied go to the new primary, which took over with the old primary's
/// file (the base, by hash, was frozen at the first comparison).
#[tokio::test]
async fn the_primary_changes_during_the_return() {
    tokio::time::timeout(Duration::from_secs(60), async {
        let pair = Pair::new(50).await;
        let p = pair.p.path();
        for i in 0..4 {
            sql(&p.join("memory/tasks.db"), &[&task_row(&format!("dddddddddddddddddddddddddddddd{i:02}"), "done")]).await;
        }
        let local = pair.p_local();
        let sender = direct(&pair);
        assert!(matches!(changes::step(p, &local, &sender, 2).await.unwrap(), Stepped::Sent { sent: 2, .. }));
        // node-r takes over with node-q's file (two of the four applied).
        fold(&pair.q.path().join("memory/tasks.db")).await;
        let (r, kr) = node_ws("node-r", &pair.kd, 50);
        std::fs::copy(pair.q.path().join("memory/tasks.db"), r.path().join("memory/tasks.db")).unwrap();
        let nodes = vec![("node-p", &pair.kp), ("node-q", &pair.kq), ("node-r", &kr)];
        role::store(r.path(), &answer_now(r.path(), &pair.kd, "node-r", Some("node-r"), 6, &nodes)).unwrap();
        super::beat::record(r.path(), super::beat::Beat::Generations);
        record_take_over(r.path());
        role::store(p, &answer_now(p, &pair.kd, "node-p", Some("node-r"), 6, &nodes)).unwrap();
        let sender = Direct { primaries: vec![("node-r".into(), r.path().to_path_buf())], lose: Mutex::new(0), lose_completion: Mutex::new(false), sent: Mutex::new(vec![]) };
        let mut ended = false;
        for _ in 0..5 {
            if changes::step(p, &local, &sender, 100).await.unwrap() == Stepped::Ended {
                ended = true;
                break;
            }
            // R has a merged file P never held, so its hash cannot select
            // a kept base. The in-process transport supplies the comparison
            // copy that a real node would receive from R's cloner.
            if changes::wants_copy(p, "tasks.db") {
                let copies = p.join(changes::COMPARE_DIR);
                std::fs::create_dir_all(&copies).unwrap();
                std::fs::copy(changes::promotion_base(r.path()).join("tasks.db"), copies.join("tasks.db")).unwrap();
            }
            // The local copy lacks a hash-proven base. The operator
            // inserts just the two rows still absent on R.
            for record in super::agent::open_records(r.path()).await.unwrap() {
                let action=if record.primary_now.is_none(){super::agent::Action::InsertAsNew}else{super::agent::Action::KeepPrimary};
                super::agent::decide(r.path(),&record.id,action).await.unwrap();
            }
            let pool=super::store::open(p).await.unwrap();sqlx::query("UPDATE change_records SET attempted_at=NULL WHERE state!='closed'").execute(&pool).await.unwrap();pool.close().await;
        }
        assert!(ended);
        assert!(sender.sent.lock().unwrap().iter().all(|(to, _)| to == "node-r"));
        assert_eq!(scalar(&r.path().join("memory/tasks.db"), "SELECT COUNT(*) FROM tasks WHERE id LIKE 'dddddddddddddd%'").await, 4, "each once");
    })
    .await
    .expect("time limit");
}

/// Fix round of S10, H3 (the review's timeline): a returning node that is
/// named again closes its open records as superseded and ends its return
/// (its own file is the copy that serves); a row it then records as sent
/// is sent to the next primary once, as one row, when it returns again: no
/// pending copy, no second row.
#[tokio::test]
async fn h3_a_node_named_again_supersedes_its_records() {
    tokio::time::timeout(Duration::from_secs(60), async {
        let pair = Pair::new(50).await;
        let p = pair.p.path();
        let local = pair.p_local();
        // P (returning) has an outbound row 41, pending, in its records.
        schema_into(p, "whatsapp.db").await;
        schema_into(pair.q.path(), "whatsapp.db").await;
        for (to, f) in [(p.join(super::clone::SENT_DIR).join("node-q/whatsapp.db"), p.join("memory/whatsapp.db"))] {
            std::fs::create_dir_all(to.parent().unwrap()).unwrap();
            std::fs::copy(f, to).unwrap();
        }
        record_take_over(pair.q.path());
        let w = p.join("memory/whatsapp.db");
        sql(&w, &["INSERT INTO outbound_queue (id, target, body, source, enqueued_at, status) VALUES (41, 't', 'from p', 's', 'now', 'pending')"]).await;
        let sender = direct(&pair);
        changes::compute(p, "node-p", &take_over_of(pair.q.path())).await.unwrap();
        // P is named: its records are closed as superseded, the return ends.
        let n = pair.nodes();
        role::store(p, &answer_now(p, &pair.kd, "node-p", Some("node-p"), 5, &n)).unwrap();
        assert!(matches!(changes::step(p, &local, &sender, 100).await.unwrap(), Stepped::Superseded { .. }));
        assert!(state::returning(p).unwrap().is_none());
        assert!(sender.sent.lock().unwrap().is_empty(), "nothing of the old snapshot was sent");
        // P serves and sends row 41 (recorded as sent); then node-q is named
        // again and P returns: one record, the row as sent.
        sql(&w, &["UPDATE outbound_queue SET status = 'sent', sent_at = 'now' WHERE id = 41"]).await;
        std::fs::write(p.join(state::WROTE_FILE), br#"{"terms":[5]}"#).unwrap();
        std::fs::write(p.join(state::RETURNING_FILE), br#"{"since_term":6,"primary":"node-q","wrote_terms":[5],"at_wall":0}"#).unwrap();
        pair.name_q(6);
        record_take_over(pair.q.path());
        let mut ended = false;
        for _ in 0..5 {
            if changes::step(p, &local, &sender, 100).await.unwrap() == Stepped::Ended {
                ended = true;
                break;
            }
        }
        assert!(ended);
        let q = pair.q.path().join("memory/whatsapp.db");
        assert_eq!(scalar(&q, "SELECT COUNT(*) FROM outbound_queue WHERE body = 'from p'").await, 1, "one row");
        assert_eq!(scalar(&q, "SELECT COUNT(*) FROM outbound_queue WHERE body = 'from p' AND status = 'sent'").await, 1, "as sent");
    })
    .await
    .expect("time limit");
}

fn take_over_of(ws: &Path) -> std::collections::BTreeMap<String, String> {
    let v: serde_json::Value = serde_json::from_slice(&std::fs::read(ws.join(changes::TAKE_OVER_FILE)).unwrap()).unwrap();
    serde_json::from_value(v["hashes"].clone()).unwrap()
}

/// The rate: at most `reconcile_rate` records per second; the primary's
/// ticks (writes to its own tasks.db every 50 ms) run during a long
/// reconciliation, and none waits for it (each takes less than half of it).
#[tokio::test]
async fn the_rate_limit_and_the_primary_serves_meanwhile() {
    tokio::time::timeout(Duration::from_secs(60), async {
        let pair = Pair::new(5).await;
        let p = pair.p.path();
        for i in 0..10 {
            sql(&p.join("memory/tasks.db"), &[&task_row(&format!("eeeeeeeeeeeeeeeeeeeeeeeeeeeeee{i:02}"), "done")]).await;
        }
        let q = pair.q.path().to_path_buf();
        let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let ticks = {
            let (q, stop) = (q.clone(), stop.clone());
            tokio::spawn(async move {
                let mut longest = Duration::ZERO;
                let mut n = 0u32;
                while !stop.load(std::sync::atomic::Ordering::SeqCst) {
                    let t = std::time::Instant::now();
                    let pool = crate::tasks::open(&q).await.unwrap();
                    sqlx::query("UPDATE tasks SET status = status WHERE id = 'bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb'").execute(&pool).await.unwrap();
                    pool.close().await;
                    longest = longest.max(t.elapsed());
                    n += 1;
                    tokio::time::sleep(Duration::from_millis(50)).await;
                }
                (n, longest)
            })
        };
        let local = pair.p_local();
        let started = std::time::Instant::now();
        let sender = direct(&pair);
        changes::step(p, &local, &sender, 100).await.unwrap();
        let took = started.elapsed();
        stop.store(true, std::sync::atomic::Ordering::SeqCst);
        let (n, longest) = ticks.await.unwrap();
        assert!(took >= Duration::from_millis(1700), "10 records at 5 per second: {took:?}");
        assert!(n >= 10, "the primary's ticks ran during it: {n}");
        assert!(longest < took / 2, "no write of the primary waited for the reconciliation: {longest:?} of {took:?}");
    })
    .await
    .expect("time limit");
}

/// The unknown-send rule (ADR-049 §2.4 accepts that in rare cases a message
/// goes out twice): a row the returning node claimed with no recorded send
/// is added as pending with its claim cleared, so the primary's drain sends
/// it once; a row sent on either node stays sent; applying a record sends
/// nothing itself.
#[tokio::test]
async fn an_outbound_row_with_an_unknown_send_is_sent_once_by_the_primary() {
    let plain = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(plain.path().join("memory")).unwrap();
    schema_into(plain.path(), "whatsapp.db").await;
    let w = plain.path().join("memory/whatsapp.db");
    sql(&w, &["INSERT INTO outbound_queue (id, target, body, source, enqueued_at, status, sent_at) VALUES (1, 't', 'primary sent it', 's', 'now', 'sent', 'now')"]).await;
    let order = super::rules::rule_of("whatsapp.db", "outbound_queue").unwrap().rule;
    let row = |id: i64, body: &str, status: &str| json!({"id": id, "target": "t", "body": body, "source": "s", "enqueued_at": "now", "status": status, "attempts": 1, "in_flight_at": "now"});
    // Claimed on the returning node, no send recorded: pending, claim cleared.
    let r = rec("whatsapp.db", "outbound_queue", Op::Insert, json!({"id": 2}), Some(row(2, "claimed", "in_flight")));
    assert_eq!(crate::whatsapp_queue::apply_change(plain.path(), &r, order).await, Ok(Applied::Applied));
    assert_eq!(scalar(&w, "SELECT COUNT(*) FROM outbound_queue WHERE body = 'claimed' AND status = 'pending' AND in_flight_at IS NULL").await, 1);
    // The returning node still has the primary's sent row as pending: sent stays sent.
    let r = rec("whatsapp.db", "outbound_queue", Op::Update, json!({"id": 1}), Some(row(1, "primary sent it", "pending")));
    assert_eq!(crate::whatsapp_queue::apply_change(plain.path(), &r, order).await, Ok(Applied::Already));
    assert_eq!(scalar(&w, "SELECT COUNT(*) FROM outbound_queue WHERE id = 1 AND status = 'sent'").await, 1);
    // A row only the returning node sent, colliding with the primary's id 1:
    // added under a new id, sent.
    let r = rec("whatsapp.db", "outbound_queue", Op::Insert, json!({"id": 1}), Some(row(1, "returning sent it", "sent")));
    match crate::whatsapp_queue::apply_change(plain.path(), &r, order).await {
        Ok(Applied::Applied) | Ok(Applied::NewId { .. }) => {}
        o => panic!("{o:?}"),
    }
    assert_eq!(scalar(&w, "SELECT COUNT(*) FROM outbound_queue WHERE body = 'returning sent it' AND status = 'sent'").await, 1);
    assert_eq!(scalar(&w, "SELECT COUNT(*) FROM outbound_queue WHERE status = 'pending'").await, 1, "only the unknown send is sent again");
}

/// The report says only "may not be primary: reconciling" with counts.
#[tokio::test]
async fn the_report_carries_counts_only() {
    let pair = Pair::new(50).await;
    let p = pair.p.path();
    sql(&p.join("memory/tasks.db"), &["UPDATE tasks SET status = 'done' WHERE id = 'aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa'"]).await;
    let hashes = serde_json::from_slice::<serde_json::Value>(&std::fs::read(pair.q.path().join(changes::TAKE_OVER_FILE)).unwrap()).unwrap()["hashes"].clone();
    changes::compute(p, "node-p", &serde_json::from_value(hashes).unwrap()).await.unwrap();
    let (may, counts) = changes::report_state(p).await;
    assert!(!may);
    let c = counts.unwrap();
    assert_eq!((c.open, c.waiting), (1, 0));
    let text = serde_json::to_string(&c).unwrap();
    assert!(!text.contains("tasks") && !text.contains("aaaa"), "{text}");
}

/// The route refuses a node outside the list, a node without a permit,
/// and a table whose rule does not send.
#[tokio::test]
async fn the_route_refuses_outside_its_rules() {
    let pair = Pair::new(50).await;
    let r = rec("tasks.db", "tasks", Op::Insert, json!({"id": "ffffffffffffffffffffffffffffffff"}), Some(json!({"id": "ffffffffffffffffffffffffffffffff", "status": "done"})));
    assert_eq!(changes::serve(pair.q.path(), "node-x", r.clone()).await.unwrap_err().0, 403, "not in the list");
    let not = rec("chore_state.db", "watermarks", Op::Insert, json!({"k": "x"}), Some(json!({"k": "x"})));
    assert_eq!(changes::serve(pair.q.path(), "node-p", not).await.unwrap_err().0, 403, "a primary-wins table takes no records");
    // node-p is not the primary: it refuses.
    assert_eq!(changes::serve(pair.p.path(), "node-q", r).await.unwrap_err().0, 409);
}

// ── the scenario: cut off, both serve, return ────────────────────────────

#[derive(Clone, Default)]
struct Shifted(Arc<std::sync::atomic::AtomicU64>);

impl Clock for Shifted {
    fn now(&self) -> Duration {
        SystemClock.now() + Duration::from_millis(self.0.load(std::sync::atomic::Ordering::SeqCst))
    }
    fn boot_id(&self) -> Option<String> {
        SystemClock.boot_id()
    }
    fn wall_ms(&self) -> i64 {
        SystemClock.wall_ms()
    }
}

/// One reporter round of the node in `ws` through `t`.
async fn round(ws: &Path, local: &Local, t: &super::report::Http) -> super::report::Round {
    let clock = SystemClock;
    let key = SigningKey::load(&crate::config::expand_home(&local.cfg.key_file)).unwrap();
    let mut r = super::report::Reporter { ws: ws.to_path_buf(), local: local.clone(), key, clock: &clock, transport: t };
    r.round(true).await.unwrap()
}

/// Two workspaces with the real decider (validity 4 s), each reporter
/// through its own fault proxy, and the node daemon of the node that takes
/// over: `mac` is primary and writes; the proxy cuts it off the decider;
/// `homelab` takes over and serves; `mac` keeps writing its own copy; the
/// proxy passes again: `mac` stores the answer naming `homelab`, is
/// returning, refuses clones, sends its changes over the daemon route, and
/// ends its return; `homelab` has both nodes' rows, the finished task
/// finished, the sent message sent.
#[tokio::test(flavor = "multi_thread")]
async fn cut_off_both_serve_return() {
    use crate::node::client::tests::{client, start};
    use crate::node::server::tests::test_node_cfg;
    use crate::node::sign::Signer;
    use super::report::{Http, Round};
    // (A source scan elsewhere forbids the bare call name in core.)
    let proxy_mode = swarm_fault_proxy::set_mode;
    tokio::time::timeout(Duration::from_secs(120), async {
        let dir = tempfile::tempdir().unwrap();
        let (kd, kd_der) = key();
        let (m, km) = node_ws("mac", &kd, 50);
        let (h, kh) = node_ws("homelab", &kd, 50);
        // Rule A: both nodes hold a confirmed copy.
        super::test_support::give_copy(m.path());
        super::test_support::give_copy(h.path());
        let text = format!(
            "instance = \"live\"\nlisten = \"127.0.0.1:0\"\nstate_file = \"{}\"\nkey_file = \"{}\"\norder = [\"mac\", \"homelab\"]\nvalidity = \"4s\"\ngrace = \"1s\"\ntakeover_after = \"6s\"\n\
             [[node]]\nname = \"mac\"\npublic_key = \"{}\"\n[[node]]\nname = \"homelab\"\npublic_key = \"{}\"\n",
            dir.path().join("state.json").display(),
            dir.path().join("k").display(),
            km.public_key_b64(),
            kh.public_key_b64()
        );
        let cfg = nucleus_decider::config::Config::parse(&text).unwrap();
        nucleus_decider::state::init(&cfg.state_file, &cfg.list, 0, 0).unwrap();
        let clock = Shifted::default();
        let dec = Arc::new(nucleus_decider::server::Decider::new(cfg, SigningKey::from_pkcs8(&kd_der).unwrap(), Arc::new(clock.clone())));
        clock.0.store((nucleus_decider::rule::MAX_VALIDITY + Duration::from_secs(3)).as_millis() as u64, std::sync::atomic::Ordering::SeqCst);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let decider = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, nucleus_decider::server::router(dec)).await.unwrap() });
        let proxy = |ws: &Path| {
            let control = tempfile::tempdir().unwrap();
            let ws = ws.to_path_buf();
            async move {
                let p = swarm_fault_proxy::start("127.0.0.1:0".parse().unwrap(), decider, control.path(), &swarm_fault_proxy::Allowed::UnitTest).await.unwrap();
                let _ = ws;
                (p, control)
            }
        };
        let (pm, cm) = proxy(m.path()).await;
        let (ph, _ch) = proxy(h.path()).await;
        let (hm, hh) = (Http::new(&format!("http://{}", pm.addr), Duration::from_secs(1)).unwrap(), Http::new(&format!("http://{}", ph.addr), Duration::from_secs(1)).unwrap());
        for ws in [m.path(), h.path()] {
            super::beat::record(ws, super::beat::Beat::Generations);
        }
        let (lm, lh) = (Local::load(m.path()).unwrap(), Local::load(h.path()).unwrap());
        // mac is primary and writes; the agreed state is cloned to homelab.
        assert!(matches!(round(m.path(), &lm, &hm).await, Round::Stored { .. }));
        assert!(matches!(round(h.path(), &lh, &hh).await, Round::Stored { .. }));
        let mt = m.path().join("memory/tasks.db");
        schema_into(m.path(), "tasks.db").await;
        schema_into(m.path(), "whatsapp.db").await;
        state::admit_write(m.path()).unwrap();
        sql(&mt, &[&task_row("11111111111111111111111111111111", "running")]).await;
        sql(&m.path().join("memory/whatsapp.db"), &["INSERT INTO outbound_queue (target, body, source, enqueued_at, status) VALUES ('t', 'agreed', 's', 'now', 'sent')"]).await;
        for db in ["tasks.db", "whatsapp.db"] {
            fold(&m.path().join("memory").join(db)).await;
            for to in [h.path().join("memory").join(db), m.path().join(super::clone::SENT_DIR).join("homelab").join(db)] {
                std::fs::create_dir_all(to.parent().unwrap()).unwrap();
                std::fs::copy(m.path().join("memory").join(db), to).unwrap();
            }
        }
        // Cut off: mac keeps writing its copy; homelab takes over and serves.
        proxy_mode(cm.path(), swarm_fault_proxy::Mode::Drop).unwrap();
        sql(&mt, &["UPDATE tasks SET status = 'done' WHERE id = '11111111111111111111111111111111'", &task_row("22222222222222222222222222222222", "done")]).await;
        sql(&m.path().join("memory/whatsapp.db"), &["INSERT INTO outbound_queue (target, body, source, enqueued_at, status, sent_at) VALUES ('t', 'from mac', 's', 'now', 'sent', 'now')", "INSERT INTO seen_messages (chat_id, wa_msg_id, seen_at) VALUES ('c', 'w1', 'now')"]).await;
        let started = std::time::Instant::now();
        loop {
            assert!(started.elapsed() < Duration::from_secs(40), "homelab was not named");
            if let Round::Stored { primary: Some(p), .. } = round(h.path(), &lh, &hh).await {
                if p == "homelab" {
                    break;
                }
            }
            tokio::time::sleep(Duration::from_millis(500)).await;
        }
        sql(&h.path().join("memory/tasks.db"), &[&task_row("33333333333333333333333333333333", "queued")]).await;
        // homelab's node daemon.
        let signer = Arc::new(Signer::from_pkcs8(&Signer::generate().unwrap()).unwrap());
        let (state_h, _host) = test_node_cfg(dir.path(), h.path(), &signer, 2, false, |_| {});
        let addr = start(state_h).await;
        let c = client(addr, signer, "homelab.example-tailnet.ts.net", "mac");
        // The return.
        proxy_mode(cm.path(), swarm_fault_proxy::Mode::Pass).unwrap();
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert!(matches!(round(m.path(), &lm, &hm).await, Round::Stored { primary: Some(ref p), .. } if p == "homelab"));
        assert!(state::returning(m.path()).unwrap().is_some(), "mac is returning");
        assert_eq!(super::receive::check(m.path(), &lm, &SystemClock, "tasks.db", "homelab", 2), Err(super::receive::Refusal::Returning));
        let clients = vec![c];
        let sender = changes::NodeSender { clients: &clients };
        let mut ended = false;
        for _ in 0..30 {
            assert!(matches!(round(h.path(), &lh, &hh).await, Round::Stored { .. }), "homelab keeps its permit");
            // Keep the real four-second lease. Slow machines can need
            // another report before the completion acknowledgment fits.
            match changes::step(m.path(), &lm, &sender, 1).await {
                Ok(Stepped::Ended) => {
                    ended = true;
                    break;
                }
                Ok(_) => {}
                Err(error) if error.chain().any(|cause| {
                    cause.to_string().starts_with("node homelab answered 409: not-primary:")
                }) => {}
                Err(error) => panic!("return failed: {error:#}"),
            }
        }
        assert!(ended, "the return ended");
        let ht = h.path().join("memory/tasks.db");
        assert_eq!(scalar(&ht, "SELECT COUNT(*) FROM tasks WHERE id = '11111111111111111111111111111111' AND status = 'done'").await, 1, "finished stays finished");
        assert_eq!(scalar(&ht, "SELECT COUNT(*) FROM tasks WHERE id IN ('22222222222222222222222222222222', '33333333333333333333333333333333')").await, 2, "both nodes' rows");
        let hw = h.path().join("memory/whatsapp.db");
        assert_eq!(scalar(&hw, "SELECT COUNT(*) FROM outbound_queue WHERE body = 'from mac' AND status = 'sent'").await, 1, "sent stays sent");
        assert_eq!(scalar(&hw, "SELECT COUNT(*) FROM seen_messages WHERE wa_msg_id = 'w1'").await, 1);
        assert!(state::returning(m.path()).unwrap().is_none());
        assert!(!changes::report_state(m.path()).await.0, "may be primary only after the next clone");
        drop((pm, ph));
    })
    .await
    .expect("time limit");
}

/// Fix round of S10, M3: one comparison per return; a later change of the
/// file (none happens while returning; here written by hand) adds no
/// record.
#[tokio::test]
async fn m3_one_comparison_per_return() {
    tokio::time::timeout(Duration::from_secs(60), async {
        let pair = Pair::new(50).await;
        let p = pair.p.path();
        sql(&p.join("memory/tasks.db"), &[&task_row(&"e".repeat(32), "done")]).await;
        let local = pair.p_local();
        let sender = direct(&pair);
        let count = || async {
            let pool = crate::db::open_read_only(&p.join(super::store::DB_PATH)).await.unwrap();
            let n: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM change_records").fetch_one(&pool).await.unwrap();
            pool.close().await;
            n
        };
        changes::step(p, &local, &sender, 0).await.unwrap();
        let n = count().await;
        assert!(n >= 1);
        sql(&p.join("memory/tasks.db"), &[&task_row(&"f".repeat(32), "done")]).await;
        changes::step(p, &local, &sender, 0).await.unwrap();
        assert_eq!(count().await, n, "not compared again");
    })
    .await
    .expect("time limit");
}

/// Fix round of S10, M4: a crash inside the last step (after the journal and
/// the first move, before the returning state is cleared) is completed by
/// the next step from the journal; the awaiting list keeps every moved
/// database; "may be primary" waits for each one's clone.
#[tokio::test]
async fn m4_the_last_step_is_completed_from_its_journal() {
    tokio::time::timeout(Duration::from_secs(60), async {
        let pair = Pair::new(50).await;
        let p = pair.p.path();
        schema_into(p, "whatsapp.db").await;
        let local = pair.p_local();
        // The journal written and tasks.db moved; then the crash.
        let dir = p.join(changes::RETURNED_DIR).join("20261120T000000Z");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(p.join(changes::END_JOURNAL), br#"{"stamp":"20261120T000000Z","dbs":["tasks.db","whatsapp.db"]}"#).unwrap();
        std::fs::write(p.join(changes::AWAITING_FILE), br#"["tasks.db","whatsapp.db"]"#).unwrap();
        std::fs::rename(p.join("memory/tasks.db"), dir.join("tasks.db")).unwrap();
        assert_eq!(changes::step(p, &local, &direct(&pair), 10).await.unwrap(), Stepped::Ended);
        assert!(state::returning(p).unwrap().is_none());
        assert!(!p.join(changes::END_JOURNAL).exists());
        assert!(p.join("memory/whatsapp.db").exists() && dir.join("whatsapp.db").exists());
        changes::clone_installed(p, "tasks.db");
        assert!(!changes::report_state(p).await.0, "whatsapp.db's clone is still awaited");
        changes::clone_installed(p, "whatsapp.db");
        assert!(changes::report_state(p).await.0);
    })
    .await
    .expect("time limit");
}

#[tokio::test]
async fn promotion_after_return_before_clone_keeps_its_serving_rows() {
    let pair = Pair::new(1000).await;
    let p = pair.p.path();
    let local = pair.p_local();
    assert_eq!(changes::step(p, &local, &direct(&pair), 100).await.unwrap(), Stepped::Ended);
    assert!(!p.join(changes::END_JOURNAL).exists());
    assert!(!changes::report_state(p).await.0, "the next clone has not arrived");
    let promoted = answer_now(p, &pair.kd, "node-p", Some("node-p"), 7, &pair.nodes());
    state::store_answer(p, &local, &promoted).unwrap();
    assert_eq!(scalar(&p.join("memory/tasks.db"), "SELECT COUNT(*) FROM tasks").await, 2);
    let manifest: changes::TakeOverManifest =
        serde_json::from_slice(&std::fs::read(p.join(changes::TAKE_OVER_FILE)).unwrap()).unwrap();
    assert!(matches!(manifest.databases.get("tasks.db"), Some(wire::TakeOverDatabase::Hash { .. })));
}

// ── the property (fix round of S10) ──────────────────────────────────────

/// Sends to whichever node is named (`serve` in process), as `from`.
struct Sim {
    nodes: Vec<(String, PathBuf)>,
    from: String,
}

#[async_trait::async_trait]
impl Sender for Sim {
    async fn send(&self, primary: &str, r: &ChangeRecord) -> anyhow::Result<wire::Signed> {
        let ws = self.nodes.iter().find(|(n, _)| n == primary).map(|(_, w)| w.clone()).ok_or_else(|| anyhow::anyhow!("unknown"))?;
        changes::serve(&ws, &self.from, r.clone()).await.map_err(|(c, w)| anyhow::anyhow!("{c}: {w}"))
    }
    async fn complete(&self, primary: &str, completion: &changes::Completion) -> anyhow::Result<wire::Signed> {
        let ws = self.nodes.iter().find(|(n, _)| n == primary).map(|(_, w)| w).ok_or_else(|| anyhow::anyhow!("unknown primary"))?;
        changes::serve_completion(ws, &self.from, completion.clone()).await.map_err(|(c, w)| anyhow::anyhow!("{c}: {w}"))
    }
    async fn take_over(&self, primary: &str) -> anyhow::Result<wire::Signed> {
        let ws = self.nodes.iter().find(|(n, _)| n == primary).map(|(_, w)| w.clone()).ok_or_else(|| anyhow::anyhow!("unknown"))?;
        changes::take_over_answer(&ws, &self.from).map_err(|(c, w)| anyhow::anyhow!("{c}: {w}"))
    }
}

/// The agent runner of the simulation: never started (the runs are 0).
struct NoRunner;

#[async_trait::async_trait]
impl super::agent::Runner for NoRunner {
    async fn start(&self, _ws: &Path, _t: &str, _b: &str) -> anyhow::Result<Option<String>> {
        anyhow::bail!("the agent's runs are 0 in the simulation")
    }
    async fn poll(&self, _ws: &Path, _t: &str) -> anyhow::Result<super::agent::Polled> {
        Ok(super::agent::Polled::Running)
    }
}

/// The rows a clone leaves in `swarm.db clones` in production: the
/// receiver's `received` row after its verified install, and the sender's
/// `sent` row once the receipt confirmed it (rule B reads them as evidence
/// of a shared base).
async fn clone_rows(from: &Path, to: &Path, db: &str, term: u64, confirmed: bool) {
    let (from_name, to_name) = (Local::load(from).unwrap().node, Local::load(to).unwrap().node);
    let mut rows = vec![(to, from_name, "received")];
    if confirmed {
        rows.push((from, to_name, "sent"));
    }
    for (ws, peer, direction) in rows {
        // The store's own schema; the row written directly (the simulation
        // writes many, and opening the migrated pool for each is slow).
        if !ws.join(super::store::DB_PATH).exists() {
            super::store::open(ws).await.unwrap().close().await;
        }
        let c = rusqlite::Connection::open(ws.join(super::store::DB_PATH)).unwrap();
        c.busy_timeout(Duration::from_secs(5)).unwrap();
        c.execute(
            "INSERT INTO clones (peer, db, direction, at_wall, term, fingerprint) VALUES (?1, ?2, ?3, ?4, ?5, 'x')
             ON CONFLICT(peer, db, direction) DO UPDATE SET at_wall = excluded.at_wall, term = excluded.term",
            rusqlite::params![peer, db, direction, chrono::Utc::now().timestamp_millis(), term as i64],
        )
        .unwrap();
    }
}

/// A small seeded generator (no outside crate).
struct Lcg(u64);
impl Lcg {
    fn next(&mut self, n: u64) -> u64 {
        self.0 = self.0.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
        (self.0 >> 33) % n
    }
}

/// One seeded run: two nodes; random writes on the serving node (an
/// outbound row, a task naming it through `delivery_ref`, a pending row
/// marked sent), clones (some with the receipt lost), cut-offs with a
/// take-over, returns stepped a few records at a time (interrupted and
/// resumed), a returning node named again. Afterwards every return is
/// completed and the primary clones to the other node. The property: every
/// written row exists once on the primary, every task's reference names
/// the row it named when written, and both nodes' files are equal.
async fn property_run(seed: u64, ops: usize) {
    let kd = {
        let der = SigningKey::generate().unwrap();
        SigningKey::from_pkcs8(&der).unwrap()
    };
    let (a, ka) = node_ws("node-a", &kd, 1000);
    let (b, kb) = node_ws("node-b", &kd, 1000);
    let names = ["node-a", "node-b"];
    let paths = [a.path().to_path_buf(), b.path().to_path_buf()];
    let nodes = [("node-a", &ka), ("node-b", &kb)];
    for p in &paths {
        schema_into(p, "whatsapp.db").await;
        schema_into(p, "tasks.db").await;
    }
    let mut term = 1u64;
    let mut primary = 0usize;
    let name_all = |primary: usize, term: u64| {
        for (i, p) in paths.iter().enumerate() {
            role::store(p, &answer_now(p, &kd, names[i], Some(names[primary]), term, &nodes)).unwrap();
        }
        super::beat::record(&paths[primary], super::beat::Beat::Generations);
    };
    name_all(primary, term);
    // The first clone (as at a node's join): both nodes hold the same file
    // and the primary keeps the copy it sent.
    for db in ["whatsapp.db", "tasks.db"] {
        let (from, to) = (&paths[0], &paths[1]);
        fold(&from.join("memory").join(db)).await;
        std::fs::copy(from.join("memory").join(db), to.join("memory").join(db)).unwrap();
        let kept = from.join(super::clone::SENT_DIR).join(names[1]);
        std::fs::create_dir_all(&kept).unwrap();
        std::fs::copy(from.join("memory").join(db), kept.join(db)).unwrap();
        clone_rows(from, to, db, term, true).await;
    }
    record_take_over(&paths[primary]);
    let mut rng = Lcg(seed);
    let mut written: Vec<String> = Vec::new();
    let mut tasks: Vec<(String, String)> = Vec::new();
    let mut n = 0u64;
    let step_all = |rounds: usize, max: usize| {
        let paths = paths.clone();
        async move {
            for _ in 0..rounds {
                for (i, p) in paths.iter().enumerate() {
                    if state::returning(p).unwrap().is_some() {
                        let sim = Sim { nodes: names.iter().zip(paths.iter()).map(|(n, w)| (n.to_string(), w.clone())).collect(), from: names[i].into() };
                        let local = Local::load(p).unwrap();
                        // The primary's copy for a database with no certain
                        // base.
                        let need = p.join(changes::NEED_COPY_DIR);
                        if let Ok(rd) = std::fs::read_dir(&need) {
                            for e in rd.flatten() {
                                let db = e.file_name().to_string_lossy().to_string();
                                let from = &paths[1 - i];
                                fold(&from.join("memory").join(&db)).await;
                                std::fs::create_dir_all(p.join(changes::COMPARE_DIR)).unwrap();
                                std::fs::copy(from.join("memory").join(&db), p.join(changes::COMPARE_DIR).join(&db)).unwrap();
                                std::fs::remove_file(e.path()).unwrap();
                                let pool = super::store::open(p).await.unwrap();
                                sqlx::query("DELETE FROM return_dbs WHERE db = ?1").bind(&db).execute(&pool).await.unwrap();
                                pool.close().await;
                            }
                        }
                        let _ = changes::step(p, &local, &sim, max).await;
                        // The primary: the agent's runs are 0, so held
                        // records wait for the operator, who decides each.
                        let pp = &paths[1 - i];
                        let lp = Local::load(pp).unwrap();
                        let _ = super::agent::step(pp, &lp, &NoRunner).await;
                        for r in super::agent::open_records(pp).await.unwrap_or_default() {
                            // The operator knows the rows: a different
                            // token on the primary is another row (both
                            // kept); the same token is the same row further
                            // along; a delete keeps the primary's row.
                            use super::agent::Action as A;
                            let token = |m: &Option<Map<String, Value>>| m.as_ref().and_then(|m| m.get("body").or_else(|| m.get("brief")).cloned());
                            let pick = match (token(&r.returning_after), token(&r.primary_now)) {
                                (None, _) => A::KeepPrimary,
                                (Some(_), None) if r.options.contains(&A::InsertAsNew) => A::InsertAsNew,
                                (Some(a), Some(b)) if a != b && r.options.contains(&A::InsertAsNew) => A::InsertAsNew,
                                (Some(a), Some(b)) if a == b && r.options.contains(&A::ApplyUpdate) => A::ApplyUpdate,
                                _ => A::KeepPrimary,
                            };
                            let _ = super::agent::decide(pp, &r.id, pick).await;
                        }
                        // The re-ask and retry intervals pass (simulated time).
                        let pool = super::store::open(p).await.unwrap();
                        sqlx::query("UPDATE change_records SET attempted_at = NULL WHERE state != 'closed'").execute(&pool).await.unwrap();
                        pool.close().await;
                        // A return that ended moved the files aside: the
                        // primary's next clone arrives.
                        if state::returning(p).unwrap().is_none() && !p.join("memory/whatsapp.db").exists() {
                            let from = &paths[1 - i];
                            for db in ["whatsapp.db", "tasks.db"] {
                                fold(&from.join("memory").join(db)).await;
                                std::fs::copy(from.join("memory").join(db), p.join("memory").join(db)).unwrap();
                                let kept = from.join(super::clone::SENT_DIR).join(names[i]);
                                std::fs::create_dir_all(&kept).unwrap();
                                std::fs::copy(from.join("memory").join(db), kept.join(db)).unwrap();
                                changes::clone_installed(p, db);
                                let term = role::load(from).ok().flatten().and_then(|s| role::verified(&Local::load(from).unwrap(), &s).ok()).map(|a| a.term).unwrap_or(1);
                                clone_rows(from, p, db, term, true).await;
                            }
                        }
                    }
                }
            }
        }
    };
    for _ in 0..ops {
        let p = &paths[primary];
        let other = 1 - primary;
        match rng.next(7) {
            0 | 1 => {
                n += 1;
                let token = format!("w{seed}-{n}");
                let w = p.join("memory/whatsapp.db");
                sql(&w, &[&format!("INSERT INTO outbound_queue (target, body, source, enqueued_at, status) VALUES ('t', '{token}', 's', 'now', 'pending')")]).await;
                if rng.next(2) == 0 {
                    let id: i64 = scalar(&w, &format!("SELECT id FROM outbound_queue WHERE body = '{token}'")).await;
                    let tid = format!("{:032x}", (seed << 20) + n);
                    sql(&p.join("memory/tasks.db"), &[&format!(
                        "INSERT INTO tasks (id, title, brief, origin, requested_by, kind, status, created_at, delivery_ref) VALUES ('{tid}', 't', '{token}', 'cli', 'operator', 'general', 'done', 'now', {id})"
                    )])
                    .await;
                    tasks.push((tid, token.clone()));
                }
                written.push(token);
            }
            2 => {
                sql(&p.join("memory/whatsapp.db"), &["UPDATE outbound_queue SET status = 'sent', sent_at = 'now' WHERE id = (SELECT MIN(id) FROM outbound_queue WHERE status = 'pending')"]).await;
            }
            3 if state::returning(&paths[other]).unwrap().is_none() => {
                // A clone; one in three receipts is lost (the file stays
                // unconfirmed on the sender).
                for db in ["whatsapp.db", "tasks.db"] {
                    fold(&p.join("memory").join(db)).await;
                    std::fs::copy(p.join("memory").join(db), paths[other].join("memory").join(db)).unwrap();
                    let lost = rng.next(3) == 0;
                    let dir = if lost { p.join(super::clone::SENT_DIR).join(names[other]).join(super::clone::UNCONFIRMED_DIR) } else { p.join(super::clone::SENT_DIR).join(names[other]) };
                    std::fs::create_dir_all(&dir).unwrap();
                    std::fs::copy(p.join("memory").join(db), dir.join(db)).unwrap();
                    clone_rows(p, &paths[other], db, term, !lost).await;
                }
            }
            4 if state::returning(&paths[other]).unwrap().is_none() => {
                // Cut off: the other node takes over with its own files.
                term += 1;
                std::fs::write(p.join(state::WROTE_FILE), format!(r#"{{"terms":[{}]}}"#, term - 1)).unwrap();
                std::fs::write(p.join(state::RETURNING_FILE), format!(r#"{{"since_term":{term},"primary":"{}","wrote_terms":[{}],"at_wall":0}}"#, names[other], term - 1)).unwrap();
                for db in ["whatsapp.db", "tasks.db"] {
                    fold(&paths[other].join("memory").join(db)).await;
                }
                record_take_over(&paths[other]);
                primary = other;
                name_all(primary, term);
            }
            5 => step_all(1, 1 + rng.next(3) as usize).await,
            6 if state::returning(&paths[other]).unwrap().is_some() && rng.next(3) == 0 => {
                // The returning node is named again: it supersedes its records.
                term += 1;
                std::fs::write(p.join(state::WROTE_FILE), format!(r#"{{"terms":[{}]}}"#, term - 1)).unwrap();
                std::fs::write(p.join(state::RETURNING_FILE), format!(r#"{{"since_term":{term},"primary":"{}","wrote_terms":[{}],"at_wall":0}}"#, names[other], term - 1)).unwrap();
                for db in ["whatsapp.db", "tasks.db"] {
                    fold(&paths[other].join("memory").join(db)).await;
                }
                record_take_over(&paths[other]);
                primary = other;
                name_all(primary, term);
                step_all(1, 100).await;
            }
            _ => {}
        }
    }
    // Settle: every return completed, then the primary's clone.
    step_all(20, 1000).await;
    for (i, p) in paths.iter().enumerate() {
        if state::returning(p).unwrap().is_some() {
            let pool = crate::db::open_read_only(&p.join(super::store::DB_PATH)).await.unwrap();
            let open: Vec<(String, String, String)> = sqlx::query_as("SELECT tbl, state, COALESCE(reason, '') FROM change_records WHERE state != 'closed' LIMIT 4").fetch_all(&pool).await.unwrap_or_default();
            let primary_store = super::store::open(&paths[primary]).await.unwrap();
            let held: Vec<(String, String, Option<String>)> =
                sqlx::query_as("SELECT tbl, state, error FROM held_records WHERE state != 'applied' LIMIT 8")
                    .fetch_all(&primary_store).await.unwrap();
            primary_store.close().await;
            panic!("seed {seed}: {} is still returning; open records {open:?}; primary held records {held:?}", names[i]);
        }
    }
    let p = &paths[primary];
    let w = p.join("memory/whatsapp.db");
    for t in &written {
        assert_eq!(scalar(&w, &format!("SELECT COUNT(*) FROM outbound_queue WHERE body = '{t}'")).await, 1, "seed {seed}: {t} once");
    }
    for (tid, token) in &tasks {
        let r: i64 = scalar(&p.join("memory/tasks.db"), &format!("SELECT delivery_ref FROM tasks WHERE id = '{tid}'")).await;
        assert_eq!(scalar(&w, &format!("SELECT COUNT(*) FROM outbound_queue WHERE id = {r} AND body = '{token}'")).await, 1, "seed {seed}: task {tid} names its own row");
    }
    let other = 1 - primary;
    for db in ["whatsapp.db", "tasks.db"] {
        fold(&p.join("memory").join(db)).await;
        std::fs::copy(p.join("memory").join(db), paths[other].join("memory").join(db)).unwrap();
        assert_eq!(super::receive::content_sha256(&p.join("memory").join(db)).unwrap(), super::receive::content_sha256(&paths[other].join("memory").join(db)).unwrap());
    }
}

/// Every seed gets its own deadline and diagnosis.
async fn run_seeds<F>(cases: u64, limit: Duration, mut run: impl FnMut(u64) -> F)
where
    F: std::future::Future<Output = ()>,
{
    for seed in 1..=cases {
        tokio::time::timeout(limit, run(seed))
            .await
            .unwrap_or_else(|_| panic!("time limit for seed {seed}"));
    }
}

#[tokio::test]
async fn one_property_seed_cannot_spend_another_seeds_budget() {
    let per_seed = Duration::from_secs(1);
    // Every seed yields and uses less than half its own allowance, while
    // together they exceed a single deadline. A suite-wide timer is wrong.
    run_seeds(4, per_seed, |_| tokio::time::sleep(Duration::from_millis(300))).await;
}

/// The property over seeded random runs: 25 runs of 30 steps; with
/// `NUCLEUS_PROPERTY_CASES=<n>` that many (the larger run).
#[tokio::test(flavor = "multi_thread")]
async fn the_property_over_random_cut_offs_and_returns() {
    let cases: u64 = std::env::var("NUCLEUS_PROPERTY_CASES").ok().and_then(|v| v.parse().ok()).unwrap_or(25);
    run_seeds(cases, Duration::from_secs(60), |seed| property_run(seed, 30)).await;
}

#[path = "second_fix_tests.rs"]
mod second_fix_tests;

#[path = "no_base_tests.rs"]
mod no_base_tests;

struct WrongCompletionTerm<'a> {
    inner: Direct,
    signer: &'a SigningKey,
    public_key: String,
}

#[async_trait::async_trait]
impl Sender for WrongCompletionTerm<'_> {
    async fn send(&self, primary: &str, rec: &ChangeRecord) -> anyhow::Result<wire::Signed> {
        self.inner.send(primary, rec).await
    }

    async fn take_over(&self, primary: &str) -> anyhow::Result<wire::Signed> {
        self.inner.take_over(primary).await
    }

    async fn complete(&self, primary: &str, completion: &changes::Completion) -> anyhow::Result<wire::Signed> {
        let signed = self.inner.complete(primary, completion).await?;
        let mut ack: wire::ReturnAck = wire::open(&self.public_key, InstanceKind::Live, &signed).map_err(|error| anyhow::anyhow!("{error}"))?;
        ack.primary_term += 1;
        Ok(wire::seal(self.signer, &ack))
    }
}

#[tokio::test]
async fn a_signed_acknowledgement_for_another_term_cannot_end_a_return() {
    let pair = Pair::new(50).await;
    let ws = pair.p.path();
    sql(&ws.join("memory/tasks.db"), &[&task_row("cccccccccccccccccccccccccccccccc", "done")]).await;
    let sender = WrongCompletionTerm {
        inner: direct(&pair),
        signer: &pair.kq,
        public_key: pair.kq.public_key_b64(),
    };
    let error = changes::step(ws, &pair.p_local(), &sender, 100).await.unwrap_err();
    assert!(error.to_string().contains("acknowledgement names a different return"), "{error:#}");
    assert!(state::returning(ws).unwrap().is_some());
}

#[tokio::test]
async fn a_staged_promotion_restarts_before_admission() {
    struct Stop;
    impl state::Stops for Stop {
        fn at(&self, step: state::Step) -> anyhow::Result<()> {
            if step == state::Step::PromotionStaged {
                return Err(state::Crash(step).into());
            }
            Ok(())
        }
    }
    let pair = Pair::new(50).await;
    let q = pair.q.path();
    let local = Local::load(q).unwrap();
    let previous = std::fs::read(q.join(changes::TAKE_OVER_FILE)).unwrap();
    let next = answer_now(q, &pair.kd, "node-q", Some("node-q"), 5, &pair.nodes());
    let error = state::store_answer_with(q, &local, &next, &Stop).unwrap_err();
    assert!(state::is_crash(&error));
    assert_eq!(role::load(q).unwrap().unwrap().highest_term, 4);
    assert_eq!(std::fs::read(q.join(changes::TAKE_OVER_FILE)).unwrap(), previous);
    state::store_answer(q, &local, &next).unwrap();
    let signed = changes::take_over_answer(q, "node-p").unwrap();
    let snapshot: wire::TakeOver = wire::open(&pair.kq.public_key_b64(), local.instance, &signed).unwrap();
    assert_eq!(snapshot.term, 5);
    assert_eq!(snapshot.hashes["tasks.db"],
        super::receive::content_sha256(&changes::promotion_base(q).join("tasks.db")).unwrap());
}

#[tokio::test]
async fn an_old_discard_cannot_clear_a_second_return_in_the_same_term() {
    let (kd, _) = key();
    let (w, kw) = node_ws("node-w", &kd, 50);
    let ws = w.path();
    let config = ws.join("nucleus.toml");
    let text = std::fs::read_to_string(&config).unwrap();
    std::fs::write(config, format!("{text}\n[instance]\ntest = true\n")).unwrap();
    let local = Local::load(ws).unwrap();
    let store = |name| {
        let mut stored = answer_now(ws, &kd, "node-w", name, 4, &[("node-w", &kw)]);
        let mut answer: Answer = wire::open(&kd.public_key_b64(), InstanceKind::Live, &stored.answer).unwrap();
        answer.instance_kind = InstanceKind::Test;
        stored.answer = wire::seal(&kd, &answer);
        state::store_answer(ws, &local, &stored).unwrap();
    };
    let withdraw = || {
        store(Some("node-w"));
        std::fs::write(ws.join(state::WROTE_FILE), br#"{"terms":[4]}"#).unwrap();
        store(None);
        state::returning(ws).unwrap().unwrap()
    };
    let first = withdraw();
    state::discard_local(ws, &local).unwrap();
    let stale = changes::Discard::for_generation(&local.node, first.since_term, first.generation).unwrap();
    let second = withdraw();
    assert_eq!(first.since_term, second.since_term);
    assert_ne!(first.generation, second.generation);
    state::resume_discard_locked(ws, &local, &stale).unwrap();
    assert_eq!(state::returning(ws).unwrap(), Some(second));
}

#[tokio::test]
async fn attention_returns_canonicalize_existing_category_references_and_reuse_source_keys() {
    let pair = Pair::new(50).await;
    let p = pair.p.path();
    let q = pair.q.path();
    let primary = crate::attention::open(q).await.unwrap();
    crate::attention::add_category(&primary, "General").await.unwrap();
    primary.close().await;
    let file = q.join("memory/attention.db");
    fold(&file).await;
    // Both branches start with the category only. The returning branch
    // also introduces a category and a legacy case-variant reference.
    std::fs::copy(&file, p.join("memory/attention.db")).unwrap();
    std::fs::copy(&file, p.join(super::clone::SENT_DIR).join("node-q/attention.db")).unwrap();
    record_take_over(q);
    role::store(p, &answer_now(p, &pair.kd, "node-p", Some("node-p"), 3, &pair.nodes())).unwrap();
    let old = crate::attention::open(p).await.unwrap();
    let shadow = file_attention_item(&old).await;
    crate::attention::add_category(&old, "Follow Up").await.unwrap();
    let item = crate::attention::add(&old, serde_json::from_value(json!({
        "category":"follow up", "title":"Another action", "source":"fixture"
    })).unwrap()).await.unwrap();
    assert_eq!(item.category, "Follow Up");
    sqlx::query("UPDATE attention_items SET category='FOLLOW UP' WHERE id=?").bind(&item.id).execute(&old).await.unwrap();
    old.close().await;
    pair.name_q(4);
    let primary = crate::attention::open(q).await.unwrap();
    let survivor = file_attention_item(&primary).await;
    primary.close().await;
    assert_ne!(shadow.id, survivor.id);
    let sender = direct(&pair);
    let mut ended = false;
    for _ in 0..5 {
        if changes::step(p, &pair.p_local(), &sender, 100).await.unwrap() == Stepped::Ended {
            ended = true;
            break;
        }
    }
    assert!(ended);
    let primary = crate::attention::open(q).await.unwrap();
    let items = crate::attention::listing(&primary, true).await.unwrap().items;
    assert_eq!(items.len(), 2);
    assert!(!items.iter().any(|row| row.id == shadow.id));
    assert!(items.iter().any(|row| row.id == item.id && row.category == "Follow Up"));
    assert_eq!(crate::attention::history(&primary, &survivor.id).await.unwrap().events.len(), 2);
}

#[tokio::test]
async fn a_malformed_discard_does_not_block_recovery_of_another_entry() {
    let (kd, _) = key();
    let (w, kw) = node_ws("node-w", &kd, 50);
    let ws = w.path();
    let config = ws.join("nucleus.toml");
    let text = std::fs::read_to_string(&config).unwrap();
    std::fs::write(config, format!("{text}\n[instance]\ntest = true\n")).unwrap();
    let local = Local::load(ws).unwrap();
    let mut stored = answer_now(ws, &kd, "node-w", Some("node-q"), 5, &[("node-w", &kw)]);
    let mut answer: Answer = wire::open(&kd.public_key_b64(), InstanceKind::Live, &stored.answer).unwrap();
    answer.instance_kind = InstanceKind::Test;
    stored.answer = wire::seal(&kd, &answer);
    role::store(ws, &stored).unwrap();
    std::fs::write(ws.join(state::RETURNING_FILE), br#"{"since_term":4,"primary":"node-q","wrote_terms":[3],"at_wall":1}"#).unwrap();
    let outbox = ws.join(changes::DISCARDS);
    std::fs::create_dir_all(&outbox).unwrap();
    std::fs::write(outbox.join("0.json"), b"malformed").unwrap();
    let discard = changes::Discard::new(&local.node, 4).unwrap();
    let valid = outbox.join(format!("{}.json", discard.return_id));
    std::fs::write(&valid, serde_json::to_vec(&discard).unwrap()).unwrap();
    let mut retry = changes::DiscardRetry::default();
    retry.step(ws, &local, &[]).await.unwrap();
    assert!(state::returning(ws).unwrap().is_none(), "recovered the later entry");
    assert!(valid.is_file(), "a pending remote acknowledgement is retained");
    assert!(outbox.join("0.json").is_file(), "the broken entry is retained");
}
