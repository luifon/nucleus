//! The safety property of the takeover half as a property (package S2b,
//! ADR-049 plan §6): for random schedules of reports, decider outages,
//! promise requests, restarts, reboots (a lost clock base), sleeps and
//! message delays, no two nodes ever hold permits whose intervals overlap in
//! real time.
//!
//! The real code runs: the decider (`nucleus_decider::server::Decider`, its
//! rule and its state file), each node's reporter round, stored answer,
//! promise code, outage rounds and permit (`gate::permit_with`), each node on
//! its own workspace and its own fake sleep-counting clock. Real time is the
//! simulation's; each clock runs at its own rate within 1 ± 0.1 % (A1).
//!
//! Package S3 adds sends: each node sends with an ordinary permit (the act's
//! maximum up to `[swarm] act_max`) and sometimes a long act (up to 280 s)
//! through the long path: its refusal asks the next report for a long
//! answer, the decider gives it only to the primary and holds for it, and a
//! granted long act runs its whole maximum in real time while its permit is
//! dropped at once (the next answers are normal again). The property covers
//! every send.
//!
//! Seeded and reproducible: a failing schedule prints its seed. The normal
//! run checks [`DEFAULT_SCHEDULES`] schedules of [`STEPS`] simulated
//! seconds; `NUCLEUS_S2B_SCHEDULES=<n>` runs more, `NUCLEUS_S2B_SEED=<s>`
//! runs one schedule.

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
const RHO: f64 = 0.001;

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

/// The decider as a node reaches it: up or not for this node, with delays.
struct ToDecider {
    decider: Arc<Mutex<Arc<nucleus_decider::server::Decider>>>,
    up: bool,
    clocks: Arc<Clocks>,
    delay: (Duration, Duration),
}

#[async_trait::async_trait]
impl Transport for ToDecider {
    async fn send(&self, report: &Signed) -> Result<Signed, String> {
        self.clocks.advance(self.delay.0);
        if !self.up {
            return Err("decider-unreachable".into());
        }
        let d = self.decider.lock().unwrap().clone();
        let r = d.report(report).map_err(|r| format!("decider-refused-{}", r.word()));
        self.clocks.advance(self.delay.1);
        r
    }
}

struct SimNode {
    n: Node,
    asleep_until: Option<Duration>,
    link_up: bool,
    phase: u64,
}

/// Promise requests to the peers, with delays; a sleeping peer does not
/// answer.
struct ToPeers<'a> {
    nodes: &'a [SimNode],
    clocks: Arc<Clocks>,
    decider_up: bool,
    delay: Duration,
}

#[async_trait::async_trait]
impl PeerTransport for ToPeers<'_> {
    async fn ask(&self, peer: &str, request: &Signed) -> Result<Signed, String> {
        self.clocks.advance(self.delay);
        let real = self.clocks.real();
        let p = self.nodes.iter().find(|x| x.n.name == peer).ok_or("unknown")?;
        if p.asleep_until.is_some_and(|u| real < u) {
            return Err("no answer".into());
        }
        let reach = self.decider_up && p.link_up;
        let r = super::promise::answer_request(p.n.ws.path(), &p.n.local(), &p.n.clock, &p.n.key(), request, || async move { reach })
            .await
            .map_err(|e| format!("{e:#}"));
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

/// What one schedule exercised.
#[derive(Default)]
struct Stats {
    permits: usize,
    /// Permits held while the decider was down for the holding node.
    outage_permits: usize,
    /// Different nodes that held a permit.
    holders: std::collections::BTreeSet<usize>,
    /// Ordinary sends and granted long acts (package S3).
    sends: usize,
    long_acts: usize,
}

/// One schedule. Returns the overlapping pair when the property fails.
async fn schedule(seed: u64) -> Result<Stats, String> {
    let mut rng = Rng(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1);
    let dir = tempfile::tempdir().unwrap();
    let kd_der = SigningKey::generate().unwrap();
    let kd = SigningKey::from_pkcs8(&kd_der).unwrap();
    let rate = |rng: &mut Rng| 1.0 + RHO * ((rng.next() % 2001) as f64 / 1000.0 - 1.0);
    let wall0 = 1_800_000_000_000;
    let names = ["node-a", "node-b", "node-c"];
    let mut nodes: Vec<SimNode> = names
        .iter()
        .map(|n| SimNode { n: node(n, &kd.public_key_b64(), true, true, FakeClock::new(Duration::from_secs(1000), wall0)), asleep_until: None, link_up: true, phase: 0 })
        .collect();
    for (i, n) in nodes.iter_mut().enumerate() {
        n.phase = rng.range(0, 4) + i as u64;
    }
    let decider_clock = FakeClock::new(Duration::from_secs(5000), wall0);
    let mut all = vec![(decider_clock.clone(), rate(&mut rng))];
    for n in &nodes {
        all.push((n.n.clock.clone(), rate(&mut rng)));
    }
    let clocks = Arc::new(Clocks { real: Mutex::new(Duration::ZERO), clocks: all });
    let text = format!(
        "instance = \"test\"\nstate_file = \"{}\"\nkey_file = \"{}\"\norder = [\"node-a\", \"node-b\", \"node-c\"]\nmax_reports_per_minute = 600\n{}",
        dir.path().join("state.json").display(),
        dir.path().join("k").display(),
        nodes.iter().map(|n| format!("[[node]]\nname = \"{}\"\npublic_key = \"{}\"\n", n.n.name, n.n.key().public_key_b64())).collect::<String>()
    );
    let cfg = nucleus_decider::config::Config::parse(&text).unwrap();
    nucleus_decider::state::init(&cfg.state_file, &cfg.list, 0, wall0).unwrap();
    let new_decider = || Arc::new(nucleus_decider::server::Decider::new(cfg.clone(), SigningKey::from_pkcs8(&kd_der).unwrap(), Arc::new(decider_clock.clone())));
    let decider = Arc::new(Mutex::new(new_decider()));
    let mut decider_up = true;
    // (node, real start, real end)
    let mut intervals: Vec<(usize, Duration, Duration)> = Vec::new();
    let mut boots = 1u64;
    let mut stats = Stats::default();
    for step in 0..STEPS {
        let real = clocks.real();
        // Events.
        if rng.chance(0.004) {
            decider_up = !decider_up;
        }
        if rng.chance(0.001) {
            *decider.lock().unwrap() = new_decider(); // a decider restart
        }
        for i in 0..nodes.len() {
            if rng.chance(0.003) {
                nodes[i].link_up = !nodes[i].link_up;
            }
            if rng.chance(0.001) {
                nodes[i].asleep_until = Some(real + Duration::from_secs(rng.range(10, 300)));
            }
            if rng.chance(0.0005) {
                boots += 1;
                let down = Duration::from_secs(rng.range(20, 120));
                nodes[i].n.clock.reboot(&format!("boot-{boots}"), Duration::from_secs(rng.range(1, 30)), down);
                nodes[i].asleep_until = Some(real + down);
            }
            // A process restart: the reporter keeps nothing in memory that a
            // decision reads (S2-02), so a new reporter per round is one.
        }
        // Reports and outage rounds.
        for i in 0..nodes.len() {
            let real = clocks.real();
            if nodes[i].asleep_until.is_some_and(|u| real < u) || (step + nodes[i].phase) % 5 != 0 {
                continue;
            }
            write_beats(&nodes[i].n);
            let t = ToDecider {
                decider: decider.clone(),
                up: decider_up && nodes[i].link_up,
                clocks: clocks.clone(),
                delay: (Duration::from_millis(rng.range(0, 1500)), Duration::from_millis(rng.range(0, 1500))),
            };
            let local = nodes[i].n.local();
            let key = nodes[i].n.key();
            let mut r = Reporter { ws: nodes[i].n.ws.path().to_path_buf(), local: local.clone(), key, clock: &nodes[i].n.clock, transport: &t };
            let round = r.round(true).await.map_err(|e| format!("seed {seed}: round: {e:#}"))?;
            match round {
                Round::Stored { .. } => outage::on_report_ok(nodes[i].n.ws.path()),
                Round::Failed(_) => {
                    if outage::on_report_failed(nodes[i].n.ws.path(), &local, &nodes[i].n.clock) {
                        let peers = ToPeers { nodes: &nodes, clocks: clocks.clone(), decider_up, delay: Duration::from_millis(rng.range(0, 800)) };
                        outage::round(nodes[i].n.ws.path(), &local, &nodes[i].n.clock, &nodes[i].n.key(), &peers).await.map_err(|e| format!("seed {seed}: outage round: {e:#}"))?;
                    }
                }
            }
        }
        // Permits.
        for (i, sn) in nodes.iter().enumerate() {
            let real = clocks.real();
            if sn.asleep_until.is_some_and(|u| real < u) || !rng.chance(0.5) {
                continue;
            }
            // Package S3: a send of up to act_max, or now and then a long act
            // through the long path (its key stays the same until granted).
            let long = rng.chance(0.05);
            let d = if long { Duration::from_secs(rng.range(41, 280)) } else { Duration::from_secs(rng.range(0, 40)) };
            let action = Action { kind: if long { ActionKind::GitNetwork } else { ActionKind::WhatsAppSend }, max: d };
            let granted = if long {
                gate::permit_long_with(sn.n.ws.path(), &sn.n.local(), &sn.n.clock, &action, &format!("sim-long-{i}")).is_ok()
            } else {
                gate::permit_with(sn.n.ws.path(), &sn.n.local(), &sn.n.clock, &action).is_ok()
            };
            if granted {
                if long {
                    stats.long_acts += 1;
                } else {
                    stats.sends += 1;
                }
                // The action runs for d on the node's clock: at most
                // d / (1 - rho) real time.
                let end = real + Duration::from_secs_f64(d.as_secs_f64() / (1.0 - RHO));
                intervals.push((i, real, end));
                stats.permits += 1;
                stats.holders.insert(i);
                if !(decider_up && sn.link_up) {
                    stats.outage_permits += 1;
                }
            }
        }
        clocks.advance(Duration::from_secs(1));
    }
    // The property.
    intervals.sort_by_key(|x| x.1);
    let mut last_end: [Option<Duration>; 3] = [None; 3];
    for &(i, start, end) in &intervals {
        for (j, e) in last_end.iter().enumerate() {
            if j != i && e.is_some_and(|e| e > start) {
                return Err(format!(
                    "seed {seed}: {} held a permit at real {:?} while {}'s permit ran to {:?}",
                    names[i],
                    start,
                    names[j],
                    e.unwrap()
                ));
            }
        }
        last_end[i] = Some(last_end[i].map_or(end, |x| x.max(end)));
    }
    Ok(stats)
}

#[tokio::test(flavor = "multi_thread")]
async fn no_two_nodes_ever_hold_overlapping_permits() {
    let one: Option<u64> = std::env::var("NUCLEUS_S2B_SEED").ok().and_then(|s| s.parse().ok());
    let n: u64 = std::env::var("NUCLEUS_S2B_SCHEDULES").ok().and_then(|s| s.parse().ok()).unwrap_or(DEFAULT_SCHEDULES);
    let seeds: Vec<u64> = match one {
        Some(s) => vec![s],
        None => (1..=n).collect(),
    };
    let limit = Duration::from_secs(60 + 30 * seeds.len() as u64);
    tokio::time::timeout(limit, async {
        let (mut permits, mut outage, mut takeovers, mut sends, mut long_acts) = (0, 0, 0, 0, 0);
        for seed in seeds.iter().copied() {
            match schedule(seed).await {
                Ok(st) => {
                    permits += st.permits;
                    outage += st.outage_permits;
                    takeovers += usize::from(st.holders.len() > 1);
                    sends += st.sends;
                    long_acts += st.long_acts;
                }
                Err(e) => panic!("{e}"),
            }
        }
        eprintln!(
            "S2B-PROPERTY {} schedules of {STEPS} s: {permits} permits ({sends} sends, {long_acts} long acts), {outage} while the decider was unreachable, {takeovers} schedules with more than one holder; no overlap",
            seeds.len()
        );
        assert!(permits > 0 && outage > 0, "the schedules exercised permits and the outage path");
        assert!(sends > 0 && (seeds.len() < 3 || long_acts > 0), "the schedules exercised sends and long acts");
    })
    .await
    .expect("time limit");
}
