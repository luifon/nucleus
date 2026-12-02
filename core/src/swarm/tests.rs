//! Package S2: the permit, the stored answer, the self-check, the reporter.

use std::path::Path;
use std::time::Duration;

use swarm_proto::clock::{Clock, FakeClock};
use swarm_proto::keys::SigningKey;
use swarm_proto::wire::{self, Answer, InstanceKind, NodeKey, Note, Signed};

use super::gate::{self, Action, ActionKind, Refusal};
use super::report::{self, Observed, Reporter, Round, Transport};
use super::role::{self, Local, Role, StoredAnswer};
use crate::config::SwarmConfig;

const S: Duration = Duration::from_secs(1);

fn key() -> (SigningKey, Vec<u8>) {
    let der = SigningKey::generate().unwrap();
    (SigningKey::from_pkcs8(&der).unwrap(), der)
}

/// A workspace with `[swarm]` as given.
fn workspace(enabled: bool, test: bool, decider_key: &str) -> tempfile::TempDir {
    let d = tempfile::tempdir().unwrap();
    std::fs::write(
        d.path().join("nucleus.toml"),
        format!(
            "[swarm]\nenabled = {enabled}\ndecider_key = \"{decider_key}\"\ninternet_probe = \"127.0.0.1:9\"\nkey_file = \"{}\"\n[nodes]\nname = \"node-a\"\n[instance]\ntest = {test}\n",
            d.path().join("report.key").display()
        ),
    )
    .unwrap();
    d
}

fn answer(to: &str, primary: Option<&str>, term: u64, seq: u64, kind: InstanceKind) -> Answer {
    Answer {
        observations: Vec::new(), history: Vec::new(), push_receipts: Vec::new(),
            to: to.into(),
        seq,
        instance_kind: kind,
        primary: primary.map(String::from),
        term,
        validity_ms: 60_000,
        list_version: "v".into(),
        nodes: vec![NodeKey { name: "node-a".into(), public_key: "k".into() }],
        as_of_wall: 0,
        note: None,
        broker_nonce: None,
    }
}

/// Store `a` signed by `k`, sent at the fake clock's now.
fn store(ws: &Path, k: &SigningKey, a: &Answer, clock: &FakeClock, highest: u64) {
    let s = StoredAnswer {
        format: role::ANSWER_FORMAT,
        answer: wire::seal(k, a),
        sent_at_boot_ms: clock.now().as_millis() as u64,
        boot_id: clock.boot_id().unwrap(),
        sent_at_wall: clock.wall_ms(),
        received_at_wall: clock.wall_ms(),
        highest_term: highest,
        named_since_boot_ms: None,
        named_term: None,
    };
    role::store(ws, &s).unwrap();
}

fn act(max: u64) -> Action {
    Action { kind: ActionKind::WhatsAppSend, max: Duration::from_secs(max) }
}

struct Fx {
    ws: tempfile::TempDir,
    k: SigningKey,
    kder: Vec<u8>,
    local: Local,
    clock: FakeClock,
}

fn fx() -> Fx {
    let (k, kder) = key();
    let ws = workspace(true, true, &k.public_key_b64());
    let local = Local::load(ws.path()).unwrap();
    Fx { ws, k, kder, local, clock: FakeClock::new(1000 * S, 1_800_000_000_000) }
}

impl Fx {
    fn permit(&self, max: u64) -> Result<gate::Permit, Refusal> {
        // Above act_max (40 s) through the long path (package S3).
        if max > 40 {
            gate::permit_long_with(self.ws.path(), &self.local, &self.clock, &act(max), "edge")
        } else {
            gate::permit_with(self.ws.path(), &self.local, &self.clock, &act(max))
        }
    }
    fn primary(&self) {
        store(self.ws.path(), &self.k, &answer("node-a", Some("node-a"), 3, 1, InstanceKind::Test), &self.clock, 3);
    }
}

/// The permit at its edges: n + d + m < until, until = sent + validity.
#[test]
fn the_permit_at_the_edges_of_the_remaining_validity() {
    let f = fx();
    f.primary();
    // 60 s validity, 5 s margin: at once, an action of up to 54 s passes.
    assert!(f.permit(54).is_ok());
    // Above act_max the long path refuses with a request for a long answer.
    assert!(matches!(f.permit(55), Err(Refusal::LongAnswerPending { term: 3, .. })), "55 + 5 = 60 is not below 60");
    assert!(matches!(
        gate::permit_with(f.ws.path(), &f.local, &f.clock, &act(41)),
        Err(Refusal::ActTooLong { .. })
    ), "an ordinary permit above act_max is refused");
    f.clock.advance(30 * S);
    assert_eq!(f.permit(24).unwrap().deadline(), Some(f.clock.now() + 24 * S));
    assert!(f.permit(25).is_err());
    f.clock.advance(25 * S);
    assert!(matches!(f.permit(0), Err(Refusal::TooShort { .. })), "5 s remain: 0 + 5 is not below 5");
}

#[test]
fn the_last_edge_and_expiry() {
    let f = fx();
    f.primary();
    f.clock.advance(Duration::from_millis(54_999));
    assert!(f.permit(0).is_ok(), "5.001 s remain, 0 + 5 < 5.001");
    f.clock.advance(Duration::from_millis(1));
    assert!(matches!(f.permit(0), Err(Refusal::TooShort { .. })), "5 s remain exactly");
    f.clock.advance(5 * S);
    assert_eq!(f.permit(0), Err(Refusal::Expired { term: 3 }));
}

/// A stored answer changed in the file (a forged validity) gives no permit:
/// the signature is checked when the file is read.
#[test]
fn a_forged_stored_answer_is_refused() {
    let f = fx();
    f.primary();
    let p = f.ws.path().join(super::ANSWER_FILE);
    let text = std::fs::read_to_string(&p).unwrap();
    let forged = text.replace("validity_ms\\\":60000", "validity_ms\\\":6000000");
    assert_ne!(forged, text);
    std::fs::write(&p, forged).unwrap();
    f.clock.advance(100 * S);
    assert_eq!(f.permit(1), Err(Refusal::BadSignature));
    // An answer signed by another key.
    let (other, _) = key();
    store(f.ws.path(), &other, &answer("node-a", Some("node-a"), 3, 1, InstanceKind::Test), &f.clock, 3);
    assert_eq!(f.permit(1), Err(Refusal::BadSignature));
    // A live answer at a test node.
    store(f.ws.path(), &f.k, &answer("node-a", Some("node-a"), 3, 1, InstanceKind::Live), &f.clock, 3);
    assert_eq!(f.permit(1), Err(Refusal::BadSignature));
}

/// The wall clock takes no part: a jump forward or back changes no permit.
#[test]
fn a_wall_clock_jump_changes_no_permit() {
    let f = fx();
    f.primary();
    for jump in [3_600_000i64, -7_200_000, 86_400_000] {
        f.clock.jump_wall(jump);
        assert!(f.permit(54).is_ok(), "jump {jump}");
        assert!(f.permit(55).is_err());
    }
}

/// A sleep: the sleep-counting clock moves on while the process is stopped.
/// At wake the answer has expired.
#[test]
fn a_sleep_longer_than_the_validity_leaves_no_permit() {
    let f = fx();
    f.primary();
    assert!(f.permit(10).is_ok());
    f.clock.advance(120 * S);
    assert_eq!(f.permit(0), Err(Refusal::Expired { term: 3 }));
    assert!(!matches!(gate::role_for_display(f.ws.path(), &f.local, &f.clock), Role::Primary { .. }));
}

/// After a reboot the clock base is gone: the stored answer gives no permit
/// until a new answer arrives, and its term stays the highest seen.
#[test]
fn after_a_reboot_the_stored_answer_gives_no_permit() {
    let f = fx();
    f.primary();
    f.clock.reboot("boot-2", 30 * S, 40 * S);
    assert_eq!(f.permit(0), Err(Refusal::Rebooted));
    let Role::NotPrimary { term, .. } = gate::role_for_display(f.ws.path(), &f.local, &f.clock) else { panic!() };
    assert_eq!(term, 3, "the highest term survives");
    f.clock.set_boot_id(None);
    assert_eq!(f.permit(0), Err(Refusal::BootIdUnknown));
}

#[test]
fn answers_that_do_not_name_this_node_or_are_older_give_no_permit() {
    let f = fx();
    store(f.ws.path(), &f.k, &answer("node-a", Some("node-b"), 4, 1, InstanceKind::Test), &f.clock, 4);
    assert_eq!(f.permit(0), Err(Refusal::NamesOther { primary: "node-b".into(), term: 4 }));
    let mut nobody = answer("node-a", None, 4, 1, InstanceKind::Test);
    nobody.note = Some(Note::HandoverWaiting);
    store(f.ws.path(), &f.k, &nobody, &f.clock, 4);
    assert_eq!(f.permit(0), Err(Refusal::NamesNobody { term: 4, note: Some(Note::HandoverWaiting) }));
    store(f.ws.path(), &f.k, &answer("node-b", Some("node-a"), 4, 1, InstanceKind::Test), &f.clock, 4);
    assert_eq!(f.permit(0), Err(Refusal::OtherNode));
    store(f.ws.path(), &f.k, &answer("node-a", Some("node-a"), 3, 1, InstanceKind::Test), &f.clock, 4);
    assert_eq!(f.permit(0), Err(Refusal::LowerTerm { term: 3, highest: 4 }));
    std::fs::write(f.ws.path().join(super::ANSWER_FILE), "{").unwrap();
    assert_eq!(f.permit(0), Err(Refusal::Unreadable));
    std::fs::remove_file(f.ws.path().join(super::ANSWER_FILE)).unwrap();
    assert_eq!(f.permit(0), Err(Refusal::NoAnswer));
}

/// A7: a stored promise refuses every permit, also with a valid answer
/// naming this node (package S2b adds the writer).
#[test]
fn a_stored_promise_refuses_every_permit() {
    let f = fx();
    f.primary();
    let promise = |boot: &str, made: Duration, len: u64| {
        let p = super::promise::PromiseRecord { format: 1, boot_id: boot.into(), made_at_boot_ms: made.as_millis() as u64, length_ms: len * 1000, to: "node-b".into(), to_term: 3 };
        std::fs::write(f.ws.path().join(super::PROMISE_FILE), serde_json::to_string(&p).unwrap()).unwrap();
    };
    promise("boot-1", f.clock.now(), 20);
    assert_eq!(f.permit(0), Err(Refusal::PromiseRunning { remaining: 20 * S }));
    f.clock.advance(20 * S);
    assert!(f.permit(0).is_ok(), "an ended promise of this boot does not refuse");
    // S2b (A8) and review S2b-03: a promise of another boot, or an
    // unreadable record, binds for MAX_PROMISE (300 s) from the moment it is
    // read, whatever promise_for says now (a lowered setting and a reboot
    // must not shorten it).
    promise("boot-0", Duration::ZERO, 300);
    assert_eq!(f.permit(0), Err(Refusal::PromiseOtherBoot));
    assert_eq!(f.permit(0), Err(Refusal::PromiseRunning { remaining: 300 * S }), "rewritten for this boot with the longest length");
    f.clock.advance(300 * S);
    f.primary();
    assert!(f.permit(0).is_ok());
    // A record of this boot binds for its own stored length, not the
    // current setting (60 s): 200 s here.
    promise("boot-1", f.clock.now(), 200);
    f.clock.advance(100 * S);
    f.primary();
    assert_eq!(f.permit(0), Err(Refusal::PromiseRunning { remaining: 100 * S }));
    f.clock.advance(100 * S);
    // Review S2b-08: an unreadable record has its own refusal.
    std::fs::write(f.ws.path().join(super::PROMISE_FILE), "garbage").unwrap();
    assert_eq!(f.permit(0), Err(Refusal::PromiseUnreadable));
    f.clock.advance(299 * S);
    assert!(matches!(f.permit(0), Err(Refusal::PromiseRunning { .. })));
}

/// F-A (takeover acceptance preparation): the "own jobs" item reads the
/// beat only the generations supervisor writes, so a node without an
/// installed generation (or without its supervisor binary) is never
/// "working". The rule stays; the cause is named in one code-owned line by
/// `swarm status` and the reporter, whose start refuses to report with it.
#[test]
fn f_a_a_node_without_a_generation_names_why_it_is_never_working() {
    use std::os::unix::fs::PermissionsExt;
    let (k, _) = key();
    let ws = workspace(true, true, &k.public_key_b64());
    std::fs::write(ws.path().join(".env"), "NUCLEUS_DECIDER_URL=http://127.0.0.1:9\n").unwrap();
    let local = Local::load(ws.path()).unwrap();
    let clock = FakeClock::new(1000 * S, 0);
    assert_eq!(super::beat::jobs_beat_cause(ws.path()).as_deref(), Some(super::beat::NO_GENERATION));
    match report::plan(ws.path(), &local) {
        report::Plan::Idle(why) => assert!(why.contains(super::beat::NO_GENERATION), "{why}"),
        other => panic!("{other:?}"),
    }
    assert!(crate::cmd::swarm::status_text(ws.path(), &clock).contains(super::beat::NO_GENERATION));
    // A generation without its supervisor binary.
    let gens = ws.path().join("gens");
    std::fs::create_dir_all(ws.path().join("memory")).unwrap();
    std::fs::create_dir_all(gens.join("supervisor")).unwrap();
    std::fs::write(ws.path().join("memory/generations-location"), gens.display().to_string()).unwrap();
    let cause = super::beat::jobs_beat_cause(ws.path()).unwrap();
    assert!(cause.starts_with("a generation is installed but its window supervisor") && cause.contains("supervisor-from-current"), "{cause}");
    // F-S after the third upgrade: outside a window the installed build
    // writes the beat, so a missing supervisor no longer stops the reporter.
    assert!(matches!(report::plan(ws.path(), &local), report::Plan::Run { .. }));
    assert!(crate::cmd::swarm::status_text(ws.path(), &clock).contains(&cause));
    // With the supervisor: no cause, the reporter runs.
    let sup = gens.join("supervisor/nucleus");
    std::fs::write(&sup, "#!/bin/sh\n").unwrap();
    std::fs::set_permissions(&sup, std::fs::Permissions::from_mode(0o755)).unwrap();
    assert_eq!(super::beat::jobs_beat_cause(ws.path()), None);
    assert!(matches!(report::plan(ws.path(), &local), report::Plan::Run { .. }));
    assert!(!crate::cmd::swarm::status_text(ws.path(), &clock).contains("jobs beat"));
}

/// F-J2: one line per change of state, with its time; a failing step that
/// works again writes one line; a repeated failure writes nothing.
#[test]
fn f_j2_the_report_log_writes_changes_of_state_only() {
    let mut l = report::StepLog::default();
    assert_eq!(l.note("the report", Ok(()), "t0"), None, "working from the start: nothing");
    assert_eq!(l.note("the report", Err("decider-unreachable".into()), "t1").as_deref(), Some("t1 swarm report: the report: decider-unreachable"));
    assert_eq!(l.note("the report", Err("decider-unreachable".into()), "t2"), None, "the same failure again");
    assert_eq!(l.note("the return step", Err("409".into()), "t2").as_deref(), Some("t2 swarm report: the return step: 409"), "steps are apart");
    assert_eq!(l.note("the report", Err("answer-lower-term".into()), "t3").as_deref(), Some("t3 swarm report: the report: answer-lower-term"));
    assert_eq!(l.note("the report", Ok(()), "t4").as_deref(), Some("t4 swarm report: the report: works again"));
    assert_eq!(l.note("the report", Ok(()), "t5"), None);
    assert_eq!(l.note("the return step", Ok(()), "t6").as_deref(), Some("t6 swarm report: the return step: works again"));
}

/// With [swarm] off nothing is read or refused: the permit is given, every
/// node is primary, the reporter idles, intake runs.
#[test]
fn with_swarm_off_nothing_runs_or_refuses() {
    let (k, _) = key();
    let ws = workspace(false, false, &k.public_key_b64());
    // Even a stored answer naming another node and a running promise change
    // nothing while the switch is off.
    let clock = FakeClock::new(1000 * S, 0);
    store(ws.path(), &k, &answer("node-a", Some("node-b"), 9, 1, InstanceKind::Live), &clock, 9);
    std::fs::write(ws.path().join(super::PROMISE_FILE), "garbage").unwrap();
    assert_eq!(gate::permit(ws.path(), &act(600)).unwrap().deadline(), None);
    assert_eq!(crate::intake::control_permit(ws.path()).unwrap().deadline(), None, "not in a swarm: allowed");
    let local = Local::load(ws.path()).unwrap();
    assert!(matches!(report::plan(ws.path(), &local), report::Plan::Idle(_)));
    assert!(crate::cmd::swarm::status_text(ws.path(), &clock).starts_with("swarm: off"));
    // A workspace with no nucleus.toml: off.
    let empty = tempfile::tempdir().unwrap();
    assert!(crate::intake::control_permit(empty.path()).is_ok());
    assert_eq!(SwarmConfig::default().enabled, false);
}

/// intake's question with [swarm] on: only a valid answer naming this node.
#[test]
fn intake_control_permit_follows_the_stored_answer_when_on() {
    let (k, _) = key();
    let ws = workspace(true, true, &k.public_key_b64());
    assert_eq!(crate::intake::control_permit(ws.path()).unwrap_err(), Refusal::NoAnswer);
    let real = FakeClock::new(swarm_proto::clock::boot_now(), 0);
    real.set_boot_id(swarm_proto::clock::boot_id().as_deref());
    store(ws.path(), &k, &answer("node-a", Some("node-a"), 1, 1, InstanceKind::Test), &real, 1);
    // 60 s of validity: a control tick of 40 s + 5 s margin fits, with a
    // deadline (with [swarm] on there is never a permit without one).
    let p = crate::intake::control_permit(ws.path()).unwrap();
    assert!(p.deadline().is_some());
    // A running promise refuses it (review S2-01: the promise is read).
    let pr = super::promise::PromiseRecord { format: 1, boot_id: real.boot_id().unwrap(), made_at_boot_ms: swarm_proto::clock::boot_now().as_millis() as u64, length_ms: 60_000, to: "node-b".into(), to_term: 2 };
    super::promise::store(ws.path(), &pr).unwrap();
    assert!(matches!(crate::intake::control_permit(ws.path()), Err(Refusal::PromiseRunning { .. })));
    std::fs::remove_file(ws.path().join(super::PROMISE_FILE)).unwrap();
    store(ws.path(), &k, &answer("node-a", Some("node-b"), 2, 1, InstanceKind::Test), &real, 2);
    assert!(crate::intake::control_permit(ws.path()).is_err());
    // Unreadable settings with the switch possibly on: no permit.
    std::fs::write(ws.path().join("nucleus.toml"), "[swarm\n").unwrap();
    assert_eq!(crate::intake::control_permit(ws.path()).unwrap_err(), Refusal::Settings);
}

fn timing() -> crate::config::SwarmTiming {
    SwarmConfig::default().timing().unwrap()
}

fn observed() -> Observed {
    Observed {
        internet: true,
        disk_free_bytes: Some(100 << 30),
        jobs_age: Some(30 * S),
        reminders_age: Some(30 * S),
        work_age: Some(30 * S),
        whatsapp_age: Some(30 * S),
        named_for: None,
    }
}

/// D-S2.1, each item with a fake.
#[test]
fn the_self_check_of_each_item() {
    use wire::{Check, Reason};
    let t = timing();
    let (c, s) = report::self_check(&observed(), &t, 5);
    assert!(s.working && s.may_be_primary && s.why.is_empty());
    assert_eq!((c.ticks, c.whatsapp), (Check::NotChecked, Check::NotChecked), "a worker runs no ticks and keeps WhatsApp off");
    let cases: Vec<(Box<dyn Fn(&mut Observed)>, Reason)> = vec![
        (Box::new(|o| o.internet = false), Reason::NoInternet),
        (Box::new(|o| o.disk_free_bytes = Some(4 << 30)), Reason::DiskLow),
        (Box::new(|o| o.disk_free_bytes = None), Reason::DiskLow),
        (Box::new(|o| o.jobs_age = Some(181 * S)), Reason::JobsNotRunning),
        (Box::new(|o| o.jobs_age = None), Reason::JobsNotRunning),
    ];
    for (f, want) in cases {
        let mut o = observed();
        f(&mut o);
        let (_, s) = report::self_check(&o, &t, 5);
        assert_eq!((s.working, s.why), (false, vec![want]));
    }
    // Named primary: the ticks are judged after ticks_within, WhatsApp after
    // whatsapp_within.
    let mut o = observed();
    o.reminders_age = None;
    o.whatsapp_age = None;
    o.named_for = Some(60 * S);
    assert!(report::self_check(&o, &t, 5).1.working, "just named: not judged by jobs that ran nowhere");
    o.named_for = Some(180 * S);
    assert_eq!(report::self_check(&o, &t, 5).1.why, vec![Reason::TicksNotRunning]);
    o.reminders_age = Some(10 * S);
    o.work_age = Some(181 * S);
    assert_eq!(report::self_check(&o, &t, 5).1.why, vec![Reason::TicksNotRunning]);
    o.work_age = Some(10 * S);
    assert!(report::self_check(&o, &t, 5).1.working, "WhatsApp is judged only after 10 minutes");
    o.named_for = Some(600 * S);
    assert_eq!(report::self_check(&o, &t, 5).1.why, vec![Reason::WhatsAppDown]);
    o.whatsapp_age = Some(599 * S);
    assert!(report::self_check(&o, &t, 5).1.working);
}

/// A fake decider: answers with the workspace's decider key (or another),
/// after moving the clock by `delay`.
struct FakeDecider {
    key: SigningKey,
    clock: FakeClock,
    delay: Duration,
    primary: Option<&'static str>,
    term: u64,
    fail: bool,
    wrong_seq: bool,
}

#[async_trait::async_trait]
impl Transport for FakeDecider {
    async fn send(&self, report: &Signed) -> Result<Signed, String> {
        if self.fail {
            return Err("decider-unreachable".into());
        }
        let r: wire::Report = serde_json::from_str(&report.body).unwrap();
        self.clock.advance(self.delay);
        let seq = if self.wrong_seq { r.seq + 1 } else { r.seq };
        Ok(wire::seal(&self.key, &answer(&r.node, self.primary, self.term, seq, r.instance_kind)))
    }
}

fn fake(f: &Fx) -> FakeDecider {
    FakeDecider { key: SigningKey::from_pkcs8(&f.kder).unwrap(), clock: f.clock.clone(), delay: S, primary: Some("node-a"), term: 1, fail: false, wrong_seq: false }
}

fn reporter<'a>(f: &'a Fx, t: &'a FakeDecider) -> Reporter<'a> {
    let (rk, _) = key();
    Reporter { ws: f.ws.path().to_path_buf(), local: f.local.clone(), key: rk, clock: &f.clock, transport: t }
}

#[tokio::test]
async fn dark_wakes_do_not_renew_an_answer() {
    let f = fx();
    let d = fake(&f);
    let mut r = reporter(&f, &d);
    let awake = report::mac_power("Current System Capabilities are: CPU Graphics Audio Network", true) != report::Power::Dark;
    let dark = report::mac_power("Current System Capabilities are: CPU Network", true) != report::Power::Dark;
    assert!(awake);
    assert!(!dark);
    assert_eq!(report::mac_power("Current System Capabilities are: CPU Network", false), report::Power::Awake);
    assert_eq!(report::mac_power("missing capability output", true), report::Power::Unknown);
    assert!(matches!(r.round_with_power(true, async { awake }).await.unwrap(), Round::Stored { .. }));
    let first = role::load(f.ws.path()).unwrap().unwrap();
    for _ in 0..6 {
        f.clock.advance(23 * S);
        assert_eq!(r.round_with_power(true, async { dark }).await.unwrap(), Round::Sleeping);
    }
    assert_eq!(role::load(f.ws.path()).unwrap().unwrap().sent_at_boot_ms, first.sent_at_boot_ms);
    assert!(matches!(r.round_with_power(true, async { awake }).await.unwrap(), Round::Stored { .. }));
    assert!(role::load(f.ws.path()).unwrap().unwrap().sent_at_boot_ms > first.sent_at_boot_ms);
    let unknown = report::mac_power("missing capability output", true);
    assert!(matches!(r.round_with_power(true, async { unknown != report::Power::Dark }).await.unwrap(), Round::Stored { .. }));
}

#[tokio::test]
async fn expired_primary_checks_only_jobs_on_reconnect() {
    use wire::{Check, Reason};
    let f = fx();
    let d = fake(&f);
    let mut r = reporter(&f, &d);
    r.round(true).await.unwrap();
    for _ in 0..12 {
        f.clock.advance(55 * S);
        r.round(true).await.unwrap();
    }
    let t = f.local.cfg.timing().unwrap();
    let (primary, _) = report::self_check(&r.observe(), &t, 0);
    assert_eq!((primary.ticks, primary.whatsapp), (Check::Failed, Check::Failed));

    f.clock.advance(60 * S);
    let (expired, state) = report::self_check(&r.observe(), &t, 0);
    assert_eq!((expired.ticks, expired.whatsapp), (Check::NotChecked, Check::NotChecked));
    assert!(state.why.contains(&Reason::JobsNotRunning));
}

/// The reporter stores the answer with the SEND time; an answer that comes
/// later than the validity is stored and gives no permit.
#[tokio::test]
async fn the_permit_is_measured_from_the_send_and_a_slow_decider_gives_none() {
    let f = fx();
    let d = FakeDecider { delay: 10 * S, ..fake(&f) };
    let sent = f.clock.now();
    assert_eq!(reporter(&f, &d).round(true).await.unwrap(), Round::Stored { primary: Some("node-a".into()), term: 1 });
    let stored = role::load(f.ws.path()).unwrap().unwrap();
    assert_eq!(stored.sent_at_boot_ms, sent.as_millis() as u64, "measured from the send");
    // 10 s passed in the request: 50 s remain; 44 + 5 < 50, 45 + 5 is not.
    assert!(f.permit(44).is_ok() && f.permit(45).is_err());
    // A decider slower than the validity: stored, no permit.
    let slow = FakeDecider { delay: 61 * S, term: 2, ..fake(&f) };
    assert!(matches!(reporter(&f, &slow).round(true).await.unwrap(), Round::Stored { term: 2, .. }));
    assert_eq!(f.permit(0), Err(Refusal::Expired { term: 2 }));
}

#[tokio::test]
async fn damaged_notice_state_does_not_prevent_a_new_role_answer() {
    let f = fx();
    let notices = f.ws.path().join("memory/swarm/operator-alerts.json");
    std::fs::create_dir_all(notices.parent().unwrap()).unwrap();
    std::fs::write(&notices, b"broken notice state").unwrap();

    assert_eq!(
        reporter(&f, &fake(&f)).round(true).await.unwrap(),
        Round::Stored { primary: Some("node-a".into()), term: 1 }
    );
    assert_eq!(std::fs::read(notices).unwrap(), b"broken notice state");
}

/// Answers that must not be stored, and a failed request that keeps the
/// stored answer (which expires by itself).
#[tokio::test]
async fn bad_answers_are_not_stored_and_a_failure_keeps_the_last_one() {
    let f = fx();
    reporter(&f, &FakeDecider { term: 5, ..fake(&f) }).round(true).await.unwrap();
    let before = std::fs::read(f.ws.path().join(super::ANSWER_FILE)).unwrap();
    let (other, _) = key();
    let cases = [
        (FakeDecider { key: other, ..fake(&f) }, "answer-bad-signature"),
        (FakeDecider { wrong_seq: true, term: 6, ..fake(&f) }, "answer-not-for-this-report"),
        (FakeDecider { term: 4, ..fake(&f) }, "answer-lower-term"),
        (FakeDecider { fail: true, ..fake(&f) }, "decider-unreachable"),
    ];
    for (d, word) in cases {
        assert_eq!(reporter(&f, &d).round(true).await.unwrap(), Round::Failed(word.into()));
        assert_eq!(std::fs::read(f.ws.path().join(super::ANSWER_FILE)).unwrap(), before, "{word}");
        assert_eq!(report::load_state(f.ws.path()).last_error.as_deref(), Some(word));
    }
    assert!(f.permit(10).is_ok(), "the kept answer is still valid");
    f.clock.advance(60 * S);
    assert!(f.permit(0).is_err(), "and expires by itself");
}

/// The report number grows across a restart and a lost record.
#[tokio::test]
async fn the_report_number_always_grows() {
    let f = fx();
    let d = fake(&f);
    reporter(&f, &d).round(true).await.unwrap();
    let a = report::load_state(f.ws.path()).last_seq;
    reporter(&f, &d).round(true).await.unwrap();
    let b = report::load_state(f.ws.path()).last_seq;
    std::fs::remove_file(f.ws.path().join(super::REPORTER_FILE)).unwrap();
    f.clock.advance(S);
    reporter(&f, &d).round(true).await.unwrap();
    let c = report::load_state(f.ws.path()).last_seq;
    assert!(a < b && b < c, "{a} {b} {c}");
}

/// The report names this node only and carries what the stored answer gave.
#[tokio::test]
async fn the_report_is_about_this_node_only() {
    struct Capture(std::sync::Mutex<Vec<wire::Report>>, FakeDecider);
    #[async_trait::async_trait]
    impl Transport for Capture {
        async fn send(&self, report: &Signed) -> Result<Signed, String> {
            self.0.lock().unwrap().push(serde_json::from_str(&report.body).unwrap());
            self.1.send(report).await
        }
    }
    let f = fx();
    // The jobs ran 10 s ago on the fake wall clock.
    std::fs::create_dir_all(f.ws.path().join(super::BEATS_DIR)).unwrap();
    std::fs::write(f.ws.path().join(super::BEATS_DIR).join("generations"), (f.clock.wall_ms() - 10_000).to_string()).unwrap();
    let cap = Capture(Default::default(), FakeDecider { term: 7, ..fake(&f) });
    let (rk, _) = key();
    let public = rk.public_key_b64();
    let mut r = Reporter { ws: f.ws.path().to_path_buf(), local: f.local.clone(), key: rk, clock: &f.clock, transport: &cap };
    r.round(false).await.unwrap();
    r.round(true).await.unwrap();
    let sent = cap.0.lock().unwrap().clone();
    assert!(sent.iter().all(|x| x.node == "node-a" && x.instance_kind == InstanceKind::Test));
    assert_eq!(sent[0].state.why, vec![wire::Reason::NoInternet]);
    assert_eq!((sent[1].term_seen, sent[1].list_version.as_deref()), (7, Some("v")));
    let _ = public;
}

/// Rule A (operator decision of 2026-11-23): a node made from a seed that
/// never cloned reports "not working" with `copy: missing` although every
/// self-check passes, so no decider names it, also as the only working
/// node; with its record it reports working.
#[tokio::test]
async fn a_seed_node_that_never_cloned_reports_not_working() {
    struct Capture(std::sync::Mutex<Vec<wire::Report>>, FakeDecider);
    #[async_trait::async_trait]
    impl Transport for Capture {
        async fn send(&self, report: &Signed) -> Result<Signed, String> {
            self.0.lock().unwrap().push(serde_json::from_str(&report.body).unwrap());
            self.1.send(report).await
        }
    }
    let f = fx();
    std::fs::create_dir_all(f.ws.path().join(super::BEATS_DIR)).unwrap();
    std::fs::write(f.ws.path().join(super::BEATS_DIR).join("generations"), (f.clock.wall_ms() - 10_000).to_string()).unwrap();
    let _ = std::fs::remove_file(f.ws.path().join(super::copy::COPY_FILE));
    let cap = Capture(Default::default(), FakeDecider { primary: None, ..fake(&f) });
    let (rk, _) = key();
    let mut r = Reporter { ws: f.ws.path().to_path_buf(), local: f.local.clone(), key: rk, clock: &f.clock, transport: &cap };
    r.round(true).await.unwrap();
    let sent = cap.0.lock().unwrap().clone();
    assert!(sent[0].self_check.internet == wire::Check::Ok && sent[0].self_check.jobs == wire::Check::Ok);
    assert!(!sent[0].state.working && sent[0].state.copy == Some(wire::CopyState::Missing) && sent[0].state.why.is_empty());
    super::test_support::give_copy(f.ws.path());
    r.round(true).await.unwrap();
    let sent = cap.0.lock().unwrap().clone();
    assert!(sent[1].state.working && sent[1].state.copy == Some(wire::CopyState::Confirmed));
}

/// Rule A, a joining node: with no record it may start (the instance
/// check's copy row waits, it does not refuse), it reports `copy: missing`
/// and is not working, it receives a confirmed clone of every shared
/// database from the primary, its copy check writes the record, and its
/// next report says working with `copy: confirmed`.
#[tokio::test]
async fn a_joining_node_without_a_copy_starts_takes_its_clones_and_becomes_eligible() {
    struct Capture(std::sync::Mutex<Vec<wire::Report>>, FakeDecider);
    #[async_trait::async_trait]
    impl Transport for Capture {
        async fn send(&self, report: &Signed) -> Result<Signed, String> {
            self.0.lock().unwrap().push(serde_json::from_str(&report.body).unwrap());
            self.1.send(report).await
        }
    }
    struct NoManifest;
    #[async_trait::async_trait]
    impl super::copy::ManifestSource for NoManifest {
        async fn take_over(&self, _primary: &str) -> anyhow::Result<Signed> {
            anyhow::bail!("not asked: every shared database was received")
        }
    }
    let f = fx();
    std::fs::create_dir_all(f.ws.path().join(super::BEATS_DIR)).unwrap();
    std::fs::write(f.ws.path().join(super::BEATS_DIR).join("generations"), (f.clock.wall_ms() - 10_000).to_string()).unwrap();
    let _ = std::fs::remove_file(f.ws.path().join(super::copy::COPY_FILE));
    // It may start.
    let mut check = crate::instance::report(&crate::instance::tests::passing(f.ws.path()));
    crate::instance::add_copy_state(&mut check, f.ws.path());
    assert!(check.passes(), "{}", check.render());
    assert!(check.render().contains("waiting") && !check.render().contains("REFUSED"), "{}", check.render());
    // Its first report: not working, copy missing; node-b is the primary.
    let cap = Capture(Default::default(), FakeDecider { primary: Some("node-b"), term: 3, ..fake(&f) });
    let (rk, _) = key();
    let mut r = Reporter { ws: f.ws.path().to_path_buf(), local: f.local.clone(), key: rk, clock: &f.clock, transport: &cap };
    r.round(true).await.unwrap();
    {
        let sent = cap.0.lock().unwrap();
        assert!(!sent[0].state.working && sent[0].state.copy == Some(wire::CopyState::Missing));
    }
    // Not yet: no clone received.
    assert!(matches!(super::copy::check(f.ws.path(), &f.local, &NoManifest, true).await.unwrap(), super::copy::Checked::Incomplete { .. }));
    // A confirmed clone of every shared database, recorded as the receive
    // command records an installed clone.
    std::fs::create_dir_all(f.ws.path().join("memory")).unwrap();
    for db in super::shared::shared_names() {
        crate::swarm::changes::after_receive(f.ws.path(), "node-b", db, 3, &"ab".repeat(32), false).await.unwrap();
    }
    assert_eq!(super::copy::check(f.ws.path(), &f.local, &NoManifest, true).await.unwrap(), super::copy::Checked::Confirmed { written: true });
    r.round(true).await.unwrap();
    let sent = cap.0.lock().unwrap().clone();
    assert!(sent[1].state.working && sent[1].state.copy == Some(wire::CopyState::Confirmed), "{:?}", sent[1].state);
    let mut check = crate::instance::report(&crate::instance::tests::passing(f.ws.path()));
    crate::instance::add_copy_state(&mut check, f.ws.path());
    assert!(check.passes() && check.render().contains("copy: confirmed (clone from node-b, term 3"), "{}", check.render());
}

/// The test instance's decider URL comes only from its own .env.
#[test]
fn a_test_instance_reports_only_to_the_decider_its_env_names() {
    let d = tempfile::tempdir().unwrap();
    assert!(report::decider_url(d.path(), true).is_err());
    std::fs::write(d.path().join(".env"), "NUCLEUS_DECIDER_URL=http://127.0.0.1:7390\n").unwrap();
    assert_eq!(report::decider_url(d.path(), true).unwrap(), "http://127.0.0.1:7390");
    std::fs::write(d.path().join(".env"), "NUCLEUS_DECIDER_URL=ftp://x.example.invalid\n").unwrap();
    assert!(report::decider_url(d.path(), true).is_err());
    std::fs::write(d.path().join(".env"), "NUCLEUS_DECIDER_URL=http://decider.example.invalid\n").unwrap();
    assert!(report::decider_url(d.path(), false).is_err(), "a live instance needs https");
}

/// The status output: code-owned lines.
#[test]
fn the_status_names_the_role_term_validity_and_the_refusal() {
    let f = fx();
    let text = crate::cmd::swarm::status_text(f.ws.path(), &f.clock);
    assert!(text.contains("role: not primary (no usable primary)") && text.contains("permit: no (no answer from the decider has been stored)"), "{text}");
    f.primary();
    f.clock.advance(10 * S);
    let text = crate::cmd::swarm::status_text(f.ws.path(), &f.clock);
    for want in ["node: node-a (test instance)", "role: primary", "term: 3", "validity: 50.0 s remain", "highest term seen: 3", "permit: yes"] {
        assert!(text.contains(want), "{want} in\n{text}");
    }
    f.clock.advance(60 * S);
    let text = crate::cmd::swarm::status_text(f.ws.path(), &f.clock);
    assert!(text.contains("permit: no (the answer of term 3 is no longer valid)"), "{text}");
}

/// Finding 4 after the acceptance on the final build: the status names the
/// decider's last change, a restart's wait by its own name.
#[test]
fn f4_the_status_names_a_restarts_wait_by_its_own_name() {
    let f = fx();
    let mut a = answer("node-a", Some("node-a"), 3, 1, InstanceKind::Test);
    a.history.push(wire::HistoryEntry { term: 3, primary: None, at_wall: f.clock.wall_ms() - 4_000, change: wire::Change::Withdrawn, restart: true });
    store(f.ws.path(), &f.k, &a, &f.clock, 3);
    let text = crate::cmd::swarm::status_text(f.ws.path(), &f.clock);
    assert!(text.contains("decider's last change: term 3 restart: waiting for the stored primary's report (4 s ago)"), "{text}");
    a.history.push(wire::HistoryEntry { term: 4, primary: Some("node-a".into()), at_wall: f.clock.wall_ms(), change: wire::Change::Takeover, restart: false });
    a.term = 4;
    store(f.ws.path(), &f.k, &a, &f.clock, 4);
    assert!(crate::cmd::swarm::status_text(f.ws.path(), &f.clock).contains("decider's last change: term 4 Takeover"));
}

/// Finding 8 after the acceptance on the final build: `swarm status` prints
/// one line when the node daemon's installed file was replaced.
#[test]
fn f8_the_status_says_when_the_node_daemons_file_was_replaced() {
    use std::os::unix::fs::MetadataExt;
    let f = fx();
    f.primary();
    let bin = f.ws.path().join("node-bin");
    std::fs::copy("/bin/sleep", &bin).unwrap();
    let mut child = std::process::Command::new(&bin).arg("30").spawn().unwrap();
    let m = std::fs::metadata(&bin).unwrap();
    let rec = super::receive::DaemonStart { pid: child.id(), exe: bin.clone(), dev: m.dev(), ino: m.ino(), started_wall: 0 };
    std::fs::create_dir_all(f.ws.path().join("memory/node")).unwrap();
    std::fs::write(f.ws.path().join(super::receive::DAEMON_START_FILE), serde_json::to_vec(&rec).unwrap()).unwrap();
    assert!(!crate::cmd::swarm::status_text(f.ws.path(), &f.clock).contains("node daemon:"));
    let new = f.ws.path().join(".nucleus.new");
    std::fs::copy("/bin/sleep", &new).unwrap();
    std::fs::rename(&new, &bin).unwrap();
    let text = crate::cmd::swarm::status_text(f.ws.path(), &f.clock);
    assert_eq!(text.matches("node daemon: its installed binary").count(), 1, "{text}");
    assert!(text.contains("restart the node job"), "{text}");
    child.kill().unwrap();
    child.wait().unwrap();
}

/// Two reporters and the real decider over TCP (in-process, test kind):
/// both see the same term and primary; the worker's permit names the
/// primary; a live node refuses the test decider's answer.
#[tokio::test(flavor = "multi_thread")]
async fn two_reporters_and_the_decider_agree() {
    tokio::time::timeout(Duration::from_secs(60), async {
        let dir = tempfile::tempdir().unwrap();
        let (ka, _) = key();
        let (kb, _) = key();
        let (kd, kd_der) = key();
        let text = format!(
            "instance = \"test\"\nlisten = \"127.0.0.1:0\"\nstate_file = \"{}\"\nkey_file = \"{}\"\norder = [\"node-a\", \"node-b\"]\n\
             [[node]]\nname = \"node-a\"\npublic_key = \"{}\"\n[[node]]\nname = \"node-b\"\npublic_key = \"{}\"\n",
            dir.path().join("state.json").display(),
            dir.path().join("k").display(),
            ka.public_key_b64(),
            kb.public_key_b64()
        );
        let cfg = nucleus_decider::config::Config::parse(&text).unwrap();
        nucleus_decider::state::init(&cfg.state_file, &cfg.list, 0, 0).unwrap();
        // The decider on a fake clock moved past its start hold (an init
        // state holds for the bound, review S1-02).
        let dclock = FakeClock::new(1000 * S, swarm_proto::clock::wall_ms());
        let decider = std::sync::Arc::new(nucleus_decider::server::Decider::new(cfg, SigningKey::from_pkcs8(&kd_der).unwrap(), std::sync::Arc::new(dclock.clone())));
        dclock.advance(nucleus_decider::rule::MAX_VALIDITY + 3 * S);
        // The wall clock stays the real one (the replay window).
        dclock.jump_wall(-((nucleus_decider::rule::MAX_VALIDITY + 3 * S).as_millis() as i64));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, nucleus_decider::server::router(decider)).await.unwrap() });
        let http = report::Http::new(&url, Duration::from_secs(3)).unwrap();
        let clock = swarm_proto::clock::SystemClock;
        let node_ws = |name: &str, test: bool| {
            let d = tempfile::tempdir().unwrap();
            std::fs::write(
                d.path().join("nucleus.toml"),
                format!("[swarm]\nenabled = true\ndecider_key = \"{}\"\ninternet_probe = \"127.0.0.1:9\"\n[nodes]\nname = \"{name}\"\n[instance]\ntest = {test}\n", kd.public_key_b64()),
            )
            .unwrap();
            // This node's own jobs ran (the self-check's evidence).
            std::fs::create_dir_all(d.path().join(super::BEATS_DIR)).unwrap();
            super::beat::record(d.path(), super::beat::Beat::Generations);
            // Rule A: both nodes hold a confirmed copy.
            super::test_support::give_copy(d.path());
            d
        };
        let (wa, wb) = (node_ws("node-a", true), node_ws("node-b", true));
        let (la, lb) = (Local::load(wa.path()).unwrap(), Local::load(wb.path()).unwrap());
        let mut ra = Reporter { ws: wa.path().into(), local: la.clone(), key: ka, clock: &clock, transport: &http };
        let mut rb = Reporter { ws: wb.path().into(), local: lb.clone(), key: kb, clock: &clock, transport: &http };
        assert_eq!(ra.round(true).await.unwrap(), Round::Stored { primary: Some("node-a".into()), term: 1 });
        assert_eq!(rb.round(true).await.unwrap(), Round::Stored { primary: Some("node-a".into()), term: 1 });
        assert!(gate::permit_with(wa.path(), &la, &clock, &act(30)).is_ok());
        assert_eq!(gate::permit_with(wb.path(), &lb, &clock, &act(1)), Err(Refusal::NamesOther { primary: "node-a".into(), term: 1 }));
        // A live node with the same key: the test decider's answer does not
        // verify under the live domain (its report is refused first).
        let wl = node_ws("node-a", false);
        let ll = Local::load(wl.path()).unwrap();
        let (kl, _) = key();
        let mut rl = Reporter { ws: wl.path().into(), local: ll, key: kl, clock: &clock, transport: &http };
        assert_eq!(rl.round(true).await.unwrap(), Round::Failed("decider-refused-403".into()));
        assert!(role::load(wl.path()).unwrap().is_none());
    })
    .await
    .expect("time limit");
}

/// The instance row "Decider": off with [swarm] off; a test instance with
/// the switch on needs the test decider of its own .env (ON refuses it).
#[test]
fn the_instance_row_names_the_decider() {
    use crate::instance::{report as instance_report, Inputs, State};
    let row = |i: &Inputs| instance_report(i).actions.into_iter().find(|a| a.name == "Decider").unwrap();
    let mut i = Inputs { test: true, ..Inputs::default() };
    assert_eq!(row(&i).state, State::Off);
    i.swarm_enabled = true;
    i.decider_url = Err("NUCLEUS_DECIDER_URL is not set in this test instance's .env".into());
    assert_eq!(row(&i).state, State::On);
    i.decider_url = Ok("http://127.0.0.1:7390".into());
    assert_eq!(row(&i).state, State::Scratch);
}

/// The example's [swarm] parses, is off and has the plan's values.
#[test]
fn the_example_swarm_settings_are_off_with_the_plans_values() {
    let text = std::fs::read_to_string(Path::new(env!("CARGO_MANIFEST_DIR")).join("../nucleus.toml.example")).unwrap();
    let v: toml::Value = toml::from_str(&text).unwrap();
    let c: SwarmConfig = v["swarm"].clone().try_into().unwrap();
    assert!(!c.enabled);
    let t = c.timing().unwrap();
    assert_eq!((t.report_every, t.send_margin, t.ticks_within, t.whatsapp_within), (5 * S, 5 * S, 180 * S, 600 * S));
    // With a key it validates (the probe is a placeholder address).
    let (k, _) = key();
    SwarmConfig { decider_key: k.public_key_b64(), ..c.clone() }.validate().unwrap();
    assert!(SwarmConfig { decider_key: k.public_key_b64(), internet_probe: String::new(), ..c }.validate().is_err());
}

/// Review S2-02: how long this node has been named is kept with the stored
/// answer, so a new reporter process (a restart) continues it; a term in
/// which it is not named clears it.
#[tokio::test]
async fn the_named_time_survives_a_reporter_restart() {
    let f = fx();
    let d = fake(&f);
    let t0 = f.clock.now();
    reporter(&f, &d).round(true).await.unwrap();
    assert_eq!(role::load(f.ws.path()).unwrap().unwrap().named_since_boot_ms, Some(t0.as_millis() as u64));
    f.clock.advance(200 * S);
    // A new reporter (a process restart) in the same term: unchanged.
    reporter(&f, &d).round(true).await.unwrap();
    assert_eq!(role::load(f.ws.path()).unwrap().unwrap().named_since_boot_ms, Some(t0.as_millis() as u64));
    let other = FakeDecider { primary: Some("node-b"), term: 2, ..fake(&f) };
    reporter(&f, &other).round(true).await.unwrap();
    assert_eq!(role::load(f.ws.path()).unwrap().unwrap().named_since_boot_ms, None);
}

/// Review S2-03: a job record dated after now (the wall clock was set back)
/// counts as no record.
#[test]
fn a_job_record_from_the_future_counts_as_none() {
    let d = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(d.path().join(super::BEATS_DIR)).unwrap();
    std::fs::write(d.path().join(super::BEATS_DIR).join("work-tick"), "1000000").unwrap();
    assert_eq!(super::beat::age(d.path(), super::beat::Beat::WorkTick, 990_000), None, "10 s in the future");
    assert_eq!(super::beat::age(d.path(), super::beat::Beat::WorkTick, 997_000), Some(Duration::ZERO), "within 5 s");
    assert_eq!(super::beat::age(d.path(), super::beat::Beat::WorkTick, 1_030_000), Some(30 * S));
}


/// Package S3: a long act asks for a long answer, starts when the stored
/// answer covers it, removes its request when it ends; on the outage path
/// it waits for the decider.
#[test]
fn a_long_act_asks_for_a_long_answer_and_starts_when_it_covers_it() {
    let f = fx();
    f.primary();
    let long = Action { kind: ActionKind::GitNetwork, max: 200 * S };
    let r = gate::permit_long_with(f.ws.path(), &f.local, &f.clock, &long, "git-push x");
    assert!(matches!(r, Err(Refusal::LongAnswerPending { .. })), "{r:?}");
    assert_eq!(super::long_act::wanted(f.ws.path(), &f.clock), Some(213_000), "200 s + margin 5 + report 5 + request 3");
    // The decider's long answer arrives.
    let mut a = answer("node-a", Some("node-a"), 3, 2, InstanceKind::Test);
    a.validity_ms = 213_000;
    store(f.ws.path(), &f.k, &a, &f.clock, 3);
    let p = gate::permit_long_with(f.ws.path(), &f.local, &f.clock, &long, "git-push x").expect("covered");
    assert_eq!((p.max(), p.deadline()), (200 * S, Some(f.clock.now() + 200 * S)));
    drop(p);
    assert_eq!(super::long_act::wanted(f.ws.path(), &f.clock), None, "the act ended: back to the normal validity");
    // Above the long limit: never.
    let too = Action { kind: ActionKind::GitNetwork, max: 290 * S };
    assert!(matches!(gate::permit_long_with(f.ws.path(), &f.local, &f.clock, &too, "k"), Err(Refusal::ActTooLong { .. })));
}

/// Package S3, reason (b): the daemon accepts a placement only from the node
/// its stored answer names as primary (verified, this boot, highest term),
/// also after the answer's validity (the outage path).
#[test]
fn a_placement_is_accepted_only_from_the_named_primary() {
    let f = fx();
    assert_eq!(gate::accepts_placement_with(f.ws.path(), &f.local, &f.clock, "node-b"), Err(Refusal::NoAnswer));
    store(f.ws.path(), &f.k, &answer("node-a", Some("node-b"), 3, 1, InstanceKind::Test), &f.clock, 3);
    assert_eq!(gate::accepts_placement_with(f.ws.path(), &f.local, &f.clock, "node-b"), Ok(()));
    assert!(matches!(gate::accepts_placement_with(f.ws.path(), &f.local, &f.clock, "node-c"), Err(Refusal::NamesOther { .. })));
    f.clock.advance(120 * S);
    assert_eq!(gate::accepts_placement_with(f.ws.path(), &f.local, &f.clock, "node-b"), Ok(()), "validity is not required");
    store(f.ws.path(), &f.k, &answer("node-a", Some("node-b"), 3, 2, InstanceKind::Test), &f.clock, 4);
    assert!(matches!(gate::accepts_placement_with(f.ws.path(), &f.local, &f.clock, "node-b"), Err(Refusal::LowerTerm { .. })), "a higher term was seen");
    let (other, _) = key();
    store(f.ws.path(), &other, &answer("node-a", Some("node-b"), 5, 3, InstanceKind::Test), &f.clock, 5);
    assert_eq!(gate::accepts_placement_with(f.ws.path(), &f.local, &f.clock, "node-b"), Err(Refusal::BadSignature));
}


/// Reviews S2b-03, S2b-04, S2b-07: the settings loader's bounds.
#[test]
fn the_loader_bounds_the_promise_its_grace_and_the_probe() {
    let ok = |extra: &str| {
        let (k, _) = key();
        let d = tempfile::tempdir().unwrap();
        std::fs::write(
            d.path().join("nucleus.toml"),
            format!("[swarm]\nenabled = true\ndecider_key = \"{}\"\ninternet_probe = \"127.0.0.1:9\"\n{extra}", k.public_key_b64()),
        )
        .unwrap();
        Local::load(d.path()).unwrap().cfg.validate().map_err(|e| e.to_string())
    };
    assert!(ok("").is_ok(), "{:?}", ok(""));
    assert!(ok("validity = \"300s\"\npromise_for = \"301s\"\npromise_grace = \"2s\"\n").unwrap_err().contains("at most"));
    // Review S2b-01r: a promise never outlasts the validity.
    assert!(ok("promise_for = \"61s\"\n").unwrap_err().contains("promise_for must be at most validity"));
    // 2 × 0.001 × 300 s = 0.6 s: with promise_for at its bound, the
    // smallest grace the duration grammar allows (1 s) passes the drift
    // check; the check refuses only if MAX_PROMISE is raised above 500 s.
    assert!(ok("validity = \"300s\"\npromise_for = \"300s\"\npromise_grace = \"1s\"\n").is_ok());
    assert!(ok("validity = \"300s\"\npromise_for = \"300s\"\npromise_grace = \"2s\"\n").is_ok());
    assert!(ok("promise_probe_timeout = \"5s\"\n").unwrap_err().contains("promise_probe_timeout must be shorter than promise_every"));
}

// ── package S4: shared databases on a worker ────────────────────────────────

fn store_named(ws: &Path, k: &SigningKey, a: &Answer, clock: &FakeClock, highest: u64, named: Option<u64>) {
    let s = StoredAnswer {
        format: role::ANSWER_FORMAT,
        answer: wire::seal(k, a),
        sent_at_boot_ms: clock.now().as_millis() as u64,
        boot_id: clock.boot_id().unwrap(),
        sent_at_wall: clock.wall_ms(),
        received_at_wall: clock.wall_ms(),
        highest_term: highest,
        named_term: named,
        named_since_boot_ms: None,
    };
    role::store(ws, &s).unwrap();
}

/// The one-sentence rule over its cases (with `[swarm]` on): the answer's
/// validity does not take part; the term and the named node do.
#[test]
fn s4_the_shared_write_rule_over_its_cases() {
    let f = fx();
    let ws = f.ws.path();
    let w = || role::shared_writes_with(ws, &f.local);
    assert!(w().unwrap_err().why.contains("no answer"), "no answer: read-only");
    // Named in term 3: writes, also after the validity ended (the strict
    // case: a demoted primary keeps its own copy).
    store_named(ws, &f.k, &answer("node-a", Some("node-a"), 3, 1, InstanceKind::Test), &f.clock, 3, Some(3));
    assert!(w().is_ok());
    f.clock.advance(600 * S);
    assert!(w().is_ok(), "expired, still the writer of its own copy");
    // The decider names nobody in the same term (it waits to hand over).
    store_named(ws, &f.k, &answer("node-a", None, 3, 2, InstanceKind::Test), &f.clock, 3, Some(3));
    assert!(w().is_ok());
    // Nobody in a later term, another node: read-only, naming it.
    store_named(ws, &f.k, &answer("node-a", None, 4, 3, InstanceKind::Test), &f.clock, 4, Some(3));
    assert!(w().is_err());
    store_named(ws, &f.k, &answer("node-a", Some("node-b"), 4, 4, InstanceKind::Test), &f.clock, 4, Some(3));
    let e = w().unwrap_err();
    assert_eq!(e.primary.as_deref(), Some("node-b"));
    assert!(e.to_string().contains("the primary is node-b"), "{e}");
    // An answer of a lower term than the highest seen, for another node,
    // signed by another key, or of the other instance kind: read-only.
    store_named(ws, &f.k, &answer("node-a", Some("node-a"), 3, 5, InstanceKind::Test), &f.clock, 5, Some(3));
    assert!(w().is_err(), "lower term");
    store_named(ws, &f.k, &answer("node-b", Some("node-a"), 6, 6, InstanceKind::Test), &f.clock, 6, Some(6));
    assert!(w().is_err(), "for another node");
    let (other, _) = key();
    store_named(ws, &other, &answer("node-a", Some("node-a"), 7, 7, InstanceKind::Test), &f.clock, 7, Some(7));
    assert!(w().is_err(), "another key");
    store_named(ws, &f.k, &answer("node-a", Some("node-a"), 7, 7, InstanceKind::Live), &f.clock, 7, Some(7));
    assert!(w().is_err(), "a live answer at a test node");
    // A forged named_term cannot make a node named by the decider another's
    // writer: the primary field is signed.
    store_named(ws, &f.k, &answer("node-a", Some("node-b"), 8, 8, InstanceKind::Test), &f.clock, 8, Some(8));
    assert!(w().is_err());
}

/// With `[swarm]` off nothing changes: a stored answer naming another node
/// is not read, every database opens writable.
#[tokio::test]
async fn s4_with_the_swarm_off_every_database_is_writable() {
    tokio::time::timeout(Duration::from_secs(30), async {
        let (k, _) = key();
        let ws = workspace(false, true, &k.public_key_b64());
        let clock = FakeClock::new(1000 * S, 1_800_000_000_000);
        store_named(ws.path(), &k, &answer("node-a", Some("node-b"), 4, 1, InstanceKind::Test), &clock, 4, None);
        assert!(role::shared_writes(ws.path()).is_ok());
        let db = ws.path().join("memory/reminders.db");
        let pool = crate::db::open(&db).await.unwrap();
        sqlx::query("CREATE TABLE t (x INTEGER)").execute(&pool).await.unwrap();
        sqlx::query("INSERT INTO t VALUES (1)").execute(&pool).await.unwrap();
        pool.close().await;
        crate::db::admit(&db).await.unwrap();
        let start = super::forward::decide(ws.path(), "tasks", &["cancel".into(), "x".into()], Some(crate::cmd::tasks::command_tree())).await.unwrap();
        assert!(matches!(start, super::forward::Start::Run), "{start:?}");
    })
    .await
    .expect("time limit");
}

/// On a worker: a shared database opens read-only (reads work, writes
/// fail), a direct admission is refused with NotPrimary, a per-machine
/// database stays writable, the writing command is refused with the
/// primary's name; a pool opened while primary is refused at its next
/// transaction after the role changed.
#[tokio::test]
async fn s4_each_database_kind_on_a_worker_and_a_primary() {
    tokio::time::timeout(Duration::from_secs(30), async {
        let f = fx();
        let ws = f.ws.path();
        store_named(ws, &f.k, &answer("node-a", Some("node-a"), 3, 1, InstanceKind::Test), &f.clock, 3, Some(3));
        let shared = ws.join("memory/reminders.db");
        let machine = ws.join("memory/approvals.db");
        // Primary: both writable.
        let pool = crate::db::open(&shared).await.unwrap();
        sqlx::query("CREATE TABLE t (x INTEGER)").execute(&pool).await.unwrap();
        sqlx::query("INSERT INTO t VALUES (1)").execute(&pool).await.unwrap();
        let mp = crate::db::open(&machine).await.unwrap();
        sqlx::query("CREATE TABLE m (x INTEGER)").execute(&mp).await.unwrap();
        mp.close().await;
        // The role changes: the decider names node-b in term 4.
        store_named(ws, &f.k, &answer("node-a", Some("node-b"), 4, 2, InstanceKind::Test), &f.clock, 4, Some(3));
        let e = sqlx::query("INSERT INTO t VALUES (2)").execute(&pool).await.unwrap_err();
        assert!(e.to_string().contains("readonly"), "the next write is refused: {e}");
        let n: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM t").fetch_one(&pool).await.unwrap();
        assert_eq!(n, 1, "reads go on");
        pool.close().await;
        // A new open: read-only.
        let ro = crate::db::open(&shared).await.unwrap();
        let n: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM t").fetch_one(&ro).await.unwrap();
        assert_eq!(n, 1);
        assert!(sqlx::query("INSERT INTO t VALUES (3)").execute(&ro).await.is_err(), "a write on the replica fails");
        ro.close().await;
        let e = crate::db::admit(&shared).await.unwrap_err();
        assert!(e.downcast_ref::<role::NotPrimary>().is_some(), "{e:#}");
        crate::db::open_read_only(&shared).await.unwrap().close().await;
        // Per machine: writable.
        let mp = crate::db::open(&machine).await.unwrap();
        sqlx::query("INSERT INTO m VALUES (1)").execute(&mp).await.unwrap();
        mp.close().await;
        // Commands on a worker (ruling D-S4.1, package S4b): a refused one
        // names its reason, a reading one runs on the replica.
        let tree = || Some(crate::cmd::tasks::command_tree());
        let e = super::forward::decide(ws, "tasks", &["sweep".into()], tree()).await.unwrap_err();
        assert!(e.to_string().starts_with("forward-refused: `tasks sweep`"), "{e}");
        match super::forward::decide(ws, "tasks", &["list".into()], tree()).await.unwrap() {
            super::forward::Start::Replica(line) => assert!(line.contains("tasks.db here is a replica of the primary node-b"), "{line}"),
            other => panic!("{other:?}"),
        }
        // Back to primary in term 5: writable again.
        store_named(ws, &f.k, &answer("node-a", Some("node-a"), 5, 3, InstanceKind::Test), &f.clock, 5, Some(5));
        let pool = crate::db::open(&shared).await.unwrap();
        sqlx::query("INSERT INTO t VALUES (4)").execute(&pool).await.unwrap();
        pool.close().await;
    })
    .await
    .expect("time limit");
}

/// A registered store opens read-only on a worker through its own open and
/// migrate: the migration steps are skipped, its rows read.
#[tokio::test]
async fn s4_a_store_open_reads_its_replica_on_a_worker() {
    tokio::time::timeout(Duration::from_secs(30), async {
        let f = fx();
        let ws = f.ws.path();
        store_named(ws, &f.k, &answer("node-a", Some("node-a"), 3, 1, InstanceKind::Test), &f.clock, 3, Some(3));
        let pool = crate::tasks::open(ws).await.unwrap();
        pool.close().await;
        store_named(ws, &f.k, &answer("node-a", Some("node-b"), 4, 2, InstanceKind::Test), &f.clock, 4, Some(3));
        let pool = crate::tasks::open(ws).await.unwrap();
        let n: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM tasks").fetch_one(&pool).await.unwrap();
        assert_eq!(n, 0);
        pool.close().await;
    })
    .await
    .expect("time limit");
}

/// The reporter records the latest term in which this node was named and
/// keeps it while later answers name nobody.
#[tokio::test]
async fn s4_the_reporter_records_the_named_term() {
    let f = fx();
    reporter(&f, &FakeDecider { term: 3, ..fake(&f) }).round(true).await.unwrap();
    assert_eq!(role::load(f.ws.path()).unwrap().unwrap().named_term, Some(3));
    reporter(&f, &FakeDecider { term: 3, primary: None, ..fake(&f) }).round(true).await.unwrap();
    assert_eq!(role::load(f.ws.path()).unwrap().unwrap().named_term, Some(3));
    assert!(role::shared_writes_with(f.ws.path(), &f.local).is_ok());
    reporter(&f, &FakeDecider { term: 4, primary: Some("node-b"), ..fake(&f) }).round(true).await.unwrap();
    assert_eq!(role::load(f.ws.path()).unwrap().unwrap().named_term, Some(3));
    assert!(role::shared_writes_with(f.ws.path(), &f.local).is_err());
}

// ── package S5: the receiver's refusals ─────────────────────────────────────

/// Each refusal of the receiver: the swarm off, a database not in the list,
/// a node that holds a permit, no answer, a sender that is not the primary
/// this node knows, a lower term; and the one accepted case.
#[test]
fn s5_the_receiver_refuses_each_case() {
    use super::receive::{check, Refusal as R};
    let f = fx();
    let ws = f.ws.path();
    let c = |db: &str, sender: &str, term: u64| check(ws, &f.local, &f.clock, db, sender, term);
    assert_eq!(c("tasks.db", "node-b", 4), Err(R::NoAnswer));
    // This node is the primary (holds a permit): never overwritten.
    store_named(ws, &f.k, &answer("node-a", Some("node-a"), 3, 1, InstanceKind::Test), &f.clock, 3, Some(3));
    assert_eq!(c("tasks.db", "node-b", 4), Err(R::HoldsPermit { term: 3 }));
    // A worker of node-b in term 4. This node held the role in term 3 but
    // never opened a shared database for writing (no write mark), so it is
    // not returning (the returning cases: `fix_round::h1_*`).
    store_named(ws, &f.k, &answer("node-a", Some("node-b"), 4, 2, InstanceKind::Test), &f.clock, 4, Some(3));
    assert_eq!(c("tasks.db", "node-b", 4), Ok("tasks.db"));
    assert_eq!(c("tasks.db", "node-b", 9), Ok("tasks.db"), "a higher term is not refused");
    assert_eq!(c("approvals.db", "node-b", 4), Err(R::NotShared));
    assert_eq!(c("../tasks.db", "node-b", 4), Err(R::NotShared));
    assert_eq!(c("tasks.db", "node-c", 4), Err(R::NotThePrimary { sender: "node-c".into(), primary: Some("node-b".into()) }));
    // A receiver that gets a lower term than the highest it has seen.
    store_named(ws, &f.k, &answer("node-a", Some("node-b"), 6, 3, InstanceKind::Test), &f.clock, 6, Some(3));
    assert_eq!(c("tasks.db", "node-b", 5), Err(R::LowerTerm { term: 5, highest: 6 }));
    // A stored answer older than the highest term seen is no usable answer.
    store_named(ws, &f.k, &answer("node-a", Some("node-b"), 4, 3, InstanceKind::Test), &f.clock, 6, Some(3));
    assert_eq!(c("tasks.db", "node-b", 6), Err(R::NoAnswer));
    // The old primary of a lower term, after the takeover.
    store_named(ws, &f.k, &answer("node-a", Some("node-b"), 7, 4, InstanceKind::Test), &f.clock, 7, Some(3));
    assert_eq!(c("tasks.db", "node-b", 6), Err(R::LowerTerm { term: 6, highest: 7 }));
    // The answer names nobody.
    store_named(ws, &f.k, &answer("node-a", None, 8, 5, InstanceKind::Test), &f.clock, 8, Some(3));
    assert_eq!(c("tasks.db", "node-b", 8), Err(R::NotThePrimary { sender: "node-b".into(), primary: None }));
    // A forged answer.
    let (other, _) = key();
    store_named(ws, &other, &answer("node-a", Some("node-b"), 9, 6, InstanceKind::Test), &f.clock, 9, Some(3));
    assert_eq!(c("tasks.db", "node-b", 9), Err(R::NoAnswer));
    // The swarm off.
    let off = Local { cfg: crate::config::SwarmConfig::default(), ..f.local.clone() };
    assert_eq!(check(ws, &off, &f.clock, "tasks.db", "node-b", 9), Err(R::SwarmOff));
}

/// The clone a worker accepts is refused once it became the primary: a
/// promotion between two transfers of the same sender.
#[test]
fn s5_a_worker_that_becomes_primary_refuses_the_old_primary() {
    use super::receive::{check, Refusal as R};
    let f = fx();
    let ws = f.ws.path();
    store_named(ws, &f.k, &answer("node-a", Some("node-b"), 4, 1, InstanceKind::Test), &f.clock, 4, None);
    assert!(check(ws, &f.local, &f.clock, "work.db", "node-b", 4).is_ok());
    store_named(ws, &f.k, &answer("node-a", Some("node-a"), 5, 2, InstanceKind::Test), &f.clock, 5, Some(5));
    assert_eq!(check(ws, &f.local, &f.clock, "work.db", "node-b", 4), Err(R::HoldsPermit { term: 5 }));
    // Its validity ended without a newer answer: still not overwritten by
    // the lower term.
    f.clock.advance(120 * S);
    assert_eq!(check(ws, &f.local, &f.clock, "work.db", "node-b", 4), Err(R::NotThePrimary { sender: "node-b".into(), primary: Some("node-a".into()) }));
}

// ── package S4b: commands on a worker ───────────────────────────────────────

mod s4b {
    use super::*;
    use crate::caller::{ForwardedCaller, StatedRole};
    use crate::node::client::tests::{client, start};
    use crate::node::server::tests::test_node_cfg;
    use crate::node::sign::Signer;
    use crate::swarm::forward::{self, Answer, ForwardError, Job, Outcome, Request, RunStatement, Runner};
    use std::sync::{Arc, Mutex};

    /// A workspace of node `name` (a live instance, like the test daemon).
    fn ws_of(name: &str, enabled: bool, decider_key: &str) -> tempfile::TempDir {
        let d = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(d.path().join("memory")).unwrap();
        std::fs::write(
            d.path().join("nucleus.toml"),
            format!(
                "[swarm]\nenabled = {enabled}\ndecider_key = \"{decider_key}\"\ninternet_probe = \"127.0.0.1:9\"\nkey_file = \"{}\"\n[nodes]\nname = \"{name}\"\n",
                d.path().join("report.key").display()
            ),
        )
        .unwrap();
        d
    }

    /// Store an answer to `to` naming `primary`, sent now on this machine's
    /// clocks (the primary's permit is checked on them).
    fn answer_now(ws: &Path, k: &SigningKey, to: &str, primary: Option<&str>, term: u64) {
        role::store(ws, &stored_now(k, to, primary, term)).unwrap();
    }

    fn stored_now(k: &SigningKey, to: &str, primary: Option<&str>, term: u64) -> StoredAnswer {
        let clock = swarm_proto::clock::SystemClock;
        let mut a = answer(to, primary, term, term, InstanceKind::Live);
        a.validity_ms = 600_000;
        let s = StoredAnswer {
            format: role::ANSWER_FORMAT,
            answer: wire::seal(k, &a),
            sent_at_boot_ms: clock.now().as_millis() as u64,
            boot_id: clock.boot_id().unwrap(),
            sent_at_wall: clock.wall_ms(),
            received_at_wall: clock.wall_ms(),
            highest_term: term,
            named_term: (primary == Some(to)).then_some(term),
            named_since_boot_ms: None,
        };
        s
    }

    /// Review L6: `admit_write` takes the role lock to record the mark. A
    /// hand-out that starts while another process holds the lock and stores
    /// an answer naming another node is decided by that answer: refused, no
    /// mark (without the lock it would be admitted on the old answer).
    #[test]
    fn admit_write_waits_for_the_role_lock() {
        let (k, _) = key();
        let w = ws_of("homelab", true, &k.public_key_b64());
        let ws = w.path().to_path_buf();
        answer_now(&ws, &k, "homelab", Some("homelab"), 3);
        let lock = crate::swarm::state::role_lock(&ws).unwrap();
        let b = {
            let ws = ws.clone();
            std::thread::spawn(move || crate::swarm::state::admit_write(&ws))
        };
        std::thread::sleep(Duration::from_millis(300));
        assert!(!b.is_finished(), "the hand-out waits for the lock");
        role::store(&ws, &stored_now(&k, "homelab", Some("node-c"), 4)).unwrap();
        drop(lock);
        assert!(b.join().unwrap().is_err(), "decided by the answer stored under the lock");
        assert!(!crate::swarm::state::wrote(&ws).unwrap().terms.contains(&3));
    }

    /// Fix round of S6 (L3, L6): a forwarded command's write carries its
    /// request id on a database the command creates (the table did not
    /// exist when the connection opened: the store's first use), through
    /// `db::open`'s own hooks; a write of another workspace in the same
    /// process carries none. The task worker and every session drop the
    /// two variables (`SESSION_VARS`).
    #[tokio::test]
    async fn a_forwarded_write_carries_its_id_on_a_new_database() {
        tokio::time::timeout(Duration::from_secs(60), async {
            let (k, _) = key();
            let w = ws_of("homelab", true, &k.public_key_b64());
            answer_now(w.path(), &k, "homelab", Some("homelab"), 3);
            forward::set_forwarded_for_test(w.path(), ID, "reminders-add");
            let pool = crate::db::open(&w.path().join("memory/reminders.db")).await.unwrap();
            // One connection: the store migrates on it, returns it, and its
            // next hand-out writes.
            let mut c = pool.acquire().await.unwrap();
            assert_eq!(pool.size(), 1);
            sqlx::query("CREATE TABLE fresh (x TEXT)").execute(&mut *c).await.unwrap();
            drop(c);
            while pool.num_idle() < 1 {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            let mut c = pool.acquire().await.unwrap();
            assert_eq!(pool.size(), 1, "the same connection");
            sqlx::query("INSERT INTO fresh VALUES ('effect')").execute(&mut *c).await.unwrap();
            drop(c);
            pool.close().await;
            assert_eq!(forward::recorded(w.path(), ID).await.map(|r| r.0).as_deref(), Some("reminders-add"));
            let other = ws_of("homelab", true, &k.public_key_b64());
            answer_now(other.path(), &k, "homelab", Some("homelab"), 3);
            let pool = crate::db::open(&other.path().join("memory/reminders.db")).await.unwrap();
            sqlx::query("CREATE TABLE fresh (x TEXT)").execute(&pool).await.unwrap();
            sqlx::query("INSERT INTO fresh VALUES ('effect')").execute(&pool).await.unwrap();
            pool.close().await;
            assert!(forward::recorded(other.path(), ID).await.is_none());
            for v in [forward::ENV_FORWARD_ID, forward::ENV_FORWARD_COMMAND] {
                assert!(crate::proc_tree::SESSION_VARS.contains(&v), "{v}");
            }
        })
        .await
        .expect("time limit");
    }

    /// Fix round of S6: a forwarded command that creates a store migrates it
    /// whole (the request-id triggers are not on the connection during a
    /// migration step that drops or rebuilds tables), and its later write
    /// carries the id.
    #[tokio::test]
    async fn a_forwarded_command_migrates_a_new_store() {
        tokio::time::timeout(Duration::from_secs(60), async {
            let (k, _) = key();
            let w = ws_of("homelab", true, &k.public_key_b64());
            answer_now(w.path(), &k, "homelab", Some("homelab"), 3);
            forward::set_forwarded_for_test(w.path(), ID, "work-start");
            let pool = crate::work::store::open(w.path()).await.unwrap();
            pool.close().await;
            let pool = crate::tasks::open(w.path()).await.unwrap();
            sqlx::query("INSERT INTO tasks (id, title, brief, origin, requested_by, kind, status, created_at) VALUES ('aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa', 't', 'b', 'cli', 'operator', 'general', 'queued', 'now')")
                .execute(&pool)
                .await
                .unwrap();
            pool.close().await;
            let tasks = crate::db::open_read_only(&w.path().join("memory/tasks.db")).await.unwrap();
            let n: i64 = sqlx::query_scalar(&format!("SELECT COUNT(*) FROM {} WHERE id = ?1", forward::REQUEST_TABLE)).bind(ID).fetch_one(&tasks).await.unwrap();
            tasks.close().await;
            assert_eq!(n, 1, "the write after the migration carries the id");
        })
        .await
        .expect("time limit");
    }

    /// Fix round of S6, N4, with the dashboard's open path (`db::open`, the
    /// pools `nucleus-dashboard` keeps for its life): a pool opened while
    /// this node was primary; its connection closed; an answer naming
    /// another node converts the replica (`store_answer`); the next query on
    /// the old pool opens a new connection, which leaves the file in
    /// rollback-journal mode. Also the mutation "no conversion in
    /// `store_answer`" (review L6).
    #[tokio::test]
    async fn an_old_pool_does_not_put_a_replica_back_in_wal_mode() {
        tokio::time::timeout(Duration::from_secs(60), async {
            let (k, _) = key();
            let w = ws_of("homelab", true, &k.public_key_b64());
            let ws = w.path();
            let local = role::Local::load(ws).unwrap();
            crate::swarm::state::store_answer(ws, &local, &stored_now(&k, "homelab", Some("homelab"), 3)).unwrap();
            let db = ws.join("memory/reminders.db");
            let pool = crate::db::open(&db).await.unwrap();
            sqlx::query("CREATE TABLE t (x INTEGER)").execute(&pool).await.unwrap();
            assert!(crate::swarm::state::in_wal_mode(&db), "the primary writes in write-ahead-log mode");
            // Close the pool's connections and keep the pool.
            for _ in 0..10 {
                if pool.size() == 0 {
                    break;
                }
                let c = pool.acquire().await.unwrap().detach();
                sqlx::Connection::close(c).await.unwrap();
            }
            crate::swarm::state::store_answer(ws, &local, &stored_now(&k, "homelab", Some("node-c"), 4)).unwrap();
            assert!(!crate::swarm::state::in_wal_mode(&db), "store_answer converts the replica");
            let n: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM t").fetch_one(&pool).await.unwrap();
            assert_eq!(n, 0);
            pool.close().await;
            assert!(!crate::swarm::state::in_wal_mode(&db), "a new connection of the old pool does not set the log mode");
            // The receiver's final step would accept it (no log beside it).
            assert!(!ws.join("memory/reminders.db-wal").exists() || std::fs::metadata(ws.join("memory/reminders.db-wal")).unwrap().len() == 0);
        })
        .await
        .expect("time limit");
    }

    /// Records each job and its statement, writes its effect into the
    /// shared `reminders.db` with the request id in the same transaction (as
    /// a forwarded command's writes do), and answers with the job's words.
    /// With `hold`, it waits for the test before it ends.
    #[derive(Default)]
    struct Recorder {
        runs: Mutex<Vec<(Job, RunStatement, bool)>>,
        hold: Option<Arc<tokio::sync::Notify>>,
        slow: Option<Duration>,
        /// Waits after the effect is written, until notified.
        after: Option<Arc<tokio::sync::Notify>>,
    }

    pub(super) async fn effect(ws: &Path, id: &str, command: &str) {
        use sqlx::{ConnectOptions, Connection};
        use std::str::FromStr;
        let mut c = sqlx::sqlite::SqliteConnectOptions::from_str(&format!("sqlite://{}", ws.join("memory/reminders.db").display())).unwrap().create_if_missing(true).connect().await.unwrap();
        sqlx::query("CREATE TABLE IF NOT EXISTS effect (x TEXT)").execute(&mut c).await.unwrap();
        forward::record_writes(&mut c, id, command).await.unwrap();
        sqlx::query("INSERT INTO effect VALUES ('done')").execute(&mut c).await.unwrap();
        c.close().await.unwrap();
    }

    #[async_trait::async_trait]
    impl Runner for Recorder {
        async fn run(&self, ws: &Path, job: &Job, st: &RunStatement) -> anyhow::Result<Outcome> {
            // While it runs, the statement's token is valid; afterwards not.
            let valid = forward::token_ok(ws, &st.id, &st.token, &st.caller).await;
            self.runs.lock().unwrap().push((job.clone(), st.clone(), valid));
            if let Some(h) = &self.hold {
                h.notified().await;
            }
            let command = serde_json::to_value(job.command).unwrap().as_str().unwrap().to_string();
            effect(ws, &st.id, &command).await;
            if let Some(h) = &self.after {
                h.notified().await;
            }
            if let Some(d) = self.slow {
                tokio::time::sleep(d).await;
            }
            Ok(Outcome { code: 3, stdout: format!("ran {}\n", job.command.argv(&job.args).join(" ")), stderr: "note\n".into(), cut: false })
        }
    }

    fn operator(node: &str) -> ForwardedCaller {
        ForwardedCaller { node: node.into(), role: StatedRole::Operator, in_session: false, inbound_hop: 0, agent: None }
    }

    #[tokio::test]
    async fn an_attention_read_waits_for_its_first_replica() {
        let (key, _) = key();
        let ws = ws_of("node-a", true, &key.public_key_b64());
        answer_now(ws.path(), &key, "node-a", Some("node-b"), 4);
        let args = ["list".into()];
        let run = || forward::decide(ws.path(), "needs-me", &args, Some(crate::cmd::attention::command_tree()));
        assert!(matches!(run().await.unwrap(), forward::Start::AttentionUnavailable(line) if line.contains("no clone of it has completed yet")));
        let exit = forward::at_start(ws.path(), "needs-me", &args, Some(crate::cmd::attention::command_tree())).await.unwrap();
        assert_eq!(exit, Some(75));
        assert!(!ws.path().join(crate::attention::DB).exists());
        tokio::fs::write(ws.path().join(crate::attention::DB), b"replica").await.unwrap();
        assert!(matches!(run().await.unwrap(), forward::Start::Replica(_)));
    }

    fn request(id: &str, caller: ForwardedCaller) -> Request {
        Request {
            id: id.into(),
            command: forward::Command::RemindersCancel,
            args: vec!["7".into()],
            stdin: None,
            caller,
            term: 3,
        }
    }

    struct Pair {
        primary: tempfile::TempDir,
        _dir: tempfile::TempDir,
        k: SigningKey,
        rec: Arc<Recorder>,
        c: crate::node::client::NodeClient,
    }

    /// A primary `homelab` (a test daemon on localhost) and the worker
    /// `mac`'s client of it.
    async fn pair() -> Pair {
        let (k, _) = key();
        let primary = ws_of("homelab", true, &k.public_key_b64());
        answer_now(primary.path(), &k, "homelab", Some("homelab"), 3);
        let dir = tempfile::tempdir().unwrap();
        let signer = Arc::new(Signer::from_pkcs8(&Signer::generate().unwrap()).unwrap());
        let (state, _host) = test_node_cfg(dir.path(), primary.path(), &signer, 2, false, |_| {});
        let rec = Arc::new(Recorder::default());
        let addr = start(state.with_forward_runner(rec.clone())).await;
        let c = client(addr, signer, "homelab.example-tailnet.ts.net", "mac");
        Pair { primary, _dir: dir, k, rec, c }
    }

    const ID: &str = "0123456789abcdef0123456789abcdef";
    const LIMIT: Duration = Duration::from_secs(20);

    /// The route runs a request once, with the authenticated sender's
    /// statement and a token valid only while it runs; a repeated id gets
    /// the stored outcome without a second run; the same id for another
    /// request is refused.
    #[tokio::test]
    async fn a_request_runs_once_and_a_repeated_id_gets_the_stored_outcome() {
        tokio::time::timeout(Duration::from_secs(60), async {
            let p = pair().await;
            let a: Answer = forward::send(&request(ID, operator("mac")), "homelab", std::slice::from_ref(&p.c), LIMIT).await.unwrap();
            assert_eq!(a.outcome.code, 3);
            assert_eq!(a.outcome.stdout, "ran reminders cancel 7\n");
            assert!(!a.repeated);
            assert_eq!(a.primary, "homelab");
            let again = forward::send(&request(ID, operator("mac")), "homelab", std::slice::from_ref(&p.c), LIMIT).await.unwrap();
            assert!(again.repeated, "the stored outcome");
            assert_eq!(again.outcome, a.outcome);
            let (job, st, valid) = {
                let runs = p.rec.runs.lock().unwrap();
                assert_eq!(runs.len(), 1, "run once");
                runs[0].clone()
            };
            assert_eq!(job.command, forward::Command::RemindersCancel);
            assert_eq!(st.caller, operator("mac"));
            assert!(valid, "the token is valid while the request runs");
            assert!(!forward::token_ok(p.primary.path(), ID, &st.token, &st.caller).await, "and not after");
            // The id's row is beside the effect, in the shared database.
            let pool = crate::db::open_read_only(&p.primary.path().join("memory/reminders.db")).await.unwrap();
            let (cmd, outcome): (String, Option<String>) = sqlx::query_as(&format!("SELECT command, outcome FROM {} WHERE id = ?1", forward::REQUEST_TABLE)).bind(ID).fetch_one(&pool).await.unwrap();
            pool.close().await;
            assert_eq!(cmd, "reminders-cancel");
            assert!(outcome.unwrap().contains("ran reminders cancel 7"));
            let mut other = request(ID, operator("mac"));
            other.command = forward::Command::RemindersPause;
            match forward::send(&other, "homelab", std::slice::from_ref(&p.c), LIMIT).await.unwrap_err() {
                ForwardError::PrimaryRefused { why, .. } => assert!(why.contains("another request"), "{why}"),
                e => panic!("{e}"),
            }
        })
        .await
        .expect("time limit");
    }

    /// The stated caller is bounded: a statement for another node, a chat
    /// role and a malformed id are refused before anything runs; a worker
    /// task's statement reaches the runner as a worker task (the command's
    /// own check on the primary refuses what a worker task may not do).
    #[tokio::test]
    async fn the_stated_caller_cannot_be_raised() {
        tokio::time::timeout(Duration::from_secs(60), async {
            let p = pair().await;
            let refused = |e: ForwardError| match e {
                ForwardError::PrimaryRefused { why, .. } => why,
                e => panic!("{e}"),
            };
            // Another node's statement: refused by the signer broker's rule
            // (here: the daemon's own check of the sender).
            let why = refused(forward::send(&request(ID, operator("node-c")), "homelab", std::slice::from_ref(&p.c), LIMIT).await.unwrap_err());
            assert!(why.contains("states node node-c but comes from mac"), "{why}");
            let chat = ForwardedCaller { role: StatedRole::Chat { origin: "whatsapp-dm".into(), chat: "c".into() }, ..operator("mac") };
            let why = refused(forward::send(&request(ID, chat), "homelab", std::slice::from_ref(&p.c), LIMIT).await.unwrap_err());
            assert!(why.contains("chat session does not run on a worker"), "{why}");
            let why = refused(forward::send(&request("XYZ", operator("mac")), "homelab", std::slice::from_ref(&p.c), LIMIT).await.unwrap_err());
            assert!(why.contains("32 lowercase hex"), "{why}");
            assert!(p.rec.runs.lock().unwrap().is_empty(), "nothing ran");
            // A worker task's statement: refused (Rule 13, review F7).
            let worker = ForwardedCaller { role: StatedRole::Worker { task_id: Some("t1".into()) }, in_session: true, ..operator("mac") };
            let why = refused(forward::send(&request(ID, worker), "homelab", std::slice::from_ref(&p.c), LIMIT).await.unwrap_err());
            assert!(why.contains("Rule 13"), "{why}");
            assert!(p.rec.runs.lock().unwrap().is_empty(), "nothing ran");
            // A detached process's statement reaches the run as exactly that.
            let detached = ForwardedCaller { role: StatedRole::Detached, ..operator("mac") };
            forward::send(&request(ID, detached.clone()), "homelab", std::slice::from_ref(&p.c), LIMIT).await.unwrap();
            assert_eq!(p.rec.runs.lock().unwrap()[0].1.caller, detached, "exactly the stated kind");
        })
        .await
        .expect("time limit");
    }

    /// The forwarded process's caller is the statement while the primary's
    /// record holds it, an unknown caller otherwise, and never the daemon's
    /// own process tree; the command's own environment only restricts.
    #[tokio::test]
    async fn the_forwarded_caller_kind_in_the_process() {
        tokio::time::timeout(Duration::from_secs(60), async {
            use crate::caller::Role;
            use crate::proc_tree::{NucleusSession, Origin, SESSION_FORWARDED};
            let p = pair().await;
            // A running request with a known token, through the route's
            // record: a runner that checks the caller in the middle.
            struct Probe(Mutex<Vec<crate::caller::Caller>>);
            #[async_trait::async_trait]
            impl Runner for Probe {
                async fn run(&self, ws: &Path, _job: &Job, st: &RunStatement) -> anyhow::Result<Outcome> {
                    let origin = |s: Option<String>| {
                        Origin::Nucleus(NucleusSession {
                            pid: 1,
                            kind: SESSION_FORWARDED.into(),
                            agent: None,
                            scope: None,
                            worker: None,
                            session_id: None,
                            automation: None,
                            node: None,
                            forwarded: s,
                        })
                    };
                    let good = serde_json::to_string(st).unwrap();
                    let mut forged = st.clone();
                    forged.token = "0".repeat(32);
                    let mut out = vec![crate::caller::caller_for(ws, &origin(Some(good)), None).await];
                    out.push(crate::caller::caller_for(ws, &origin(Some(serde_json::to_string(&forged).unwrap())), None).await);
                    out.push(crate::caller::caller_for(ws, &origin(None), None).await);
                    self.0.lock().unwrap().extend(out);
                    Ok(Outcome { code: 0, stdout: String::new(), stderr: String::new(), cut: false })
                }
            }
            let dir = tempfile::tempdir().unwrap();
            let signer = Arc::new(Signer::from_pkcs8(&Signer::generate().unwrap()).unwrap());
            let (state, _host) = test_node_cfg(dir.path(), p.primary.path(), &signer, 2, false, |_| {});
            let probe = Arc::new(Probe(Mutex::new(vec![])));
            let addr = start(state.with_forward_runner(probe.clone())).await;
            let c = client(addr, signer, "homelab.example-tailnet.ts.net", "mac");
            let session = ForwardedCaller { in_session: true, inbound_hop: 1, ..operator("mac") };
            forward::send(&request(ID, session), "homelab", &[c], LIMIT).await.unwrap();
            let seen = probe.0.lock().unwrap().clone();
            assert_eq!(seen[0].role, Role::Operator);
            assert!(seen[0].in_session && seen[0].inbound_hop == 1 && !seen[0].is_human_terminal(), "the stated scope, not more");
            assert_eq!(seen[0].forwarded_from.as_deref(), Some("mac"));
            assert!(matches!(seen[1].role, Role::Unknown(_)), "a forged token: {:?}", seen[1].role);
            assert!(matches!(seen[2].role, Role::Unknown(_)), "no statement: {:?}", seen[2].role);
        })
        .await
        .expect("time limit");
    }

    /// A node that is not the primary refuses and names the primary its
    /// answer names; the worker retries there once (here: not a peer, the
    /// named error). A worker that saw a newer term than the primary's is
    /// refused too (the primary changed between the worker's answer and
    /// the request). Without a permit (the answer expired): refused.
    #[tokio::test]
    async fn the_primary_changed_between_the_answer_and_the_request() {
        tokio::time::timeout(Duration::from_secs(60), async {
            let p = pair().await;
            let mut newer = request(ID, operator("mac"));
            newer.term = 4;
            match forward::send(&newer, "homelab", std::slice::from_ref(&p.c), LIMIT).await.unwrap_err() {
                ForwardError::NotPrimary { asked, why } => {
                    assert_eq!(asked, "homelab");
                    assert!(why.contains("primary=- : the worker has seen term 4"), "{why}");
                }
                e => panic!("{e}"),
            }
            answer_now(p.primary.path(), &p.k, "homelab", Some("node-c"), 4);
            let mut r = request(ID, operator("mac"));
            r.term = 4;
            match forward::send(&r, "homelab", std::slice::from_ref(&p.c), LIMIT).await.unwrap_err() {
                ForwardError::NotAPeer(n) => assert_eq!(n, "node-c", "retried at the named primary"),
                e => panic!("{e}"),
            }
            assert!(p.rec.runs.lock().unwrap().is_empty(), "nothing ran");
        })
        .await
        .expect("time limit");
    }

    /// An unreachable primary: the named error after one resend with the
    /// same id; nothing is queued (no record on the worker).
    #[tokio::test]
    async fn an_unreachable_primary_is_a_named_error() {
        tokio::time::timeout(Duration::from_secs(60), async {
            let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            let addr = listener.local_addr().unwrap();
            drop(listener);
            let signer = Arc::new(Signer::from_pkcs8(&Signer::generate().unwrap()).unwrap());
            let c = client(addr, signer, "homelab.example-tailnet.ts.net", "mac");
            let e = forward::send(&request(ID, operator("mac")), "homelab", &[c], Duration::from_secs(2)).await.unwrap_err();
            assert!(matches!(e, ForwardError::Unreachable { .. }), "{e}");
            assert!(e.to_string().starts_with("forward-unreachable: the primary homelab cannot be reached"), "{e}");
            assert!(e.to_string().contains("nothing was queued"));
        })
        .await
        .expect("time limit");
    }

    /// F-I (takeover acceptance preparation): a request that fails before
    /// it is sent (here: the signer broker's socket is missing, so nothing
    /// is signed) never reached the primary: the named "not sent" error,
    /// which says the command did not run and may be repeated; never
    /// "outcome unknown".
    #[tokio::test]
    async fn a_request_that_was_never_sent_is_not_an_unknown_outcome() {
        tokio::time::timeout(Duration::from_secs(60), async {
            use crate::node::identity::{Fixed, PeerIdentity};
            let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            let addr = listener.local_addr().unwrap();
            let mut ids = Fixed::default();
            ids.peers.insert(addr.ip(), PeerIdentity { node: "homelab.example-tailnet.ts.net".into(), stable_id: String::new(), host: "homelab".into(), login: Some(crate::node::server::tests::OPERATOR_LOGIN.into()), tags: vec![] });
            let missing = tempfile::tempdir().unwrap();
            let broker = crate::node::signer::Broker { socket: missing.path().join("no-signer.sock"), require_other_uid: false, workspace: None };
            let c = crate::node::client::NodeClient::new(std::path::PathBuf::from("/nonexistent-ws"), crate::node::client::tests::test_peer(addr), "mac".into(), Arc::new(broker), Arc::new(ids))
                .unwrap()
                .allow_any_address();
            let e = forward::send(&request(ID, operator("mac")), "homelab", &[c], Duration::from_secs(2)).await.unwrap_err();
            assert!(matches!(e, ForwardError::NotSent { .. }), "{e}");
            let text = e.to_string();
            assert!(text.starts_with("forward-not-sent: the request to the primary homelab was not sent"), "{text}");
            assert!(text.contains("the command did not run") && text.contains("may be repeated") && !text.contains("received it"), "{text}");
            drop(listener);
        })
        .await
        .expect("time limit");
    }

    /// `[swarm]` off on the node asked: refused, nothing runs; on a worker
    /// with `[swarm]` off every command runs as usual.
    #[tokio::test]
    async fn with_the_swarm_off_nothing_is_forwarded() {
        tokio::time::timeout(Duration::from_secs(60), async {
            let p = pair().await;
            let toml = std::fs::read_to_string(p.primary.path().join("nucleus.toml")).unwrap().replace("enabled = true", "enabled = false");
            std::fs::write(p.primary.path().join("nucleus.toml"), toml).unwrap();
            match forward::send(&request(ID, operator("mac")), "homelab", std::slice::from_ref(&p.c), LIMIT).await.unwrap_err() {
                ForwardError::PrimaryRefused { why, .. } => assert!(why.starts_with("swarm-off"), "{why}"),
                e => panic!("{e}"),
            }
            assert!(p.rec.runs.lock().unwrap().is_empty());
            let w = ws_of("mac", false, "");
            let tree = || Some(crate::cmd::tasks::command_tree());
            for args in [vec!["start", "--title", "x", "--brief", "y"], vec!["sweep"], vec!["list"]] {
                let args: Vec<String> = args.into_iter().map(String::from).collect();
                assert!(matches!(forward::decide(w.path(), "tasks", &args, tree()).await.unwrap(), forward::Start::Run));
            }
        })
        .await
        .expect("time limit");
    }

    /// On a worker: a non-listed command path is refused by name; the
    /// arguments that name this machine's files or folders, a chat role and
    /// a session setting a reminder condition are not forwarded.
    #[tokio::test]
    async fn what_a_worker_refuses_before_sending() {
        tokio::time::timeout(Duration::from_secs(60), async {
            let (k, _) = key();
            let w = ws_of("mac", true, &k.public_key_b64());
            answer_now(w.path(), &k, "mac", Some("homelab"), 3);
            let tasks = || Some(crate::cmd::tasks::command_tree());
            let a = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
            // Refused subcommands, by name.
            let e = forward::decide(w.path(), "tasks", &a(&["run", "x"]), tasks()).await.unwrap_err();
            assert!(e.to_string().contains("`tasks run` does not run on a worker: internal"), "{e}");
            // A reading one: the replica line names the primary.
            match forward::decide(w.path(), "tasks", &a(&["status", "x"]), tasks()).await.unwrap() {
                forward::Start::Replica(l) => assert!(l.contains("replica of the primary homelab: no clone of it has completed yet"), "{l}"),
                o => panic!("{o:?}"),
            }
            // Help and parse errors: the command prints them itself.
            assert!(matches!(forward::decide(w.path(), "tasks", &a(&["--help"]), tasks()).await.unwrap(), forward::Start::Run));
            // The argument checks, with the family's parser.
            let parse = |args: &[&str]| forward::parse(crate::cmd::tasks::command_tree(), "tasks", &a(args)).unwrap();
            let op = operator("mac");
            let e = forward::check(forward::Command::TasksStart, &parse(&["start", "--title", "t", "--brief-file", "/x"]), &op).unwrap_err();
            assert!(e.contains("--brief-file names a file of this machine"), "{e}");
            let e = forward::check(forward::Command::TasksStart, &parse(&["start", "--title", "t", "--brief", "b", "--workspace-root", "/x"]), &op).unwrap_err();
            assert!(e.contains("--workspace-root"), "{e}");
            let e = forward::check(forward::Command::TasksStart, &parse(&["--workspace-root", "/x", "start", "--title", "t", "--brief", "b"]), &op).unwrap_err();
            assert!(e.contains("option before the subcommand") || e.contains("--workspace-root"), "{e}");
            assert_eq!(forward::check(forward::Command::TasksStart, &parse(&["start", "--title", "t", "--brief", "-"]), &op), Ok(true));
            assert_eq!(forward::check(forward::Command::TasksStart, &parse(&["start", "--title", "t", "--brief", "b"]), &op), Ok(false));
            let e = forward::check(forward::Command::TasksCancel, &parse(&["start", "--title", "t", "--brief", "b"]), &op).unwrap_err();
            assert!(e.contains("is not `tasks cancel`"), "{e}");
            let chat = ForwardedCaller { role: StatedRole::UnscopedChat, ..operator("mac") };
            assert!(forward::check(forward::Command::TasksCancel, &parse(&["cancel", "x"]), &chat).is_err());
            let skills = |args: &[&str]| forward::parse(crate::cmd::skills::command_tree(), "skills", &a(args)).unwrap();
            let e = forward::check(forward::Command::SkillsEdit, &skills(&["suggestions", "edit", "3", "--file", "/tmp/x"]), &op).unwrap_err();
            assert!(e.contains("--file names a file of this machine"), "{e}");
            assert_eq!(forward::check(forward::Command::SkillsEdit, &skills(&["suggestions", "edit", "3", "--file", "-"]), &op), Ok(true));
        })
        .await
        .expect("time limit");
    }

    /// A primary with a given runner.
    async fn pair_with(rec: Arc<Recorder>) -> Pair {
        let (k, _) = key();
        let primary = ws_of("homelab", true, &k.public_key_b64());
        answer_now(primary.path(), &k, "homelab", Some("homelab"), 3);
        let dir = tempfile::tempdir().unwrap();
        let signer = Arc::new(Signer::from_pkcs8(&Signer::generate().unwrap()).unwrap());
        let (state, _host) = test_node_cfg(dir.path(), primary.path(), &signer, 2, false, |_| {});
        let addr = start(state.with_forward_runner(rec.clone())).await;
        let c = client(addr, signer, "homelab.example-tailnet.ts.net", "mac");
        Pair { primary, _dir: dir, k, rec, c }
    }

    /// Review L7: a resend while the first run lasts answers "in-progress"
    /// and does not run the command again (the mutation "a running id runs
    /// again" fails this test).
    #[tokio::test]
    async fn a_resend_while_the_first_run_lasts_does_not_run_again() {
        tokio::time::timeout(Duration::from_secs(60), async {
            let hold = Arc::new(tokio::sync::Notify::new());
            let p = pair_with(Arc::new(Recorder { hold: Some(hold.clone()), ..Default::default() })).await;
            let c1 = p.c.clone();
            let first = tokio::spawn(async move { c1.forward(&request(ID, operator("mac")), LIMIT).await });
            while p.rec.runs.lock().unwrap().is_empty() {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            match forward::send(&request(ID, operator("mac")), "homelab", std::slice::from_ref(&p.c), LIMIT).await.unwrap_err() {
                ForwardError::InProgress(n) => assert_eq!(n, "homelab"),
                e => panic!("{e}"),
            }
            hold.notify_one();
            first.await.unwrap().unwrap();
            assert_eq!(p.rec.runs.lock().unwrap().len(), 1, "run once");
        })
        .await
        .expect("time limit");
    }

    /// Review F6: the caller's connection closes during the run; the run
    /// completes and stores its outcome beside the effect; the resend gets
    /// that outcome without a second run.
    #[tokio::test]
    async fn a_closed_connection_keeps_the_run_and_its_outcome() {
        tokio::time::timeout(Duration::from_secs(60), async {
            let p = pair_with(Arc::new(Recorder { slow: Some(Duration::from_secs(2)), ..Default::default() })).await;
            assert!(p.c.forward(&request(ID, operator("mac")), Duration::from_millis(500)).await.is_err(), "the caller gives up");
            tokio::time::sleep(Duration::from_secs(3)).await;
            let a = p.c.forward(&request(ID, operator("mac")), LIMIT).await.unwrap();
            assert!(a.repeated, "the stored outcome");
            assert_eq!(a.outcome.stdout, "ran reminders cancel 7\n");
            assert_eq!(p.rec.runs.lock().unwrap().len(), 1, "run once");
        })
        .await
        .expect("time limit");
    }

    /// Review F1: the old primary ran the request (its effect and id are in
    /// its reminders.db); the new primary received that file by the clone
    /// and answers the resend from the row, without running it.
    #[tokio::test]
    async fn the_new_primary_answers_from_the_cloned_row() {
        tokio::time::timeout(Duration::from_secs(60), async {
            let old = tempfile::tempdir().unwrap();
            std::fs::create_dir_all(old.path().join("memory")).unwrap();
            effect(old.path(), ID, "reminders-cancel").await;
            let p = pair().await;
            std::fs::copy(old.path().join("memory/reminders.db"), p.primary.path().join("memory/reminders.db")).unwrap();
            let a = forward::send(&request(ID, operator("mac")), "homelab", std::slice::from_ref(&p.c), LIMIT).await.unwrap();
            assert!(a.repeated);
            assert!(a.outcome.stderr.contains("ran this request earlier"), "{:?}", a.outcome);
            assert!(p.rec.runs.lock().unwrap().is_empty(), "not run again");
            // A write that is rolled back leaves no row.
            use sqlx::{ConnectOptions, Connection};
            use std::str::FromStr;
            let mut c = sqlx::sqlite::SqliteConnectOptions::from_str(&format!("sqlite://{}", old.path().join("memory/reminders.db").display())).unwrap().connect().await.unwrap();
            let other = "ffffffffffffffffffffffffffffffff";
            forward::record_writes(&mut c, other, "reminders-add").await.unwrap();
            sqlx::query("BEGIN").execute(&mut c).await.unwrap();
            sqlx::query("INSERT INTO effect VALUES ('x')").execute(&mut c).await.unwrap();
            sqlx::query("ROLLBACK").execute(&mut c).await.unwrap();
            c.close().await.unwrap();
            assert!(forward::recorded(old.path(), other).await.is_none(), "no record without the effect");
        })
        .await
        .expect("time limit");
    }

    /// A second daemon, `node-c`, primary in term 4 under the same decider
    /// key, and the worker's client of it.
    async fn node_c(k: &SigningKey) -> (tempfile::TempDir, tempfile::TempDir, Arc<Recorder>, crate::node::client::NodeClient) {
        let ws = ws_of("node-c", true, &k.public_key_b64());
        answer_now(ws.path(), k, "node-c", Some("node-c"), 4);
        let dir = tempfile::tempdir().unwrap();
        let signer = Arc::new(Signer::from_pkcs8(&Signer::generate().unwrap()).unwrap());
        let (state, _host) = test_node_cfg(dir.path(), ws.path(), &signer, 2, false, |c| c.name = "node-c".into());
        let rec = Arc::new(Recorder::default());
        let addr = start(state.with_forward_runner(rec.clone())).await;
        let c = crate::node::client::tests::client_named(addr, signer, "node-c.example-tailnet.ts.net", "mac");
        (ws, dir, rec, c)
    }

    /// Fix round of S6, N1 (the review's timeline): `homelab` runs the
    /// request and writes its effect; the worker's answer is lost; the
    /// decider names `node-c`, which has no copy of the row; the worker
    /// resends to `homelab`, which answers "not primary, primary=node-c".
    /// The worker does not move the request: the named "outcome unknown"
    /// error with the request id and the list command; `node-c` runs
    /// nothing.
    #[tokio::test]
    async fn a_lost_answer_never_moves_the_request() {
        tokio::time::timeout(Duration::from_secs(90), async {
            let after = Arc::new(tokio::sync::Notify::new());
            let p = pair_with(Arc::new(Recorder { after: Some(after.clone()), ..Default::default() })).await;
            let (_cws, _cdir, crec, cc) = node_c(&p.k).await;
            let clients = vec![p.c.clone(), cc];
            let worker = {
                let clients = clients.clone();
                // limit 0: the call waits 15 s for the answer, then resends.
                tokio::spawn(async move { forward::send(&request(ID, operator("mac")), "homelab", &clients, Duration::ZERO).await })
            };
            while p.rec.runs.lock().unwrap().is_empty() || forward::recorded(p.primary.path(), ID).await.is_none() {
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
            // The effect is committed; the decider names node-c.
            answer_now(p.primary.path(), &p.k, "homelab", Some("node-c"), 4);
            // The run ends after the worker gave up on the first answer.
            tokio::time::sleep(Duration::from_millis(15_300)).await;
            after.notify_one();
            match worker.await.unwrap().unwrap_err() {
                ForwardError::OutcomeUnknown { asked, id, list, .. } => {
                    assert_eq!((asked.as_str(), id.as_str(), list), ("homelab", ID, "nucleus reminders list"));
                }
                e => panic!("{e}"),
            }
            assert_eq!(p.rec.runs.lock().unwrap().len(), 1);
            assert!(crec.runs.lock().unwrap().is_empty(), "node-c runs nothing");
        })
        .await
        .expect("time limit");
    }

    /// N1: a first send refused before any effect (the node answers "not
    /// primary" to the first send itself) still moves once, and the request
    /// runs once on the named primary; the error text of an unknown outcome
    /// names the request and the list command.
    #[tokio::test]
    async fn a_first_send_refusal_still_moves_once() {
        tokio::time::timeout(Duration::from_secs(60), async {
            let p = pair().await;
            answer_now(p.primary.path(), &p.k, "homelab", Some("node-c"), 4);
            let (_cws, _cdir, crec, cc) = node_c(&p.k).await;
            let mut r = request(ID, operator("mac"));
            r.term = 4;
            let a = forward::send(&r, "homelab", &[p.c.clone(), cc], LIMIT).await.unwrap();
            assert_eq!(a.primary, "node-c");
            assert!(p.rec.runs.lock().unwrap().is_empty());
            assert_eq!(crec.runs.lock().unwrap().len(), 1, "run once on node-c");
            let text = ForwardError::OutcomeUnknown { asked: "homelab".into(), id: ID.into(), list: "nucleus reminders list", why: "x".into() }.to_string();
            assert!(text.starts_with("forward-outcome-unknown:") && text.contains(ID) && text.contains("`nucleus reminders list` on the new primary"), "{text}");
        })
        .await
        .expect("time limit");
    }

    /// Every forwarded command names a list command of its own family that
    /// runs on the replica.
    #[test]
    fn every_forwarded_command_names_a_local_list_command() {
        for e in forward::TABLE {
            if let forward::Class::Forward(c) = e.class {
                let words: Vec<&str> = c.list_command().split_whitespace().skip(1)
                    .take_while(|word| !word.starts_with("--")).collect();
                assert_eq!(words[0], e.family, "{c:?}");
                assert!(forward::TABLE.iter().any(|x| x.family == words[0] && x.path == &words[1..] && x.class == forward::Class::Local), "{c:?}: {words:?}");
            }
        }
    }

    /// Review F3: the default act maximum fits a 60 s answer; a maximum that
    /// can never get a permit is refused at load.
    #[test]
    fn the_act_maximum_fits_an_answer() {
        let t = crate::config::SwarmConfig::default().timing().unwrap();
        assert!(t.act_max + t.send_margin < Duration::from_secs(60), "a forwarded command gets a permit from a 60 s answer");
        let cfg: crate::config::SwarmConfig = toml::from_str("act_max = \"60s\"\ndecider_key = \"x\"").unwrap();
        let e = cfg.validate().unwrap_err();
        assert!(format!("{e:#}").contains("act_max"), "{e:#}");
    }

    /// Review F7: the operator's terminal and sessions and detached
    /// processes forward; a session Nucleus started on a worker does not.
    #[test]
    fn who_forwards_from_a_worker() {
        assert!(forward::not_forwarded_role(&StatedRole::Operator).is_none());
        assert!(forward::not_forwarded_role(&StatedRole::Detached).is_none());
        assert!(forward::not_forwarded_role(&StatedRole::Worker { task_id: None }).unwrap().contains("Rule 13"));
        assert!(forward::not_forwarded_role(&StatedRole::Session { kind: "agent".into() }).is_some());
        assert!(forward::not_forwarded_role(&StatedRole::UnscopedChat).is_some());
    }

    /// Review L1: the broker signs a forward only when the statement is what
    /// the requesting process's tree shows.
    #[test]
    fn the_statement_must_match_the_process_tree() {
        use crate::proc_tree::Origin;
        let op = operator("mac");
        let session = ForwardedCaller { in_session: true, ..operator("mac") };
        let detached = ForwardedCaller { role: StatedRole::Detached, ..operator("mac") };
        assert!(forward::statement_matches_origin(&Origin::Terminal, &op).is_ok());
        assert!(forward::statement_matches_origin(&Origin::Terminal, &session).is_err());
        assert!(forward::statement_matches_origin(&Origin::OperatorSession { session_id: None }, &session).is_ok());
        assert!(forward::statement_matches_origin(&Origin::OperatorSession { session_id: None }, &op).is_err(), "a session may not state the terminal");
        assert!(forward::statement_matches_origin(&Origin::Detached, &detached).is_ok());
        assert!(forward::statement_matches_origin(&Origin::Detached, &op).is_err(), "a detached process may not state the operator");
        assert!(forward::statement_matches_origin(&Origin::Unknown("x".into()), &op).is_err());
    }

    #[test]
    fn inspected_forward_callers_cannot_hide_restrictions() {
        let terminal = operator("node-a");
        let session = ForwardedCaller { in_session: true, ..terminal.clone() };
        let reacting = ForwardedCaller { inbound_hop: 2, ..session.clone() };
        assert!(forward::statement_matches_caller(Some(&terminal), &terminal).is_ok());
        assert!(forward::statement_matches_caller(Some(&terminal), &session).is_ok());
        assert!(forward::statement_matches_caller(Some(&session), &terminal).is_err());
        assert!(forward::statement_matches_caller(Some(&session), &session).is_ok());
        assert!(forward::statement_matches_caller(Some(&reacting), &session).is_err());
        assert!(forward::statement_matches_caller(Some(&reacting), &reacting).is_ok());
        assert!(forward::statement_matches_caller(None, &terminal).is_err());
        assert!(forward::statement_matches_caller(None, &session).is_err());
        for role in [StatedRole::UnscopedChat, StatedRole::Worker { task_id: None }, StatedRole::Session { kind: "agent".into() }] {
            let restricted = ForwardedCaller { role, ..session.clone() };
            assert!(forward::statement_matches_caller(Some(&restricted), &session).is_err());
            assert!(forward::statement_matches_caller(Some(&restricted), &restricted).is_err());
        }
        let detached = ForwardedCaller { role: StatedRole::Detached, ..session.clone() };
        assert!(forward::statement_matches_caller(Some(&detached), &detached).is_ok());
        assert!(forward::statement_matches_caller(Some(&detached), &terminal).is_err());
    }

    /// Every subcommand of the core families is in the table (the
    /// reminders family is checked in the nucleus crate, which has its
    /// parser), every table entry exists, and each forwarded command has
    /// one entry.
    #[test]
    fn every_core_subcommand_is_forwarded_local_or_refused() {
        let trees = [
            ("tasks", crate::cmd::tasks::command_tree()),
            ("work", crate::cmd::work::command_tree()),
            ("intake", crate::cmd::intake::command_tree()),
            ("skills", crate::cmd::skills::command_tree()),
            ("agents", crate::cmd::agents::command_tree()),
            ("events", crate::cmd::events::command_tree()),
            ("services", crate::cmd::services::command_tree()),
            ("models", crate::cmd::models::command_tree()),
        ];
        for (family, tree) in trees {
            let leaves = forward::leaves(&tree);
            let missing: Vec<String> = leaves.iter().filter(|p| forward::entry(family, p).is_none()).map(|p| format!("`{family} {}`", p.join(" "))).collect();
            assert!(missing.is_empty(), "neither forwarded, local nor refused on a worker: {}", missing.join(", "));
            for e in forward::TABLE.iter().filter(|e| e.family == family) {
                let p: Vec<String> = e.path.iter().map(|s| s.to_string()).collect();
                assert!(leaves.contains(&p), "the table names `{family} {}`, which does not exist", p.join(" "));
            }
        }
        let mut seen = std::collections::HashSet::new();
        for e in forward::TABLE {
            if let forward::Class::Forward(c) = e.class {
                assert!(seen.insert(c), "{c:?} twice");
            }
        }
    }
}

// ── packages S4 and S5, fix round ──────────────────────────────────────────

mod fix_round {
    use super::*;
    use crate::swarm::receive::{check, Refusal as R};
    use crate::swarm::state;

    fn stored(f: &Fx, primary: Option<&str>, term: u64, named: Option<u64>) -> StoredAnswer {
        StoredAnswer {
            format: role::ANSWER_FORMAT,
            answer: wire::seal(&f.k, &answer("node-a", primary, term, term, InstanceKind::Test)),
            sent_at_boot_ms: f.clock.now().as_millis() as u64,
            boot_id: f.clock.boot_id().unwrap(),
            sent_at_wall: f.clock.wall_ms(),
            received_at_wall: f.clock.wall_ms(),
            highest_term: term,
            named_term: named,
            named_since_boot_ms: None,
        }
    }

    fn writes(f: &Fx) -> state::Writes {
        serde_json::from_slice(&std::fs::read(f.ws.path().join(state::WRITES_FILE)).unwrap()).unwrap()
    }

    /// H1, the review's timeline: P (node-a) is primary in term 3 and
    /// writes its copy; the decider names node-b in term 4; P stores that
    /// answer and is returning in the same locked step; node-b's clone is
    /// refused for every shared database; the status says so. Only the
    /// test-instance discard clears it (refused on a live instance).
    #[tokio::test]
    async fn h1_the_review_timeline() {
        tokio::time::timeout(Duration::from_secs(30), async {
            let f = fx();
            let ws = f.ws.path();
            state::store_answer(ws, &f.local, &stored(&f, Some("node-a"), 3, Some(3))).unwrap();
            assert!(writes(&f).writable);
            // P writes rows that only P has.
            let pool = crate::db::open(&ws.join("memory/tasks.db")).await.unwrap();
            sqlx::query("CREATE TABLE t (x INTEGER)").execute(&pool).await.unwrap();
            sqlx::query("INSERT INTO t VALUES (1)").execute(&pool).await.unwrap();
            pool.close().await;
            assert_eq!(state::wrote(ws).unwrap().terms, vec![3], "the durable mark of term 3");
            // The decider names node-b in term 4; P stores it.
            state::store_answer(ws, &f.local, &stored(&f, Some("node-b"), 4, Some(3))).unwrap();
            let r = state::returning(ws).unwrap().expect("returning");
            assert_eq!((r.since_term, r.primary.as_deref(), r.wrote_terms.clone()), (4, Some("node-b"), vec![3]));
            assert!(!writes(&f).writable && writes(&f).returning);
            for db in crate::swarm::shared::shared_names() {
                assert_eq!(check(ws, &f.local, &f.clock, db, "node-b", 4), Err(R::Returning), "{db}");
            }
            assert!(crate::cmd::swarm::status_text(ws, &f.clock).contains("returning: local changes not yet compared"));
            // A later answer keeps it.
            state::store_answer(ws, &f.local, &stored(&f, Some("node-b"), 5, Some(3))).unwrap();
            assert_eq!(check(ws, &f.local, &f.clock, "tasks.db", "node-b", 5), Err(R::Returning));
            // A live instance may not discard it.
            let live = Local { instance: InstanceKind::Live, ..f.local.clone() };
            let e = state::discard_local(ws, &live).unwrap_err();
            assert!(format!("{e:#}").contains("discard-refused"), "{e:#}");
            assert!(state::returning(ws).unwrap().is_some());
            // A test instance may; the uncertain mark of the discarded return
            // goes with it (it made the next return uncertain).
            std::fs::write(ws.join(super::super::changes::UNCERTAIN_FILE), "true").unwrap();
            state::discard_local(ws, &f.local).unwrap();
            assert!(state::returning(ws).unwrap().is_none() && state::wrote(ws).unwrap().terms.is_empty());
            assert!(!ws.join(super::super::changes::UNCERTAIN_FILE).exists(), "the uncertain mark is cleared");
            assert_eq!(check(ws, &f.local, &f.clock, "tasks.db", "node-b", 5), Ok("tasks.db"));
        })
        .await
        .expect("time limit");
    }

    /// H1: a node that was never primary is not returning.
    #[tokio::test]
    async fn h1_a_node_never_primary_is_not_returning() {
        let f = fx();
        let ws = f.ws.path();
        state::store_answer(ws, &f.local, &stored(&f, Some("node-b"), 2, None)).unwrap();
        // Its opens are read-only and record no mark.
        std::fs::create_dir_all(ws.join("memory")).unwrap();
        {
            use sqlx::{ConnectOptions, Connection};
            use std::str::FromStr;
            let c = sqlx::sqlite::SqliteConnectOptions::from_str(&format!("sqlite://{}", ws.join("memory/tasks.db").display())).unwrap().create_if_missing(true).connect().await.unwrap();
            c.close().await.unwrap();
        }
        crate::db::open(&ws.join("memory/tasks.db")).await.unwrap().close().await;
        assert!(state::wrote(ws).unwrap().terms.is_empty());
        state::store_answer(ws, &f.local, &stored(&f, Some("node-b"), 3, None)).unwrap();
        assert!(state::returning(ws).unwrap().is_none());
        assert_eq!(check(ws, &f.local, &f.clock, "tasks.db", "node-b", 3), Ok("tasks.db"));
    }

    struct StopAt(state::Step);
    impl state::Stops for StopAt {
        fn at(&self, step: state::Step) -> anyhow::Result<()> {
            if step == self.0 {
                return Err(anyhow::Error::new(state::Crash(step)));
            }
            Ok(())
        }
    }

    /// H1: a crash between the mark and the answer. The mark is recorded
    /// at the write open, before any write; a stop after the returning
    /// state and before the answer leaves the node refusing clones (the
    /// returning state first, never the answer alone); the next store
    /// completes and keeps it.
    #[tokio::test]
    async fn h1_a_crash_between_the_mark_and_the_answer() {
        let f = fx();
        let ws = f.ws.path();
        state::store_answer(ws, &f.local, &stored(&f, Some("node-a"), 3, Some(3))).unwrap();
        state::admit_write(ws).unwrap();
        assert_eq!(state::wrote(ws).unwrap().terms, vec![3]);
        let next = stored(&f, Some("node-b"), 4, Some(3));
        let e = state::store_answer_with(ws, &f.local, &next, &StopAt(state::Step::ReturningStored)).unwrap_err();
        assert!(state::is_crash(&e));
        assert!(state::returning(ws).unwrap().is_some(), "the state first");
        assert_eq!(role::load(ws).unwrap().unwrap().highest_term, 3, "the answer not yet");
        assert!(check(ws, &f.local, &f.clock, "tasks.db", "node-b", 4).is_err());
        // A stop after the answer, before the role file: the next store
        // writes it.
        let e = state::store_answer_with(ws, &f.local, &next, &StopAt(state::Step::AnswerStored)).unwrap_err();
        assert!(state::is_crash(&e));
        assert_eq!(check(ws, &f.local, &f.clock, "tasks.db", "node-b", 4), Err(R::Returning));
        state::store_answer(ws, &f.local, &next).unwrap();
        assert!(!writes(&f).writable && writes(&f).returning);
        assert_eq!(check(ws, &f.local, &f.clock, "tasks.db", "node-b", 4), Err(R::Returning));
    }

    /// H4 (the Rust side): a connection a process holds across the role
    /// change keeps writing until it is returned to its pool (the write
    /// window is the holder's own time); the next hand-out is query-only.
    #[tokio::test]
    async fn h4_a_held_connection_writes_until_it_is_returned() {
        tokio::time::timeout(Duration::from_secs(30), async {
            let f = fx();
            let ws = f.ws.path();
            state::store_answer(ws, &f.local, &stored(&f, Some("node-a"), 3, Some(3))).unwrap();
            let pool = crate::db::open(&ws.join("memory/tasks.db")).await.unwrap();
            sqlx::query("CREATE TABLE t (x INTEGER)").execute(&pool).await.unwrap();
            let mut held = pool.acquire().await.unwrap();
            state::store_answer(ws, &f.local, &stored(&f, Some("node-b"), 4, Some(3))).unwrap();
            sqlx::query("INSERT INTO t VALUES (1)").execute(&mut *held).await.unwrap();
            drop(held);
            let e = sqlx::query("INSERT INTO t VALUES (2)").execute(&pool).await.unwrap_err();
            assert!(e.to_string().contains("readonly"), "{e}");
            pool.close().await;
        })
        .await
        .expect("time limit");
    }

    /// Fix round of S4b, F5: a pool opened as primary in term 3 and used
    /// again after a promotion in term 5 records the mark of term 5 at its
    /// hand-out; at the next demotion the node is returning.
    #[tokio::test]
    async fn f5_a_pool_reused_across_terms_records_each_term() {
        tokio::time::timeout(Duration::from_secs(30), async {
            let f = fx();
            let ws = f.ws.path();
            state::store_answer(ws, &f.local, &stored(&f, Some("node-a"), 3, Some(3))).unwrap();
            let pool = crate::db::open(&ws.join("memory/tasks.db")).await.unwrap();
            sqlx::query("CREATE TABLE t (x INTEGER)").execute(&pool).await.unwrap();
            assert_eq!(state::wrote(ws).unwrap().terms, vec![3]);
            state::store_answer(ws, &f.local, &stored(&f, Some("node-a"), 5, Some(5))).unwrap();
            sqlx::query("INSERT INTO t VALUES (1)").execute(&pool).await.unwrap();
            assert_eq!(state::wrote(ws).unwrap().terms, vec![3, 5], "the term-5 write is marked");
            pool.close().await;
            state::store_answer(ws, &f.local, &stored(&f, Some("node-b"), 6, Some(5))).unwrap();
            assert_eq!(state::returning(ws).unwrap().unwrap().wrote_terms, vec![3, 5]);
        })
        .await
        .expect("time limit");
    }

    /// Review L5: with `[swarm]` off, settings that cannot be parsed leave
    /// every database writable; with the switch on they refuse.
    #[test]
    fn l5_unparsable_settings_with_the_swarm_off() {
        assert!(role::swarm_switch_on("[swarm\nenabled = true\n"), "a broken header that names the table counts as on");
        assert!(!role::swarm_switch_on("[swarm]\nenabled = false\n[x]\nenabled = true\n"));
        assert!(role::swarm_switch_on("[swarm]\n# c\nenabled = true # on\n"));
        assert!(role::swarm_switch_on("[swarm]\nenabled=tru\n"), "a value that is not false counts as on");
        let d = tempfile::tempdir().unwrap();
        std::fs::write(d.path().join("nucleus.toml"), "[nodes]\nname = \"x\"\nbroken = [\n").unwrap();
        assert!(role::shared_writes(d.path()).is_ok());
        let d = tempfile::tempdir().unwrap();
        std::fs::write(d.path().join("nucleus.toml"), "[swarm]\nenabled = true\nbroken = [\n").unwrap();
        assert!(role::shared_writes(d.path()).is_err());
    }

    /// Review section C: a worker whose replica lacks a migration the binary
    /// has opens it read-only and skips the step (it writes nothing).
    #[tokio::test]
    async fn c_the_migration_skip_on_a_worker() {
        use crate::migrate::{Migration, Schema, Step};
        const ONE: Migration = Migration { version: 1, name: "one", step: Step::Sql("CREATE TABLE one (x INTEGER)") };
        const TWO: Migration = Migration { version: 2, name: "two", step: Step::Sql("CREATE TABLE two (x INTEGER)") };
        const OLD: Schema = Schema { db: "memory/tasks.db", migrations: &[ONE] };
        const NEW: Schema = Schema { db: "memory/tasks.db", migrations: &[ONE, TWO] };
        let f = fx();
        let ws = f.ws.path();
        state::store_answer(ws, &f.local, &stored(&f, Some("node-a"), 3, Some(3))).unwrap();
        let pool = crate::db::open(&ws.join("memory/tasks.db")).await.unwrap();
        crate::migrate::migrate(&pool, &OLD).await.unwrap();
        pool.close().await;
        // Now a worker: the newer binary's migration is skipped.
        store_named(ws, &f.k, &answer("node-a", Some("node-b"), 4, 4, InstanceKind::Test), &f.clock, 4, Some(3));
        let pool = crate::db::open(&ws.join("memory/tasks.db")).await.unwrap();
        crate::migrate::migrate(&pool, &NEW).await.unwrap();
        let two: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM sqlite_master WHERE name = 'two'").fetch_one(&pool).await.unwrap();
        assert_eq!(two, 0, "nothing written on the replica");
        pool.close().await;
    }
}

// ── package S6: the role gate of the control jobs ──────────────────────────

mod s6 {
    use super::*;

    fn ws_named(enabled: bool, k: &SigningKey) -> tempfile::TempDir {
        let d = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(d.path().join("memory")).unwrap();
        std::fs::write(
            d.path().join("nucleus.toml"),
            format!("[swarm]\nenabled = {enabled}\ndecider_key = \"{}\"\ninternet_probe = \"127.0.0.1:9\"\n[nodes]\nname = \"node-w\"\n", k.public_key_b64()),
        )
        .unwrap();
        d
    }

    fn answer_now(ws: &Path, k: &SigningKey, primary: Option<&str>, term: u64) {
        let clock = swarm_proto::clock::SystemClock;
        let mut a = answer("node-w", primary, term, term, InstanceKind::Live);
        a.validity_ms = 120_000;
        role::store(
            ws,
            &StoredAnswer {
                format: role::ANSWER_FORMAT,
                answer: wire::seal(k, &a),
                sent_at_boot_ms: clock.now().as_millis() as u64,
                boot_id: clock.boot_id().unwrap(),
                sent_at_wall: clock.wall_ms(),
                received_at_wall: clock.wall_ms(),
                highest_term: term,
                named_since_boot_ms: None,
                named_term: None,
            },
        )
        .unwrap();
    }

    fn a(v: &[&str]) -> Vec<String> {
        v.iter().map(|s| s.to_string()).collect()
    }

    /// Review L6: the control jobs, as a fixed list here (every job that
    /// sends, acts outward or writes the primary's stores): a job whose
    /// class is flipped in `tools/jobs.toml` and regenerated fails this test.
    #[test]
    fn the_control_jobs_are_these() {
        let want: &[&[&str]] = &[
            &["distiller"],
            &["gmail-metabolism"],
            &["models", "check"],
            &["news-fetcher"],
            &["reminders", "due"],
            &["services", "check"],
            &["skill-gap-learner", "learn"],
            &["vault-check", "--scheduled"],
            &["work", "tick"],
        ];
        assert_eq!(crate::swarm::control_jobs::CONTROL_JOB_COMMANDS, want);
    }

    /// The generated list's commands match by their words; other commands
    /// and other subcommands of the same families do not.
    #[test]
    fn the_control_commands_are_matched_by_their_words() {
        assert_eq!(role::control_job_command("reminders", &a(&["due"])), Some(&["reminders", "due"][..]));
        assert_eq!(role::control_job_command("vault-check", &a(&["--scheduled"])), Some(&["vault-check", "--scheduled"][..]));
        assert_eq!(role::control_job_command("distiller", &[]), Some(&["distiller"][..]));
        assert_eq!(role::control_job_command("reminders", &a(&["list"])), None);
        assert_eq!(role::control_job_command("vault-check", &[]), None, "the operator's own vault check is not the job's");
        assert_eq!(role::control_job_command("swarm", &a(&["report"])), None, "an every-node job");
        assert!(super::super::control_jobs::CONTROL_JOB_COMMANDS.contains(&&["work", "tick"][..]));
    }

    /// With `[swarm]` off the gate is inert; on a worker it gives the line;
    /// on the primary (a control permit) the command runs.
    #[test]
    fn the_gate_is_inert_with_the_swarm_off_and_refuses_on_a_worker() {
        let (k, _) = key();
        let off = ws_named(false, &k);
        answer_now(off.path(), &k, Some("node-p"), 3);
        assert_eq!(role::control_job_gate(off.path(), "reminders", &a(&["due"])), None);
        let w = ws_named(true, &k);
        answer_now(w.path(), &k, Some("node-p"), 3);
        let line = role::control_job_gate(w.path(), "reminders", &a(&["due"])).unwrap();
        assert!(line.starts_with("worker: not run (reminders due): the decider names node-p"), "{line}");
        assert_eq!(role::control_job_gate(w.path(), "reminders", &a(&["list"])), None, "not a control job's command");
        answer_now(w.path(), &k, Some("node-w"), 4);
        assert_eq!(role::control_job_gate(w.path(), "reminders", &a(&["due"])), None, "the primary runs it");
        // No answer at all: no permit.
        let none = ws_named(true, &k);
        assert!(role::control_job_gate(none.path(), "work", &a(&["tick"])).is_some());
    }
}

/// The join of S3 with S6 (review of S6, finding N2): until the takeover
/// half is complete in this build, `[swarm] enabled = true` is refused at
/// load on a live instance and accepted on a test instance.
#[test]
fn the_swarm_is_refused_on_a_live_instance_until_the_takeover_half_is_complete() {
    assert!(!crate::config::SWARM_TAKEOVER_COMPLETE);
    crate::config::INTERLOCK_IN_TESTS.with(|c| c.set(true));
    let d = tempfile::tempdir().unwrap();
    std::fs::write(d.path().join("nucleus.toml"), "[swarm]\nenabled = true\n[nodes]\nname = \"node-a\"\n").unwrap();
    let e = crate::config::load_swarm(d.path()).unwrap_err().to_string();
    assert!(e.contains("refused on a live instance"), "{e}");
    std::fs::write(d.path().join("nucleus.toml"), "[swarm]\nenabled = true\n[nodes]\nname = \"node-a\"\n[instance]\ntest = true\n").unwrap();
    assert!(crate::config::load_swarm(d.path()).unwrap().0.enabled);
    std::fs::write(d.path().join("nucleus.toml"), "[swarm]\nenabled = false\n").unwrap();
    assert!(crate::config::load_swarm(d.path()).is_ok(), "off: no refusal");
}

#[tokio::test]
async fn f7_a_broken_notice_input_never_stops_the_report_round() {
    let f=fx();let d=fake(&f);
    std::fs::create_dir_all(f.ws.path().join("memory/swarm")).unwrap();
    std::fs::write(f.ws.path().join(super::ANSWER_FILE),"broken").unwrap();
    std::fs::write(f.ws.path().join("memory/swarm/operator-alerts.json"),"broken").unwrap();
    let result=reporter(&f,&d).round(true).await.unwrap();
    assert!(matches!(result,Round::Stored{..}));
    assert!(role::load(f.ws.path()).unwrap().is_some(),"the new answer repairs the old answer");
}

#[tokio::test]
async fn f7_an_approvals_read_error_is_unknown_and_does_not_stop_the_report() {
    let f=fx();let d=fake(&f);
    std::fs::create_dir_all(f.ws.path().join("memory")).unwrap();
    crate::approvals::epoch::current(f.ws.path()).unwrap();
    std::fs::write(f.ws.path().join(crate::approvals::APPROVALS_DB_PATH),"broken sqlite").unwrap();
    assert!(matches!(reporter(&f,&d).round(true).await.unwrap(),Round::Stored{..}));
    let status=super::notices::local_status(f.ws.path(),&f.local,&wire::NodeState{working:true,may_be_primary:true,why:vec![],copy:None}).await.unwrap();
    assert!(status.approval_count_error);
    assert!(super::notices::input_error_count("approvals-count")>0);
}

#[test]
fn f1_decider_outage_recurrences_keep_the_key_until_the_clear_hold() {
    let f=fx();f.primary();assert!(super::outage::on_report_failed(f.ws.path(),&f.local,&f.clock));
    let first=super::outage::load(f.ws.path()).notice_started_wall;
    super::outage::on_report_ok_with(f.ws.path(),&f.clock);f.clock.advance(30*S);f.primary();
    assert!(super::outage::on_report_failed(f.ws.path(),&f.local,&f.clock));
    assert_eq!(super::outage::load(f.ws.path()).notice_started_wall,first);
    super::outage::on_report_ok_with(f.ws.path(),&f.clock);
    for _ in 0..360 {f.clock.advance(10*S);super::outage::on_report_ok_with(f.ws.path(),&f.clock);}
    f.primary();
    assert!(super::outage::on_report_failed(f.ws.path(),&f.local,&f.clock));
    assert_ne!(super::outage::load(f.ws.path()).notice_started_wall,first);
}


#[test]
fn a_real_child_binds_the_gate_to_its_executable_at_startup() {
    const MODE: &str = "NUCLEUS_TEST_GATE_INSTALLED_CHILD";
    const TEST: &str = "swarm::tests::a_real_child_binds_the_gate_to_its_executable_at_startup";
    if let Ok(mode) = std::env::var(MODE) {
        gate::bind_process();
        let other = std::env::current_dir().unwrap();
        match mode.as_str() {
            "on" => assert!(matches!(gate::permit(&other, &act(1)),
                Err(Refusal::NamesOther { .. })), "the executable lives on the worker"),
            "off" => {
                let exe = std::env::current_exe().unwrap();
                std::fs::remove_file(exe).unwrap();
                assert_eq!(gate::permit(&other, &act(1)).unwrap().deadline(), None);
            }
            "scratch-off" => assert_eq!(gate::permit_for(&act(1)).unwrap().deadline(), None),
            _ => panic!("unexpected test mode"),
        }
        return;
    }
    use super::test_support::{ws, Gate};
    let off = ws(Gate::Off);
    std::fs::remove_file(off.path().join("nucleus.toml")).unwrap();
    let on = ws(Gate::NotPrimary);
    let scratch = ws(Gate::Off);
    let executable = std::env::current_exe().unwrap();
    for (mode, installed, unrelated) in [
        ("on", on.path(), off.path()), ("off", off.path(), on.path()),
        ("scratch-off", scratch.path(), scratch.path()),
    ] {
        let exe = installed.join(if mode == "scratch-off" { "scratch/nucleus" } else { "target/debug/nucleus" });
        std::fs::create_dir_all(exe.parent().unwrap()).unwrap();
        if std::fs::hard_link(&executable, &exe).is_err() {
            std::fs::copy(&executable, &exe).unwrap();
        }
        let output = std::process::Command::new(exe)
            .args(["--exact", TEST, "--test-threads=1"])
            .env(MODE, mode)
            .env("NUCLEUS_WORKSPACE_ROOT", unrelated)
            .current_dir(unrelated)
            .output().unwrap();
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(output.status.success() && stdout.contains("test result: ok. 1 passed"), "{mode}: {stdout}");
    }
}

#[tokio::test]
async fn mac_power_needs_positive_recent_resume_and_handles_probe_faults() {
    use report::{Power, Resume, mac_power, probe_power};
    let mut resume = Resume::default();
    let sec = std::time::Duration::from_secs;
    assert!(!resume.recent(sec(100), sec(100)));
    assert!(resume.recent(sec(200), sec(101)));
    assert_eq!(mac_power("Current System Capabilities are: CPU Network", true), Power::Dark);
    assert_eq!(mac_power("Current System Capabilities are: CPU Graphics", true), Power::Awake);
    assert!(!resume.recent(sec(230), sec(131)));
    assert_eq!(mac_power("Current System Capabilities are: CPU Network", false), Power::Awake);
    assert_eq!(probe_power(tokio::process::Command::new("/no-such-power-probe"), sec(1), true).await, Power::Unknown);
    let mut slow = tokio::process::Command::new("sleep");
    slow.arg("5");
    assert_eq!(probe_power(slow, std::time::Duration::from_millis(10), true).await, Power::Unknown);
}
