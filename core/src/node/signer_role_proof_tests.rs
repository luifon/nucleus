//! F-B (takeover acceptance preparation): the broker's own proof of the
//! role. The broker runs as its own OS user and cannot read the workspace's
//! private files; these tests make them unreadable, which is that boundary.

use super::tests::FixedLedger;
use super::*;
use crate::node::signer_role::{BrokerRole, RoleProof};
use crate::swarm::role::Local;
use std::collections::HashMap;
use std::os::unix::fs::PermissionsExt;
use swarm_proto::clock::{Clock, FakeClock};
use swarm_proto::keys::SigningKey;
use swarm_proto::wire::{self, Answer, InstanceKind, NodeKey, PromiseReply};

const TASK: &str = "0123456789abcdef0123456789abcdef";
const SID: &str = "11111111-2222-3333-4444-555555555555";

fn running(pid: i64) -> TaskFacts {
    TaskFacts { status: "running".into(), runner_pid: Some(pid), host: Some("homelab".into()), session_id: Some(SID.into()), ..Default::default() }
}

fn submit(proof: Option<RoleProof>) -> SignRequest {
    SignRequest {
        target: "homelab".into(),
        caller: "mac".into(),
        method: "POST".into(),
        path: format!("/v1/sessions/{SID}/submit"),
        body: "{}".into(),
        task_id: Some(TASK.into()),
        test_instance: false,
        role_proof: proof,
    }
}

fn unreadable(p: &std::path::Path) {
    std::fs::set_permissions(p, std::fs::Permissions::from_mode(0o000)).unwrap();
    assert!(std::fs::read(p).is_err(), "{} must be unreadable for this test (not run as root)", p.display());
}

fn key() -> SigningKey {
    SigningKey::from_pkcs8(&SigningKey::generate().unwrap()).unwrap()
}

/// A swarm of node-a (this broker's node), node-b and node-c, a decider,
/// and the broker's own configuration folder and state.
struct Swarm {
    decider: SigningKey,
    b: SigningKey,
    c: SigningKey,
    config: tempfile::TempDir,
    clock: FakeClock,
    /// Report numbers follow the wall clock; each one is new.
    next: std::sync::atomic::AtomicU64,
}

impl Swarm {
    fn new(extra: &str) -> Swarm {
        let (decider, b, c) = (key(), key(), key());
        let config = tempfile::tempdir().unwrap();
        std::fs::write(
            config.path().join("nucleus.toml"),
            format!("[swarm]\nenabled = true\ndecider_key = \"{}\"\ninternet_probe = \"127.0.0.1:9\"\n{extra}\n[nodes]\nname = \"node-a\"\n[instance]\ntest = true\n", decider.public_key_b64()),
        )
        .unwrap();
        Swarm { decider, b, c, config, clock: FakeClock::new(Duration::from_secs(1000), 1_700_000_000_000), next: Default::default() }
    }

    fn local(&self) -> Local {
        Local::load(self.config.path()).unwrap()
    }

    fn state(&self) -> std::path::PathBuf {
        self.config.path().join("role-state.json")
    }

    fn role(&self) -> Arc<BrokerRole> {
        Arc::new(BrokerRole::with(self.local(), self.state(), Arc::new(self.clock.clone())).unwrap())
    }

    fn answer(&self, to: &str, primary: Option<&str>, term: u64, seq: u64, validity: Duration) -> wire::Signed {
        let a = Answer {
            observations: Vec::new(),
            history: Vec::new(),
            push_receipts: Vec::new(),
            to: to.into(),
            seq,
            instance_kind: InstanceKind::Test,
            primary: primary.map(String::from),
            term,
            validity_ms: validity.as_millis() as u64,
            list_version: "v".into(),
            nodes: vec![
                NodeKey { name: "node-a".into(), public_key: key().public_key_b64() },
                NodeKey { name: "node-b".into(), public_key: self.b.public_key_b64() },
                NodeKey { name: "node-c".into(), public_key: self.c.public_key_b64() },
            ],
            as_of_wall: 0,
            note: None,
        };
        wire::seal(&self.decider, &a)
    }

    /// The broker signs node-a's promise request to `peer`; the reply,
    /// signed with `by`.
    fn promise(&self, role: &BrokerRole, peer: &str, by: &SigningKey, term: u64, promised: Option<u64>) -> wire::Signed {
        let local = self.local();
        let req = crate::swarm::promise::request(&local, &key(), peer, term, "v", &self.clock);
        let nonce = serde_json::from_str::<serde_json::Value>(&req.body).unwrap()["nonce"].as_str().unwrap().to_string();
        role.record_promise_request(peer, &serde_json::to_string(&req).unwrap()).unwrap();
        wire::seal(by, &PromiseReply { node: peer.into(), to: "node-a".into(), instance_kind: InstanceKind::Test, term, nonce, promised_ms: promised, refused: None })
    }

    /// A new report number now: the wall clock in milliseconds, above every
    /// earlier one (as the reporter's `max(last + 1, wall)`).
    fn now_wall_seq(&self) -> u64 {
        self.clock.wall_ms() as u64 + 1 + self.next.fetch_add(1, std::sync::atomic::Ordering::SeqCst)
    }
}

fn policy(role: Option<Arc<BrokerRole>>) -> BrokerPolicy {
    let ledger = Arc::new(FixedLedger(std::sync::Mutex::new(HashMap::from([(TASK.to_string(), running(77))]))));
    BrokerPolicy { client_uid: 501, caller: "mac".into(), peers: vec!["homelab".into()], ledger, test_instance: false, clone_collect_window: CLONE_COLLECT_WINDOW_MIN, role }
}

fn signer() -> Signer {
    Signer::from_pkcs8(&Signer::generate().unwrap()).unwrap()
}

/// F-B, at the broker's boundary: the workspace's settings and stored
/// answer are unreadable (as they are to the broker's own OS user). At
/// `2c3212a` this test's first form (the broker reading the workspace
/// through `RoleWatch`) was refused "this node is not the primary now";
/// now the request carries the answer, the broker verifies it with its own
/// configuration copy and its own notice of the report, and signs.
#[tokio::test]
async fn f_b_the_workspace_files_are_unreadable_to_the_broker() {
    let s = Swarm::new("");
    let ws = tempfile::tempdir().unwrap();
    std::fs::write(ws.path().join("nucleus.toml"), "[swarm]\nenabled = true\n").unwrap();
    let role = s.role();
    let seq = s.now_wall_seq();
    role.notice(seq).unwrap();
    let answer = s.answer("node-a", Some("node-a"), 3, seq, Duration::from_secs(60));
    // The workspace's own copy of the answer, then made unreadable.
    let stored = crate::swarm::role::StoredAnswer {
        format: crate::swarm::role::ANSWER_FORMAT,
        answer: answer.clone(),
        sent_at_boot_ms: 0,
        boot_id: "boot-1".into(),
        sent_at_wall: 0,
        received_at_wall: 0,
        highest_term: 3,
        named_since_boot_ms: None,
        named_term: Some(3),
    };
    crate::swarm::role::store(ws.path(), &stored).unwrap();
    let proof = RoleProof::of_workspace(ws.path()).expect("the client (the workspace user) reads its answer");
    unreadable(&ws.path().join("nucleus.toml"));
    unreadable(&ws.path().join(crate::swarm::ANSWER_FILE));
    let p = policy(Some(role));
    let key = signer();
    p.handle(&key, 501, Some(77), &submit(Some(proof))).await.expect("the primary's broker signs from the proof");
    let e = p.handle(&key, 501, Some(77), &submit(None)).await.unwrap_err();
    assert!(format!("{e:#}").contains("not the primary now"), "no proof: {e:#}");
}

/// The normal case and its attack cases: an answer counts from its
/// report's notice; replay of an old answer after a role switch, an answer
/// for another node or naming another primary, a lower term and an
/// unnoticed report are refused.
#[tokio::test]
async fn the_answer_counts_from_its_reports_notice() {
    let s = Swarm::new("outage_path = false");
    let role = s.role();
    let p = policy(Some(role.clone()));
    let key = signer();
    let validity = Duration::from_secs(30);
    let seq = s.now_wall_seq();
    role.notice(seq).unwrap();
    let a = s.answer("node-a", Some("node-a"), 3, seq, validity);
    let proof = RoleProof { answer: a.clone(), promises: vec![] };
    // The answer arrives a little later; it counts from the notice.
    s.clock.advance(Duration::from_secs(5));
    assert!(p.handle(&key, 501, Some(77), &submit(Some(proof.clone()))).await.is_ok());
    // Shown for the first time long after: no fresh validity (first sight
    // does not count).
    s.clock.advance(Duration::from_secs(30));
    let e = p.handle(&key, 501, Some(77), &submit(Some(proof.clone()))).await.unwrap_err();
    assert!(format!("{e:#}").contains("no longer valid"), "{e:#}");
    // A notice of the old report again is refused, so the old answer stays
    // refused (replay after a role switch).
    assert!(role.notice(seq).is_err());
    assert!(p.handle(&key, 501, Some(77), &submit(Some(proof))).await.is_err());
    // A report never noticed.
    let unnoticed = s.answer("node-a", Some("node-a"), 3, seq + 999_999, validity);
    let e = p.handle(&key, 501, Some(77), &submit(Some(RoleProof { answer: unnoticed, promises: vec![] }))).await.unwrap_err();
    assert!(format!("{e:#}").contains("not noticed"), "{e:#}");
    // Another node's answer, another primary, a forged signature.
    let seq2 = s.now_wall_seq();
    role.notice(seq2).unwrap();
    for (a, want) in [
        (s.answer("node-b", Some("node-a"), 4, seq2, validity), "another node"),
        (s.answer("node-a", Some("node-b"), 4, seq2, validity), "names node-b"),
        (wire::seal(&key_forged(), &serde_json::from_str::<Answer>(&s.answer("node-a", Some("node-a"), 4, seq2, validity).body).unwrap()), "signature"),
    ] {
        let e = p.handle(&key, 501, Some(77), &submit(Some(RoleProof { answer: a, promises: vec![] }))).await.unwrap_err();
        assert!(format!("{e:#}").contains(want), "{want}: {e:#}");
    }
    // A higher term seen; then a lower term is refused even when fresh.
    let seq3 = s.now_wall_seq() + 1;
    role.notice(seq3).unwrap();
    assert!(p.handle(&key, 501, Some(77), &submit(Some(RoleProof { answer: s.answer("node-a", Some("node-a"), 5, seq3, validity), promises: vec![] }))).await.is_ok());
    let seq4 = seq3 + 1;
    role.notice(seq4).unwrap();
    let e = p.handle(&key, 501, Some(77), &submit(Some(RoleProof { answer: s.answer("node-a", Some("node-a"), 4, seq4, validity), promises: vec![] }))).await.unwrap_err();
    assert!(format!("{e:#}").contains("lower than the highest term"), "{e:#}");
    // Routes a worker uses need no proof.
    let caps = SignRequest { method: "GET".into(), path: "/v1/capabilities".into(), body: String::new(), task_id: None, ..submit(None) };
    assert!(p.handle(&key, 501, Some(1), &caps).await.is_ok());
}

fn key_forged() -> SigningKey {
    key()
}

/// Decision B: the decider is out; the primary continues on every other
/// node's promise, each answering a request this broker signed; a forged,
/// missing, refused or unrecorded promise gives nothing; the end is the
/// broker's signing time plus the promise, less the grace.
#[tokio::test]
async fn decision_b_rests_on_promises_to_requests_the_broker_signed() {
    let s = Swarm::new("");
    let t = s.local().cfg.timing().unwrap();
    let role = s.role();
    let p = policy(Some(role.clone()));
    let key = signer();
    let validity = Duration::from_secs(20);
    let seq = s.now_wall_seq();
    role.notice(seq).unwrap();
    let a = s.answer("node-a", Some("node-a"), 7, seq, validity);
    s.clock.advance(Duration::from_secs(10));
    let long = (t.promise_for.as_millis() as u64) * 2;
    let pb = s.promise(&role, "node-b", &s.b, 7, Some(long));
    let pc = s.promise(&role, "node-c", &s.c, 7, Some(long));
    let signed_at = s.clock.now();
    // Past the answer's validity.
    s.clock.advance(Duration::from_secs(15));
    let with = |promises: Vec<wire::Signed>| submit(Some(RoleProof { answer: a.clone(), promises }));
    assert!(p.handle(&key, 501, Some(77), &with(vec![pb.clone(), pc.clone()])).await.is_ok(), "every other node promised");
    assert!(p.handle(&key, 501, Some(77), &with(vec![pb.clone()])).await.is_err(), "node-c missing");
    let forged = wire::seal(&key_forged(), &serde_json::from_str::<PromiseReply>(&pc.body).unwrap());
    assert!(p.handle(&key, 501, Some(77), &with(vec![pb.clone(), forged])).await.is_err(), "a forged promise");
    let unrecorded = wire::seal(&s.c, &PromiseReply { nonce: "f".repeat(32), ..serde_json::from_str(&pc.body).unwrap() });
    assert!(p.handle(&key, 501, Some(77), &with(vec![pb.clone(), unrecorded])).await.is_err(), "a promise to a request the broker did not sign");
    let refused = s.promise(&role, "node-c", &s.c, 7, None);
    assert!(p.handle(&key, 501, Some(77), &with(vec![pb.clone(), refused])).await.is_err(), "no promise");
    // The end: signing time + promise_for - grace, less the margin.
    let end = signed_at + t.promise_for - t.promise_grace;
    let now = s.clock.now();
    s.clock.advance(end.saturating_sub(now).saturating_sub(t.send_margin));
    let e = p.handle(&key, 501, Some(77), &with(vec![pb, pc])).await.unwrap_err();
    assert!(format!("{e:#}").contains("promises' end has passed"), "{e:#}");
}

/// A broker restart in the same boot keeps the notices; after a reboot an
/// answer of a report from before it is refused, and only the next report's
/// notice gives a proof again. A missing state starts at the wall clock.
#[tokio::test]
async fn a_restart_keeps_the_notices_a_reboot_drops_them() {
    let s = Swarm::new("outage_path = false");
    let key = signer();
    let validity = Duration::from_secs(60);
    let seq = s.now_wall_seq();
    s.role().notice(seq).unwrap();
    let proof = RoleProof { answer: s.answer("node-a", Some("node-a"), 2, seq, validity), promises: vec![] };
    // Restart: a new BrokerRole reads the state.
    assert!(policy(Some(s.role())).handle(&key, 501, Some(77), &submit(Some(proof.clone()))).await.is_ok());
    // Reboot.
    s.clock.reboot("boot-2", Duration::from_secs(30), Duration::from_secs(60));
    let after = s.role();
    assert!(policy(Some(after.clone())).handle(&key, 501, Some(77), &submit(Some(proof))).await.is_err());
    assert!(after.notice(seq).is_err(), "the old report cannot be noticed again");
    let seq2 = s.now_wall_seq();
    after.notice(seq2).unwrap();
    assert!(policy(Some(after)).handle(&key, 501, Some(77), &submit(Some(RoleProof { answer: s.answer("node-a", Some("node-a"), 2, seq2, validity), promises: vec![] }))).await.is_ok());
    // A lost state file: reports sent before the start cannot be noticed.
    std::fs::remove_file(s.state()).unwrap();
    s.clock.advance(Duration::from_secs(1));
    let fresh = s.role();
    assert!(fresh.notice(seq2 + 1).is_err(), "a report from before the broker's start");
    s.clock.advance(Duration::from_secs(1));
    assert!(fresh.notice(s.now_wall_seq()).is_ok());
    // A far-future number is refused (it would block every later notice).
    assert!(fresh.notice(s.now_wall_seq() + 10 * 24 * 3600 * 1000).is_err());
}

/// With `[swarm]` off in the broker's own copy there is no role check (as
/// before the swarm); a notice is refused with a reason.
#[tokio::test]
async fn swarm_off_in_the_brokers_copy_signs_as_before() {
    let config = tempfile::tempdir().unwrap();
    std::fs::write(config.path().join("nucleus.toml"), "[swarm]\nenabled = false\n").unwrap();
    let role = BrokerRole::open(config.path(), config.path().join("s.json"), Arc::new(FakeClock::new(Duration::from_secs(1), 1))).unwrap();
    assert!(role.is_none());
    let p = policy(None);
    assert!(p.handle(&signer(), 501, Some(77), &submit(None)).await.is_ok());
    assert!(p.notice(501, 5).is_err());
}

/// Over the socket: a report notice, then a primary-only request whose
/// proof the client attaches from the workspace.
#[tokio::test]
async fn over_the_socket_the_client_attaches_the_proof() {
    let s = Swarm::new("outage_path = false");
    let dir = tempfile::tempdir().unwrap();
    let ws = dir.path().join("ws");
    std::fs::create_dir_all(&ws).unwrap();
    let path = dir.path().join("signer.sock");
    let me = std::process::id() as i64;
    let ledger = Arc::new(FixedLedger(std::sync::Mutex::new(HashMap::from([(TASK.to_string(), running(me))]))));
    let role = s.role();
    let pol = Arc::new(BrokerPolicy { client_uid: current_uid(), caller: "mac".into(), peers: vec!["homelab".into()], ledger, test_instance: false, clone_collect_window: CLONE_COLLECT_WINDOW_MIN, role: Some(role) });
    let l = bind(&path).unwrap();
    tokio::spawn(serve(l, Arc::new(signer()), pol));
    let seq = s.now_wall_seq();
    let p2 = path.clone();
    tokio::task::spawn_blocking(move || crate::node::signer_role::send_report_notice(&p2, seq)).await.unwrap().unwrap();
    let stored = crate::swarm::role::StoredAnswer {
        format: crate::swarm::role::ANSWER_FORMAT,
        answer: s.answer("node-a", Some("node-a"), 1, seq, Duration::from_secs(60)),
        sent_at_boot_ms: 0,
        boot_id: "b".into(),
        sent_at_wall: 0,
        received_at_wall: 0,
        highest_term: 1,
        named_since_boot_ms: None,
        named_term: None,
    };
    crate::swarm::role::store(&ws, &stored).unwrap();
    let without = Broker { socket: path.clone(), require_other_uid: false, workspace: None };
    assert!(without.sign(&submit(None)).await.is_err(), "no workspace, no proof");
    let with = Broker { socket: path, require_other_uid: false, workspace: Some(ws) };
    with.sign(&submit(None)).await.expect("the proof attached by the client");
}

/// The data clone's candidate (F-B, M2 kept): the request passes the kept
/// candidate's descriptor; the broker checks the kernel's path, the owner,
/// the link count and the content hash itself, reading no workspace file.
#[tokio::test]
async fn a_clone_request_only_with_the_kept_candidate_passed() {
    let d = tempfile::tempdir().unwrap();
    let ws = d.path().canonicalize().unwrap();
    std::fs::create_dir_all(ws.join("memory")).unwrap();
    let ledger = Arc::new(SqliteLedger { path: ws.join("memory/tasks.db") });
    let me = current_uid();
    let p = BrokerPolicy { client_uid: me, caller: "mac".into(), peers: vec!["homelab".into()], ledger, test_instance: false, clone_collect_window: CLONE_COLLECT_WINDOW_MIN, role: None };
    let key = signer();
    let cand = ws.join("memory/swarm/sent/homelab/candidate/tasks.db");
    std::fs::create_dir_all(cand.parent().unwrap()).unwrap();
    std::fs::write(&cand, vec![7u8; 4096]).unwrap();
    let sha = crate::swarm::receive::content_sha256(&cand).unwrap();
    let body = |sha: &str| serde_json::json!({"db": "tasks.db", "term": 3, "sha256": sha, "nonce": "0123456789abcdef0123456789abcdef"}).to_string();
    let req = |b: String| SignRequest { method: "POST".into(), path: "/v1/swarm/clone".into(), body: b, task_id: None, ..submit(None) };
    let open = |p: &std::path::Path| Some(std::fs::File::open(p).unwrap());
    assert!(p.handle_with(&key, me, Some(4242), &req(body(&sha)), None).await.is_err(), "nothing passed");
    p.handle_with(&key, me, Some(4242), &req(body(&sha)), open(&cand)).await.expect("the kept candidate");
    let e = p.handle_with(&key, me, Some(4242), &req(body(&"b".repeat(64))), open(&cand)).await.unwrap_err();
    assert!(format!("{e:#}").contains("not the candidate the swarm-clone job keeps"), "{e:#}");
    // The same content elsewhere (a session's own file).
    let other = ws.join("own.db");
    std::fs::copy(&cand, &other).unwrap();
    assert!(p.handle_with(&key, me, Some(4242), &req(body(&sha)), open(&other)).await.is_err(), "another path");
    // A second link to the candidate.
    std::fs::hard_link(&cand, ws.join("link.db")).unwrap();
    assert!(p.handle_with(&key, me, Some(4242), &req(body(&sha)), open(&cand)).await.is_err(), "two links");
    std::fs::remove_file(ws.join("link.db")).unwrap();
    // Another owner (the broker answers only the workspace uid's files).
    let p501 = BrokerPolicy { client_uid: 501, ..policy(None) };
    let p501 = BrokerPolicy { ledger: Arc::new(SqliteLedger { path: ws.join("memory/tasks.db") }), ..p501 };
    assert!(p501.handle_with(&key, 501, Some(4242), &req(body(&sha)), open(&cand)).await.is_err(), "not the workspace user's file");
    // Changed content.
    std::fs::write(&cand, vec![8u8; 4096]).unwrap();
    assert!(p.handle_with(&key, me, Some(4242), &req(body(&sha)), open(&cand)).await.is_err(), "the candidate changed");
    // The workspace's swarm.db is not read: none exists here at all.
    assert!(!ws.join("memory/swarm.db").exists());
}

/// Over the socket, the client passes the candidate's descriptor itself.
#[tokio::test]
async fn over_the_socket_the_client_passes_the_candidate() {
    let d = tempfile::tempdir().unwrap();
    let ws = d.path().canonicalize().unwrap();
    std::fs::create_dir_all(ws.join("memory")).unwrap();
    let cand = ws.join("memory/swarm/sent/homelab/candidate/tasks.db");
    std::fs::create_dir_all(cand.parent().unwrap()).unwrap();
    std::fs::write(&cand, vec![7u8; 4096]).unwrap();
    let sha = crate::swarm::receive::content_sha256(&cand).unwrap();
    let path = ws.join("signer.sock");
    let pol = Arc::new(BrokerPolicy { client_uid: current_uid(), caller: "mac".into(), peers: vec!["homelab".into()], ledger: Arc::new(SqliteLedger { path: ws.join("memory/tasks.db") }), test_instance: false, clone_collect_window: CLONE_COLLECT_WINDOW_MIN, role: None });
    tokio::spawn(serve(bind(&path).unwrap(), Arc::new(signer()), pol));
    let req = SignRequest {
        method: "POST".into(),
        path: "/v1/swarm/clone".into(),
        body: serde_json::json!({"db": "tasks.db", "term": 3, "sha256": sha, "nonce": "0123456789abcdef0123456789abcdef"}).to_string(),
        task_id: None,
        ..submit(None)
    };
    assert!(Broker { socket: path.clone(), require_other_uid: false, workspace: None }.sign(&req).await.is_err());
    Broker { socket: path, require_other_uid: false, workspace: Some(ws) }.sign(&req).await.expect("the candidate passed");
}
