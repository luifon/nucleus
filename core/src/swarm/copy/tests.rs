//! Rule A (operator decision of 2026-11-23): the record, the copy check,
//! genesis, the upgrade migration and the install guard.
use std::path::Path;

use swarm_proto::clock::{Clock, SystemClock};
use swarm_proto::keys::SigningKey;
use swarm_proto::wire::{self, Answer, Check, CloneInfo, CopyState, InstanceKind, NodeKey, NodeState, Observation, Report, SelfCheck, TakeOverDatabase};

use super::*;
use crate::swarm::role::StoredAnswer;

fn key() -> SigningKey {
    SigningKey::from_pkcs8(&SigningKey::generate().unwrap()).unwrap()
}

struct Node {
    ws: tempfile::TempDir,
    key: SigningKey,
}

fn node(name: &str, kd: &SigningKey, enabled: bool) -> Node {
    let d = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(d.path().join("memory/swarm")).unwrap();
    let key_file = d.path().join("report.key");
    SigningKey::create_file(&key_file).unwrap();
    let k = SigningKey::load(&key_file).unwrap();
    std::fs::write(
        d.path().join("nucleus.toml"),
        format!(
            "[swarm]\nenabled = {enabled}\ndecider_key = \"{}\"\ninternet_probe = \"127.0.0.1:9\"\nkey_file = \"{}\"\n[nodes]\nname = \"{name}\"\n",
            kd.public_key_b64(),
            key_file.display()
        ),
    )
    .unwrap();
    Node { ws: d, key: k }
}

fn report(name: &str, seq: u64, working: bool, copy: Option<CopyState>) -> Report {
    Report {
        operator: Default::default(),
        node: name.into(),
        instance_kind: InstanceKind::Live,
        seq,
        sent_at_wall: 1,
        self_check: SelfCheck { internet: Check::Ok, disk: Check::Ok, jobs: Check::Ok, ticks: Check::NotChecked, whatsapp: Check::NotChecked },
        state: NodeState { working, may_be_primary: true, why: vec![], copy },
        term_seen: 0,
        list_version: None,
        clone: CloneInfo::default(),
        want_validity_ms: None,
        reconciling: None,
        broker_nonce: None,
    }
}

fn store(ws: &Path, kd: &SigningKey, to: &str, primary: Option<&str>, term: u64, nodes: &[(&str, &SigningKey)], obs: Vec<Report>) {
    let clock = SystemClock;
    let a = Answer {
        observations: obs.into_iter().map(|report| Observation { report, received_wall: 0, problems: vec![], down_since_wall: None, return_since_wall: None }).collect(),
        history: vec![],
        push_receipts: vec![],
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
    let s = StoredAnswer {
        format: role::ANSWER_FORMAT,
        answer: wire::seal(kd, &a),
        sent_at_boot_ms: clock.now().as_millis() as u64,
        boot_id: clock.boot_id().unwrap(),
        sent_at_wall: clock.wall_ms(),
        received_at_wall: clock.wall_ms(),
        highest_term: term,
        named_since_boot_ms: None,
        named_term: (primary == Some(to)).then_some(term),
    };
    role::store(ws, &s).unwrap();
}

fn local(ws: &Path) -> Local {
    Local::load(ws).unwrap()
}

fn shared_db(ws: &Path, db: &str) {
    let c = rusqlite::Connection::open(ws.join("memory").join(db)).unwrap();
    c.execute_batch("CREATE TABLE IF NOT EXISTS t (a INTEGER)").unwrap();
}

async fn received(ws: &Path, peer: &str, dbs: &[&str]) {
    for db in dbs {
        crate::swarm::store::record(ws, peer, db, "received", 3, Some("x")).await.unwrap();
    }
}

fn all_dbs() -> Vec<&'static str> {
    crate::swarm::shared::shared_names().collect()
}

/// The primary's signed manifest, from a fixed set of absent databases.
struct Manifest {
    key: SigningKey,
    node: String,
    to: String,
    term: u64,
    absent: Vec<&'static str>,
    calls: std::sync::Mutex<u32>,
}

#[async_trait::async_trait]
impl ManifestSource for Manifest {
    async fn take_over(&self, primary: &str) -> Result<wire::Signed> {
        *self.calls.lock().unwrap() += 1;
        assert_eq!(primary, self.node);
        let databases = crate::swarm::shared::shared_names()
            .map(|db| (db.to_string(), if self.absent.contains(&db) { TakeOverDatabase::Absent } else { TakeOverDatabase::Unknown }))
            .collect();
        Ok(wire::seal(&self.key, &wire::TakeOver { node: self.node.clone(), to: self.to.clone(), instance_kind: InstanceKind::Live, term: self.term, hashes: Default::default(), databases }))
    }
}

fn manifest(p: &Node, absent: Vec<&'static str>, term: u64) -> Manifest {
    Manifest { key: SigningKey::load(&p.ws.path().join("report.key")).unwrap(), node: "node-p".into(), to: "node-w".into(), term, absent, calls: Default::default() }
}

// ── (1) the record ──────────────────────────────────────────────────────

#[test]
fn a_record_counts_only_as_a_private_regular_file_of_this_node() {
    let kd = key();
    let w = node("node-w", &kd, true);
    let ws = w.ws.path();
    assert_eq!(state(ws, "node-w"), State::Missing);
    let rec = CopyRecord { format: 1, node: "node-w".into(), kind: Kind::Genesis, from: None, term: None, at_wall: 1, dbs: vec![], evidence: None };
    write_new(ws, &rec).unwrap();
    use std::os::unix::fs::PermissionsExt;
    assert_eq!(std::fs::metadata(ws.join(COPY_FILE)).unwrap().permissions().mode() & 0o777, 0o600);
    assert!(state(ws, "node-w").eligible());
    assert!(matches!(state(ws, "node-x"), State::Unreadable(_)), "another node's record does not count");
    assert!(write_new(ws, &rec).is_err(), "never overwritten");
    std::fs::set_permissions(ws.join(COPY_FILE), std::fs::Permissions::from_mode(0o644)).unwrap();
    assert!(matches!(state(ws, "node-w"), State::Unreadable(w) if w.contains("644")));
    std::fs::set_permissions(ws.join(COPY_FILE), std::fs::Permissions::from_mode(0o600)).unwrap();
    std::fs::write(ws.join(COPY_FILE), b"{\"format\":1,\"node\":\"node-w\",\"kind\":\"genesis\",\"extra\":1}").unwrap();
    assert!(matches!(state(ws, "node-w"), State::Unreadable(_)), "a hand-written file is not a record");
    std::fs::remove_file(ws.join(COPY_FILE)).unwrap();
    std::os::unix::fs::symlink("/etc/hostname", ws.join(COPY_FILE)).unwrap();
    assert!(matches!(state(ws, "node-w"), State::Unreadable(_)), "a link does not count");
}

#[test]
fn a_node_without_a_record_reports_not_working_with_copy_missing() {
    let mut s = NodeState { working: true, may_be_primary: true, why: vec![], copy: None };
    apply(&mut s, &State::Missing);
    assert!(!s.working && s.copy == Some(CopyState::Missing) && s.why.is_empty(), "no new reason: an older decider would refuse it");
    let mut s = NodeState { working: true, may_be_primary: true, why: vec![], copy: None };
    apply(&mut s, &State::Unreadable("x".into()));
    assert!(!s.working && s.copy_missing());
    let mut s = NodeState { working: true, may_be_primary: true, why: vec![], copy: None };
    apply(&mut s, &State::Confirmed(CopyRecord { format: 1, node: "n".into(), kind: Kind::Clone, from: None, term: None, at_wall: 0, dbs: vec![], evidence: None }));
    assert!(s.working && s.copy == Some(CopyState::Confirmed));
    // The field is absent on the wire when unset and read as None from an
    // older build's report.
    let j = serde_json::to_value(NodeState { working: true, may_be_primary: true, why: vec![], copy: None }).unwrap();
    assert!(j.get("copy").is_none());
    let old: NodeState = serde_json::from_str(r#"{"working":true,"may_be_primary":true,"why":[]}"#).unwrap();
    assert_eq!(old.copy, None);
}

// ── the copy check ──────────────────────────────────────────────────────

#[tokio::test]
async fn the_copy_check_records_once_every_database_of_the_primary_was_received() {
    let kd = key();
    let (p, w) = (node("node-p", &kd, true), node("node-w", &kd, true));
    let nodes = [("node-p", &p.key), ("node-w", &w.key)];
    store(w.ws.path(), &kd, "node-w", Some("node-p"), 5, &nodes, vec![]);
    let l = local(w.ws.path());
    let src = manifest(&p, vec![], 5);
    // Nothing received: no fetch, no record.
    assert!(matches!(check(w.ws.path(), &l, &src, true).await.unwrap(), Checked::Incomplete { .. }));
    assert_eq!(*src.calls.lock().unwrap(), 0);
    // A part received: the manifest is asked (it names nothing absent).
    let dbs = all_dbs();
    received(w.ws.path(), "node-p", &dbs[..3]).await;
    match check(w.ws.path(), &l, &src, true).await.unwrap() {
        Checked::Incomplete { primary, missing } => assert!(primary == "node-p" && missing.len() == dbs.len() - 3),
        other => panic!("{other:?}"),
    }
    assert!(!state(w.ws.path(), "node-w").eligible());
    // Received from another node: does not count.
    received(w.ws.path(), "node-x", &dbs).await;
    assert!(matches!(check(w.ws.path(), &l, &src, false).await.unwrap(), Checked::Incomplete { .. }));
    // Every one: the record, without a fetch.
    let calls = *src.calls.lock().unwrap();
    received(w.ws.path(), "node-p", &dbs).await;
    assert_eq!(check(w.ws.path(), &l, &src, true).await.unwrap(), Checked::Confirmed { written: true });
    assert_eq!(*src.calls.lock().unwrap(), calls);
    match state(w.ws.path(), "node-w") {
        State::Confirmed(r) => assert!(r.kind == Kind::Clone && r.from.as_deref() == Some("node-p") && r.term == Some(5)),
        other => panic!("{other:?}"),
    }
    assert_eq!(check(w.ws.path(), &l, &src, true).await.unwrap(), Checked::Confirmed { written: false });
}

#[tokio::test]
async fn databases_the_primary_does_not_hold_are_not_required_by_its_signed_manifest() {
    let kd = key();
    let (p, w) = (node("node-p", &kd, true), node("node-w", &kd, true));
    let nodes = [("node-p", &p.key), ("node-w", &w.key)];
    store(w.ws.path(), &kd, "node-w", Some("node-p"), 5, &nodes, vec![]);
    let l = local(w.ws.path());
    let dbs = all_dbs();
    let (have, absent) = dbs.split_at(dbs.len() - 3);
    received(w.ws.path(), "node-p", have).await;
    // Without a fetch allowed: incomplete.
    assert!(matches!(check(w.ws.path(), &l, &manifest(&p, absent.to_vec(), 5), false).await.unwrap(), Checked::Incomplete { .. }));
    // A manifest of another term does not count.
    assert!(check(w.ws.path(), &l, &manifest(&p, absent.to_vec(), 4), true).await.is_err());
    // A manifest signed by another key does not count.
    let mut forged = manifest(&p, absent.to_vec(), 5);
    forged.key = key();
    assert!(check(w.ws.path(), &l, &forged, true).await.is_err());
    assert!(!state(w.ws.path(), "node-w").eligible());
    // A database the manifest holds but this node never received: incomplete.
    assert!(matches!(check(w.ws.path(), &l, &manifest(&p, absent[..2].to_vec(), 5), true).await.unwrap(), Checked::Incomplete { missing, .. } if missing.len() == 1));
    assert_eq!(check(w.ws.path(), &l, &manifest(&p, absent.to_vec(), 5), true).await.unwrap(), Checked::Confirmed { written: true });
}

#[tokio::test]
async fn the_copy_check_writes_nothing_without_another_primary() {
    let kd = key();
    let (p, w) = (node("node-p", &kd, true), node("node-w", &kd, true));
    let nodes = [("node-p", &p.key), ("node-w", &w.key)];
    let l = local(w.ws.path());
    let src = manifest(&p, vec![], 5);
    assert_eq!(check(w.ws.path(), &l, &src, true).await.unwrap(), Checked::NoPrimary, "no answer");
    store(w.ws.path(), &kd, "node-w", None, 5, &nodes, vec![]);
    received(w.ws.path(), "node-p", &all_dbs()).await;
    assert_eq!(check(w.ws.path(), &l, &src, true).await.unwrap(), Checked::NoPrimary, "the answer names nobody");
    assert!(!state(w.ws.path(), "node-w").eligible());
}

// ── (2) genesis ─────────────────────────────────────────────────────────

#[test]
fn genesis_is_refused_twice() {
    let kd = key();
    let m = node("node-m", &kd, false);
    shared_db(m.ws.path(), "reminders.db");
    let l = local(m.ws.path());
    let rec = genesis(m.ws.path(), &l).unwrap();
    assert!(rec.kind == Kind::Genesis && rec.dbs == vec!["reminders.db".to_string()]);
    assert!(state(m.ws.path(), "node-m").eligible());
    let e = genesis(m.ws.path(), &l).unwrap_err().to_string();
    assert!(e.contains("already has a confirmed copy"), "{e}");
}

#[test]
fn genesis_is_refused_without_data_and_on_an_unreadable_record() {
    let kd = key();
    let m = node("node-m", &kd, false);
    let l = local(m.ws.path());
    assert!(genesis(m.ws.path(), &l).unwrap_err().to_string().contains("no shared database"));
    shared_db(m.ws.path(), "reminders.db");
    role::write_private(&m.ws.path().join(COPY_FILE), b"garbage").unwrap();
    assert!(genesis(m.ws.path(), &l).unwrap_err().to_string().contains("Remove that file yourself"));
}

#[test]
fn genesis_is_refused_on_a_second_node_known_from_the_deciders_answer() {
    let kd = key();
    let (a, b) = (node("node-a", &kd, true), node("node-b", &kd, true));
    let nodes = [("node-a", &a.key), ("node-b", &b.key)];
    shared_db(b.ws.path(), "reminders.db");
    let l = local(b.ws.path());
    // A reports a confirmed copy: refused.
    store(b.ws.path(), &kd, "node-b", None, 7, &nodes, vec![report("node-a", 9, false, Some(CopyState::Confirmed)), report("node-b", 9, false, Some(CopyState::Missing))]);
    let e = genesis(b.ws.path(), &l).unwrap_err().to_string();
    assert!(e.contains("node-a") && e.contains("refused"), "{e}");
    // A of an older build (no field): the decider treats it as eligible.
    store(b.ws.path(), &kd, "node-b", None, 7, &nodes, vec![report("node-a", 9, false, None)]);
    assert!(genesis(b.ws.path(), &l).is_err());
    // A real missing report allows genesis.
    store(b.ws.path(), &kd, "node-b", None, 7, &nodes, vec![report("node-a", 9, true, Some(CopyState::Missing))]);
    assert!(genesis(b.ws.path(), &l).is_ok());
    std::fs::remove_file(b.ws.path().join(COPY_FILE)).unwrap();
    store(b.ws.path(), &kd, "node-b", None, 7, &nodes, vec![report("node-a", 0, false, None)]);
    assert!(genesis(b.ws.path(), &l).unwrap_err().to_string().contains("no report confirms"));
}

#[test]
fn genesis_refuses_an_expired_answer() {
    let kd = key();
    let n = node("node-a", &kd, true);
    let ws = n.ws.path();
    shared_db(ws, "reminders.db");
    store(ws, &kd, "node-a", None, 1, &[("node-a", &n.key)], vec![]);
    let mut stored = role::load(ws).unwrap().unwrap();
    stored.sent_at_boot_ms = 0;
    let answer = role::verified(&local(ws), &stored).unwrap();
    let mut expired = answer;
    expired.validity_ms = 0;
    stored.answer = wire::seal(&kd, &expired);
    role::write_private(&ws.join(crate::swarm::ANSWER_FILE), &serde_json::to_vec(&stored).unwrap()).unwrap();
    assert!(genesis(ws, &local(ws)).unwrap_err().to_string().contains("expired"));
}

#[test]
fn mistaken_enablement_keeps_the_origin_serving_only_without_a_known_holder() {
    let kd = key();
    let a = node("node-a", &kd, true);
    let b = node("node-b", &kd, true);
    let ws = a.ws.path();
    let l = local(ws);
    shared_db(ws, "reminders.db");
    rusqlite::Connection::open(ws.join("memory/reminders.db")).unwrap().execute("INSERT INTO t VALUES (1)", []).unwrap();
    store(ws, &kd, "node-a", None, 0, &[("node-a", &a.key)], vec![]);
    let probe = crate::swarm::gate::Action {
        kind: crate::swarm::gate::ActionKind::StatusProbe,
        max: std::time::Duration::ZERO,
    };
    assert!(crate::swarm::gate::permit_with(ws, &l, &SystemClock, &probe).is_ok());
    assert!(crate::swarm::role::shared_writes_with(ws, &l).is_ok());

    let both = [("node-a", &a.key), ("node-b", &b.key)];
    for peer in [report("node-b", 9, false, Some(CopyState::Missing)), report("node-b", 0, false, None)] {
        store(ws, &kd, "node-a", None, 0, &both, vec![peer]);
        assert!(crate::swarm::gate::permit_with(ws, &l, &SystemClock, &probe).is_ok());
    }
    store(ws, &kd, "node-a", None, 1, &both, vec![]);
    assert!(crate::swarm::gate::permit_with(ws, &l, &SystemClock, &probe).is_err());
    std::fs::remove_file(ws.join(crate::swarm::ANSWER_FILE)).unwrap();
    assert!(crate::swarm::gate::permit_with(ws, &l, &SystemClock, &probe).is_err());
    store(ws, &kd, "node-a", Some("node-b"), 2, &both, vec![report("node-b", 9, true, Some(CopyState::Confirmed))]);
    assert!(crate::swarm::gate::permit_with(ws, &l, &SystemClock, &probe).is_err());
    assert!(crate::swarm::role::shared_writes_with(ws, &l).is_err());
    store(ws, &kd, "node-a", None, 0, &both, vec![report("node-b", 9, false, Some(CopyState::Missing))]);
    assert!(before_genesis(ws, &l, &SystemClock));
    let mut check = crate::instance::Report { test: false, actions: vec![], paths: vec![], states: vec![], warnings: vec![] };
    crate::instance::add_copy_state(&mut check, ws);
    assert!(!check.passes());
    assert!(check.render().contains(BEFORE_GENESIS));
    genesis(ws, &l).unwrap();
    assert!(!before_genesis(ws, &l, &SystemClock));
    assert!(crate::swarm::gate::permit_with(ws, &l, &SystemClock, &probe).is_ok(), "genesis does not leave a gap until the first nomination");
}

#[test]
fn genesis_needs_the_deciders_answer_while_the_swarm_is_on() {
    let kd = key();
    let on = node("node-a", &kd, true);
    shared_db(on.ws.path(), "reminders.db");
    let e = genesis(on.ws.path(), &local(on.ws.path())).unwrap_err().to_string();
    assert!(e.contains("no usable answer"), "{e}");
    // The second node of a real setup after A got genesis.
    let a = node("node-a", &kd, false);
    shared_db(a.ws.path(), "reminders.db");
    genesis(a.ws.path(), &local(a.ws.path())).unwrap();
}

// ── (3) the migration and the install guard ─────────────────────────────

#[test]
fn the_migration_records_a_copy_from_each_kind_of_role_history_once() {
    let kd = key();
    let cases: Vec<(&str, Box<dyn Fn(&Path, &SigningKey, &[(&str, &SigningKey)])>)> = vec![
        ("named primary", Box::new(|ws, kd, n| store(ws, kd, "node-a", Some("node-a"), 21, n, vec![]))),
        ("named earlier", Box::new(|ws, kd, n| {
            store(ws, kd, "node-a", Some("node-b"), 22, n, vec![]);
            let mut s = role::load(ws).unwrap().unwrap();
            s.named_term = Some(18);
            role::store(ws, &s).unwrap();
        })),
        ("promoted", Box::new(|ws, _, _| {
            crate::swarm::changes::save_promotion(ws, &crate::swarm::changes::promotion_manifest(ws, 14, &[])).unwrap();
        })),
        ("wrote", Box::new(|ws, _, _| std::fs::write(ws.join(crate::swarm::state::WROTE_FILE), br#"{"terms":[16]}"#).unwrap())),
    ];
    for (what, setup) in cases {
        let (a, b) = (node("node-a", &kd, true), node("node-b", &kd, true));
        let nodes = [("node-a", &a.key), ("node-b", &b.key)];
        setup(a.ws.path(), &kd, &nodes);
        let line = migrate(a.ws.path(), &local(a.ws.path())).unwrap().unwrap();
        assert!(line.contains("role history"), "{what}: {line}");
        match state(a.ws.path(), "node-a") {
            State::Confirmed(r) => assert!(r.kind == Kind::Migration && r.evidence.is_some(), "{what}"),
            other => panic!("{what}: {other:?}"),
        }
        assert_eq!(migrate(a.ws.path(), &local(a.ws.path())).unwrap(), None, "{what}: once");
    }
}

#[tokio::test]
async fn the_migration_reads_the_switch_history() {
    let kd = key();
    let a = node("node-a", &kd, true);
    crate::swarm::store::open(a.ws.path()).await.unwrap().close().await;
    let c = rusqlite::Connection::open(a.ws.path().join(crate::swarm::store::DB_PATH)).unwrap();
    c.execute("INSERT INTO switch_history (term, kind, at_wall, detail) VALUES (12, 'promote', 0, 'x')", []).unwrap();
    assert!(migrate(a.ws.path(), &local(a.ws.path())).unwrap().is_some());
    assert!(state(a.ws.path(), "node-a").eligible());
}

#[test]
fn the_migration_without_evidence_leaves_the_node_not_eligible_and_says_how_to_fix_it() {
    let kd = key();
    let (a, b) = (node("node-a", &kd, true), node("node-b", &kd, true));
    let nodes = [("node-a", &a.key), ("node-b", &b.key)];
    store(b.ws.path(), &kd, "node-b", Some("node-a"), 3, &nodes, vec![]);
    let line = migrate(b.ws.path(), &local(b.ws.path())).unwrap().unwrap();
    assert!(line.contains("genesis") && line.contains("clones"), "{line}");
    assert_eq!(state(b.ws.path(), "node-b"), State::Missing, "never true by default");
    // Role history appearing later does not count: the migration was once.
    std::fs::write(b.ws.path().join(crate::swarm::state::WROTE_FILE), br#"{"terms":[4]}"#).unwrap();
    assert_eq!(migrate(b.ws.path(), &local(b.ws.path())).unwrap(), None);
    assert_eq!(state(b.ws.path(), "node-b"), State::Missing);
}

/// The install guard refuses only an install that itself removes the last
/// node that may be named: this node serves capacity on an older build
/// (its own last report says working, without the copy field), has no
/// record and no role history, and no other node is known to have a copy
/// and work. A joiner (no report of its own yet, or one that already says
/// `missing`) is never refused for its own missing record.
#[tokio::test]
async fn the_install_guard_refuses_when_no_node_would_stay_eligible() {
    let kd = key();
    let (a, b) = (node("node-a", &kd, true), node("node-b", &kd, true));
    let nodes = [("node-a", &a.key), ("node-b", &b.key)];
    // A joiner: no answer at all; then an answer without its own report,
    // or with its own report saying missing, while A is down: allowed.
    assert_eq!(install_guard(b.ws.path()), None, "no answer yet");
    store(b.ws.path(), &kd, "node-b", None, 3, &nodes, vec![report("node-a", 5, false, None)]);
    assert_eq!(install_guard(b.ws.path()), None, "no report of its own");
    store(b.ws.path(), &kd, "node-b", None, 3, &nodes, vec![report("node-a", 5, false, None), report("node-b", 5, false, Some(CopyState::Missing))]);
    assert_eq!(install_guard(b.ws.path()), None, "already a build of rule A");
    // B working on an older build, no history, A down or missing: refused,
    // naming genesis.
    store(b.ws.path(), &kd, "node-b", None, 3, &nodes, vec![report("node-a", 5, false, None), report("node-b", 5, true, None)]);
    assert!(install_guard(b.ws.path()).unwrap().contains("nucleus swarm genesis"));
    store(b.ws.path(), &kd, "node-b", Some("node-a"), 3, &nodes, vec![report("node-a", 5, true, Some(CopyState::Missing)), report("node-b", 5, true, None)]);
    assert!(install_guard(b.ws.path()).is_some());
    // The same with A working on an older build: allowed.
    store(b.ws.path(), &kd, "node-b", Some("node-a"), 3, &nodes, vec![report("node-a", 5, true, None), report("node-b", 5, true, None)]);
    assert_eq!(install_guard(b.ws.path()), None);
    // B with every database received from A: allowed (its check records it).
    store(b.ws.path(), &kd, "node-b", Some("node-a"), 3, &nodes, vec![report("node-a", 5, true, Some(CopyState::Missing)), report("node-b", 5, true, None)]);
    received(b.ws.path(), "node-a", &all_dbs()).await;
    assert_eq!(install_guard(b.ws.path()), None);
    // A primary of an older build (role history): allowed whatever B says.
    store(a.ws.path(), &kd, "node-a", Some("node-a"), 3, &nodes, vec![report("node-b", 5, false, Some(CopyState::Missing))]);
    assert_eq!(install_guard(a.ws.path()), None);
    // The swarm off: nothing to guard.
    let off = node("node-c", &kd, false);
    assert_eq!(install_guard(off.ws.path()), None);
}

// ── (4) what the operator sees ──────────────────────────────────────────

#[test]
fn the_status_lines_name_the_state_and_the_fix() {
    let kd = key();
    let (a, b) = (node("node-a", &kd, true), node("node-b", &kd, true));
    let nodes = [("node-a", &a.key), ("node-b", &b.key)];
    assert!(status_line(&State::Missing).contains("nucleus swarm genesis"));
    store(b.ws.path(), &kd, "node-b", None, 3, &nodes, vec![report("node-a", 5, false, Some(CopyState::Confirmed)), report("node-b", 5, false, Some(CopyState::Missing))]);
    let ans = role::verified(&local(b.ws.path()), &role::load(b.ws.path()).unwrap().unwrap()).unwrap();
    let line = nobody_line(&ans, "node-b", &State::Missing).unwrap();
    assert!(line.contains("no node may serve") && line.contains("node-a") && !line.contains("genesis"), "{line}");
    // A primary is named: no such line.
    store(b.ws.path(), &kd, "node-b", Some("node-a"), 3, &nodes, vec![report("node-a", 5, true, Some(CopyState::Confirmed))]);
    let ans = role::verified(&local(b.ws.path()), &role::load(b.ws.path()).unwrap().unwrap()).unwrap();
    assert_eq!(nobody_line(&ans, "node-b", &State::Missing), None);
    let text = crate::cmd::swarm::status_text(b.ws.path(), &SystemClock);
    assert!(text.contains("copy: none"), "{text}");
}

/// The row "Swarm confirmed copy" is a state, never a refusal: a joining
/// node without a copy must start (its daemon receives the first clone).
#[test]
fn the_instance_check_row_never_refuses_a_node_without_a_copy() {
    let kd = key();
    let (a, b) = (node("node-a", &kd, true), node("node-b", &kd, true));
    let nodes = [("node-a", &a.key), ("node-b", &b.key)];
    // A joiner: no answer, no record: waiting, with the fix as a warning.
    let row = instance_row(b.ws.path());
    assert!(!row.eligible && row.detail.contains("copy: none") && row.detail.contains("waiting"), "{}", row.detail);
    assert!(row.warning.as_deref().is_some_and(|w| w.contains("clones")));
    // Nothing may serve (A down, B without a copy): still waiting, and the
    // warning says that no node may serve.
    store(b.ws.path(), &kd, "node-b", None, 3, &nodes, vec![report("node-a", 5, false, Some(CopyState::Confirmed))]);
    let row = instance_row(b.ws.path());
    assert!(!row.eligible && row.warning.as_deref().is_some_and(|w| w.contains("no node may serve")), "{row:?}");
    // A serves with a copy: waiting, naming it.
    store(b.ws.path(), &kd, "node-b", Some("node-a"), 3, &nodes, vec![report("node-a", 5, true, Some(CopyState::Confirmed))]);
    let row = instance_row(b.ws.path());
    assert!(!row.eligible && row.detail.contains("node-a"), "{}", row.detail);
    // With its own record: confirmed, no warning.
    crate::swarm::test_support::give_copy(b.ws.path());
    let row = instance_row(b.ws.path());
    assert!(row.eligible && row.detail.starts_with("copy: confirmed") && row.warning.is_none(), "{}", row.detail);
}

/// The copy check asks the primary's manifest at most once a minute.
#[test]
fn the_manifest_is_asked_at_most_once_a_minute() {
    let t0 = std::time::Instant::now();
    let mut last = None;
    assert!(may_fetch(&mut last, t0), "the first check may ask");
    assert!(!may_fetch(&mut last, t0 + std::time::Duration::from_secs(30)));
    assert!(!may_fetch(&mut last, t0 + std::time::Duration::from_secs(59)));
    assert!(may_fetch(&mut last, t0 + std::time::Duration::from_secs(60)));
    assert!(!may_fetch(&mut last, t0 + std::time::Duration::from_secs(61)), "counted from the last ask");
}
