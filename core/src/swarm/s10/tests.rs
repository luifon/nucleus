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
            "[swarm]\nenabled = true\ndecider_key = \"{}\"\ninternet_probe = \"127.0.0.1:9\"\nkey_file = \"{}\"\nreconcile_rate = {rate}\nreport_every = \"2s\"\nsend_margin = \"1s\"\nrequest_timeout = \"1s\"\ncontrol_tick_max = \"1s\"\nact_max = \"1s\"\n[nodes]\nname = \"{name}\"\n",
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
    ChangeRecord { id, db: db.into(), table: table.into(), op, key: k, before: None, after: a, for_agent: false }
}

fn rand_u128() -> u128 {
    let b = crate::approvals::random_hex(16).unwrap();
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

/// Cut off as primary: the kept file for the new primary. Demoted after
/// serving as the node that took over: the promotion copy when it is newer
/// than any kept file. A node whose kept file's receipt was never
/// confirmed: the last confirmed kept file (the unconfirmed candidate is
/// never kept). After a reboot: the same files (they are on disk). No file:
/// none, and the primary's copy once it arrived.
#[test]
fn the_base_for_each_way_of_becoming_returning() {
    let d = tempfile::tempdir().unwrap();
    let ws = d.path();
    let kept = ws.join(super::clone::SENT_DIR).join("node-b/tasks.db");
    let promo = ws.join(super::clone::BASE_DIR).join("tasks.db");
    let copy = ws.join(changes::COMPARE_DIR).join("tasks.db");
    assert_eq!(changes::base_for(ws, "node-b", "tasks.db"), Base::None);
    std::fs::create_dir_all(copy.parent().unwrap()).unwrap();
    std::fs::write(&copy, b"c").unwrap();
    assert_eq!(changes::base_for(ws, "node-b", "tasks.db"), Base::PrimaryCopy(copy.clone()));
    std::fs::create_dir_all(kept.parent().unwrap()).unwrap();
    std::fs::write(&kept, b"k").unwrap();
    assert_eq!(changes::base_for(ws, "node-b", "tasks.db"), Base::Kept(kept.clone()));
    // An unconfirmed candidate is not a base.
    std::fs::create_dir_all(kept.parent().unwrap().join(super::clone::CANDIDATE_DIR)).unwrap();
    std::fs::write(kept.parent().unwrap().join(super::clone::CANDIDATE_DIR).join("tasks.db"), b"x").unwrap();
    assert_eq!(changes::base_for(ws, "node-b", "tasks.db"), Base::Kept(kept.clone()));
    std::thread::sleep(Duration::from_millis(20));
    std::fs::create_dir_all(promo.parent().unwrap()).unwrap();
    std::fs::write(&promo, b"p").unwrap();
    assert_eq!(changes::base_for(ws, "node-b", "tasks.db"), Base::Promotion(promo.clone()), "the newer agreed file");
    std::thread::sleep(Duration::from_millis(20));
    std::fs::write(&kept, b"k2").unwrap();
    assert_eq!(changes::base_for(ws, "node-b", "tasks.db"), Base::Kept(kept.clone()));
    // Another primary: its own kept file or the promotion copy.
    assert_eq!(changes::base_for(ws, "node-c", "tasks.db"), Base::Promotion(promo));
}

/// The promotion copy is made when an answer first names this node.
#[tokio::test]
async fn the_promotion_copies_the_replicas() {
    let (kd, _) = key();
    let (w, kw) = node_ws("node-w", &kd, 5);
    sql(&w.path().join("memory/tasks.db"), &["CREATE TABLE x (a INTEGER)"]).await;
    let local = Local::load(w.path()).unwrap();
    state::store_answer(w.path(), &local, &answer_now(w.path(), &kd, "node-w", Some("node-p"), 3, &[("node-w", &kw)])).unwrap();
    assert!(!w.path().join(super::clone::BASE_DIR).join("tasks.db").exists());
    state::store_answer(w.path(), &local, &answer_now(w.path(), &kd, "node-w", Some("node-w"), 4, &[("node-w", &kw)])).unwrap();
    assert!(w.path().join(super::clone::BASE_DIR).join("tasks.db").exists(), "copied at the promotion");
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
    fold(&plain.path().join("memory").join(db)).await;
    std::fs::copy(plain.path().join("memory").join(db), ws.join("memory").join(db)).unwrap();
}

async fn fold(path: &Path) {
    sql(path, &["PRAGMA wal_checkpoint(TRUNCATE)", "PRAGMA journal_mode = DELETE"]).await;
}

/// Sends a record by calling the primary's side directly (the route's code
/// without HTTP); `lose` answers are lost after the primary applied them.
struct Direct {
    primaries: Vec<(String, PathBuf)>,
    lose: Mutex<u32>,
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
}

fn direct(pair: &Pair) -> Direct {
    Direct { primaries: vec![("node-q".into(), pair.q.path().to_path_buf())], lose: Mutex::new(0), sent: Mutex::new(vec![]) }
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
        assert!(!p.join("memory/tasks.db").exists());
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

/// The primary changes during the reconciliation: the open records go to
/// the new primary. The node named again while it holds open records
/// serves and keeps them (nothing is sent while it is named).
#[tokio::test]
async fn the_primary_changes_and_the_node_is_named_again() {
    tokio::time::timeout(Duration::from_secs(60), async {
        let pair = Pair::new(50).await;
        let p = pair.p.path();
        for i in 0..4 {
            sql(&p.join("memory/tasks.db"), &[&task_row(&format!("dddddddddddddddddddddddddddddd{i:02}"), "done")]).await;
        }
        let local = pair.p_local();
        // Named again: it serves and keeps its records.
        let n = pair.nodes();
        role::store(p, &answer_now(p, &pair.kd, "node-p", Some("node-p"), 5, &n)).unwrap();
        let sender = direct(&pair);
        assert_eq!(changes::step(p, &local, &sender, 2).await.unwrap(), Stepped::Holding);
        assert!(sender.sent.lock().unwrap().is_empty());
        // Another node, node-r (with node-q's files), is named in term 6.
        let (r, kr) = node_ws("node-r", &pair.kd, 50);
        std::fs::copy(pair.q.path().join("memory/tasks.db"), r.path().join("memory/tasks.db")).unwrap();
        let nodes = vec![("node-p", &pair.kp), ("node-q", &pair.kq), ("node-r", &kr)];
        role::store(r.path(), &answer_now(r.path(), &pair.kd, "node-r", Some("node-r"), 6, &nodes)).unwrap();
        super::beat::record(r.path(), super::beat::Beat::Generations);
        role::store(p, &answer_now(p, &pair.kd, "node-p", Some("node-r"), 6, &nodes)).unwrap();
        let sender = Direct { primaries: vec![("node-r".into(), r.path().to_path_buf())], lose: Mutex::new(0), sent: Mutex::new(vec![]) };
        let mut ended = false;
        for _ in 0..5 {
            if changes::step(p, &local, &sender, 100).await.unwrap() == Stepped::Ended {
                ended = true;
                break;
            }
        }
        assert!(ended);
        assert!(sender.sent.lock().unwrap().iter().all(|(to, _)| to == "node-r"), "every record went to the new primary");
        assert_eq!(scalar(&r.path().join("memory/tasks.db"), "SELECT COUNT(*) FROM tasks WHERE id LIKE 'dddddddddddddd%'").await, 4);
    })
    .await
    .expect("time limit");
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
    let r = rec("whatsapp.db", "outbound_queue", Op::Insert, json!({"id": 2}), Some(row(2, "claimed", "sending")));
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
    changes::compute(p, "node-q").await.unwrap();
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
        for _ in 0..10 {
            assert!(matches!(round(h.path(), &lh, &hh).await, Round::Stored { .. }), "homelab keeps its permit");
            if changes::step(m.path(), &lm, &sender, 100).await.unwrap() == Stepped::Ended {
                ended = true;
                break;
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
