//! Package S2b: the promise, the outage permit, assumption A7.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::Duration;

use swarm_proto::clock::{Clock, FakeClock};
use swarm_proto::keys::SigningKey;
use swarm_proto::wire::{self, Answer, InstanceKind, NodeKey, PromiseRefusal, PromiseReply, Signed};

use super::gate::{self, Action, ActionKind, Refusal};
use super::outage::{self, PeerTransport};
use super::promise;
use super::role::{self, Local, StoredAnswer};

const S: Duration = Duration::from_secs(1);

pub(super) struct Node {
    pub name: &'static str,
    pub ws: tempfile::TempDir,
    pub der: Vec<u8>,
    pub clock: FakeClock,
    pub test: bool,
}

impl Node {
    pub fn key(&self) -> SigningKey {
        SigningKey::from_pkcs8(&self.der).unwrap()
    }
    pub fn local(&self) -> Local {
        Local::load(self.ws.path()).unwrap()
    }
    pub fn public(&self) -> NodeKey {
        NodeKey { name: self.name.into(), public_key: self.key().public_key_b64() }
    }
}

pub(super) fn node(name: &'static str, decider_public: &str, enabled: bool, test: bool, clock: FakeClock) -> Node {
    let ws = tempfile::tempdir().unwrap();
    let der = SigningKey::generate().unwrap();
    std::fs::write(
        ws.path().join("nucleus.toml"),
        format!(
            "[swarm]\nenabled = {enabled}\ndecider_key = \"{decider_public}\"\ninternet_probe = \"127.0.0.1:9\"\n[nodes]\nname = \"{name}\"\n[instance]\ntest = {test}\n"
        ),
    )
    .unwrap();
    Node { name, ws, der, clock, test }
}

/// Store an answer for `n` signed by the decider key `kd`, sent now.
pub(super) fn store_answer(n: &Node, kd: &SigningKey, primary: Option<&str>, term: u64, seq: u64, nodes: &[NodeKey]) {
    let a = Answer {
        to: n.name.into(),
        seq,
        instance_kind: InstanceKind::of(n.test),
        primary: primary.map(String::from),
        term,
        validity_ms: 60_000,
        list_version: wire::list_version(nodes),
        nodes: nodes.to_vec(),
        as_of_wall: n.clock.wall_ms(),
        note: None,
    };
    let s = StoredAnswer {
        format: role::ANSWER_FORMAT,
        answer: wire::seal(kd, &a),
        sent_at_boot_ms: n.clock.now().as_millis() as u64,
        boot_id: n.clock.boot_id().unwrap(),
        sent_at_wall: n.clock.wall_ms(),
        received_at_wall: n.clock.wall_ms(),
        highest_term: term,
        named_since_boot_ms: None,
    };
    role::store(n.ws.path(), &s).unwrap();
}

fn permit(n: &Node, max: u64) -> Result<gate::Permit, Refusal> {
    gate::permit_with(n.ws.path(), &n.local(), &n.clock, &Action { kind: ActionKind::WhatsAppSend, max: Duration::from_secs(max) })
}

/// Promise requests delivered directly to the peers' promise code.
struct Direct<'a> {
    peers: HashMap<&'static str, &'a Node>,
    /// Peers whose probe reaches the decider.
    reach: HashSet<&'static str>,
    /// Peers that do not answer.
    silent: Mutex<HashSet<&'static str>>,
}

#[async_trait::async_trait]
impl PeerTransport for Direct<'_> {
    async fn ask(&self, peer: &str, request: &Signed) -> Result<Signed, String> {
        if self.silent.lock().unwrap().contains(peer) {
            return Err("no answer".into());
        }
        let n = self.peers.get(peer).ok_or("unknown")?;
        let reach = self.reach.contains(peer);
        promise::answer_request(n.ws.path(), &n.local(), &n.clock, &n.key(), request, || async move { reach }).await.map_err(|e| format!("{e:#}"))
    }
}

struct Swarm {
    kd: SigningKey,
    a: Node,
    b: Node,
    c: Node,
}

fn swarm() -> Swarm {
    let kd = SigningKey::from_pkcs8(&SigningKey::generate().unwrap()).unwrap();
    let pk = kd.public_key_b64();
    let clock = |w| FakeClock::new(1000 * S, w);
    let (a, b, c) = (node("node-a", &pk, true, true, clock(0)), node("node-b", &pk, true, true, clock(0)), node("node-c", &pk, true, true, clock(0)));
    let list = [a.public(), b.public(), c.public()];
    store_answer(&a, &kd, Some("node-a"), 3, 10, &list);
    store_answer(&b, &kd, Some("node-a"), 3, 11, &list);
    store_answer(&c, &kd, Some("node-a"), 3, 12, &list);
    Swarm { kd, a, b, c }
}

impl Swarm {
    fn list(&self) -> Vec<NodeKey> {
        vec![self.a.public(), self.b.public(), self.c.public()]
    }
    fn direct(&self) -> Direct<'_> {
        Direct { peers: HashMap::from([("node-a", &self.a), ("node-b", &self.b), ("node-c", &self.c)]), reach: HashSet::new(), silent: Mutex::new(HashSet::new()) }
    }
    fn advance(&self, d: Duration) {
        for n in [&self.a, &self.b, &self.c] {
            n.clock.advance(d);
        }
    }
    fn request(&self, from: &Node, to: &str, term: u64) -> Signed {
        promise::request(&from.local(), &from.key(), to, term, &from.clock)
    }
}

fn reply(n: &Node, signed: &Signed) -> PromiseReply {
    wire::open(&n.key().public_key_b64(), InstanceKind::Test, signed).unwrap()
}

/// A8 and the order: the promise is stored before the checks run, and binds
/// the node until its end whatever the answer.
#[tokio::test]
async fn the_promise_is_stored_before_the_check_and_binds_whatever_the_answer() {
    tokio::time::timeout(Duration::from_secs(30), async {
        let s = swarm();
        let req = s.request(&s.a, "node-b", 3);
        let ws = s.b.ws.path().to_path_buf();
        let probe = || async move {
            assert!(ws.join(super::PROMISE_FILE).exists(), "stored before the probe");
            false
        };
        let r = promise::answer_request(s.b.ws.path(), &s.b.local(), &s.b.clock, &s.b.key(), &req, probe).await.unwrap();
        assert_eq!((reply(&s.b, &r).promised_ms, reply(&s.b, &r).refused), (Some(60_000), None));
        // B's own answer could name B later: its gate gives no permit while
        // the promise runs.
        store_answer(&s.b, &s.kd, Some("node-b"), 4, 20, &s.list());
        assert!(matches!(permit(&s.b, 0), Err(Refusal::PromiseRunning { .. })));
        // A refused promise binds too.
        let req = s.request(&s.a, "node-c", 3);
        let r = promise::answer_request(s.c.ws.path(), &s.c.local(), &s.c.clock, &s.c.key(), &req, || async { true }).await.unwrap();
        assert_eq!(reply(&s.c, &r).refused, Some(PromiseRefusal::ReachesDecider));
        store_answer(&s.c, &s.kd, Some("node-c"), 4, 21, &s.list());
        assert!(matches!(permit(&s.c, 0), Err(Refusal::PromiseRunning { .. })));
        s.advance(60 * S);
        store_answer(&s.c, &s.kd, Some("node-c"), 4, 22, &s.list());
        assert!(permit(&s.c, 0).is_ok(), "after its end the promise binds no more");
    })
    .await
    .unwrap();
}

/// Every refusal reason, and the term rule in both directions (D-S2b.4).
#[tokio::test]
async fn the_refusals_and_the_term_rule() {
    tokio::time::timeout(Duration::from_secs(30), async {
        let s = swarm();
        // B's last answer names B with term 4; A asks with term 3: refused.
        store_answer(&s.b, &s.kd, Some("node-b"), 4, 30, &s.list());
        let r = promise::answer_request(s.b.ws.path(), &s.b.local(), &s.b.clock, &s.b.key(), &s.request(&s.a, "node-b", 3), || async { false }).await.unwrap();
        assert_eq!(reply(&s.b, &r).refused, Some(PromiseRefusal::NamesMe));
        // B (term 4) asks A, whose last answer names A with term 3: promised.
        let r = promise::answer_request(s.a.ws.path(), &s.a.local(), &s.a.clock, &s.a.key(), &s.request(&s.b, "node-a", 4), || async { false }).await.unwrap();
        assert_eq!(reply(&s.a, &r).refused, None);
        // C is on the path itself: refused.
        store_answer(&s.c, &s.kd, Some("node-c"), 5, 31, &s.list());
        assert!(outage::on_report_failed(s.c.ws.path(), &s.c.local(), &s.c.clock));
        let r = promise::answer_request(s.c.ws.path(), &s.c.local(), &s.c.clock, &s.c.key(), &s.request(&s.a, "node-c", 6), || async { false }).await.unwrap();
        assert_eq!(reply(&s.c, &r).refused, Some(PromiseRefusal::OnPath));
        assert!(!outage::on_path(s.c.ws.path()), "a node that promised leaves its own path");
    })
    .await
    .unwrap();
}

/// A forged request, another instance kind, another addressee, and a node
/// with [swarm] off: refused, nothing stored.
#[tokio::test]
async fn forged_requests_and_a_node_with_swarm_off_store_nothing() {
    tokio::time::timeout(Duration::from_secs(30), async {
        let s = swarm();
        let other = SigningKey::from_pkcs8(&SigningKey::generate().unwrap()).unwrap();
        let forged = promise::request(&s.a.local(), &other, "node-b", 3, &s.a.clock);
        assert!(promise::answer_request(s.b.ws.path(), &s.b.local(), &s.b.clock, &s.b.key(), &forged, || async { false }).await.is_err());
        let not_for_b = s.request(&s.a, "node-c", 3);
        assert!(promise::answer_request(s.b.ws.path(), &s.b.local(), &s.b.clock, &s.b.key(), &not_for_b, || async { false }).await.is_err());
        // A live node's request at a test node.
        let live = node("node-a", &s.kd.public_key_b64(), true, false, s.a.clock.clone());
        let live_req = promise::request(&live.local(), &s.a.key(), "node-b", 3, &s.a.clock);
        assert!(promise::answer_request(s.b.ws.path(), &s.b.local(), &s.b.clock, &s.b.key(), &live_req, || async { false }).await.is_err());
        assert!(!s.b.ws.path().join(super::PROMISE_FILE).exists());
        let off = node("node-b", &s.kd.public_key_b64(), false, true, s.b.clock.clone());
        store_answer(&off, &s.kd, Some("node-a"), 3, 40, &s.list());
        assert!(promise::answer_request(off.ws.path(), &off.local(), &off.clock, &off.key(), &s.request(&s.a, "node-b", 3), || async { false }).await.is_err());
        assert!(!off.ws.path().join(super::PROMISE_FILE).exists(), "[swarm] off: no promise");
    })
    .await
    .unwrap();
}

/// The outage permit: entered at a failed report while the answer is
/// valid; E is the earliest peer promise end minus the grace; the permit at
/// its edges; a silent peer leaves its earlier promise until E; after E the
/// path lapses and is not entered again on the same answer.
#[tokio::test]
async fn the_outage_permit_runs_to_e_and_lapses_without_re_entry() {
    tokio::time::timeout(Duration::from_secs(30), async {
        let s = swarm();
        let t = s.direct();
        assert!(outage::on_report_failed(s.a.ws.path(), &s.a.local(), &s.a.clock));
        // Before any promise the normal permit still applies (answer valid).
        assert!(permit(&s.a, 10).is_ok());
        outage::round(s.a.ws.path(), &s.a.local(), &s.a.clock, &s.a.key(), &t).await.unwrap();
        let o = outage::load(s.a.ws.path());
        assert!(o.peers.iter().all(|p| p.answered && p.last_refusal.is_none()), "{o:?}");
        let sent = s.a.clock.now();
        // The answer expires at sent + 60 s; E = sent + 60 - 2 s.
        s.advance(55 * S);
        assert_eq!(outage::permit_end(s.a.ws.path(), &s.a.local(), &s.a.clock), Ok(sent + 58 * S));
        assert!(permit(&s.a, 0).is_err(), "3 s left: 0 + 5 is not below 3");
        // A second round 5 s later: C does not answer, B promises again: E
        // stays at C's first promise.
        s.advance(Duration::ZERO);
        t.silent.lock().unwrap().insert("node-c");
        let back = s.a.clock.now() - 50 * S;
        let _ = back;
        // Rebuild: new path state with rounds at 0 and 5 s.
        std::fs::remove_file(s.a.ws.path().join(super::OUTAGE_FILE)).unwrap();
        std::fs::remove_file(s.b.ws.path().join(super::PROMISE_FILE)).unwrap();
        std::fs::remove_file(s.c.ws.path().join(super::PROMISE_FILE)).unwrap();
        store_answer(&s.a, &s.kd, Some("node-a"), 3, 50, &s.list());
        t.silent.lock().unwrap().clear();
        assert!(outage::on_report_failed(s.a.ws.path(), &s.a.local(), &s.a.clock));
        let r0 = s.a.clock.now();
        outage::round(s.a.ws.path(), &s.a.local(), &s.a.clock, &s.a.key(), &t).await.unwrap();
        s.advance(5 * S);
        t.silent.lock().unwrap().insert("node-c");
        outage::round(s.a.ws.path(), &s.a.local(), &s.a.clock, &s.a.key(), &t).await.unwrap();
        let o = outage::load(s.a.ws.path());
        assert_eq!(outage::end(&o, 2 * S), Some(r0 + 58 * S), "E from C's earlier promise");
        s.advance(55 * S); // r0 + 60: the answer expired; E passed.
        assert_eq!(permit(&s.a, 0).unwrap_err(), Refusal::Expired { term: 3 });
        outage::round(s.a.ws.path(), &s.a.local(), &s.a.clock, &s.a.key(), &t).await.unwrap();
        assert!(!outage::on_path(s.a.ws.path()), "lapsed");
        assert!(!outage::on_report_failed(s.a.ws.path(), &s.a.local(), &s.a.clock), "no re-entry on the same answer");
    })
    .await
    .unwrap();
}

/// Continuing past the answer's validity on the peers' promises, a sleep
/// that passes E, a report that reaches the decider, and the outage's one
/// message (due after outage_notice_after, ended with the outage).
#[tokio::test]
async fn continuing_past_the_validity_a_sleep_and_the_due_message() {
    tokio::time::timeout(Duration::from_secs(30), async {
        let s = swarm();
        let t = s.direct();
        assert!(outage::on_report_failed(s.a.ws.path(), &s.a.local(), &s.a.clock));
        // Rounds every 5 s for 31 minutes: the permit holds throughout.
        let mut held = 0;
        for i in 0..(31 * 12) {
            outage::round(s.a.ws.path(), &s.a.local(), &s.a.clock, &s.a.key(), &t).await.unwrap();
            if i > 12 && permit(&s.a, 30).is_ok() {
                held += 1;
            }
            s.advance(5 * S);
        }
        assert!(held > 300, "{held}");
        let n = outage::load(s.a.ws.path()).notice.expect("the message is due after 30 minutes");
        assert_eq!(n.text, "The decider cannot be reached from any node; Nucleus continues on node-a.");
        assert!(n.key.starts_with("swarm:decider-out:"));
        // B and C hold promises: no permit for them.
        store_answer(&s.b, &s.kd, Some("node-b"), 4, 60, &s.list());
        assert!(matches!(permit(&s.b, 0), Err(Refusal::PromiseRunning { .. })));
        // A sleeps past E: no permit at wake.
        s.advance(120 * S);
        assert!(permit(&s.a, 0).is_err());
        // A report reaches the decider: the path ends, the message with it.
        outage::on_report_ok(s.a.ws.path());
        let o = outage::load(s.a.ws.path());
        assert!(!o.active && o.notice.is_none());
    })
    .await
    .unwrap();
}

/// Assumption A7, from the permit side: every function of the swarm module
/// that can return a permit reads the promise (directly, or by calling one
/// that does), and no function returns a role without a deadline to
/// callers outside the gate except through a permit.
#[test]
fn every_function_that_returns_a_permit_reads_the_promise() {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("src/swarm");
    let mut fns: Vec<(String, String, bool)> = Vec::new(); // (name, body, returns a permit)
    for e in std::fs::read_dir(&dir).unwrap() {
        let p: PathBuf = e.unwrap().path();
        if p.extension().is_none_or(|x| x != "rs") || p.file_name().is_some_and(|n| n.to_string_lossy().contains("tests")) {
            continue;
        }
        let src = std::fs::read_to_string(&p).unwrap();
        let mut at = 0;
        while let Some(i) = src[at..].find("fn ") {
            let start = at + i;
            at = start + 3;
            let Some(paren) = src[start..].find('(') else { break };
            let name = src[start + 3..start + paren].trim().to_string();
            if name.is_empty() || !name.chars().all(|c| c.is_alphanumeric() || c == '_') {
                continue;
            }
            let Some(brace) = src[start..].find('{') else { break };
            let sig = &src[start..start + brace];
            // The body: to the next function (good enough to see calls).
            let end = src[start + brace..].find("fn ").map(|x| start + brace + x).unwrap_or(src.len());
            let body = src[start + brace..end].to_string();
            fns.push((name, body, sig.contains("Permit")));
        }
    }
    let mut reads: HashSet<String> = HashSet::new();
    loop {
        let before = reads.len();
        for (name, body, _) in &fns {
            if body.contains("promise::check(") || reads.iter().any(|r| body.contains(&format!("{r}("))) {
                reads.insert(name.clone());
            }
        }
        if reads.len() == before {
            break;
        }
    }
    let permit_fns: Vec<&String> = fns.iter().filter(|(_, _, p)| *p).map(|(n, _, _)| n).collect();
    assert!(permit_fns.iter().any(|n| *n == "permit") && permit_fns.iter().any(|n| *n == "permit_with"), "{permit_fns:?}");
    for n in permit_fns {
        assert!(reads.contains(n), "{n} returns a permit without reading the promise");
    }
}

/// Review S2-01: no yes-or-no answer about being the primary exists in the
/// code, a role is returned only for display, and the only permit without a
/// deadline is built in the `[swarm]`-off branch of `gate::permit`.
#[test]
fn no_role_answer_without_a_deadline_exists() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let mut stack = vec![root.clone()];
    while let Some(d) = stack.pop() {
        for e in std::fs::read_dir(&d).unwrap() {
            let p = e.unwrap().path();
            if p.is_dir() {
                stack.push(p);
                continue;
            }
            if p.extension().is_none_or(|x| x != "rs") || p.file_name().is_some_and(|n| n.to_string_lossy().contains("tests")) {
                continue;
            }
            let src = std::fs::read_to_string(&p).unwrap();
            let src = src.split("\n#[cfg(test)]\nmod ").next().unwrap();
            assert!(!src.contains("fn is_primary"), "{}: a yes-or-no primary check", p.display());
            // The swarm's role type (caller.rs has its own `Role`).
            let swarm_file = p.starts_with(root.join("swarm")) || p.starts_with(root.join("cmd/swarm.rs"));
            for (i, _) in src.match_indices(") -> Role {").filter(|_| swarm_file) {
                let line_start = src[..i].rfind("fn ").unwrap();
                let name = src[line_start + 3..].split('(').next().unwrap();
                assert!(name.ends_with("for_display"), "{}: {name} returns a role for a check", p.display());
            }
        }
    }
    let gate = std::fs::read_to_string(root.join("swarm/gate.rs")).unwrap();
    assert_eq!(gate.matches("deadline: None").count(), 1, "one permit without a deadline");
    let i = gate.find("deadline: None").unwrap();
    let before = &gate[..i];
    assert!(before.rfind("if !local.cfg.enabled {").unwrap() > before.rfind("pub fn permit(").unwrap(), "only in permit's [swarm]-off branch");
}
