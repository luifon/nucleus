//! The decider through its request handling, with signed fake reporters and
//! a fake clock (package S1's acceptance cases, run in-process).

use super::*;
use swarm_proto::clock::FakeClock;
use swarm_proto::wire::{Change, Check, CloneInfo, InstanceKind, NodeState, SelfCheck};

const S: Duration = Duration::from_secs(1);
const WALL0: i64 = 1_800_000_000_000;

struct Node {
    name: &'static str,
    der: Vec<u8>,
    key: SigningKey,
    seq: std::cell::Cell<u64>,
    kind: InstanceKind,
    /// The validity the next reports ask for (package S3).
    want: std::cell::Cell<Option<u64>>,
    /// Rule A: what the next reports say about the node's confirmed copy.
    copy: std::cell::Cell<Option<wire::CopyState>>,
}

impl Node {
    fn new(name: &'static str) -> Node {
        let der = SigningKey::generate().unwrap();
        Node {
            name,
            key: SigningKey::from_pkcs8(&der).unwrap(),
            der,
            seq: Default::default(),
            kind: InstanceKind::Test,
            want: Default::default(),
            copy: Default::default(),
        }
    }
    /// The same node and key, reporting as another instance kind.
    fn as_kind(&self, kind: InstanceKind) -> Node {
        Node {
            name: self.name,
            key: SigningKey::from_pkcs8(&self.der).unwrap(),
            der: self.der.clone(),
            seq: self.seq.clone(),
            kind,
            want: Default::default(),
            copy: Default::default(),
        }
    }
    fn report(&self, clock: &FakeClock, working: bool) -> Signed {
        self.seq.set(self.seq.get() + 1);
        self.report_with(clock, working, self.seq.get(), None)
    }
    fn report_with(
        &self,
        clock: &FakeClock,
        working: bool,
        seq: u64,
        list_version: Option<String>,
    ) -> Signed {
        let ok = Check::Ok;
        let r = Report {
            operator: Default::default(),
            node: self.name.into(),
            instance_kind: self.kind,
            seq,
            sent_at_wall: clock.wall_ms(),
            self_check: SelfCheck {
                internet: ok,
                disk: ok,
                jobs: ok,
                ticks: Check::NotChecked,
                whatsapp: Check::NotChecked,
            },
            state: NodeState {
                working,
                may_be_primary: true,
                why: vec![],
                copy: self.copy.get(),
            },
            term_seen: 0,
            list_version,
            clone: CloneInfo::default(),
            want_validity_ms: self.want.get(),
            reconciling: None,
            broker_nonce: None,
        };
        wire::seal(&self.key, &r)
    }
}

struct Fixture {
    _dir: tempfile::TempDir,
    cfg: Config,
    decider_key_der: Vec<u8>,
    decider_public: String,
    clock: FakeClock,
    a: Node,
    b: Node,
}

fn fixture() -> Fixture {
    let dir = tempfile::tempdir().unwrap();
    let (a, b) = (Node::new("node-a"), Node::new("node-b"));
    let text = format!(
        "instance = \"test\"\nstate_file = \"{}\"\nkey_file = \"{}\"\norder = [\"node-a\", \"node-b\"]\nmax_reports_per_minute = 30\n\
         [[node]]\nname = \"node-a\"\npublic_key = \"{}\"\n[[node]]\nname = \"node-b\"\npublic_key = \"{}\"\n",
        dir.path().join("state.json").display(),
        dir.path().join("decider.key").display(),
        a.key.public_key_b64(),
        b.key.public_key_b64()
    );
    let cfg = Config::parse(&text).unwrap();
    state::init(&cfg.state_file, &cfg.list, 0, WALL0).unwrap();
    // As if this build had answered before: the stored validity and grace
    // make the start hold 62 s (an `init` state alone holds for the bound).
    let Load::Ok(mut st) = state::load(&cfg.state_file) else {
        panic!()
    };
    st.held_validity_ms = Some(60_000);
    st.held_grace_ms = Some(2_000);
    state::store(&cfg.state_file, &st).unwrap();
    let der = SigningKey::generate().unwrap();
    let decider_public = SigningKey::from_pkcs8(&der).unwrap().public_key_b64();
    Fixture {
        _dir: dir,
        cfg,
        decider_key_der: der,
        decider_public,
        clock: FakeClock::new(1000 * S, WALL0),
        a,
        b,
    }
}

impl Fixture {
    /// A decider started and its start hold passed (62 s).
    fn start(&self) -> Decider {
        let d = self.restart();
        self.clock.advance(62 * S);
        d
    }
    /// A decider started now (the hold not passed).
    fn restart(&self) -> Decider {
        Decider::new(
            self.cfg.clone(),
            SigningKey::from_pkcs8(&self.decider_key_der).unwrap(),
            Arc::new(self.clock.clone()),
        )
    }
    fn answer(&self, signed: &Signed) -> Answer {
        wire::open::<Answer>(&self.decider_public, InstanceKind::Test, signed)
            .expect("the answer verifies with the decider's key")
    }
    fn state_bytes(&self) -> Vec<u8> {
        std::fs::read(&self.cfg.state_file).unwrap_or_default()
    }
    /// Both nodes report every 5 s for `secs`; returns the last answers.
    fn run(
        &mut self,
        d: &Decider,
        secs: u64,
        a: Option<bool>,
        b: Option<bool>,
    ) -> (Option<Answer>, Option<Answer>) {
        let mut last = (None, None);
        for _ in 0..secs / 5 {
            if let Some(w) = a {
                last.0 = Some(self.answer(&d.report(&self.a.report(&self.clock, w)).unwrap()));
            }
            if let Some(w) = b {
                last.1 = Some(self.answer(&d.report(&self.b.report(&self.clock, w)).unwrap()));
            }
            self.clock.advance(5 * S);
        }
        last
    }
}

/// Acceptance (1) to (3): A first; A silent: B after the hold and
/// takeover_after; A back: B for the stable period, then A with term 3.
#[test]
fn two_reporters_take_over_and_return() {
    let mut f = fixture();
    let d = f.start();
    let a1 = f.answer(&d.report(&f.a.report(&f.clock, true)).unwrap());
    assert_eq!(
        (a1.primary.as_deref(), a1.term, a1.to.as_str(), a1.seq),
        (Some("node-a"), 1, "node-a", 1)
    );
    assert_eq!(a1.validity_ms, 60_000);
    assert_eq!(a1.list_version, wire::list_version(&f.cfg.list));
    let b1 = f.answer(&d.report(&f.b.report(&f.clock, true)).unwrap());
    assert_eq!((b1.primary.as_deref(), b1.term), (Some("node-a"), 1));
    f.clock.advance(5 * S);
    f.run(&d, 60, Some(true), Some(true));
    // A stops reporting. Its last answer was 5 s ago.
    let last_a = f.clock.now() - 5 * S;
    let mut first_b = None;
    for _ in 0..40 {
        let ans = f.answer(&d.report(&f.b.report(&f.clock, true)).unwrap());
        if ans.primary.as_deref() == Some("node-b") && first_b.is_none() {
            first_b = Some((f.clock.now(), ans.term));
        }
        f.clock.advance(5 * S);
    }
    let (at, term) = first_b.expect("B is named");
    assert_eq!(term, 2);
    assert!(
        at >= last_a + 62 * S && at >= last_a + 120 * S && at <= last_a + 125 * S,
        "{:?}",
        at - last_a
    );
    // A reports working again: B stays for the stable period.
    let (a_ans, _) = f.run(&d, 1795, Some(true), Some(true));
    assert_eq!(a_ans.unwrap().primary.as_deref(), Some("node-b"));
    let (_, b_ans) = f.run(&d, 100, Some(true), Some(true));
    let b_ans = b_ans.unwrap();
    assert_eq!(
        (b_ans.primary.as_deref(), b_ans.term),
        (Some("node-a"), 3),
        "B's answers say primary A, term 3"
    );
    // The history has the changes in order.
    let Load::Ok(s) = state::load(&f.cfg.state_file) else {
        panic!()
    };
    let changes: Vec<Change> = s.history.iter().map(|h| h.change).collect();
    // A silent for takeover_after (longer than the hold): B takes over at
    // once; the return withdraws B first, then names A after the hold.
    assert_eq!(
        changes,
        [
            Change::Init,
            Change::First,
            Change::Takeover,
            Change::Withdrawn,
            Change::Return
        ]
    );
}

/// Acceptance (4): refused requests change nothing.
#[test]
fn bad_signatures_unknown_nodes_and_the_other_instance_kind_are_refused_without_a_change() {
    let f = fixture();
    let d = f.start();
    let before = f.state_bytes();
    // A signature by another key.
    let impostor = Node::new("node-a");
    assert_eq!(
        d.report(&impostor.report(&f.clock, true)).unwrap_err(),
        Refusal::Signature
    );
    // An unknown node.
    let x = Node::new("node-x");
    assert_eq!(
        d.report(&x.report(&f.clock, true)).unwrap_err(),
        Refusal::UnknownNode
    );
    // A live report to this test decider, by node-a's own key: signed under
    // the live domain.
    let a_live = f.a.as_kind(InstanceKind::Live);
    assert_eq!(
        d.report(&a_live.report(&f.clock, true)).unwrap_err(),
        Refusal::Signature,
        "the live domain does not verify at a test decider"
    );
    // Garbage.
    assert_eq!(
        d.report(&Signed {
            body: "{}".into(),
            sig: "x".into()
        })
        .unwrap_err(),
        Refusal::Malformed
    );
    assert_eq!(f.state_bytes(), before, "no state change");
    // A correct report still works afterwards.
    assert_eq!(
        f.answer(&d.report(&f.a.report(&f.clock, true)).unwrap())
            .primary
            .as_deref(),
        Some("node-a")
    );
}

#[test]
fn a_live_decider_refuses_a_test_report() {
    let f = fixture();
    let mut cfg = f.cfg.clone();
    cfg.instance = InstanceKind::Live;
    let d = Decider::new(
        cfg,
        SigningKey::from_pkcs8(&f.decider_key_der).unwrap(),
        Arc::new(f.clock.clone()),
    );
    f.clock.advance(62 * S);
    let before = f.state_bytes();
    assert_eq!(
        d.report(&f.a.report(&f.clock, true)).unwrap_err(),
        Refusal::Signature
    );
    // The same node reporting as live is accepted, and the answer is signed
    // under the live domain only.
    let ans = d
        .report(&f.a.as_kind(InstanceKind::Live).report(&f.clock, true))
        .unwrap();
    assert!(wire::open::<Answer>(&f.decider_public, InstanceKind::Test, &ans).is_err());
    assert_eq!(
        wire::open::<Answer>(&f.decider_public, InstanceKind::Live, &ans)
            .unwrap()
            .primary
            .as_deref(),
        Some("node-a")
    );
    assert_ne!(f.state_bytes(), before);
}

#[test]
fn replays_old_reports_and_floods_are_refused() {
    let f = fixture();
    let d = f.start();
    let r1 = f.a.report(&f.clock, true);
    d.report(&r1).unwrap();
    let before = f.state_bytes();
    assert_eq!(
        d.report(&r1).unwrap_err(),
        Refusal::Replay,
        "the same report again"
    );
    // A report whose wall clock is outside the window, either way.
    for delta in [-61_000, 61_000] {
        let node_clock = FakeClock::new(f.clock.now(), f.clock.wall_ms() + delta);
        assert_eq!(
            d.report(&f.a.report(&node_clock, true)).unwrap_err(),
            Refusal::OutsideWindow
        );
    }
    assert_eq!(f.state_bytes(), before);
    // A flood: 30 per minute; the 30 first in the same instant pass, then
    // refusals; a minute later it passes again.
    let mut refused = 0;
    for _ in 0..40 {
        if d.report(&f.b.report(&f.clock, true)) == Err(Refusal::RateLimited) {
            refused += 1;
        }
    }
    assert_eq!(refused, 10);
    f.clock.advance(60 * S);
    assert!(d.report(&f.b.report(&f.clock, true)).is_ok());
    // The replay check survives a restart: the last number is stored.
    let d2 = f.restart();
    assert_eq!(d2.report(&r1).unwrap_err(), Refusal::Replay);
}

/// Acceptance (5) and A3 through the state file: a restart while A is
/// primary names A at once or nobody, and B only after validity + grace.
#[test]
fn a_restart_names_the_stored_primary_or_nobody_until_the_hold_passed() {
    let mut f = fixture();
    let d = f.start();
    f.run(&d, 30, Some(true), Some(true));
    let Load::Ok(s) = state::load(&f.cfg.state_file) else {
        panic!()
    };
    assert_eq!((s.term, s.primary.as_deref()), (1, Some("node-a")));
    let t = s.last_answer_to_primary.clone().expect("T is stored");
    assert_eq!(t.boot_ms, (f.clock.now() - 5 * S).as_millis() as u64);
    drop(d);
    f.clock.advance(3 * S);
    let d = f.restart();
    // B first: nobody.
    let b = f.answer(&d.report(&f.b.report(&f.clock, true)).unwrap());
    assert_eq!((b.primary, b.note), (None, Some(Note::RestartWaiting)));
    // A: named again at once.
    let a = f.answer(&d.report(&f.a.report(&f.clock, true)).unwrap());
    assert_eq!((a.primary.as_deref(), a.term), (Some("node-a"), 1));
    // Restart again, A dead: B only after validity + grace from the start.
    drop(d);
    let start = f.clock.now();
    let d = f.restart();
    let mut first_b = None;
    for _ in 0..30 {
        let ans = f.answer(&d.report(&f.b.report(&f.clock, true)).unwrap());
        if ans.primary.as_deref() == Some("node-b") {
            first_b = Some(f.clock.now());
            break;
        }
        f.clock.advance(5 * S);
    }
    let at = first_b.unwrap();
    // This process never saw A, so A is not working; the hold from the start
    // decides.
    assert!(
        at >= start + 62 * S && at <= start + 67 * S,
        "{:?}",
        at - start
    );
}

#[test]
fn a_missing_damaged_or_newer_state_names_nobody_and_writes_nothing() {
    for (content, note) in [
        (None, Note::StateMissing),
        (Some("{"), Note::StateDamaged),
        (Some(r#"{"format":9}"#), Note::StateNewer),
    ] {
        let f = fixture();
        match content {
            None => std::fs::remove_file(&f.cfg.state_file).unwrap(),
            Some(c) => std::fs::write(&f.cfg.state_file, c).unwrap(),
        }
        let before = f.state_bytes();
        let d = f.start();
        let a = f.answer(&d.report(&f.a.report(&f.clock, true)).unwrap());
        assert_eq!((a.primary, a.term, a.note), (None, 0, Some(note)));
        assert_eq!(f.state_bytes(), before);
    }
}

/// A3: when the state cannot be stored, no answer is sent.
#[test]
fn no_answer_is_sent_when_the_state_cannot_be_stored() {
    use std::os::unix::fs::PermissionsExt;
    let f = fixture();
    let d = f.start();
    let dir = f.cfg.state_file.parent().unwrap().to_path_buf();
    std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o500)).unwrap();
    let res = d.report(&f.a.report(&f.clock, true));
    std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).unwrap();
    assert_eq!(res.unwrap_err(), Refusal::StateWrite);
    let Load::Ok(s) = state::load(&f.cfg.state_file) else {
        panic!()
    };
    assert_eq!((s.term, s.primary), (0, None));
    // The next report, with the folder writable again, names A with term 1.
    assert_eq!(
        f.answer(&d.report(&f.a.report(&f.clock, true)).unwrap())
            .term,
        1
    );
}

#[test]
fn the_history_is_read_with_a_signed_request() {
    let mut f = fixture();
    let d = f.start();
    f.run(&d, 10, Some(true), None);
    let q = HistoryRequest {
        node: "node-b".into(),
        instance_kind: InstanceKind::Test,
        sent_at_wall: f.clock.wall_ms(),
        since_term: 1,
    };
    let ans: HistoryAnswer = wire::open(
        &f.decider_public,
        InstanceKind::Test,
        &d.history(&wire::seal(&f.b.key, &q)).unwrap(),
    )
    .unwrap();
    assert_eq!(
        ans.entries
            .iter()
            .map(|e| (e.term, e.change))
            .collect::<Vec<_>>(),
        [(1, Change::First)]
    );
    let forged = wire::seal(&f.a.key, &q);
    assert_eq!(d.history(&forged).unwrap_err(), Refusal::Signature);
}

/// A9 through the decider: the answers carry the new list (and the old
/// nodes) while the change waits for the primary's report of the version.
#[test]
fn a_list_change_is_announced_and_applied_after_the_primarys_report() {
    let mut f = fixture();
    let d = f.start();
    f.run(&d, 10, Some(true), Some(true));
    drop(d);
    // The operator removes node-b and adds node-c.
    let c = Node::new("node-c");
    let mut cfg = f.cfg.clone();
    cfg.list = vec![
        f.cfg.list[0].clone(),
        NodeKey {
            name: "node-c".into(),
            public_key: c.key.public_key_b64(),
        },
    ];
    let new_version = wire::list_version(&cfg.list);
    let d = Decider::new(
        cfg.clone(),
        SigningKey::from_pkcs8(&f.decider_key_der).unwrap(),
        Arc::new(f.clock.clone()),
    );
    let a = f.answer(&d.report(&f.a.report(&f.clock, true)).unwrap());
    assert_eq!(a.list_version, new_version);
    assert_eq!(
        a.nodes.iter().map(|n| n.name.as_str()).collect::<Vec<_>>(),
        ["node-a", "node-c", "node-b"]
    );
    // node-b (only in the list in effect) is still heard.
    assert!(d.report(&f.b.report(&f.clock, true)).is_ok());
    let Load::Ok(s) = state::load(&cfg.state_file) else {
        panic!()
    };
    assert_eq!(s.list, f.cfg.list, "not applied yet");
    let n = f.a.seq.get() + 1;
    f.a.seq.set(n + 1);
    d.report(&f.a.report_with(&f.clock, true, n, Some(new_version.clone())))
        .unwrap();
    let a = f.answer(
        &d.report(&f.a.report_with(&f.clock, true, n + 1, Some(new_version)))
            .unwrap(),
    );
    let Load::Ok(s) = state::load(&cfg.state_file) else {
        panic!()
    };
    assert_eq!(s.list, cfg.list, "applied");
    assert_eq!(
        a.nodes.iter().map(|n| n.name.as_str()).collect::<Vec<_>>(),
        ["node-a", "node-c"]
    );
    assert!(d.report(&c.report(&f.clock, true)).is_ok());
    assert_eq!(
        d.report(&f.b.report(&f.clock, true)).unwrap_err(),
        Refusal::UnknownNode,
        "node-b is gone"
    );
}

#[tokio::test]
async fn the_routes_limit_the_body_and_answer_signed_reports() {
    use tower::ServiceExt;
    let f = fixture();
    let d = Arc::new(f.start());
    let app = router(d.clone());
    let req = |body: String| {
        axum::http::Request::post("/v1/report")
            .header("content-type", "application/json")
            .body(axum::body::Body::from(body))
            .unwrap()
    };
    let big = format!("{{\"body\":\"{}\",\"sig\":\"x\"}}", "a".repeat(9000));
    assert_eq!(
        app.clone().oneshot(req(big)).await.unwrap().status(),
        StatusCode::PAYLOAD_TOO_LARGE
    );
    let ok = serde_json::to_string(&f.a.report(&f.clock, true)).unwrap();
    let res = app.clone().oneshot(req(ok)).await.unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let bytes = axum::body::to_bytes(res.into_body(), 64 * 1024)
        .await
        .unwrap();
    let signed: Signed = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(f.answer(&signed).primary.as_deref(), Some("node-a"));
    let x = Node::new("node-x");
    let res = app
        .clone()
        .oneshot(req(
            serde_json::to_string(&x.report(&f.clock, true)).unwrap()
        ))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::FORBIDDEN);
    let health = app
        .oneshot(
            axum::http::Request::get("/v1/health")
                .body(axum::body::Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(health.status(), StatusCode::OK);
}

/// Review S1-01: the operator lowers the validity from 120 s to 60 s and
/// restarts the decider while the primary is silent: nobody else is named
/// before the old answer's permit (120 s) and the grace have passed.
#[test]
fn a_lower_validity_after_a_restart_waits_for_the_old_permit() {
    let f = fixture();
    let mut long = f.cfg.clone();
    long.timing.validity = 120 * S;
    long.timing.takeover_after = 130 * S;
    let d = Decider::new(
        long,
        SigningKey::from_pkcs8(&f.decider_key_der).unwrap(),
        Arc::new(f.clock.clone()),
    );
    f.clock.advance(122 * S);
    let a = f.answer(&d.report(&f.a.report(&f.clock, true)).unwrap());
    assert_eq!(
        (a.primary.as_deref(), a.validity_ms),
        (Some("node-a"), 120_000)
    );
    let t = f.clock.now();
    drop(d);
    f.clock.advance(S);
    // Restart with validity 60 s; A is silent from now on.
    let d = f.restart();
    let mut first_b = None;
    for _ in 0..60 {
        let ans = f.answer(&d.report(&f.b.report(&f.clock, true)).unwrap());
        if ans.primary.as_deref() == Some("node-b") {
            first_b = Some(f.clock.now());
            break;
        }
        f.clock.advance(5 * S);
    }
    let at = first_b.expect("B is named in the end");
    assert!(
        at >= t + 122 * S,
        "B named {:?} after A's answer with 120 s validity",
        at - t
    );
    let Load::Ok(st) = state::load(&f.cfg.state_file) else {
        panic!()
    };
    assert_eq!(
        (st.held_validity_ms, st.held_grace_ms),
        (Some(60_000), Some(2_000)),
        "the new answer's values are stored"
    );
}

/// Review S1-02: after a lost state file and `init --term-floor`, the first
/// naming waits for the bound (the earlier permit's validity is unknown);
/// so does a state file of the build before the stored validity.
#[test]
fn after_init_or_an_older_state_file_the_first_naming_waits_for_the_bound() {
    for older in [false, true] {
        let f = fixture();
        std::fs::remove_file(&f.cfg.state_file).unwrap();
        state::init(&f.cfg.state_file, &f.cfg.list, 8, WALL0).unwrap();
        if older {
            // A format-1 file: no stored validity.
            let text = std::fs::read_to_string(&f.cfg.state_file).unwrap().replace(
                &format!("\"format\":{}", crate::state::FORMAT),
                "\"format\":1",
            );
            std::fs::write(&f.cfg.state_file, text).unwrap();
        }
        let start = f.clock.now();
        let d = f.restart();
        let mut first = None;
        for _ in 0..80 {
            let ans = f.answer(&d.report(&f.b.report(&f.clock, true)).unwrap());
            if ans.primary.is_some() {
                first = Some((f.clock.now(), ans.term));
                break;
            }
            assert_eq!(ans.note, Some(Note::RestartWaiting));
            f.clock.advance(5 * S);
        }
        let (at, term) = first.expect("named after the hold");
        assert!(
            at >= start + crate::rule::MAX_VALIDITY + 2 * S,
            "older {older}: named {:?} after the start",
            at - start
        );
        assert_eq!(term, 9, "above the floor");
    }
}

/// Package S3: a long answer goes only to the named primary, bounded by
/// MAX_VALIDITY; a request from another node is ignored.
#[test]
fn a_long_validity_goes_only_to_the_named_primary_and_is_bounded() {
    let f = fixture();
    let d = f.start();
    f.a.want.set(Some(200_000));
    let a = f.answer(&d.report(&f.a.report(&f.clock, true)).unwrap());
    assert_eq!(
        (a.primary.as_deref(), a.validity_ms),
        (Some("node-a"), 200_000)
    );
    f.b.want.set(Some(200_000));
    let b = f.answer(&d.report(&f.b.report(&f.clock, true)).unwrap());
    assert_eq!(
        (b.primary.as_deref(), b.validity_ms),
        (Some("node-a"), 60_000),
        "not named: the request is ignored"
    );
    f.a.want.set(Some(900_000));
    let a = f.answer(&d.report(&f.a.report(&f.clock, true)).unwrap());
    assert_eq!(a.validity_ms, swarm_proto::wire::MAX_VALIDITY_MS, "bounded");
    f.a.want.set(Some(1_000));
    let a = f.answer(&d.report(&f.a.report(&f.clock, true)).unwrap());
    assert_eq!(a.validity_ms, 60_000, "never below the configured validity");
}

/// Package S3: after a long answer, the hold is the long one: a normal
/// answer after it does not shorten it, and neither does a restart of the
/// decider. B is named only after T + 200 s + grace.
#[test]
fn the_hold_after_a_long_answer_is_the_long_one_also_across_a_restart() {
    for restart in [false, true] {
        let f = fixture();
        let mut d = f.start();
        f.a.want.set(Some(200_000));
        let a = f.answer(&d.report(&f.a.report(&f.clock, true)).unwrap());
        assert_eq!(a.validity_ms, 200_000);
        let t = f.clock.now();
        f.clock.advance(5 * S);
        f.a.want.set(None);
        let a = f.answer(&d.report(&f.a.report(&f.clock, true)).unwrap());
        assert_eq!(a.validity_ms, 60_000, "the next answer is normal");
        if restart {
            d = f.restart();
        }
        // A stops reporting; B reports every 5 s.
        let mut first_b = None;
        for _ in 0..120 {
            f.clock.advance(5 * S);
            let ans = f.answer(&d.report(&f.b.report(&f.clock, true)).unwrap());
            if ans.primary.as_deref() == Some("node-b") {
                first_b = Some(f.clock.now());
                break;
            }
        }
        let at = first_b.expect("B is named");
        assert!(
            at >= t + 200 * S + 2 * S,
            "restart {restart}: B named {:?} after the long answer",
            at - t
        );
    }
}

/// Review S1-02r: after a start whose stored T is of another boot (a
/// restored or older state file), the stored primary is not named before
/// the start hold either.
#[test]
fn a_restored_state_names_nobody_before_the_start_hold() {
    let mut f = fixture();
    let d = f.start();
    f.run(&d, 10, Some(true), Some(true));
    drop(d);
    let Load::Ok(mut s) = state::load(&f.cfg.state_file) else {
        panic!()
    };
    s.last_answer_to_primary.as_mut().unwrap().boot_id = Some("boot-0".into());
    state::store(&f.cfg.state_file, &s).unwrap();
    let start = f.clock.now();
    let d = f.restart();
    let a = f.answer(&d.report(&f.a.report(&f.clock, true)).unwrap());
    assert_eq!(
        (a.primary, a.note),
        (None, Some(Note::RestartWaiting)),
        "the stored primary waits too"
    );
    f.clock.advance(62 * S);
    let a = f.answer(&d.report(&f.a.report(&f.clock, true)).unwrap());
    assert_eq!(
        a.primary.as_deref(),
        Some("node-a"),
        "named after the start hold ({:?})",
        f.clock.now() - start
    );
}

/// Review S2b-01, the decider side: a node new in a list version is named
/// only after the hold of the last answer given under the previous list
/// (its validity plus grace) has passed, and only after the primary
/// reported the new version.
#[test]
fn a_node_new_in_the_list_waits_for_the_previous_lists_hold() {
    let mut f = fixture();
    let d = f.start();
    f.run(&d, 10, Some(true), Some(true));
    drop(d);
    let c = Node::new("node-c");
    let mut cfg = f.cfg.clone();
    cfg.list = vec![
        NodeKey {
            name: "node-c".into(),
            public_key: c.key.public_key_b64(),
        },
        f.cfg.list[0].clone(),
        f.cfg.list[1].clone(),
    ];
    let v = wire::list_version(&cfg.list);
    let d = Decider::new(
        cfg.clone(),
        SigningKey::from_pkcs8(&f.decider_key_der).unwrap(),
        Arc::new(f.clock.clone()),
    );
    // node-c ranks first in the new list and works; A has not reported the
    // new version: node-c is not named.
    for _ in 0..30 {
        let ans = f.answer(&d.report(&c.report(&f.clock, true)).unwrap());
        assert_ne!(
            ans.primary.as_deref(),
            Some("node-c"),
            "the list is not applied while A has not reported it"
        );
        f.answer(&d.report(&f.a.report(&f.clock, true)).unwrap());
        f.clock.advance(5 * S);
    }
    // A reports the new version: the list applies; its last answer under
    // the old list was just now, so node-c waits for that answer's hold.
    let n = f.a.seq.get() + 1;
    f.a.seq.set(n);
    let applied_at = f.clock.now();
    f.answer(
        &d.report(&f.a.report_with(&f.clock, true, n, Some(v.clone())))
            .unwrap(),
    );
    let mut first_c = None;
    for _ in 0..400 {
        f.clock.advance(5 * S);
        let ans = f.answer(&d.report(&c.report(&f.clock, true)).unwrap());
        if ans.primary.as_deref() == Some("node-c") {
            first_c = Some(f.clock.now());
            break;
        }
    }
    let at = first_c.expect("node-c is named in the end (it returns first in rank)");
    assert!(
        at >= applied_at + 62 * S,
        "node-c named {:?} after the list applied",
        at - applied_at
    );
}

#[test]
fn s13_problem_keys_survive_restart_and_change_only_after_recovery() {
    let f = fixture();
    let d = f.start();
    let signed = f.a.report(&f.clock, true);
    let mut r: Report = wire::open(&f.a.key.public_key_b64(), InstanceKind::Test, &signed).unwrap();
    r.operator.alerts = vec![wire::AlertKind::LinkDevice];
    r.operator.return_id = Some("return-1".into());
    let first = f.answer(&d.report(&wire::seal(&f.a.key, &r)).unwrap());
    let key = first.observations[0].problems[0].key.clone();
    drop(d);
    let d = f.restart();
    r.seq += 1;
    let second = f.answer(&d.report(&wire::seal(&f.a.key, &r)).unwrap());
    assert_eq!(second.observations[0].problems[0].key, key);
    r.seq += 1;
    r.operator.alerts.clear();
    d.report(&wire::seal(&f.a.key, &r)).unwrap();
    r.seq += 1;
    r.operator.alerts.push(wire::AlertKind::LinkDevice);
    let third = f.answer(&d.report(&wire::seal(&f.a.key, &r)).unwrap());
    assert_eq!(third.observations[0].problems[0].key, key);
    let third_key = third.observations[0].problems[0].key.clone();
    r.seq += 1;
    r.operator.episodes = vec![wire::AlertEpisode {
        kind: wire::AlertKind::LinkDevice,
        key: "new-episode".into(),
    }];
    let fourth = f.answer(&d.report(&wire::seal(&f.a.key, &r)).unwrap());
    assert_eq!(
        fourth.observations[0].problems[0].key, third_key,
        "a producer episode does not end a held problem"
    );
    assert!(third.observations[0].return_since_wall.is_some());
}
#[tokio::test]
async fn s13_no_primary_push_is_once_per_phone_and_outage_across_restarts() {
    tokio::time::timeout(Duration::from_secs(20), async {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let f = fixture();
        let d = Arc::new(f.start());
        // No notifications before the first primary ever existed.
        let count = Arc::new(AtomicUsize::new(0));
        let deliver = |_: crate::push::Target, text: String, _: i64| {
            count.fetch_add(1, Ordering::SeqCst);
            assert!(text == wire::NO_REPORTS_NOTICE || text == wire::NO_WORKING_REPORTS_NOTICE);
            async { Ok(()) }
        };
        crate::push::tick_with(&d, deliver).await.unwrap();
        assert_eq!(count.load(Ordering::SeqCst), 0);
        d.report(&f.a.report(&f.clock, true)).unwrap();
        let pk = swarm_proto::push::generate().unwrap();
        let q = wire::Subscribe {
            node: "node-a".into(),
            instance_kind: InstanceKind::Test,
            sent_at_wall: f.clock.wall_ms(),
            subscription: wire::PushSubscription {
                endpoint: "https://push.example.test/phone".into(),
                p256dh: swarm_proto::push::public_key(&pk).unwrap(),
                auth: swarm_proto::push::encode(&[7; 16]),
            },
            vapid_pkcs8: pk,
        };
        let _ = crate::push::subscribe_route(State(d.clone()), Json(wire::seal(&f.a.key, &q)))
            .await
            .unwrap();
        f.clock.advance(599 * S);
        crate::push::tick_with(&d, deliver).await.unwrap();
        assert_eq!(count.load(Ordering::SeqCst), 0);
        f.clock.advance(S);
        crate::push::tick_with(&d, deliver).await.unwrap();
        crate::push::tick_with(&d, deliver).await.unwrap();
        assert_eq!(count.load(Ordering::SeqCst), 1);
        drop(d);
        let d = f.restart();
        crate::push::tick_with(&d, deliver).await.unwrap();
        assert_eq!(count.load(Ordering::SeqCst), 1);
        // A genuinely new outage needs a full sustained clear hold.
        for _ in 0..361 {
            f.clock.advance(10 * S);
            d.report(&f.a.report(&f.clock, true)).unwrap();
        }
        f.clock.advance(600 * S);
        crate::push::tick_with(&d, deliver).await.unwrap();
        assert_eq!(count.load(Ordering::SeqCst), 2);
    })
    .await
    .unwrap();
}

// S13/S8 review regressions: these exercise the real signed routes/state.
fn subscription(f: &Fixture) -> wire::Subscribe {
    let pk = swarm_proto::push::generate().unwrap();
    wire::Subscribe {
        node: "node-a".into(),
        instance_kind: InstanceKind::Test,
        sent_at_wall: f.clock.wall_ms(),
        subscription: wire::PushSubscription {
            endpoint: "https://push.example.test/phone".into(),
            p256dh: swarm_proto::push::public_key(&pk).unwrap(),
            auth: swarm_proto::push::encode(&[7; 16]),
        },
        vapid_pkcs8: pk,
    }
}

#[test]
fn f1_a_brief_clear_and_a_producer_episode_change_keep_the_problem_key() {
    let f = fixture();
    let d = f.start();
    let mut r: Report = wire::open(
        &f.a.key.public_key_b64(),
        InstanceKind::Test,
        &f.a.report(&f.clock, true),
    )
    .unwrap();
    r.operator.alerts = vec![wire::AlertKind::Disk];
    let first = f.answer(&d.report(&wire::seal(&f.a.key, &r)).unwrap());
    let key = first.observations[0].problems[0].key.clone();
    r.seq += 1;
    r.operator.alerts.clear();
    d.report(&wire::seal(&f.a.key, &r)).unwrap();
    f.clock.advance(60 * S);
    r.seq += 1;
    r.sent_at_wall = f.clock.wall_ms();
    r.operator.alerts.push(wire::AlertKind::Disk);
    let again = f.answer(&d.report(&wire::seal(&f.a.key, &r)).unwrap());
    assert_eq!(
        again.observations[0].problems[0].key, key,
        "one clear report is not recovery"
    );
    r.seq += 1;
    r.operator.episodes = vec![wire::AlertEpisode {
        kind: wire::AlertKind::Disk,
        key: "new-local-episode".into(),
    }];
    let again = f.answer(&d.report(&wire::seal(&f.a.key, &r)).unwrap());
    assert_eq!(again.observations[0].problems[0].key, key);
}
#[tokio::test]
async fn f3_a_restart_never_counts_its_own_downtime_as_node_silence() {
    let f = fixture();
    let d = Arc::new(f.start());
    d.report(&f.a.report(&f.clock, true)).unwrap();
    let q = subscription(&f);
    crate::push::subscribe_route(State(d.clone()), Json(wire::seal(&f.a.key, &q)))
        .await
        .unwrap();
    drop(d);
    f.clock.advance(2400 * S);
    let d = f.restart();
    crate::push::tick_with(&d, |_, _, _| async {
        panic!("no push before startup hold plus report window")
    })
    .await
    .unwrap();
}
#[test]
fn f4_registration_rejects_node_supplied_text_and_dashboard_address() {
    let f = fixture();
    let q = subscription(&f);
    let mut v = serde_json::to_value(&q).unwrap();
    v["notice_text"] = serde_json::json!("Nucleus arbitrary content");
    assert!(
        serde_json::from_value::<wire::Subscribe>(v).is_err(),
        "registration accepts no text or dashboard URL"
    );
}
#[test]
fn f4_the_state_file_never_persists_full_reports() {
    let f = fixture();
    let d = f.start();
    let mut r: Report = wire::open(
        &f.a.key.public_key_b64(),
        InstanceKind::Test,
        &f.a.report(&f.clock, true),
    )
    .unwrap();
    r.operator.tailnet_key_expiry_wall = Some(123);
    r.clone.last_sent_wall = Some(456);
    d.report(&wire::seal(&f.a.key, &r)).unwrap();
    let v: serde_json::Value = serde_json::from_slice(&f.state_bytes()).unwrap();
    assert!(
        v.get("observations").is_none(),
        "full reports belong only in memory"
    );
}
#[tokio::test]
async fn f20_push_registration_requires_the_primary_its_key_and_the_time_window() {
    let f = fixture();
    let d = Arc::new(f.start());
    d.report(&f.a.report(&f.clock, true)).unwrap();
    let mut q = subscription(&f);
    q.node = "node-b".into();
    assert_eq!(
        crate::push::subscribe_route(State(d.clone()), Json(wire::seal(&f.b.key, &q)))
            .await
            .unwrap_err(),
        Refusal::UnknownNode
    );
    q.node = "node-a".into();
    assert_eq!(
        crate::push::subscribe_route(State(d.clone()), Json(wire::seal(&f.b.key, &q)))
            .await
            .unwrap_err(),
        Refusal::Signature
    );
    for skew in [-3_600_000, 3_600_000] {
        q.sent_at_wall = f.clock.wall_ms() + skew;
        assert_eq!(
            crate::push::subscribe_route(State(d.clone()), Json(wire::seal(&f.a.key, &q)))
                .await
                .unwrap_err(),
            Refusal::OutsideWindow
        );
    }
}

#[tokio::test]
async fn f14_a_damaged_subscription_does_not_block_healthy_phones_and_gone_is_removed() {
    let f = fixture();
    let d = Arc::new(f.start());
    d.report(&f.a.report(&f.clock, true)).unwrap();
    let q = subscription(&f);
    crate::push::subscribe_route(State(d.clone()), Json(wire::seal(&f.a.key, &q)))
        .await
        .unwrap();
    let db = sqlx::SqlitePool::connect(&format!(
        "sqlite:{}",
        f.cfg.key_file.with_extension("push.db").display()
    ))
    .await
    .unwrap();
    sqlx::query("INSERT INTO subscriptions VALUES ('broken','{bad')")
        .execute(&db)
        .await
        .unwrap();
    f.clock.advance(700 * S);
    let count = std::sync::atomic::AtomicUsize::new(0);
    crate::push::tick_with(&d, |_, _, _| {
        count.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        async { Err("push-gone".into()) }
    })
    .await
    .unwrap();
    assert_eq!(count.load(std::sync::atomic::Ordering::SeqCst), 1);
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM subscriptions")
            .fetch_one(&db)
            .await
            .unwrap(),
        0
    );
    db.close().await;
}

#[test]
fn f1_state_and_producer_actions_end_only_after_their_clear_hold() {
    for kind in wire::ALERT_KINDS {
        if *kind == wire::AlertKind::Approvals {
            continue;
        } // F2 binds this kind to its promotion, never later counts.
        let f = fixture();
        let d = f.start();
        let mut r: Report = wire::open(
            &f.a.key.public_key_b64(),
            InstanceKind::Test,
            &f.a.report(&f.clock, true),
        )
        .unwrap();
        r.operator.alerts = vec![*kind];
        let a = f.answer(&d.report(&wire::seal(&f.a.key, &r)).unwrap());
        let key = a.observations[0].problems[0].key.clone();
        r.seq += 1;
        r.operator.alerts.clear();
        d.report(&wire::seal(&f.a.key, &r)).unwrap();
        drop(d);
        f.clock.advance(3599 * S);
        let d = f.restart();
        r.seq += 1;
        r.sent_at_wall = f.clock.wall_ms();
        r.operator.alerts = vec![*kind];
        let a = f.answer(&d.report(&wire::seal(&f.a.key, &r)).unwrap());
        assert_eq!(a.observations[0].problems[0].key, key, "{}", kind.word());
        r.seq += 1;
        r.operator.alerts.clear();
        d.report(&wire::seal(&f.a.key, &r)).unwrap();
        for _ in 0..60 {
            f.clock.advance(60 * S);
            r.seq += 1;
            r.sent_at_wall = f.clock.wall_ms();
            d.report(&wire::seal(&f.a.key, &r)).unwrap();
        }
        r.seq += 1;
        r.sent_at_wall = f.clock.wall_ms();
        r.operator.alerts = vec![*kind];
        let a = f.answer(&d.report(&wire::seal(&f.a.key, &r)).unwrap());
        assert_ne!(a.observations[0].problems[0].key, key, "{}", kind.word());
    }
}
#[test]
fn f2_approvals_are_snapshotted_once_at_promotion_not_at_a_later_report() {
    for count in [0, 5] {
        let f = fixture();
        let d = f.start();
        let mut a: Report = wire::open(
            &f.a.key.public_key_b64(),
            InstanceKind::Test,
            &f.a.report(&f.clock, true),
        )
        .unwrap();
        a.operator.pending_approvals = count;
        d.report(&wire::seal(&f.a.key, &a)).unwrap();
        f.clock.advance(121 * S);
        let mut b: Report = wire::open(
            &f.b.key.public_key_b64(),
            InstanceKind::Test,
            &f.b.report(&f.clock, true),
        )
        .unwrap();
        b.operator.alerts = vec![wire::AlertKind::Approvals]; // stale flag from the former episode
        let answer = f.answer(&d.report(&wire::seal(&f.b.key, &b)).unwrap());
        assert_eq!(answer.primary.as_deref(), Some("node-b"));
        if count == 0 {
            assert!(
                !answer.observations.iter().any(|o| o.report.node == "node-b"
                    && o.problems
                        .iter()
                        .any(|p| p.kind == wire::AlertKind::Approvals))
            );
        }
        let snapshot = answer
            .observations
            .iter()
            .find(|o| o.report.node == "node-b")
            .unwrap()
            .report
            .operator
            .approval_review
            .clone()
            .unwrap();
        assert_eq!(snapshot.pending, Some(count));
        a.seq += 1;
        a.sent_at_wall = f.clock.wall_ms();
        a.operator.pending_approvals = 99;
        d.report(&wire::seal(&f.a.key, &a)).unwrap();
        // Refresh the primary's report; its promotion record cannot be replaced by node text.
        let answer = f.answer(&d.report(&f.b.report(&f.clock, true)).unwrap());
        assert_eq!(
            answer
                .observations
                .iter()
                .find(|o| o.report.node == "node-b")
                .unwrap()
                .report
                .operator
                .approval_review
                .as_ref(),
            Some(&snapshot)
        );
        drop(d);
        let d = f.restart();
        let answer = f.answer(&d.report(&f.b.report(&f.clock, true)).unwrap());
        assert_eq!(
            answer
                .observations
                .iter()
                .find(|o| o.report.node == "node-b")
                .unwrap()
                .report
                .operator
                .approval_review
                .as_ref(),
            Some(&snapshot)
        );
    }
}
#[tokio::test]
async fn f3_startup_push_waits_the_stored_hold_plus_a_complete_report_window() {
    let f = fixture();
    let d = Arc::new(f.start());
    d.report(&f.a.report(&f.clock, true)).unwrap();
    let q = subscription(&f);
    crate::push::subscribe_route(State(d.clone()), Json(wire::seal(&f.a.key, &q)))
        .await
        .unwrap();
    drop(d);
    f.clock.advance(2400 * S);
    let d = f.restart();
    let count = std::sync::atomic::AtomicUsize::new(0);
    let sender = |_: crate::push::Target, text: String, _| {
        assert_eq!(text, wire::NO_REPORTS_NOTICE);
        count.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        async { Ok(()) }
    };
    f.clock.advance(661 * S);
    crate::push::tick_with(&d, sender).await.unwrap();
    assert_eq!(count.load(std::sync::atomic::Ordering::SeqCst), 0);
    f.clock.advance(S);
    crate::push::tick_with(&d, sender).await.unwrap();
    crate::push::tick_with(&d, sender).await.unwrap();
    assert_eq!(count.load(std::sync::atomic::Ordering::SeqCst), 1);
}
#[tokio::test]
async fn f4_push_store_contains_only_endpoint_keys_and_signing_material() {
    let f = fixture();
    let d = Arc::new(f.start());
    d.report(&f.a.report(&f.clock, true)).unwrap();
    let q = subscription(&f);
    crate::push::subscribe_route(State(d.clone()), Json(wire::seal(&f.a.key, &q)))
        .await
        .unwrap();
    let db = sqlx::SqlitePool::connect(&format!(
        "sqlite:{}",
        f.cfg.key_file.with_extension("push.db").display()
    ))
    .await
    .unwrap();
    let body: String = sqlx::query_scalar("SELECT body FROM subscriptions")
        .fetch_one(&db)
        .await
        .unwrap();
    let v: serde_json::Value = serde_json::from_str(&body).unwrap();
    assert_eq!(v.as_object().unwrap().len(), 2);
    assert!(v.get("subscription").is_some());
    assert!(v.get("vapid_pkcs8").is_some());
    for forbidden in [
        "node",
        "sent_at_wall",
        "instance_kind",
        "dashboard_link",
        "notice_text",
    ] {
        assert!(v.get(forbidden).is_none());
    }
    db.close().await;
}

#[test]
fn f4_format_three_reports_are_scrubbed_at_start_without_changing_problem_identity() {
    let f = fixture();
    let d = f.start();
    let mut r: Report = wire::open(
        &f.a.key.public_key_b64(),
        InstanceKind::Test,
        &f.a.report(&f.clock, true),
    )
    .unwrap();
    r.operator.alerts = vec![wire::AlertKind::Disk];
    r.operator.tailnet_key_expiry_wall = Some(123);
    let a = f.answer(&d.report(&wire::seal(&f.a.key, &r)).unwrap());
    let key = a.observations[0].problems[0].key.clone();
    drop(d);
    let mut v: serde_json::Value = serde_json::from_slice(&f.state_bytes()).unwrap();
    v["format"] = serde_json::json!(3);
    v["observations"] = serde_json::to_value(&a.observations).unwrap();
    v.as_object_mut().unwrap().remove("notice_problems");
    std::fs::write(&f.cfg.state_file, serde_json::to_vec(&v).unwrap()).unwrap();
    let d = f.restart();
    let v: serde_json::Value = serde_json::from_slice(&f.state_bytes()).unwrap();
    assert_eq!(v["format"], crate::state::FORMAT);
    assert!(v.get("observations").is_none());
    r.seq += 1;
    let a = f.answer(&d.report(&wire::seal(&f.a.key, &r)).unwrap());
    assert_eq!(a.observations[0].problems[0].key, key);
}

#[test]
fn f1_silence_is_never_counted_as_a_sustained_clear_condition() {
    let f = fixture();
    let d = f.start();
    let mut r: Report = wire::open(
        &f.a.key.public_key_b64(),
        InstanceKind::Test,
        &f.a.report(&f.clock, true),
    )
    .unwrap();
    r.operator.alerts = vec![wire::AlertKind::Disk];
    let a = f.answer(&d.report(&wire::seal(&f.a.key, &r)).unwrap());
    let key = a.observations[0].problems[0].key.clone();
    r.seq += 1;
    r.operator.alerts.clear();
    d.report(&wire::seal(&f.a.key, &r)).unwrap();
    f.clock.advance(7200 * S);
    r.seq += 1;
    r.sent_at_wall = f.clock.wall_ms();
    r.operator.alerts = vec![wire::AlertKind::Disk];
    let a = f.answer(&d.report(&wire::seal(&f.a.key, &r)).unwrap());
    assert_eq!(a.observations[0].problems[0].key, key);
}

#[test]
fn f1_return_and_down_episodes_keep_their_keys_across_brief_recoveries() {
    let f = fixture();
    let d = f.start();
    let mut r: Report = wire::open(
        &f.a.key.public_key_b64(),
        InstanceKind::Test,
        &f.a.report(&f.clock, true),
    )
    .unwrap();
    r.state.working = false;
    r.operator.return_id = Some("1-1000".into());
    r.operator.return_started_wall = Some(1000);
    let a = f.answer(&d.report(&wire::seal(&f.a.key, &r)).unwrap());
    let first = (
        a.observations[0].report.operator.return_id.clone(),
        a.observations[0].down_since_wall,
    );
    r.seq += 1;
    r.state.working = true;
    r.operator.return_id = None;
    d.report(&wire::seal(&f.a.key, &r)).unwrap();
    f.clock.advance(60 * S);
    r.seq += 1;
    r.sent_at_wall = f.clock.wall_ms();
    r.state.working = false;
    r.operator.return_id = Some("2-2000".into());
    r.operator.return_started_wall = Some(2000);
    let a = f.answer(&d.report(&wire::seal(&f.a.key, &r)).unwrap());
    assert_eq!(
        (
            a.observations[0].report.operator.return_id.clone(),
            a.observations[0].down_since_wall
        ),
        first
    );
    r.seq += 1;
    r.state.working = true;
    r.operator.return_id = None;
    d.report(&wire::seal(&f.a.key, &r)).unwrap();
    for _ in 0..60 {
        f.clock.advance(60 * S);
        r.seq += 1;
        r.sent_at_wall = f.clock.wall_ms();
        d.report(&wire::seal(&f.a.key, &r)).unwrap();
    }
    r.seq += 1;
    r.state.working = false;
    r.operator.return_id = Some("3-3000".into());
    r.operator.return_started_wall = Some(3000);
    let a = f.answer(&d.report(&wire::seal(&f.a.key, &r)).unwrap());
    assert_ne!(
        (
            a.observations[0].report.operator.return_id.clone(),
            a.observations[0].down_since_wall
        ),
        first
    );
}

#[test]
fn f7_an_unknown_notice_input_never_closes_an_existing_problem() {
    let f = fixture();
    let d = f.start();
    let mut r: Report = wire::open(
        &f.a.key.public_key_b64(),
        InstanceKind::Test,
        &f.a.report(&f.clock, true),
    )
    .unwrap();
    r.operator.alerts = vec![wire::AlertKind::Backup];
    let a = f.answer(&d.report(&wire::seal(&f.a.key, &r)).unwrap());
    let key = a.observations[0].problems[0].key.clone();
    r.operator.alerts.clear();
    r.operator.unknown_alerts = vec![wire::AlertKind::Backup];
    for _ in 0..61 {
        f.clock.advance(60 * S);
        r.seq += 1;
        r.sent_at_wall = f.clock.wall_ms();
        d.report(&wire::seal(&f.a.key, &r)).unwrap();
    }
    r.operator.unknown_alerts.clear();
    r.operator.alerts = vec![wire::AlertKind::Backup];
    r.seq += 1;
    let a = f.answer(&d.report(&wire::seal(&f.a.key, &r)).unwrap());
    assert_eq!(a.observations[0].problems[0].key, key);
}

#[tokio::test]
async fn f1_no_primary_key_is_immutable_even_when_a_node_is_named_decider() {
    let mut f = fixture();
    f.a.name = "decider";
    f.cfg.list[0].name = "decider".into();
    let d = Arc::new(f.start());
    d.report(&f.a.report(&f.clock, true)).unwrap();
    let mut q = subscription(&f);
    q.node = "decider".into();
    crate::push::subscribe_route(State(d.clone()), Json(wire::seal(&f.a.key, &q)))
        .await
        .unwrap();
    let count = std::sync::atomic::AtomicUsize::new(0);
    let sender = |_: crate::push::Target, _, _| {
        count.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        async { Ok(()) }
    };
    f.clock.advance(700 * S);
    crate::push::tick_with(&d, sender).await.unwrap();
    assert_eq!(count.load(std::sync::atomic::Ordering::SeqCst), 1);
    d.report(&f.a.report(&f.clock, true)).unwrap();
    f.clock.advance(10 * S);
    d.report(&f.a.report(&f.clock, true)).unwrap();
    f.clock.advance(600 * S);
    crate::push::tick_with(&d, sender).await.unwrap();
    assert_eq!(
        count.load(std::sync::atomic::Ordering::SeqCst),
        1,
        "no key may be inferred from a mutable prefix"
    );
}

#[test]
fn f2_approval_notice_keys_are_bound_to_the_episode_even_across_clear_holds() {
    let f = fixture();
    let d = f.start();
    let mut a: Report = wire::open(
        &f.a.key.public_key_b64(),
        InstanceKind::Test,
        &f.a.report(&f.clock, true),
    )
    .unwrap();
    a.operator.pending_approvals = 5;
    d.report(&wire::seal(&f.a.key, &a)).unwrap();
    {
        let mut g = d.inner.lock().unwrap();
        let s = g.state.as_mut().unwrap();
        s.notice_problems.push(crate::state::NoticeProblem {
            node: "node-b".into(),
            kind: "approvals".into(),
            seq: 0,
            key: "node-b:0".into(),
            since_wall: f.clock.wall_ms(),
            clear_since_wall: Some(f.clock.wall_ms()),
            last_clear_wall: Some(f.clock.wall_ms()),
        });
    }
    f.clock.advance(121 * S);
    let mut b: Report = wire::open(
        &f.b.key.public_key_b64(),
        InstanceKind::Test,
        &f.b.report(&f.clock, true),
    )
    .unwrap();
    b.operator.alerts = vec![wire::AlertKind::Approvals];
    let answer = f.answer(&d.report(&wire::seal(&f.b.key, &b)).unwrap());
    let key = answer
        .observations
        .iter()
        .find(|o| o.report.node == "node-b")
        .unwrap()
        .problems[0]
        .key
        .clone();
    assert_ne!(
        key, "node-b:0",
        "a genuinely different promotion must not be suppressed by a previous episode"
    );
    assert_eq!(key, format!("node-b:takeover:{}", answer.term));
    b.operator.alerts.clear();
    b.seq += 1;
    d.report(&wire::seal(&f.b.key, &b)).unwrap();
    for _ in 0..60 {
        f.clock.advance(60 * S);
        b.seq += 1;
        b.sent_at_wall = f.clock.wall_ms();
        d.report(&wire::seal(&f.b.key, &b)).unwrap();
    }
    b.seq += 1;
    b.operator.alerts = vec![wire::AlertKind::Approvals];
    let answer = f.answer(&d.report(&wire::seal(&f.b.key, &b)).unwrap());
    assert_eq!(
        answer
            .observations
            .iter()
            .find(|o| o.report.node == "node-b")
            .unwrap()
            .problems[0]
            .key,
        key,
        "later counts or a lost acknowledgement cannot create another notice for the same takeover"
    );
}

#[tokio::test]
async fn f3_an_incomplete_saved_hold_uses_the_same_full_bound_as_naming() {
    let f = fixture();
    let d = Arc::new(f.start());
    d.report(&f.a.report(&f.clock, true)).unwrap();
    let q = subscription(&f);
    crate::push::subscribe_route(State(d.clone()), Json(wire::seal(&f.a.key, &q)))
        .await
        .unwrap();
    drop(d);
    let Load::Ok(mut s) = state::load(&f.cfg.state_file) else {
        panic!()
    };
    s.held_grace_ms = None;
    state::store(&f.cfg.state_file, &s).unwrap();
    f.clock.advance(1200 * S);
    let d = f.restart();
    f.clock.advance(901 * S);
    crate::push::tick_with(&d, |_, _, _| async {
        panic!("a partial stored hold is unknown, not a shorter hold")
    })
    .await
    .unwrap();
    f.clock.advance(S);
    let count = std::sync::atomic::AtomicUsize::new(0);
    crate::push::tick_with(&d, |_, _, _| {
        count.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        async { Ok(()) }
    })
    .await
    .unwrap();
    assert_eq!(count.load(std::sync::atomic::Ordering::SeqCst), 1);
}

/// Review M1: the answer echoes the report's broker nonce exactly; a
/// report without one gets an answer without one; a nonce that is not 32
/// lowercase hex digits makes the report malformed.
#[test]
fn the_answer_echoes_the_reports_broker_nonce() {
    let f = fixture();
    let d = f.start();
    let with = |n: Option<&str>, seq: u64| {
        let r: Report = serde_json::from_str(&f.a.report_with(&f.clock, true, seq, None).body).unwrap();
        wire::seal(&f.a.key, &Report { broker_nonce: n.map(String::from), ..r })
    };
    let n = "0123456789abcdef0123456789abcdef";
    let a = f.answer(&d.report(&with(Some(n), 1)).unwrap());
    assert_eq!(a.broker_nonce.as_deref(), Some(n));
    let a = f.answer(&d.report(&with(None, 2)).unwrap());
    assert_eq!(a.broker_nonce, None);
    for bad in ["0123", "0123456789ABCDEF0123456789ABCDEF", "g123456789abcdef0123456789abcdef"] {
        assert!(d.report(&with(Some(bad), 3)).is_err(), "{bad}");
    }
}

/// Finding 4 after the acceptance on the final build: right after its own
/// restart the decider named nobody to the node that reported before the
/// stored primary did, and its history said "Withdrawn", then "Reinstated".
/// The case has its own name; the answers are the same.
#[test]
fn f4_a_restarts_wait_for_the_stored_primary_is_recorded_under_its_own_name() {
    let mut f = fixture();
    let d = f.start();
    f.run(&d, 30, Some(true), Some(true));
    drop(d);
    f.clock.advance(3 * S);
    let d = f.restart();
    let b = f.answer(&d.report(&f.b.report(&f.clock, true)).unwrap());
    assert_eq!((b.primary, b.note), (None, Some(Note::RestartWaiting)), "the behaviour does not change");
    f.clock.advance(3 * S);
    let a = f.answer(&d.report(&f.a.report(&f.clock, true)).unwrap());
    assert_eq!((a.primary.as_deref(), a.term), (Some("node-a"), 1));
    let tail: Vec<_> = a.history.iter().rev().take(2).rev().cloned().collect();
    assert_eq!(tail.iter().map(|h| h.change).collect::<Vec<_>>(), [Change::Withdrawn, Change::Reinstated]);
    assert!(tail.iter().all(|h| h.restart), "{tail:?}");
    assert_eq!(tail[0].label(), wire::RESTART_WAITING_LABEL);
    assert_eq!(tail[0].label(), "restart: waiting for the stored primary's report");
    assert_eq!(tail[1].label(), wire::RESTART_REPORTED_LABEL);
    let Load::Ok(s) = state::load(&f.cfg.state_file) else { panic!() };
    assert!(s.history.iter().rev().take(2).all(|h| h.restart), "the stored history has the name too");

    // A real withdrawal (the primary stops working after it reported to
    // this process) keeps its name.
    for _ in 0..20 {
        f.answer(&d.report(&f.a.report(&f.clock, false)).unwrap());
        f.answer(&d.report(&f.b.report(&f.clock, true)).unwrap());
        f.clock.advance(5 * S);
    }
    let Load::Ok(s) = state::load(&f.cfg.state_file) else { panic!() };
    let later: Vec<_> = s.history.iter().skip_while(|h| !(h.change == Change::Reinstated && h.restart)).skip(1).collect();
    assert!(!later.is_empty() && later.iter().all(|h| !h.restart), "{later:?}");
    // An older node reads the history without the field.
    let old = serde_json::to_value(&tail[0]).unwrap();
    assert_eq!(old["restart"], serde_json::Value::Bool(true));
    let plain = serde_json::to_value(later[0]).unwrap();
    assert!(plain.get("restart").is_none(), "absent when false: {plain}");
}

/// Rule A (operator decision of 2026-11-23): a node made from a seed that
/// never cloned reports "not working" with `copy: missing`. It is never
/// named, even as the only reporting node, after the start hold, and after
/// a restart of the decider; the node with a copy is named at once.
#[test]
fn a_node_that_never_received_a_confirmed_copy_is_never_named() {
    let f = fixture();
    f.b.copy.set(Some(wire::CopyState::Missing));
    let d = f.start();
    for _ in 0..200 {
        let ans = f.answer(&d.report(&f.b.report(&f.clock, false)).unwrap());
        assert_eq!((ans.primary, ans.term), (None, 0));
        f.clock.advance(5 * S);
    }
    drop(d);
    let d = f.start();
    for _ in 0..200 {
        let ans = f.answer(&d.report(&f.b.report(&f.clock, false)).unwrap());
        assert_eq!(ans.primary, None);
        let seen = ans.observations.iter().find(|o| o.report.node == "node-b").expect("the report is observed");
        assert!(seen.report.state.copy_missing(), "the field travels to the other nodes");
        f.clock.advance(5 * S);
    }
    f.a.copy.set(Some(wire::CopyState::Missing));
    let ans = f.answer(&d.report(&f.a.report(&f.clock, false)).unwrap());
    assert_eq!(ans.primary, None);
    assert!(ans.observations.iter().all(|o| o.report.seq > 0 && o.report.state.copy_missing()));
    // The origin runs genesis and reports the newly confirmed copy.
    f.a.copy.set(Some(wire::CopyState::Confirmed));
    let ans = f.answer(&d.report(&f.a.report(&f.clock, true)).unwrap());
    assert_eq!((ans.primary.as_deref(), ans.term), (Some("node-a"), 1));
}

/// Rule A: when the node with a copy is down and the other never had one,
/// the decider's existing no-primary push names that cause, once.
#[tokio::test]
async fn the_no_primary_push_names_a_missing_copy_once() {
    tokio::time::timeout(Duration::from_secs(20), async {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let f = fixture();
        let d = Arc::new(f.start());
        f.a.copy.set(Some(wire::CopyState::Confirmed));
        f.b.copy.set(Some(wire::CopyState::Missing));
        d.report(&f.a.report(&f.clock, true)).unwrap();
        let pk = swarm_proto::push::generate().unwrap();
        let q = wire::Subscribe {
            node: "node-a".into(),
            instance_kind: InstanceKind::Test,
            sent_at_wall: f.clock.wall_ms(),
            subscription: wire::PushSubscription {
                endpoint: "https://push.example.test/phone".into(),
                p256dh: swarm_proto::push::public_key(&pk).unwrap(),
                auth: swarm_proto::push::encode(&[7; 16]),
            },
            vapid_pkcs8: pk,
        };
        let _ = crate::push::subscribe_route(State(d.clone()), Json(wire::seal(&f.a.key, &q))).await.unwrap();
        let count = Arc::new(AtomicUsize::new(0));
        let texts = Arc::new(std::sync::Mutex::new(Vec::new()));
        let deliver = |_: crate::push::Target, text: String, _: i64| {
            count.fetch_add(1, Ordering::SeqCst);
            texts.lock().unwrap().push(text);
            async { Ok(()) }
        };
        // A is silent; B reports "no copy" every 10 s.
        let mut last = None;
        for _ in 0..61 {
            f.clock.advance(10 * S);
            last = Some(f.answer(&d.report(&f.b.report(&f.clock, false)).unwrap()));
        }
        assert_eq!(last.unwrap().primary, None, "B is never named");
        crate::push::tick_with(&d, deliver).await.unwrap();
        crate::push::tick_with(&d, deliver).await.unwrap();
        assert_eq!(count.load(Ordering::SeqCst), 1);
        let text = texts.lock().unwrap()[0].clone();
        assert!(text.contains("node-a has a copy and is down"), "{text}");
        assert!(!text.contains("genesis"), "{text}");
        let mut guard = d.inner.lock().unwrap();
        let state = guard.state.as_mut().unwrap();
        let a = state.observations.iter_mut().find(|o| o.report.node == "node-a").unwrap();
        a.received_wall = f.clock.wall_ms();
        a.report.state.working = false;
        a.report.state.why = vec![wire::Reason::DiskLow];
        let text = crate::push::no_primary_text(state, f.clock.wall_ms(), Duration::from_secs(600));
        assert!(text.contains("node-a has a copy and reports disk space low"), "{text}");
        assert!(!text.contains("genesis"), "{text}");
        state.observations.iter_mut().find(|o| o.report.node == "node-a").unwrap().report.state.copy = Some(wire::CopyState::Missing);
        let text = crate::push::no_primary_text(state, f.clock.wall_ms(), Duration::from_secs(600));
        assert!(text.contains("run 'nucleus swarm genesis' on the node that holds the original data"), "{text}");
    })
    .await
    .unwrap();
}
