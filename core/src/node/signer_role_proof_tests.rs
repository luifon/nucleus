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
        self.answer_n(to, primary, term, seq, validity, None)
    }

    /// The decider's answer echoing the report's broker nonce `nonce`.
    fn answer_n(&self, to: &str, primary: Option<&str>, term: u64, seq: u64, validity: Duration, nonce: Option<&str>) -> wire::Signed {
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
            broker_nonce: nonce.map(String::from),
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

    /// One report round: the broker issues a nonce, the decider answers
    /// the report that carried it.
    fn round(&self, role: &BrokerRole, primary: Option<&str>, term: u64, validity: Duration) -> wire::Signed {
        let n = role.issue_nonce().unwrap();
        self.answer_n("node-a", primary, term, self.now_wall_seq(), validity, Some(&n))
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
/// configuration copy and the nonce it issued for the report, and signs.
#[tokio::test]
async fn f_b_the_workspace_files_are_unreadable_to_the_broker() {
    let s = Swarm::new("");
    let ws = tempfile::tempdir().unwrap();
    std::fs::write(ws.path().join("nucleus.toml"), "[swarm]\nenabled = true\n").unwrap();
    let role = s.role();
    let answer = s.round(&role, Some("node-a"), 3, Duration::from_secs(60));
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

/// The normal case and its attack cases: an answer counts from the issue
/// of the nonce it echoes; an answer shown late, for another node or
/// naming another primary, of a lower term, echoing a nonce the broker
/// never issued, echoing no nonce, or a second answer for one nonce, is
/// refused.
#[tokio::test]
async fn the_answer_counts_from_its_nonces_issue() {
    let s = Swarm::new("outage_path = false");
    let role = s.role();
    let p = policy(Some(role.clone()));
    let key = signer();
    let validity = Duration::from_secs(30);
    let n = role.issue_nonce().unwrap();
    let seq = s.now_wall_seq();
    let a = s.answer_n("node-a", Some("node-a"), 3, seq, validity, Some(&n));
    let proof = RoleProof { answer: a.clone(), promises: vec![] };
    // The answer arrives a little later; it counts from the issue, and may
    // be shown for every request within its validity.
    s.clock.advance(Duration::from_secs(5));
    assert!(p.handle(&key, 501, Some(77), &submit(Some(proof.clone()))).await.is_ok());
    assert!(p.handle(&key, 501, Some(77), &submit(Some(proof.clone()))).await.is_ok(), "the same answer again");
    // A second, different answer echoing the same nonce (single use).
    let other = s.answer_n("node-a", Some("node-a"), 3, seq + 1, validity, Some(&n));
    let e = p.handle(&key, 501, Some(77), &submit(Some(RoleProof { answer: other, promises: vec![] }))).await.unwrap_err();
    assert!(format!("{e:#}").contains("already used by another answer"), "{e:#}");
    // Past its validity from the issue: refused (first sight does not count).
    s.clock.advance(Duration::from_secs(30));
    let e = p.handle(&key, 501, Some(77), &submit(Some(proof))).await.unwrap_err();
    assert!(format!("{e:#}").contains("no longer valid"), "{e:#}");
    // A nonce this broker never issued; an answer without a nonce (a
    // decider of an older build), named as such.
    let e = p.handle(&key, 501, Some(77), &submit(Some(RoleProof { answer: s.answer_n("node-a", Some("node-a"), 3, seq, validity, Some(&"0".repeat(32))), promises: vec![] }))).await.unwrap_err();
    assert!(format!("{e:#}").contains("did not issue"), "{e:#}");
    let e = p.handle(&key, 501, Some(77), &submit(Some(RoleProof { answer: s.answer("node-a", Some("node-a"), 3, seq, validity), promises: vec![] }))).await.unwrap_err();
    assert!(format!("{e:#}").contains("echoes no nonce") && format!("{e:#}").contains("older build"), "{e:#}");
    // Another node's answer, another primary, a forged signature.
    let n2 = role.issue_nonce().unwrap();
    for (a, want) in [
        (s.answer_n("node-b", Some("node-a"), 4, seq, validity, Some(&n2)), "another node"),
        (s.answer_n("node-a", Some("node-b"), 4, seq, validity, Some(&n2)), "names node-b"),
        (wire::seal(&key_forged(), &serde_json::from_str::<Answer>(&s.answer_n("node-a", Some("node-a"), 4, seq, validity, Some(&n2)).body).unwrap()), "signature"),
    ] {
        let e = p.handle(&key, 501, Some(77), &submit(Some(RoleProof { answer: a, promises: vec![] }))).await.unwrap_err();
        assert!(format!("{e:#}").contains(want), "{want}: {e:#}");
    }
    // A higher term seen; then a lower term is refused even when fresh.
    assert!(p.handle(&key, 501, Some(77), &submit(Some(RoleProof { answer: s.round(&role, Some("node-a"), 5, validity), promises: vec![] }))).await.is_ok());
    let e = p.handle(&key, 501, Some(77), &submit(Some(RoleProof { answer: s.round(&role, Some("node-a"), 4, validity), promises: vec![] }))).await.unwrap_err();
    assert!(format!("{e:#}").contains("lower than the highest term"), "{e:#}");
    // Routes a worker uses need no proof.
    let caps = SignRequest { method: "GET".into(), path: "/v1/capabilities".into(), body: String::new(), task_id: None, ..submit(None) };
    assert!(p.handle(&key, 501, Some(1), &caps).await.is_ok());
}

/// Review M1, the attack: a process of the workspace user, while this node
/// is primary, collects a series of signed answers and keeps them; the role
/// switches; later it shows them one by one, asking the broker for fresh
/// nonces as it likes. Every one is refused: each answer counts from the
/// issue of the nonce it echoes, before its report existed, and a nonce
/// asked for later is echoed by no answer naming this node. (With report
/// notices, the attack's notices sent after the switch gave each stored
/// answer a fresh window.)
#[tokio::test]
async fn m1_answers_kept_while_primary_give_nothing_after_the_switch() {
    let s = Swarm::new("outage_path = false");
    let role = s.role();
    let p = policy(Some(role.clone()));
    let key = signer();
    let validity = Duration::from_secs(60);
    let mut kept = Vec::new();
    for _ in 0..10 {
        kept.push(s.round(&role, Some("node-a"), 7, validity));
        s.clock.advance(Duration::from_secs(1));
    }
    // The reporter stops; the decider names another node after the
    // validity; hours later the stored answers are shown.
    s.clock.advance(Duration::from_secs(3 * 3600));
    for a in kept {
        // Fresh nonces, as many as it likes: none is echoed by a kept answer.
        let _ = role.issue_nonce().unwrap();
        let e = p.handle(&key, 501, Some(77), &submit(Some(RoleProof { answer: a, promises: vec![] }))).await.unwrap_err();
        assert!(format!("{e:#}").contains("not the primary now"), "{e:#}");
    }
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
    let a = s.round(&role, Some("node-a"), 7, validity);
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

/// A broker restart in the same boot keeps the nonces; after a reboot an
/// answer to a report from before it is refused, and only the next report's
/// nonce gives a proof again. A missing state starts empty; a state file of
/// the notice format keeps its highest term. Review L3: a save that fails
/// leaves the state in memory as the file is.
#[tokio::test]
async fn a_restart_keeps_the_nonces_a_reboot_drops_them() {
    let s = Swarm::new("outage_path = false");
    let key = signer();
    let validity = Duration::from_secs(60);
    let proof = RoleProof { answer: s.round(&s.role(), Some("node-a"), 2, validity), promises: vec![] };
    // Restart: a new BrokerRole reads the state.
    assert!(policy(Some(s.role())).handle(&key, 501, Some(77), &submit(Some(proof.clone()))).await.is_ok());
    // Reboot.
    s.clock.reboot("boot-2", Duration::from_secs(30), Duration::from_secs(60));
    let after = s.role();
    let e = policy(Some(after.clone())).handle(&key, 501, Some(77), &submit(Some(proof.clone()))).await.unwrap_err();
    assert!(format!("{e:#}").contains("did not issue"), "{e:#}");
    assert!(policy(Some(after.clone())).handle(&key, 501, Some(77), &submit(Some(RoleProof { answer: s.round(&after, Some("node-a"), 2, validity), promises: vec![] }))).await.is_ok());
    // A lost state file: nothing issued before the start counts.
    std::fs::remove_file(s.state()).unwrap();
    let fresh = s.role();
    assert!(policy(Some(fresh)).handle(&key, 501, Some(77), &submit(Some(proof))).await.is_err());
    // A state file of the notice format (format 1): its highest term stays.
    std::fs::write(s.state(), r#"{"format":1,"boot_id":"boot-2","highest_term":9,"highest_noticed":5,"notices":[[5,1]],"promise_requests":[]}"#).unwrap();
    let old = s.role();
    let e = policy(Some(old.clone())).handle(&key, 501, Some(77), &submit(Some(RoleProof { answer: s.round(&old, Some("node-a"), 8, validity), promises: vec![] }))).await.unwrap_err();
    assert!(format!("{e:#}").contains("lower than the highest term seen, 9"), "{e:#}");
    // L3: the state file cannot be written; the nonce is refused and not
    // kept in memory either.
    let dir = tempfile::tempdir().unwrap();
    let ro = dir.path().join("ro");
    std::fs::create_dir(&ro).unwrap();
    let r = BrokerRole::with(s.local(), ro.join(STATE_FILE_NAME), Arc::new(s.clock.clone())).unwrap();
    std::fs::set_permissions(&ro, std::fs::Permissions::from_mode(0o500)).unwrap();
    assert!(r.issue_nonce().is_err(), "the save fails");
    std::fs::set_permissions(&ro, std::fs::Permissions::from_mode(0o700)).unwrap();
    let before = std::fs::read(ro.join(STATE_FILE_NAME)).unwrap();
    let n = r.issue_nonce().unwrap();
    let saved: serde_json::Value = serde_json::from_slice(&std::fs::read(ro.join(STATE_FILE_NAME)).unwrap()).unwrap();
    assert_eq!(saved["nonces"].as_array().unwrap().len(), 1, "only the nonce whose save succeeded: {saved}");
    assert_eq!(saved["nonces"][0]["nonce"], n.as_str());
    assert_ne!(before, std::fs::read(ro.join(STATE_FILE_NAME)).unwrap());
}

const STATE_FILE_NAME: &str = crate::node::signer_role::STATE_FILE;

/// With `[swarm]` off in the broker's own copy there is no role check (as
/// before the swarm); a nonce is refused with a reason.
#[tokio::test]
async fn swarm_off_in_the_brokers_copy_signs_as_before() {
    let config = tempfile::tempdir().unwrap();
    std::fs::write(config.path().join("nucleus.toml"), "[swarm]\nenabled = false\n").unwrap();
    let role = BrokerRole::open(config.path(), config.path().join("s.json"), Arc::new(FakeClock::new(Duration::from_secs(1), 1))).unwrap();
    assert!(role.is_none());
    let p = policy(None);
    assert!(p.handle(&signer(), 501, Some(77), &submit(None)).await.is_ok());
    assert!(p.issue_nonce(501).is_err());
}

/// Over the socket: a report nonce, then a primary-only request whose
/// proof the client attaches from the workspace. An older reporter's
/// notice is refused by name (review M1: the older side fails closed).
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
    let p2 = path.clone();
    let nonce = tokio::task::spawn_blocking(move || crate::node::signer_role::request_nonce(&p2)).await.unwrap().unwrap();
    assert!(crate::node::signer_role::valid_nonce(&nonce), "{nonce}");
    let seq = s.now_wall_seq();
    let stored = crate::swarm::role::StoredAnswer {
        format: crate::swarm::role::ANSWER_FORMAT,
        answer: s.answer_n("node-a", Some("node-a"), 1, seq, Duration::from_secs(60), Some(&nonce)),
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
    let with = Broker { socket: path.clone(), require_other_uid: false, workspace: Some(ws) };
    with.sign(&submit(None)).await.expect("the proof attached by the client");
    // A reporter of the build before (a report notice).
    let p3 = path.clone();
    let reply = tokio::task::spawn_blocking(move || {
        use std::io::{BufRead, Write};
        let c = std::os::unix::net::UnixStream::connect(&p3).unwrap();
        (&c).write_all(b"{\"report_notice\":{\"seq\":5}}\n").unwrap();
        let mut out = String::new();
        std::io::BufReader::new(&c).read_line(&mut out).unwrap();
        out
    })
    .await
    .unwrap();
    assert!(reply.contains("replaced by report nonces") && reply.contains("older build"), "{reply}");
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
    let other_uid = me.checked_add(1).unwrap_or(0);
    let other = BrokerPolicy { client_uid: other_uid, ..policy(None) };
    let other = BrokerPolicy { ledger: Arc::new(SqliteLedger { path: ws.join("memory/tasks.db") }), ..other };
    assert!(other.handle_with(&key, other_uid, Some(4242), &req(body(&sha)), open(&cand)).await.is_err(), "not the workspace user's file");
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

/// Review L1: a client that sends its request a byte at a time is cut off
/// at the read limit (the reading thread ends with it); a request that
/// passes more than one descriptor gets no answer; a candidate larger than
/// the bound is refused before it is hashed.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn l1_slow_clients_extra_descriptors_and_huge_candidates_are_refused() {
    use std::io::{Read, Write};
    let d = tempfile::tempdir().unwrap();
    let ws = d.path().canonicalize().unwrap();
    std::fs::create_dir_all(ws.join("memory")).unwrap();
    let path = ws.join("signer.sock");
    let pol = Arc::new(BrokerPolicy { client_uid: current_uid(), caller: "mac".into(), peers: vec!["homelab".into()], ledger: Arc::new(SqliteLedger { path: ws.join("memory/tasks.db") }), test_instance: false, clone_collect_window: CLONE_COLLECT_WINDOW_MIN, role: None });
    tokio::spawn(serve(bind(&path).unwrap(), Arc::new(signer()), pol));
    let p = path.clone();
    let slow = tokio::task::spawn_blocking(move || {
        let c = std::os::unix::net::UnixStream::connect(&p).unwrap();
        let started = std::time::Instant::now();
        // One byte every 500 ms, never a newline: before the fix each read
        // had its own 10 s limit, so this went on for minutes.
        loop {
            if (&c).write_all(b"x").is_err() || started.elapsed() > Duration::from_secs(20) {
                break;
            }
            std::thread::sleep(Duration::from_millis(500));
        }
        started.elapsed()
    })
    .await
    .unwrap();
    assert!(slow < Duration::from_secs(8), "the slow client was cut off at the read limit: {slow:?}");
    // Two descriptors with the request line: no answer, the connection closes.
    let p = path.clone();
    let got = tokio::task::spawn_blocking(move || {
        use rustix::net::{sendmsg, SendAncillaryBuffer, SendAncillaryMessage, SendFlags};
        use std::os::fd::AsFd;
        let c = std::os::unix::net::UnixStream::connect(&p).unwrap();
        let (f1, f2) = (std::fs::File::open("/dev/null").unwrap(), std::fs::File::open("/dev/null").unwrap());
        let fds = [f1.as_fd(), f2.as_fd()];
        let mut space = [std::mem::MaybeUninit::uninit(); rustix::cmsg_space!(ScmRights(2))];
        let mut control = SendAncillaryBuffer::new(&mut space);
        control.push(SendAncillaryMessage::ScmRights(&fds));
        sendmsg(&c, &[std::io::IoSlice::new(b"{}\n")], &mut control, SendFlags::empty()).unwrap();
        c.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
        let mut out = Vec::new();
        let _ = (&c).read_to_end(&mut out);
        out
    })
    .await
    .unwrap();
    assert!(got.is_empty(), "no answer: {}", String::from_utf8_lossy(&got));
    // A sparse candidate above the bound.
    let cand = ws.join("memory/swarm/sent/homelab/candidate/tasks.db");
    std::fs::create_dir_all(cand.parent().unwrap()).unwrap();
    let f = std::fs::File::create(&cand).unwrap();
    f.set_len(MAX_CANDIDATE_BYTES + 1).unwrap();
    let f = std::fs::File::open(&cand).unwrap();
    let e = check_candidate(&f, &cand, current_uid(), &"a".repeat(64)).unwrap_err();
    assert!(format!("{e:#}").contains("larger than"), "{e:#}");
}
