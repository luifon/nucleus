//! Package S3: the shared permit cases (`core/fixtures/swarm-permit-cases.json`).
//!
//! The Rust gate (`gate::permit_with`, `gate::permit_long_with`) and the
//! WhatsApp bot's gate (`messaging/whatsapp/src/swarm_gate.ts`) read the
//! same stored answer, promise and outage state with the same rules; both
//! test suites decide every case of this file and must reach its expected
//! result. The file holds signed answers made once with a decider key that
//! exists only while the cases are written (`NUCLEUS_WRITE_PERMIT_CASES=1
//! cargo test … write_the_shared_permit_cases -- --ignored`); only its
//! public key is stored.

use std::path::Path;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use swarm_proto::clock::FakeClock;
use swarm_proto::keys::SigningKey;
use swarm_proto::wire::{self, Answer, InstanceKind, NodeKey};

use super::gate::{self, Action, ActionKind};
use super::role::{self, Local, StoredAnswer};

pub const CASES_FILE: &str = "fixtures/swarm-permit-cases.json";

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Settings {
    pub enabled: bool,
    pub decider_key: String,
    pub node: String,
    pub test: bool,
    pub send_margin: String,
    pub act_max: String,
    pub promise_for: String,
    pub promise_grace: String,
    pub outage_path: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Files {
    /// The text of `memory/swarm/answer.json`; None: no file.
    pub answer: Option<String>,
    pub promise: Option<String>,
    pub outage: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ClockReading {
    pub now_ms: u64,
    pub boot_id: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CaseAction {
    pub max_ms: u64,
    /// A long act's key (its permit is asked through the long path).
    pub long_key: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Expect {
    pub granted: bool,
    pub refusal: Option<String>,
    /// The deadline on the sleep-counting clock (None with `[swarm]` off).
    pub deadline_ms: Option<u64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Case {
    pub name: String,
    pub settings: Settings,
    pub files: Files,
    pub clock: ClockReading,
    pub action: CaseAction,
    pub expect: Expect,
}

/// The settings file a case describes.
pub fn toml_of(s: &Settings) -> String {
    format!(
        "[swarm]\nenabled = {}\ndecider_key = \"{}\"\ninternet_probe = \"127.0.0.1:9\"\nsend_margin = \"{}\"\nact_max = \"{}\"\npromise_for = \"{}\"\npromise_grace = \"{}\"\noutage_path = {}\n[nodes]\nname = \"{}\"\n[instance]\ntest = {}\n",
        s.enabled, s.decider_key, s.send_margin, s.act_max, s.promise_for, s.promise_grace, s.outage_path, s.node, s.test
    )
}

/// Decide `c` with the Rust gate in a scratch workspace.
pub fn decide(c: &Case) -> Expect {
    let d = tempfile::tempdir().unwrap();
    let ws = d.path();
    std::fs::write(ws.join("nucleus.toml"), toml_of(&c.settings)).unwrap();
    std::fs::create_dir_all(ws.join(super::SWARM_DIR)).unwrap();
    for (name, text) in [(super::ANSWER_FILE, &c.files.answer), (super::PROMISE_FILE, &c.files.promise), (super::OUTAGE_FILE, &c.files.outage)] {
        if let Some(t) = text {
            std::fs::write(ws.join(name), t).unwrap();
        }
    }
    let action = Action { kind: ActionKind::WhatsAppSend, max: Duration::from_millis(c.action.max_ms) };
    let r = if !c.settings.enabled {
        match &c.action.long_key {
            Some(k) => gate::permit_long(ws, &action, k),
            None => gate::permit(ws, &action),
        }
    } else {
        let clock = FakeClock::new(Duration::from_millis(c.clock.now_ms), 0);
        clock.set_boot_id(c.clock.boot_id.as_deref());
        let local = Local::load(ws).unwrap();
        match &c.action.long_key {
            Some(k) => gate::permit_long_with(ws, &local, &clock, &action, k),
            None => gate::permit_with(ws, &local, &clock, &action),
        }
    };
    match r {
        Ok(p) => Expect { granted: true, refusal: None, deadline_ms: p.deadline().map(|d| d.as_millis() as u64) },
        Err(why) => Expect { granted: false, refusal: Some(why.code().to_string()), deadline_ms: None },
    }
}

/// Read the cases file.
pub fn read_cases(core_dir: &Path) -> Vec<Case> {
    let text = std::fs::read_to_string(core_dir.join(CASES_FILE)).expect("the shared permit cases");
    let v: Value = serde_json::from_str(&text).unwrap();
    serde_json::from_value(v["cases"].clone()).unwrap()
}

const NOW: u64 = 1_000_000;
const BOOT: &str = "boot-1";

fn settings(enabled: bool, decider_key: &str) -> Settings {
    Settings {
        enabled,
        decider_key: decider_key.into(),
        node: "node-a".into(),
        test: false,
        send_margin: "5s".into(),
        act_max: "40s".into(),
        promise_for: "60s".into(),
        promise_grace: "2s".into(),
        outage_path: true,
    }
}

struct Gen {
    key: SigningKey,
    other: SigningKey,
}

impl Gen {
    fn answer(&self, to: &str, primary: Option<&str>, term: u64, validity_ms: u64) -> Answer {
        Answer {
            observations: Vec::new(), history: Vec::new(), push_receipts: Vec::new(),
            to: to.into(),
            seq: 7,
            instance_kind: InstanceKind::Live,
            primary: primary.map(String::from),
            term,
            validity_ms,
            list_version: "v1".into(),
            nodes: vec![NodeKey { name: "node-a".into(), public_key: "a".into() }, NodeKey { name: "node-b".into(), public_key: "b".into() }],
            as_of_wall: 0,
            note: None,
            broker_nonce: None,
        }
    }
    /// The stored answer `a` signed by `key`, sent `ago_ms` before NOW.
    fn stored(&self, key: &SigningKey, a: &Answer, ago_ms: u64, boot: &str, highest: u64, format: u32) -> String {
        let s = StoredAnswer {
            format,
            answer: wire::seal(key, a),
            sent_at_boot_ms: NOW - ago_ms,
            boot_id: boot.into(),
            sent_at_wall: 0,
            received_at_wall: 0,
            highest_term: highest,
            named_since_boot_ms: None,
            named_term: None,
        };
        serde_json::to_string(&s).unwrap()
    }
    fn primary(&self, ago_ms: u64, validity_ms: u64) -> String {
        self.stored(&self.key, &self.answer("node-a", Some("node-a"), 3, validity_ms), ago_ms, BOOT, 3, role::ANSWER_FORMAT)
    }
}

fn case(name: &str, s: &Settings, answer: Option<String>, promise: Option<String>, outage: Option<String>, max_ms: u64, long_key: Option<&str>) -> Case {
    Case {
        name: name.into(),
        settings: s.clone(),
        files: Files { answer, promise, outage },
        clock: ClockReading { now_ms: NOW, boot_id: Some(BOOT.into()) },
        action: CaseAction { max_ms, long_key: long_key.map(String::from) },
        expect: Expect { granted: false, refusal: None, deadline_ms: None },
    }
}

fn outage_state(peers_promised: bool, entered_ago_ms: u64) -> String {
    let peer = if peers_promised {
        json!({ "node": "node-b", "sent_at_boot_ms": NOW - 1_000, "length_ms": 60_000, "last_refusal": null, "answered": true, "round": 1 })
    } else {
        json!({ "node": "node-b", "sent_at_boot_ms": null, "length_ms": 0, "last_refusal": null, "answered": false, "round": 0 })
    };
    let end = peers_promised.then_some(NOW - 1_000 + 60_000 - 2_000);
    json!({
        "format": super::outage::OUTAGE_FORMAT, "active": true, "term": 3, "answer_seq": 7, "boot_id": BOOT,
        "entered_at_boot_ms": NOW - entered_ago_ms, "until_boot_ms": NOW - 1_000, "end_ms": end, "round": 1,
        "renewals_ended": false, "lapsed_seq": null, "started_wall": 0,
        "peers": [peer], "notice": null
    })
    .to_string()
}

fn outage_state_ended() -> String {
    let mut v: Value = serde_json::from_str(&outage_state(true, 30_000)).unwrap();
    v["end_ms"] = json!(NOW - 1);
    v.to_string()
}

/// Every case, with its expected result as the Rust gate decides it.
pub fn build() -> (String, Vec<Case>) {
    let der = SigningKey::generate().unwrap();
    let other = SigningKey::from_pkcs8(&SigningKey::generate().unwrap()).unwrap();
    let g = Gen { key: SigningKey::from_pkcs8(&der).unwrap(), other };
    let pk = g.key.public_key_b64();
    let on = settings(true, &pk);
    let promise = |boot: &str, made_ago: u64, len: u64| {
        json!({ "format": 1, "boot_id": boot, "made_at_boot_ms": NOW - made_ago, "length_ms": len, "to": "node-b", "to_term": 3 }).to_string()
    };
    let mut cases = vec![
        case("swarm off: allowed without a deadline", &settings(false, ""), None, None, None, 20_000, None),
        case("no stored answer", &on, None, None, None, 20_000, None),
        case("an unreadable answer file", &on, Some("{not json".into()), None, None, 20_000, None),
        case(
            "an answer file of a newer format",
            &on,
            Some(g.stored(&g.key, &g.answer("node-a", Some("node-a"), 3, 60_000), 1_000, BOOT, 3, role::ANSWER_FORMAT + 1)),
            None,
            None,
            20_000,
            None,
        ),
        case(
            "an answer signed by another key",
            &on,
            Some(g.stored(&g.other, &g.answer("node-a", Some("node-a"), 3, 60_000), 1_000, BOOT, 3, role::ANSWER_FORMAT)),
            None,
            None,
            20_000,
            None,
        ),
        case(
            "an answer to another node",
            &on,
            Some(g.stored(&g.key, &g.answer("node-b", Some("node-a"), 3, 60_000), 1_000, BOOT, 3, role::ANSWER_FORMAT)),
            None,
            None,
            20_000,
            None,
        ),
        case(
            "an answer of an earlier boot",
            &on,
            Some(g.stored(&g.key, &g.answer("node-a", Some("node-a"), 3, 60_000), 1_000, "boot-0", 3, role::ANSWER_FORMAT)),
            None,
            None,
            20_000,
            None,
        ),
        case(
            "an answer of a lower term than seen",
            &on,
            Some(g.stored(&g.key, &g.answer("node-a", Some("node-a"), 3, 60_000), 1_000, BOOT, 4, role::ANSWER_FORMAT)),
            None,
            None,
            20_000,
            None,
        ),
        case(
            "an answer that names nobody",
            &on,
            Some(g.stored(&g.key, &g.answer("node-a", None, 3, 60_000), 1_000, BOOT, 3, role::ANSWER_FORMAT)),
            None,
            None,
            20_000,
            None,
        ),
        case(
            "an answer that names another node",
            &on,
            Some(g.stored(&g.key, &g.answer("node-a", Some("node-b"), 3, 60_000), 1_000, BOOT, 3, role::ANSWER_FORMAT)),
            None,
            None,
            20_000,
            None,
        ),
        case("primary with validity left: granted", &on, Some(g.primary(1_000, 60_000)), None, None, 20_000, None),
        case("primary at the edge: 54 s + 5 s < 59 s", &on, Some(g.primary(1_000, 60_000)), None, None, 40_000, None),
        case("primary with too little validity left", &on, Some(g.primary(30_000, 60_000)), None, None, 30_000, None),
        case("primary whose answer expired", &on, Some(g.primary(61_000, 60_000)), None, None, 0, None),
        case("a running promise refuses every permit", &on, Some(g.primary(1_000, 60_000)), Some(promise(BOOT, 10_000, 60_000)), None, 20_000, None),
        case("an ended promise refuses nothing", &on, Some(g.primary(1_000, 60_000)), Some(promise(BOOT, 70_000, 60_000)), None, 20_000, None),
        case("a promise of an earlier boot", &on, Some(g.primary(1_000, 60_000)), Some(promise("boot-0", 1_000, 60_000)), None, 20_000, None),
        case("an unreadable promise", &on, Some(g.primary(1_000, 60_000)), Some("[]".into()), None, 20_000, None),
        case(
            "a promise of this boot binds for its stored length",
            &on,
            Some(g.primary(1_000, 60_000)),
            Some(promise(BOOT, 100_000, 200_000)),
            None,
            20_000,
            None,
        ),
        case(
            "the outage path past its committed end",
            &on,
            Some(g.primary(61_000, 60_000)),
            None,
            Some(outage_state_ended()),
            20_000,
            None,
        ),
        case("an ordinary permit above act_max", &on, Some(g.primary(1_000, 60_000)), None, None, 41_000, None),
        case("a long act on a normal answer asks for a long one", &on, Some(g.primary(1_000, 60_000)), None, None, 90_000, Some("wa-media-1")),
        case("a long act on a long answer: granted", &on, Some(g.primary(1_000, 103_000)), None, None, 90_000, Some("wa-media-1")),
        case("a long act above the long limit", &on, Some(g.primary(1_000, 300_000)), None, None, 290_000, Some("too-long")),
        case(
            "the outage path with every peer's promise: granted",
            &on,
            Some(g.primary(61_000, 60_000)),
            None,
            Some(outage_state(true, 30_000)),
            20_000,
            None,
        ),
        case(
            "the outage path before every peer promised",
            &on,
            Some(g.primary(61_000, 60_000)),
            None,
            Some(outage_state(false, 30_000)),
            20_000,
            None,
        ),
        case(
            "a long act on the outage path waits for the decider",
            &on,
            Some(g.primary(61_000, 60_000)),
            None,
            Some(outage_state(true, 30_000)),
            90_000,
            Some("wa-media-2"),
        ),
    ];
    let mut no_boot = case("this machine's boot identity cannot be read", &on, Some(g.primary(1_000, 60_000)), None, None, 20_000, None);
    no_boot.clock.boot_id = None;
    cases.push(no_boot);
    let mut off_outage = case("the outage path turned off", &on, Some(g.primary(61_000, 60_000)), None, Some(outage_state(true, 30_000)), 20_000, None);
    off_outage.settings.outage_path = false;
    cases.push(off_outage);
    for c in &mut cases {
        c.expect = decide(c);
    }
    (pk, cases)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn core_dir() -> std::path::PathBuf {
        std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
    }

    /// Writes the cases file (run on purpose; the file is committed).
    #[test]
    #[ignore]
    fn write_the_shared_permit_cases() {
        if std::env::var("NUCLEUS_WRITE_PERMIT_CASES").as_deref() != Ok("1") {
            return;
        }
        let (pk, cases) = build();
        let v = json!({
            "about": "Package S3: the permit cases both the Rust gate and the WhatsApp bot's gate decide (core/src/swarm/permit_cases.rs, messaging/whatsapp/src/swarm_gate.test.ts). Generated; do not edit by hand.",
            "decider_key": pk,
            "cases": cases,
        });
        let path = core_dir().join(CASES_FILE);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, serde_json::to_string_pretty(&v).unwrap() + "\n").unwrap();
    }

    /// The Rust gate reaches every case's expected result, and the cases
    /// cover every refusal the TypeScript gate must produce.
    #[test]
    fn the_rust_gate_decides_every_shared_case() {
        let cases = read_cases(&core_dir());
        assert!(cases.len() >= 25, "{}", cases.len());
        for c in &cases {
            assert_eq!(decide(c), c.expect, "{}", c.name);
        }
        let codes: std::collections::BTreeSet<String> = cases.iter().filter_map(|c| c.expect.refusal.clone()).collect();
        for want in [
            "no-answer",
            "unreadable",
            "bad-signature",
            "other-node",
            "rebooted",
            "lower-term",
            "names-nobody",
            "names-other",
            "too-short",
            "expired",
            "promise-running",
            "promise-other-boot",
            "promise-unreadable",
            "act-too-long",
            "long-answer-pending",
            "long-act-waits-for-decider",
            "boot-id-unknown",
        ] {
            assert!(codes.contains(want), "no case refuses with {want}: {codes:?}");
        }
        assert!(cases.iter().any(|c| c.expect.granted && c.expect.deadline_ms.is_none()), "the swarm-off case");
        assert!(cases.iter().filter(|c| c.expect.granted && c.expect.deadline_ms.is_some()).count() >= 4);
    }
}
