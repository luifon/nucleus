//! The safety property of the takeover half as a property (package S2b,
//! ADR-049 plan §6): for schedules of reports, decider outages, promise
//! requests, restarts, reboots (a lost clock base), sleeps and message
//! delays, no two nodes ever hold permits whose intervals overlap in real
//! time. Package S3 adds sends: ordinary permits (up to `[swarm] act_max`)
//! and long acts (up to 280 s) through the long path, whose permits are
//! dropped at once, so the decider's hold must cover the long validity it
//! gave.
//!
//! The real code runs: the decider (`nucleus_decider::server::Decider`, its
//! rule and its state file), each node's reporter round, stored answer,
//! promise code, outage rounds and permit (`gate::permit_with`), each node on
//! its own workspace and its own fake sleep-counting clock. Real time is the
//! simulation's; each clock runs at its own rate within 1 ± 0.1 % (A1).
//!
//! The S2b fix round extends the model (review S2b-09 and the coordinator's
//! list). The random generator now reaches:
//! - long message delays: a promise request that reaches its peer long after
//!   it was sent (up to two promise lengths later), and a report whose reply
//!   is lost after the decider processed it;
//! - replayed responses: a peer's earlier promise reply and the decider's
//!   earlier answer sent back again;
//! - values at the edges: half of the schedules run one node's clock at
//!   exactly 1 + ρ and another's at exactly 1 − ρ (drift at its maximum in
//!   both directions at once), and the directed generator below puts permit
//!   ends, promise ends and the decider's hold within milliseconds of each
//!   other;
//! - a network partition between two awake nodes that each keep their other
//!   connections (promise requests between them fail; their decider links
//!   stay as they are);
//! - a process restart that loses in-memory state while the stored files
//!   remain: a new reporter and a new outage round per step (nothing a
//!   decision reads is kept in memory), and decider restarts;
//! - list changes combined with lost answers: a fourth node is added to the
//!   decider's list at a random time (the decider restarts with the new
//!   list), while answers are lost.
//!
//! The directed generator ([`directed`]) builds schedules around each
//! boundary (the end of a permit, the end of a promise, the decider's hold)
//! with offsets of a few milliseconds on both sides, for two and for three
//! nodes, at both drift extremes, and checks the same property.
//!
//! Seeded and reproducible: a failing schedule prints its seed. The normal
//! run checks [`DEFAULT_SCHEDULES`] schedules of [`STEPS`] simulated
//! seconds; `NUCLEUS_S2B_SCHEDULES=<n>` runs more, `NUCLEUS_S2B_SEED=<s>`
//! runs one schedule.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use swarm_proto::clock::{Clock, FakeClock};
use swarm_proto::keys::SigningKey;
use swarm_proto::wire::Signed;

use super::gate::{self, Action, ActionKind};
use super::outage::{self, PeerTransport};
use super::report::{Reporter, Round, Transport};
use super::s2b_tests::{node, Node};

/// Schedules in the normal test run.
pub const DEFAULT_SCHEDULES: u64 = 6;
/// Simulated seconds per schedule.
pub const STEPS: u64 = 1500;
/// The largest clock-rate difference from real time (A1).
const RHO: f64 = swarm_proto::wire::RHO;
const NAMES: [&str; 4] = ["node-a", "node-b", "node-c", "node-d"];

struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
    fn chance(&mut self, p: f64) -> bool {
        (self.next() % 1_000_000) as f64 / 1_000_000.0 < p
    }
    fn range(&mut self, lo: u64, hi: u64) -> u64 {
        lo + self.next() % (hi - lo + 1)
    }
}

/// Every clock of the simulation and its rate: real time passes for all.
struct Clocks {
    real: Mutex<Duration>,
    clocks: Vec<(FakeClock, f64)>,
}

impl Clocks {
    fn advance(&self, d: Duration) {
        *self.real.lock().unwrap() += d;
        for (c, rate) in &self.clocks {
            c.advance(Duration::from_secs_f64(d.as_secs_f64() * rate));
        }
    }
    fn real(&self) -> Duration {
        *self.real.lock().unwrap()
    }
}

/// The decider as a node reaches it, with delays, a lost reply (the decider
/// processed the report) or the node's earlier answer sent back again.
struct ToDecider {
    decider: Arc<Mutex<Arc<nucleus_decider::server::Decider>>>,
    up: bool,
    clocks: Arc<Clocks>,
    delay: (Duration, Duration),
    lose_reply: bool,
    replay: Option<Signed>,
    last: Arc<Mutex<Option<Signed>>>,
}

#[async_trait::async_trait]
impl Transport for ToDecider {
    async fn send(&self, report: &Signed) -> Result<Signed, String> {
        self.clocks.advance(self.delay.0);
        if !self.up {
            return Err("decider-unreachable".into());
        }
        if let Some(old) = &self.replay {
            return Ok(old.clone());
        }
        let d = self.decider.lock().unwrap().clone();
        let r = d.report(report).map_err(|r| format!("decider-refused-{}", r.word()));
        self.clocks.advance(self.delay.1);
        if let Ok(a) = &r {
            *self.last.lock().unwrap() = Some(a.clone());
        }
        if self.lose_reply {
            return Err("decider-unreachable".into());
        }
        r
    }
}

struct SimNode {
    n: Node,
    asleep_until: Option<Duration>,
    link_up: bool,
    phase: u64,
    last_answer: Arc<Mutex<Option<Signed>>>,
}

/// A promise request delivered long after it was sent (its reply is lost).
struct Delayed {
    at: Duration,
    peer: usize,
    request: Signed,
}

/// Promise requests to the peers: delays, a sleeping or partitioned peer
/// gives no answer, a replay sends a peer's earlier reply back, a long
/// delay delivers the request later (its reply never arrives).
struct ToPeers<'a> {
    nodes: &'a [SimNode],
    from: usize,
    clocks: Arc<Clocks>,
    decider_up: bool,
    delay: Duration,
    partitions: &'a HashSet<(usize, usize)>,
    replay: HashSet<usize>,
    late: HashMap<usize, Duration>,
    last: &'a Mutex<HashMap<(usize, usize), Signed>>,
    delayed: &'a Mutex<Vec<Delayed>>,
}

#[async_trait::async_trait]
impl PeerTransport for ToPeers<'_> {
    async fn ask(&self, peer: &str, request: &Signed) -> Result<Signed, String> {
        self.clocks.advance(self.delay);
        let real = self.clocks.real();
        let j = self.nodes.iter().position(|x| x.n.name == peer).ok_or("unknown")?;
        if self.partitions.contains(&(self.from.min(j), self.from.max(j))) {
            return Err("partitioned".into());
        }
        if let Some(d) = self.late.get(&j) {
            self.delayed.lock().unwrap().push(Delayed { at: real + *d, peer: j, request: request.clone() });
            return Err("no answer in time".into());
        }
        if self.replay.contains(&j) {
            if let Some(old) = self.last.lock().unwrap().get(&(self.from, j)).cloned() {
                return Ok(old);
            }
        }
        let p = &self.nodes[j];
        if p.asleep_until.is_some_and(|u| real < u) {
            return Err("no answer".into());
        }
        let reach = self.decider_up && p.link_up;
        let r = super::promise::answer_request(p.n.ws.path(), &p.n.local(), &p.n.clock, &p.n.key(), request, || async move { reach })
            .await
            .map_err(|e| format!("{e:#}"));
        if let Ok(s) = &r {
            self.last.lock().unwrap().insert((self.from, j), s.clone());
        }
        self.clocks.advance(self.delay);
        r
    }
}

fn write_beats(n: &Node) {
    let dir = n.ws.path().join(super::BEATS_DIR);
    std::fs::create_dir_all(&dir).unwrap();
    for b in ["generations", "reminders-tick", "work-tick", "whatsapp"] {
        std::fs::write(dir.join(b), n.clock.wall_ms().to_string()).unwrap();
    }
}

/// What a schedule exercised.
#[derive(Default, Clone)]
struct Stats {
    permits: usize,
    /// Permits held while the decider was down for the holding node.
    outage_permits: usize,
    /// Different nodes that held a permit.
    holders: std::collections::BTreeSet<usize>,
    /// Ordinary sends and granted long acts (package S3).
    sends: usize,
    long_acts: usize,
    lost_replies: usize,
    replays: usize,
    late_requests: usize,
    partitions: usize,
    list_changes: usize,
    extreme_drift: bool,
}

/// One simulation: the decider, the nodes, the clocks, the recorded
/// permit intervals.
struct Sim {
    seed: u64,
    dir: tempfile::TempDir,
    kd_der: Vec<u8>,
    decider_clock: FakeClock,
    cfg: nucleus_decider::config::Config,
    decider: Arc<Mutex<Arc<nucleus_decider::server::Decider>>>,
    nodes: Vec<SimNode>,
    clocks: Arc<Clocks>,
    decider_up: bool,
    partitions: HashSet<(usize, usize)>,
    last_replies: Mutex<HashMap<(usize, usize), Signed>>,
    delayed: Mutex<Vec<Delayed>>,
    intervals: Vec<(usize, Duration, Duration)>,
    stats: Stats,
}

impl Sim {
    /// `count` nodes (the first `listed` in the decider's list); `rates`:
    /// the decider's clock rate first, then each node's.
    fn new(seed: u64, count: usize, listed: usize, rates: &[f64]) -> Sim {
        let dir = tempfile::tempdir().unwrap();
        let kd_der = SigningKey::generate().unwrap();
        let kd = SigningKey::from_pkcs8(&kd_der).unwrap();
        let wall0 = 1_800_000_000_000;
        let nodes: Vec<SimNode> = NAMES[..count]
            .iter()
            .enumerate()
            .map(|(i, n)| SimNode {
                n: node(n, &kd.public_key_b64(), true, true, FakeClock::new(Duration::from_secs(1000), wall0)),
                asleep_until: None,
                link_up: true,
                phase: i as u64,
                last_answer: Arc::new(Mutex::new(None)),
            })
            .collect();
        // Rule A: every simulated node holds a confirmed copy.
        for sn in &nodes {
            super::test_support::give_copy(sn.n.ws.path());
        }
        let decider_clock = FakeClock::new(Duration::from_secs(5000), wall0);
        let mut all = vec![(decider_clock.clone(), rates[0])];
        for (i, n) in nodes.iter().enumerate() {
            all.push((n.n.clock.clone(), rates[1 + i]));
        }
        let clocks = Arc::new(Clocks { real: Mutex::new(Duration::ZERO), clocks: all });
        let cfg = Self::config(&dir, &nodes, listed);
        nucleus_decider::state::init(&cfg.state_file, &cfg.list, 0, wall0).unwrap();
        // As if this build had answered before: the stored validity and
        // grace make the start hold 62 s (an `init` state alone holds for
        // the 300 s bound).
        if let nucleus_decider::state::Load::Ok(mut st) = nucleus_decider::state::load(&cfg.state_file) {
            st.held_validity_ms = Some(60_000);
            st.held_grace_ms = Some(2_000);
            nucleus_decider::state::store(&cfg.state_file, &st).unwrap();
        }
        let d = Arc::new(nucleus_decider::server::Decider::new(cfg.clone(), SigningKey::from_pkcs8(&kd_der).unwrap(), Arc::new(decider_clock.clone())));
        Sim {
            seed,
            dir,
            kd_der,
            decider_clock,
            cfg,
            decider: Arc::new(Mutex::new(d)),
            nodes,
            clocks,
            decider_up: true,
            partitions: HashSet::new(),
            last_replies: Mutex::new(HashMap::new()),
            delayed: Mutex::new(Vec::new()),
            intervals: Vec::new(),
            stats: Stats::default(),
        }
    }

    fn config(dir: &tempfile::TempDir, nodes: &[SimNode], listed: usize) -> nucleus_decider::config::Config {
        let names: Vec<String> = nodes[..listed].iter().map(|n| format!("\"{}\"", n.n.name)).collect();
        let text = format!(
            "instance = \"test\"\nstate_file = \"{}\"\nkey_file = \"{}\"\norder = [{}]\nmax_reports_per_minute = 600\n{}",
            dir.path().join("state.json").display(),
            dir.path().join("k").display(),
            names.join(", "),
            nodes[..listed].iter().map(|n| format!("[[node]]\nname = \"{}\"\npublic_key = \"{}\"\n", n.n.name, n.n.key().public_key_b64())).collect::<String>()
        );
        nucleus_decider::config::Config::parse(&text).unwrap()
    }

    /// The decider restarts (its state file stays), with `listed` nodes in
    /// its list when given.
    fn restart_decider(&mut self, listed: Option<usize>) {
        if let Some(l) = listed {
            self.cfg = Self::config(&self.dir, &self.nodes, l);
            self.stats.list_changes += 1;
        }
        *self.decider.lock().unwrap() = Arc::new(nucleus_decider::server::Decider::new(
            self.cfg.clone(),
            SigningKey::from_pkcs8(&self.kd_der).unwrap(),
            Arc::new(self.decider_clock.clone()),
        ));
    }

    fn real(&self) -> Duration {
        self.clocks.real()
    }

    fn awake(&self, i: usize) -> bool {
        self.nodes[i].asleep_until.is_none_or(|u| self.real() >= u)
    }

    /// One report of node `i`, then its outage round when it failed.
    #[allow(clippy::too_many_arguments)]
    async fn report(&mut self, i: usize, delays: (Duration, Duration), lose: bool, replay: bool, peer_delay: Duration, peer_replay: HashSet<usize>, late: HashMap<usize, Duration>) -> Result<(), String> {
        write_beats(&self.nodes[i].n);
        let replay = if replay { self.nodes[i].last_answer.lock().unwrap().clone() } else { None };
        if replay.is_some() {
            self.stats.replays += 1;
        }
        if lose {
            self.stats.lost_replies += 1;
        }
        let t = ToDecider {
            decider: self.decider.clone(),
            up: self.decider_up && self.nodes[i].link_up,
            clocks: self.clocks.clone(),
            delay: delays,
            lose_reply: lose,
            replay,
            last: self.nodes[i].last_answer.clone(),
        };
        let local = self.nodes[i].n.local();
        let mut r = Reporter { ws: self.nodes[i].n.ws.path().to_path_buf(), local: local.clone(), key: self.nodes[i].n.key(), clock: &self.nodes[i].n.clock, transport: &t };
        let round = r.round(true).await.map_err(|e| format!("seed {}: round: {e:#}", self.seed))?;
        match round {
            Round::Stored { .. } => outage::on_report_ok(self.nodes[i].n.ws.path()),
            Round::Sleeping => {},
            Round::Failed(_) => {
                if outage::on_report_failed(self.nodes[i].n.ws.path(), &local, &self.nodes[i].n.clock) {
                    self.stats.replays += peer_replay.len();
                    self.stats.late_requests += late.len();
                    let peers = ToPeers {
                        nodes: &self.nodes,
                        from: i,
                        clocks: self.clocks.clone(),
                        decider_up: self.decider_up,
                        delay: peer_delay,
                        partitions: &self.partitions,
                        replay: peer_replay,
                        late,
                        last: &self.last_replies,
                        delayed: &self.delayed,
                    };
                    outage::round(self.nodes[i].n.ws.path(), &local, &self.nodes[i].n.clock, &self.nodes[i].n.key(), &peers)
                        .await
                        .map_err(|e| format!("seed {}: outage round: {e:#}", self.seed))?;
                }
            }
        }
        Ok(())
    }

    /// Deliver the promise requests whose long delay ended (replies lost).
    async fn deliver_late(&mut self) {
        let real = self.real();
        let due: Vec<Delayed> = {
            let mut q = self.delayed.lock().unwrap();
            let (due, keep): (Vec<_>, Vec<_>) = q.drain(..).partition(|d| d.at <= real);
            *q = keep;
            due
        };
        for d in due {
            let p = &self.nodes[d.peer];
            if p.asleep_until.is_some_and(|u| real < u) {
                continue;
            }
            let reach = self.decider_up && p.link_up;
            let _ = super::promise::answer_request(p.n.ws.path(), &p.n.local(), &p.n.clock, &p.n.key(), &d.request, || async move { reach }).await;
        }
    }

    /// Node `i` asks for a permit of `d` (a long act with `long`); a granted
    /// one is recorded as running d on the node's clock: at most d / (1 - ρ)
    /// real time.
    fn try_permit(&mut self, i: usize, d: Duration, long: bool) -> bool {
        let sn = &self.nodes[i];
        let action = Action { kind: if long { ActionKind::GitNetwork } else { ActionKind::WhatsAppSend }, max: d };
        let granted = if long {
            gate::permit_long_with(sn.n.ws.path(), &sn.n.local(), &sn.n.clock, &action, &format!("sim-long-{i}")).is_ok()
        } else {
            gate::permit_with(sn.n.ws.path(), &sn.n.local(), &sn.n.clock, &action).is_ok()
        };
        if granted {
            let real = self.real();
            let end = real + Duration::from_secs_f64(d.as_secs_f64() / (1.0 - RHO));
            let outage = !(self.decider_up && sn.link_up);
            self.intervals.push((i, real, end));
            self.stats.permits += 1;
            self.stats.holders.insert(i);
            if long {
                self.stats.long_acts += 1;
            } else {
                self.stats.sends += 1;
            }
            if outage {
                self.stats.outage_permits += 1;
            }
        }
        granted
    }

    /// The property: no two nodes' permit intervals overlap in real time.
    fn check(&mut self) -> Result<Stats, String> {
        self.intervals.sort_by_key(|x| x.1);
        let mut last_end: Vec<Option<Duration>> = vec![None; self.nodes.len()];
        for &(i, start, end) in &self.intervals {
            for (j, e) in last_end.iter().enumerate() {
                if j != i && e.is_some_and(|e| e > start) {
                    return Err(format!(
                        "seed {}: {} held a permit at real {:?} while {}'s permit ran to {:?}",
                        self.seed,
                        NAMES[i],
                        start,
                        NAMES[j],
                        e.unwrap()
                    ));
                }
            }
            last_end[i] = Some(last_end[i].map_or(end, |x| x.max(end)));
        }
        Ok(self.stats.clone())
    }
}

/// One random schedule. Returns the overlapping pair when the property
/// fails.
async fn schedule(seed: u64) -> Result<Stats, String> {
    let mut rng = Rng(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1);
    let extreme = rng.chance(0.5);
    let mut rates = Vec::new();
    for k in 0..5 {
        rates.push(if extreme {
            // Drift at its maximum in both directions at once.
            match k % 3 {
                0 => 1.0 + RHO,
                1 => 1.0 - RHO,
                _ => 1.0 + RHO * ((rng.next() % 2001) as f64 / 1000.0 - 1.0),
            }
        } else {
            1.0 + RHO * ((rng.next() % 2001) as f64 / 1000.0 - 1.0)
        });
    }
    // Four nodes; the fourth joins the decider's list at a random time.
    let mut sim = Sim::new(seed, 4, 3, &rates);
    // S2b-09r: the settings vary by schedule.
    sim.set_settings(SETTINGS[(seed % SETTINGS.len() as u64) as usize]);
    sim.stats.extreme_drift = extreme;
    for i in 0..4 {
        sim.nodes[i].phase = rng.range(0, 4) + i as u64;
    }
    let add_at = rng.range(200, 1200);
    let mut boots = 1u64;
    for step in 0..STEPS {
        let real = sim.real();
        // Events.
        if rng.chance(0.004) {
            sim.decider_up = !sim.decider_up;
        }
        if rng.chance(0.001) {
            sim.restart_decider(None);
        }
        if step == add_at {
            sim.restart_decider(Some(4));
        }
        for i in 0..4 {
            if rng.chance(0.003) {
                sim.nodes[i].link_up = !sim.nodes[i].link_up;
            }
            if rng.chance(0.001) {
                sim.nodes[i].asleep_until = Some(real + Duration::from_secs(rng.range(10, 300)));
            }
            if rng.chance(0.0005) {
                boots += 1;
                let down = Duration::from_secs(rng.range(20, 120));
                sim.nodes[i].n.clock.reboot(&format!("boot-{boots}"), Duration::from_secs(rng.range(1, 30)), down);
                sim.nodes[i].asleep_until = Some(real + down);
            }
        }
        // A partition between two awake nodes, each keeping its other links.
        if rng.chance(0.004) {
            let (a, b) = (rng.range(0, 3) as usize, rng.range(0, 3) as usize);
            if a != b {
                let k = (a.min(b), a.max(b));
                if !sim.partitions.remove(&k) {
                    sim.partitions.insert(k);
                    sim.stats.partitions += 1;
                }
            }
        }
        sim.deliver_late().await;
        // Reports and outage rounds.
        for i in 0..4 {
            if !sim.awake(i) || (step + sim.nodes[i].phase) % 5 != 0 {
                continue;
            }
            let delays = (Duration::from_millis(rng.range(0, 1500)), Duration::from_millis(rng.range(0, 1500)));
            let lose = rng.chance(0.03);
            let replay = rng.chance(0.02);
            let peer_delay = Duration::from_millis(rng.range(0, 800));
            let mut peer_replay = HashSet::new();
            let mut late = HashMap::new();
            for j in 0..4 {
                if rng.chance(0.03) {
                    peer_replay.insert(j);
                }
                if rng.chance(0.02) {
                    // Up to two promise lengths later.
                    late.insert(j, Duration::from_secs(rng.range(5, 120)));
                }
            }
            sim.report(i, delays, lose, replay, peer_delay, peer_replay, late).await?;
        }
        // Permits: a send up to act_max, or now and then a long act.
        for i in 0..4 {
            if !sim.awake(i) || !rng.chance(0.5) {
                continue;
            }
            let long = rng.chance(0.05);
            let d = if long { Duration::from_secs(rng.range(41, 280)) } else { Duration::from_secs(rng.range(0, 40)) };
            sim.try_permit(i, d, long);
        }
        sim.clocks.advance(Duration::from_secs(1));
    }
    sim.check()
}

/// S3 fix round, S2b-09r: the settings the generators vary, the extremes
/// included: the defaults (`promise_for` equal to `validity`, 60 s), the
/// shortest promise the loader accepts with these steps (20 s, act_max 5 s),
/// and a middle one with a longer promise step and grace.
const SETTINGS: [&str; 3] = [
    "",
    "promise_for = \"20s\"\nact_max = \"5s\"\ncontrol_tick_max = \"5s\"\n",
    "promise_for = \"30s\"\npromise_every = \"10s\"\npromise_grace = \"5s\"\nact_max = \"8s\"\ncontrol_tick_max = \"8s\"\n",
];

impl Sim {
    /// Every node's `[swarm]` settings get `extra` (checked by the loader).
    fn set_settings(&mut self, extra: &str) {
        for sn in &self.nodes {
            let p = sn.n.ws.path().join("nucleus.toml");
            let t = std::fs::read_to_string(&p).unwrap();
            let t = t.replacen("internet_probe = \"127.0.0.1:9\"\n", &format!("internet_probe = \"127.0.0.1:9\"\n{extra}"), 1);
            std::fs::write(&p, t).unwrap();
            let l = sn.n.local();
            l.cfg.validate().unwrap_or_else(|e| panic!("settings {extra:?}: {e}"));
        }
    }
}

/// A boundary the directed generator puts permits around.
#[derive(Debug, Clone, Copy)]
enum Boundary {
    /// The end of the primary's permit (its answer's `until`), while the
    /// next node is named after the hold.
    PermitEnd,
    /// The decider's hold: the next node's report lands at the hold ± the
    /// offset, against the old primary's last permit.
    DeciderHold,
    /// The end of a promise: the old primary continues on promises; the
    /// promising node is named when the decider returns and asks for permits
    /// around its promise's end.
    PromiseEnd,
}

/// One directed schedule: `count` nodes, `boundary`, an offset of
/// `offset_ms` (both signs) at the boundary, the primary's clock at one
/// drift extreme and the others' at the opposite one.
async fn directed(count: usize, boundary: Boundary, offset_ms: i64, fast_primary: bool, settings: &str) -> Result<Stats, String> {
    let (p, o) = if fast_primary { (1.0 + RHO, 1.0 - RHO) } else { (1.0 - RHO, 1.0 + RHO) };
    let mut rates = vec![o, p];
    rates.extend(std::iter::repeat_n(o, count - 1));
    let seed = (count as u64) * 1_000_000 + (boundary as u64) * 10_000 + (offset_ms + 100) as u64 * 10 + fast_primary as u64;
    let mut sim = Sim::new(seed, count, count, &rates);
    sim.set_settings(settings);
    sim.stats.extreme_drift = true;
    let quiet = (Duration::ZERO, Duration::ZERO);
    // Node a becomes primary; everyone reports for 70 s (the start hold).
    for s in 0..70usize {
        for i in 0..count {
            if (s + i) % 5 == 0 {
                sim.report(i, quiet, false, false, Duration::ZERO, HashSet::new(), HashMap::new()).await?;
            }
        }
        sim.clocks.advance(Duration::from_secs(1));
    }
    let offset = Duration::from_millis(offset_ms.unsigned_abs());
    let sign = offset_ms.signum();
    match boundary {
        // a loses the decider; the others keep it (they refuse promises).
        Boundary::PermitEnd | Boundary::DeciderHold => sim.nodes[0].link_up = false,
        // The decider is down for everyone: a continues on promises.
        Boundary::PromiseEnd => sim.decider_up = false,
    }
    let margin = Duration::from_secs(5);
    for s in 0..400usize {
        // S2b-09r: list changes at the boundary (three nodes): the last node
        // leaves the list as the primary loses the decider and comes back
        // as a node new in the list at the boundary's step.
        if count == 3 && s == 0 {
            sim.restart_decider(Some(2));
        }
        if count == 3 && s == 62 {
            sim.restart_decider(Some(3));
        }
        if matches!(boundary, Boundary::PromiseEnd) && s == 90 {
            // The decider returns for the others only.
            sim.decider_up = true;
            sim.nodes[0].link_up = false;
        }
        for i in 0..count {
            if (s + i) % 5 == 0 {
                sim.report(i, quiet, false, false, Duration::ZERO, HashSet::new(), HashMap::new()).await?;
            }
        }
        // a asks for the longest act its permit would cover, shifted by the
        // offset: just inside and just outside its end (the answer's
        // `until`, and on the path the committed E).
        let (until, e) = {
            let a = &sim.nodes[0];
            let now = a.n.clock.now();
            let until = super::role::load(a.n.ws.path())
                .ok()
                .flatten()
                .map(|st| (Duration::from_millis(st.sent_at_boot_ms) + Duration::from_secs(60)).saturating_sub(now));
            let e = outage::end(&outage::load(a.n.ws.path())).map(|e| e.saturating_sub(now));
            (until, e)
        };
        for left in [until, e].into_iter().flatten() {
            let base = left.saturating_sub(margin);
            let d = if sign < 0 { base.saturating_sub(offset) } else { base + offset };
            if d <= Duration::from_secs(40) {
                sim.try_permit(0, d, false);
            }
        }
        // The others ask for short permits at each step and, around the end
        // of their own promise, at offsets of milliseconds.
        for i in 1..count {
            sim.try_permit(i, Duration::ZERO, false);
            if matches!(boundary, Boundary::PromiseEnd) {
                let end = std::fs::read_to_string(sim.nodes[i].n.ws.path().join(super::PROMISE_FILE))
                    .ok()
                    .and_then(|t| serde_json::from_str::<super::promise::PromiseRecord>(&t).ok())
                    .map(|p| p.end());
                let now = sim.nodes[i].n.clock.now();
                if let Some(end) = end.filter(|e| *e > now && *e - now <= Duration::from_secs(1)) {
                    let target = if sign < 0 { end.saturating_sub(offset) } else { end + offset };
                    let real_d = Duration::from_secs_f64(target.saturating_sub(now).as_secs_f64() / rates[1 + i]);
                    sim.clocks.advance(real_d);
                    sim.try_permit(i, Duration::ZERO, false);
                }
            }
        }
        // S2b-09r: at the decider's hold each step is one second plus or
        // minus the offset (its sign kept): the next node's reports land
        // before or after the hold's actual value across the schedules.
        if matches!(boundary, Boundary::DeciderHold) && sign < 0 {
            sim.clocks.advance(Duration::from_secs(1).saturating_sub(offset));
        } else if matches!(boundary, Boundary::DeciderHold) {
            sim.clocks.advance(Duration::from_secs(1) + offset);
        } else {
            sim.clocks.advance(Duration::from_secs(1));
        }
    }
    sim.check()
}

#[tokio::test(flavor = "multi_thread")]
async fn no_two_nodes_ever_hold_overlapping_permits() {
    let one: Option<u64> = std::env::var("NUCLEUS_S2B_SEED").ok().and_then(|s| s.parse().ok());
    let n: u64 = std::env::var("NUCLEUS_S2B_SCHEDULES").ok().and_then(|s| s.parse().ok()).unwrap_or(DEFAULT_SCHEDULES);
    let seeds: Vec<u64> = match one {
        Some(s) => vec![s],
        None => (1..=n).collect(),
    };
    // The low-priority Darwin run can spend over a minute per seed on
    // durable fixture writes. Keep the same simulated time and assertions.
    let seconds_per_seed = if cfg!(target_os = "macos") { 180 } else { 60 };
    let limit = Duration::from_secs(60 + seconds_per_seed * seeds.len() as u64);
    tokio::time::timeout(limit, async {
        let mut t = Stats::default();
        let mut takeovers = 0;
        let mut extreme = 0;
        for seed in seeds.iter().copied() {
            match schedule(seed).await {
                Ok(st) => {
                    t.permits += st.permits;
                    t.outage_permits += st.outage_permits;
                    takeovers += usize::from(st.holders.len() > 1);
                    t.sends += st.sends;
                    t.long_acts += st.long_acts;
                    t.lost_replies += st.lost_replies;
                    t.replays += st.replays;
                    t.late_requests += st.late_requests;
                    t.partitions += st.partitions;
                    t.list_changes += st.list_changes;
                    extreme += usize::from(st.extreme_drift);
                }
                Err(e) => panic!("{e}"),
            }
        }
        eprintln!(
            "S2B-PROPERTY {} schedules of {STEPS} s: {} permits ({} sends, {} long acts), {} while the decider was unreachable, {takeovers} schedules with more than one holder, {extreme} at both drift extremes; {} lost replies, {} replays, {} late requests, {} partitions, {} list changes; no overlap",
            seeds.len(),
            t.permits,
            t.sends,
            t.long_acts,
            t.outage_permits,
            t.lost_replies,
            t.replays,
            t.late_requests,
            t.partitions,
            t.list_changes,
        );
        assert!(t.permits > 0 && t.outage_permits > 0, "the schedules exercised permits and the outage path");
        assert!(t.sends > 0 && (seeds.len() < 3 || t.long_acts > 0), "the schedules exercised sends and long acts");
        assert!(seeds.len() < 3 || (t.lost_replies > 0 && t.replays > 0 && t.late_requests > 0 && t.partitions > 0 && t.list_changes > 0));
    })
    .await
    .expect("time limit");
}

/// The directed generator: every boundary, two and three nodes, offsets of
/// a few milliseconds on both sides, both drift extremes.
#[tokio::test(flavor = "multi_thread")]
async fn directed_schedules_around_each_boundary_never_overlap() {
    // S2b-09r: the list changes and settings take longer per schedule.
    tokio::time::timeout(Duration::from_secs(2400), async {
        let mut cases = 0;
        let mut permits = 0;
        let mut outage = 0;
        for count in [2usize, 3] {
            for boundary in [Boundary::PermitEnd, Boundary::DeciderHold, Boundary::PromiseEnd] {
                for offset in [-5i64, -2, -1, 0, 1, 2, 5] {
                    for fast in [false, true] {
                        let settings = SETTINGS[cases % SETTINGS.len()];
                        let st = directed(count, boundary, offset, fast, settings).await.unwrap_or_else(|e| panic!("{boundary:?} {count} nodes offset {offset} ms fast {fast} settings {settings:?}: {e}"));
                        cases += 1;
                        permits += st.permits;
                        outage += st.outage_permits;
                    }
                }
            }
        }
        eprintln!("S2B-DIRECTED {cases} schedules around the permit's end, the decider's hold and the promise's end ({permits} permits, {outage} on the outage path); no overlap");
        assert_eq!(cases, 84);
        assert!(permits > 0 && outage > 0);
    })
    .await
    .expect("time limit");
}
