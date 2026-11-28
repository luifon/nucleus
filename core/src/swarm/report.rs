//! The reporter (ADR-049 §2.2, §2.3): every `[swarm] report_every` the node
//! checks itself, sends a signed report about itself to the decider, checks
//! the answer and stores it. "Each node reports only about itself": the
//! report names this node only, and nothing here reads another node's
//! state. A failed request keeps the stored answer, which expires by itself.
//!
//! The self-check (decision D-S2.1, [`self_check`]):
//! - every node: the internet (a TCP connection to `[swarm] internet_probe`
//!   within the request timeout; reaching the decider is the other half and
//!   is implicit), the disk (`disk_min_free_gb` free in the workspace), and
//!   its own jobs (the generations supervisor ran within `jobs_within`);
//! - a node whose stored answer names it, in addition: the control ticks
//!   (the reminder tick and the work tick ran within `ticks_within`) and
//!   WhatsApp (the bot's connection was up within `whatsapp_within`). Each of
//!   these two is checked only once the node has been named for that long, so
//!   a node just named is not judged by jobs that ran nowhere before.
//!
//! The decider's URL comes from `NUCLEUS_DECIDER_URL` (a public hostname of
//! the operator's setup, Rule 1). A test instance takes it only from the
//! workspace's own `.env` and reports only to a test decider (its answers
//! verify only under the test domain).

use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use swarm_proto::clock::Clock;
use swarm_proto::keys::SigningKey;
use swarm_proto::wire::{self, Answer, Check, NodeState, Reason, Report, SelfCheck, Signed};

use super::beat::{self, Beat};
use super::role::{self, Local, StoredAnswer};
use crate::config::SwarmTiming;

/// What the self-check found (the probes' results).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Observed {
    pub internet: bool,
    pub disk_free_bytes: Option<u64>,
    pub jobs_age: Option<Duration>,
    pub reminders_age: Option<Duration>,
    pub work_age: Option<Duration>,
    pub whatsapp_age: Option<Duration>,
    /// How long the stored answer has named this node (None: it does not).
    pub named_for: Option<Duration>,
}

/// The self-check and the state (D-S2.1). Pure.
pub fn self_check(o: &Observed, t: &SwarmTiming, disk_min_free_gb: u64) -> (SelfCheck, NodeState) {
    let ok = |b: bool| if b { Check::Ok } else { Check::Failed };
    let within = |age: Option<Duration>, limit: Duration| age.is_some_and(|a| a <= limit);
    let internet = ok(o.internet);
    let disk = ok(o.disk_free_bytes.is_some_and(|b| b >= disk_min_free_gb.saturating_mul(1 << 30)));
    let jobs = ok(within(o.jobs_age, t.jobs_within));
    let (ticks, whatsapp) = match o.named_for {
        None => (Check::NotChecked, Check::NotChecked),
        Some(named) => (
            if named < t.ticks_within { Check::NotChecked } else { ok(within(o.reminders_age, t.ticks_within) && within(o.work_age, t.ticks_within)) },
            if named < t.whatsapp_within { Check::NotChecked } else { ok(within(o.whatsapp_age, t.whatsapp_within)) },
        ),
    };
    let check = SelfCheck { internet, disk, jobs, ticks, whatsapp };
    let mut why = Vec::new();
    for (c, r) in [
        (internet, Reason::NoInternet),
        (disk, Reason::DiskLow),
        (jobs, Reason::JobsNotRunning),
        (ticks, Reason::TicksNotRunning),
        (whatsapp, Reason::WhatsAppDown),
    ] {
        if c == Check::Failed {
            why.push(r);
        }
    }
    // Package S10 sets may_be_primary to false while the node reconciles.
    (check, NodeState { working: why.is_empty(), may_be_primary: true, why, copy: None })
}

/// The reporter's own record (`memory/swarm/reporter.json`): the last
/// report number and the last attempt, for `swarm status`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReporterState {
    pub last_seq: u64,
    pub last_attempt_wall: Option<i64>,
    pub last_ok_wall: Option<i64>,
    /// Code-owned word of the last failure.
    pub last_error: Option<String>,
}

pub fn load_state(ws: &Path) -> ReporterState {
    std::fs::read_to_string(ws.join(super::REPORTER_FILE)).ok().and_then(|t| serde_json::from_str(&t).ok()).unwrap_or_default()
}

fn save_state(ws: &Path, s: &ReporterState) -> Result<()> {
    role::write_private(&ws.join(super::REPORTER_FILE), &serde_json::to_vec(s)?)
}

/// Where a report goes.
#[async_trait::async_trait]
pub trait Transport: Send + Sync {
    async fn send(&self, report: &Signed) -> Result<Signed, String>;
}

/// HTTPS (or, on a test instance, plain HTTP to a private address) to
/// `<url>/v1/report`.
pub struct Http {
    client: reqwest::Client,
    url: String,
    /// Review M5: where the certificate the decider's front presents on
    /// each report's connection is recorded (`decider_tls::SERVED_FILE`).
    served: Option<std::path::PathBuf>,
}

impl Http {
    pub fn new(url: &str, timeout: Duration) -> Result<Http> {
        let client = reqwest::Client::builder().timeout(timeout).redirect(reqwest::redirect::Policy::none()).no_proxy().tls_info(true).build()?;
        Ok(Http { client, url: format!("{}/v1/report", url.trim_end_matches('/')), served: None })
    }
    /// Record the served certificate of every report's connection in `ws`.
    pub fn recording_served(mut self, ws: &Path) -> Http {
        self.served = Some(ws.to_path_buf());
        self
    }
}

#[async_trait::async_trait]
impl Transport for Http {
    async fn send(&self, report: &Signed) -> Result<Signed, String> {
        let res = self.client.post(&self.url).json(report).send().await.map_err(|_| "decider-unreachable".to_string())?;
        if let (Some(ws), Some(der)) = (&self.served, super::decider_tls::peer_der(&res)) {
            super::decider_tls::record_served(ws, &der, swarm_proto::clock::wall_ms());
        }
        if !res.status().is_success() {
            return Err(format!("decider-refused-{}", res.status().as_u16()));
        }
        // An answer is small; refuse a large body.
        let bytes = res.bytes().await.map_err(|_| "decider-unreachable".to_string())?;
        if bytes.len() > 64 * 1024 {
            return Err("answer-too-large".into());
        }
        serde_json::from_slice(&bytes).map_err(|_| "answer-malformed".to_string())
    }
}

/// The decider's URL for this instance, or why there is none.
pub fn decider_url(ws: &Path, test: bool) -> Result<String> {
    const KEY: &str = "NUCLEUS_DECIDER_URL";
    let from_file = crate::instance::env_file_value(&ws.join(".env"), KEY);
    let url = if test {
        // A test instance reports only to the decider its own .env names.
        let Some(u) = from_file else { bail!("{KEY} is not set in this test instance's .env") };
        if std::env::var(KEY).ok().is_some_and(|e| e.trim() != u.trim()) {
            bail!("{KEY} in the environment differs from this test instance's .env");
        }
        u
    } else {
        std::env::var(KEY).ok().filter(|v| !v.trim().is_empty()).or(from_file).with_context(|| format!("{KEY} is not set"))?
    };
    let u = url.trim().to_string();
    if !(u.starts_with("https://") || (test && u.starts_with("http://"))) {
        bail!("{KEY} must be an https:// URL (a test instance may use http:// to a test decider)");
    }
    Ok(u)
}

/// One reporter, with its clock and transport.
pub struct Reporter<'a> {
    pub ws: PathBuf,
    pub local: Local,
    pub key: SigningKey,
    pub clock: &'a dyn Clock,
    pub transport: &'a dyn Transport,
}

/// The result of one round.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Round {
    /// The answer was stored.
    Stored { primary: Option<String>, term: u64 },
    /// No answer was stored; the code-owned word says why.
    Failed(String),
    /// The power probe confirmed a dark wake, so no report was sent.
    Sleeping,
}

impl Reporter<'_> {
    pub(super) fn observe(&self) -> Observed {
        let now_wall = self.clock.wall_ms();
        Observed {
            internet: false, // filled by the caller's probe
            disk_free_bytes: free_bytes(&self.ws),
            jobs_age: beat::age(&self.ws, Beat::Generations, now_wall),
            reminders_age: beat::age(&self.ws, Beat::RemindersTick, now_wall),
            work_age: beat::age(&self.ws, Beat::WorkTick, now_wall),
            whatsapp_age: beat::age(&self.ws, Beat::WhatsApp, now_wall),
            // A worker owes no control beats. An expired answer cannot
            // establish that we were serving when those beats went stale.
            named_for: role::load(&self.ws).ok().flatten().and_then(|stored| {
                let (answer, until) = super::gate::evaluate(&stored, &self.local, self.clock).ok()?;
                let now = self.clock.now();
                if answer.primary.as_deref() != Some(self.local.node.as_str()) {
                    return None;
                }
                super::promise::check(&self.ws, self.clock).ok()?;
                if now >= until && super::outage::permit_end(&self.ws, &self.local, self.clock).is_err() {
                    return None;
                }
                stored.named_since_boot_ms.map(|ms| now.saturating_sub(Duration::from_millis(ms)))
            }),
        }
    }

    /// One report and its answer. `internet`: the probe's result.
    pub async fn round(&mut self, internet: bool) -> Result<Round> {
        self.round_with_power(internet, full_wake()).await
    }

    pub(super) async fn round_with_power(
        &mut self,
        internet: bool,
        full_wake: impl std::future::Future<Output = bool>,
    ) -> Result<Round> {
        let t = self.local.cfg.timing()?;
        let mut o = self.observe();
        o.internet = internet;
        let (self_check, mut state) = self_check(&o, &t, self.local.cfg.disk_min_free_gb);
        // F-A: the self-check names why "own jobs" can never pass.
        // F-J2: once per change, with the time.
        {
            static JOBS: std::sync::Mutex<Option<StepLog>> = std::sync::Mutex::new(None);
            let mut log = JOBS.lock().unwrap_or_else(|p| p.into_inner());
            let cause = (self_check.jobs == Check::Failed)
                .then(|| {
                    beat::jobs_beat_cause(&self.ws).or_else(|| {
                        super::supervisor_check::stale_cause(&self.ws, t.jobs_within.max(Duration::from_secs(120)), self.clock.wall_ms())
                            .map(|p| super::supervisor_check::line(&self.local.node, &p.cause))
                    })
                })
                .flatten();
            log.get_or_insert_with(StepLog::default).write("self-check: own jobs", cause.map_or(Ok(()), Err));
        }
        // Package S10: "may not be primary: reconciling", with counts only.
        let (may, reconciling) = super::changes::report_state(&self.ws).await;
        if !may {
            state.may_be_primary = false;
            state.why.push(wire::Reason::Reconciling);
        }
        super::whatsapp::qualify(&self.ws,self.local.instance,&mut state);
        // Rule A (operator decision of 2026-11-23): without a confirmed
        // copy this node is not working, so no decider names it.
        super::copy::apply(&mut state, &super::copy::state(&self.ws, &self.local.node));
        let stored = role::load(&self.ws).ok().flatten();
        let mut rs = load_state(&self.ws);
        // The report number grows across restarts and a lost record.
        let seq = (rs.last_seq + 1).max(self.clock.wall_ms().max(0) as u64);
        rs.last_seq = seq;
        rs.last_attempt_wall = Some(self.clock.wall_ms());
        save_state(&self.ws, &rs)?;
        let list_version = stored.as_ref().and_then(|s| role::verified(&self.local, s).ok()).map(|a| a.list_version);
        // Display telemetry must not prevent a report from renewing the
        // term or from telling the decider that this node is returning.
        let telemetry = tokio::time::timeout(t.request_timeout, async {
            tokio::join!(
                super::notices::local_status(&self.ws, &self.local, &state),
                super::notices::clone_info(&self.ws),
            )
        }).await;
        let (operator, clone) = match telemetry {
            Ok((operator, clone)) => (
                operator.unwrap_or_else(|error| {
                    tracing::warn!(%error, "swarm report: operator status unavailable");
                    Default::default()
                }),
                clone.unwrap_or_else(|error| {
                    tracing::warn!(%error, "swarm report: clone status unavailable");
                    Default::default()
                }),
            ),
            Err(_) => {
                tracing::warn!("swarm report: display telemetry exceeded its time limit");
                Default::default()
            }
        };
        // Review M1: the signer broker issues a nonce before the report
        // exists; the report carries it and the decider's answer echoes it,
        // so the broker counts the answer from the nonce's issue.
        let ws = self.ws.clone();
        let broker_nonce = tokio::task::spawn_blocking(move || crate::node::signer_role::nonce_for_workspace(&ws)).await.ok().flatten();
        let report = Report {
            operator,
            node: self.local.node.clone(),
            instance_kind: self.local.instance,
            seq,
            sent_at_wall: self.clock.wall_ms(),
            self_check,
            state,
            term_seen: stored.as_ref().map(|s| s.highest_term).unwrap_or(0),
            list_version,
            clone,
            want_validity_ms: super::long_act::wanted(&self.ws, self.clock),
            reconciling,
            broker_nonce: broker_nonce.clone(),
        };
        if !full_wake.await {
            return Ok(Round::Sleeping);
        }
        let boot_id = self.clock.boot_id();
        // The send time: the permit is measured from here (§6).
        let sent_at = self.clock.now();
        let sent_at_wall = self.clock.wall_ms();
        let result = self.transport.send(&wire::seal(&self.key, &report)).await;
        let outcome = match result {
            Err(word) => Round::Failed(word),
            Ok(signed) => self.accept(signed, seq, broker_nonce.as_deref(), sent_at, sent_at_wall, boot_id, stored.as_ref()),
        };
        match &outcome {
            Round::Stored { .. } => {
                rs.last_ok_wall = Some(self.clock.wall_ms());
                rs.last_error = None;
            }
            Round::Failed(w) => rs.last_error = Some(w.clone()),
            Round::Sleeping => unreachable!("a sleeping node did not send a report"),
        }
        save_state(&self.ws, &rs)?;
        Ok(outcome)
    }

    #[allow(clippy::too_many_arguments)]
    fn accept(&self, signed: Signed, seq: u64, nonce: Option<&str>, sent_at: Duration, sent_at_wall: i64, boot_id: Option<String>, prev: Option<&StoredAnswer>) -> Round {
        let Ok(a) = wire::open::<Answer>(&self.local.cfg.decider_key, self.local.instance, &signed) else {
            return Round::Failed("answer-bad-signature".into());
        };
        if a.to != self.local.node || a.seq != seq {
            return Round::Failed("answer-not-for-this-report".into());
        }
        // Review M1: an answer echoes the report's broker nonce. One with
        // another nonce is not this report's; one with none (a decider of
        // an older build) is stored for this node's own gate, and the
        // broker refuses it as a proof of the role.
        match (nonce, a.broker_nonce.as_deref()) {
            (Some(n), Some(e)) if n != e => return Round::Failed("answer-not-for-this-report".into()),
            (None, Some(_)) => return Round::Failed("answer-not-for-this-report".into()),
            (Some(_), None) => tracing::warn!("swarm report: the decider's answer echoes no broker nonce (a decider of an older build): the signer broker refuses primary-only requests until the decider is upgraded"),
            _ => {}
        }
        let highest = prev.map(|p| p.highest_term).unwrap_or(0);
        if a.term < highest {
            return Round::Failed("answer-lower-term".into());
        }
        let Some(boot_id) = boot_id else { return Round::Failed("boot-id-unknown".into()) };
        // S2-02: when this node has been named since, in this term and boot.
        let names_me = a.primary.as_deref() == Some(self.local.node.as_str());
        let earlier = prev.filter(|p| p.boot_id == boot_id).and_then(|p| {
            let pa: Answer = role::verified(&self.local, p).ok()?;
            (pa.term == a.term && pa.primary.as_deref() == Some(self.local.node.as_str())).then_some(p.named_since_boot_ms).flatten()
        });
        let named_since_boot_ms = names_me.then(|| earlier.unwrap_or(sent_at.as_millis() as u64));
        let s = StoredAnswer {
            format: role::ANSWER_FORMAT,
            answer: signed,
            sent_at_boot_ms: sent_at.as_millis() as u64,
            boot_id,
            sent_at_wall,
            received_at_wall: self.clock.wall_ms(),
            highest_term: highest.max(a.term),
            named_since_boot_ms,
            // Package S4: the latest term in which this node was named.
            named_term: if a.primary.as_deref() == Some(self.local.node.as_str()) { Some(a.term) } else { prev.and_then(|p| p.named_term) },
        };
        // Under the role lock, with the returning state first (fix round H1).
        match super::state::store_answer(&self.ws, &self.local, &s) {
            Ok(()) => Round::Stored { primary: a.primary, term: a.term },
            Err(e) if e.to_string() == super::state::LOWER_TERM => Round::Failed(super::state::LOWER_TERM.into()),
            Err(_) => Round::Failed("answer-not-stored".into()),
        }
    }
}

/// Free bytes on the workspace's file system.
pub fn free_bytes(ws: &Path) -> Option<u64> {
    use std::os::unix::ffi::OsStrExt;
    let c = std::ffi::CString::new(ws.as_os_str().as_bytes()).ok()?;
    let mut s: libc::statvfs = unsafe { std::mem::zeroed() };
    // SAFETY: `c` is a valid C string and `s` a writable statvfs.
    if unsafe { libc::statvfs(c.as_ptr(), &mut s) } != 0 {
        return None;
    }
    Some((s.f_bavail as u64).saturating_mul(s.f_frsize as u64))
}

#[cfg(any(target_os = "macos", test))]
#[derive(Debug, PartialEq, Eq)]
pub(super) enum Power {
    Awake,
    Dark,
    Unknown,
}

#[cfg(any(target_os = "macos", test))]
pub(super) fn mac_power(output: &str, recently_resumed: bool) -> Power {
    for line in output.lines() {
        let Some(capabilities) = line.strip_prefix("Current System Capabilities are: ") else { continue };
        let has = |capability| capabilities.split_whitespace().any(|word| word == capability);
        if capabilities == "None" {
            return Power::Awake;
        }
        if has("CPU") && capabilities.split_whitespace().all(|word|
            matches!(word, "CPU" | "Graphics" | "Audio" | "Network" | "Disk")
        ) {
            return if recently_resumed && !has("Graphics") && !has("Audio") {
                Power::Dark
            } else {
                Power::Awake
            };
        }
    }
    Power::Unknown
}

#[cfg(any(target_os = "macos", test))]
#[derive(Default)]
pub(super) struct Resume {
    gap: Option<Duration>,
    observed_at: Option<Duration>,
}

#[cfg(any(target_os = "macos", test))]
impl Resume {
    pub(super) fn recent(&mut self, boot: Duration, awake: Duration) -> bool {
        let gap = boot.saturating_sub(awake);
        // Allow 100 ms for clock sampling jitter. A 30-second observation
        // window covers a short maintenance wake without mistaking a
        // sustained CPU-only awake session for sleep.
        if self.gap.is_some_and(|previous| gap > previous + Duration::from_millis(100)) {
            self.observed_at = Some(awake);
        }
        self.gap = Some(gap);
        self.observed_at.is_some_and(|at| awake.saturating_sub(at) < Duration::from_secs(30))
    }
}

#[cfg(any(target_os = "macos", test))]
pub(super) async fn probe_power(mut command: tokio::process::Command, timeout: Duration, recent: bool) -> Power {
    command.kill_on_drop(true);
    match tokio::time::timeout(timeout, command.output()).await {
        Ok(Ok(output)) if output.status.success() => mac_power(&String::from_utf8_lossy(&output.stdout), recent),
        _ => Power::Unknown,
    }
}

async fn full_wake() -> bool {
    #[cfg(target_os = "macos")]
    {
        static RESUME: std::sync::Mutex<Resume> = std::sync::Mutex::new(Resume { gap: None, observed_at: None });
        static DIAGNOSED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
        use std::sync::atomic::Ordering::Relaxed;
        let mut time = libc::timespec { tv_sec: 0, tv_nsec: 0 };
        let recent = if unsafe { libc::clock_gettime(libc::CLOCK_UPTIME_RAW, &mut time) } == 0 {
            RESUME.lock().unwrap_or_else(|p| p.into_inner()).recent(
                swarm_proto::clock::boot_now(),
                Duration::new(time.tv_sec as u64, time.tv_nsec as u32),
            )
        } else {
            false
        };
        let mut pmset = tokio::process::Command::new("/usr/bin/pmset");
        pmset.args(["-g", "systemstate"]);
        let power = probe_power(pmset, Duration::from_secs(1), recent).await;
        if power == Power::Awake {
            RESUME.lock().unwrap_or_else(|p| p.into_inner()).observed_at = None;
        }
        if power == Power::Unknown && !DIAGNOSED.swap(true, Relaxed) {
            tracing::warn!("swarm report: system power probe unavailable; reporting continues");
        } else if power != Power::Unknown {
            DIAGNOSED.store(false, Relaxed);
        }
        power != Power::Dark
    }
    #[cfg(not(target_os = "macos"))]
    {
        true
    }
}

/// The internet probe: a TCP connection to `host:port` within `timeout`.
pub async fn internet(probe: &str, timeout: Duration) -> bool {
    if probe.trim().is_empty() {
        return false;
    }
    matches!(tokio::time::timeout(timeout, tokio::net::TcpStream::connect(probe.trim())).await, Ok(Ok(_)))
}

/// What the resident job does with these settings.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Plan {
    /// Do nothing (the reason is printed once).
    Idle(String),
    Run { url: String },
}

/// Decide whether the reporter runs: only with `[swarm] enabled`, valid
/// settings, and (a test instance) a test decider named in its own `.env`.
pub fn plan(ws: &Path, local: &Local) -> Plan {
    if !local.cfg.enabled {
        return Plan::Idle("[swarm] enabled = false: the reporter does nothing".into());
    }
    if let Err(e) = local.cfg.validate() {
        return Plan::Idle(format!("[swarm] settings: {e:#}"));
    }
    // F-A: a node without a generation never writes its jobs beat, so it is
    // never "working"; its reporter does not start, with the cause. F-S: a
    // missing supervisor binary no longer stops it (outside a window the
    // installed build writes the beat); the start check names it.
    if let Some(cause) = beat::jobs_beat_cause(ws).filter(|c| c == beat::NO_GENERATION) {
        return Plan::Idle(cause);
    }
    match decider_url(ws, local.instance == wire::InstanceKind::Test) {
        Ok(url) => Plan::Run { url },
        Err(e) => Plan::Idle(format!("{e:#}")),
    }
}

/// The decider probe a node makes before it promises (package S2b): one
/// report with `[swarm] promise_probe_timeout`. True when it reached the
/// decider (an answer was stored, or the decider answered with an error);
/// false only when the decider could not be reached.
pub async fn probe(ws: &Path, local: &Local) -> bool {
    let Ok(t) = local.cfg.timing() else { return true };
    let Ok(url) = decider_url(ws, local.instance == wire::InstanceKind::Test) else { return false };
    let Ok(key) = SigningKey::load(&crate::config::expand_home(&local.cfg.key_file)) else { return true };
    let Ok(transport) = Http::new(&url, t.promise_probe_timeout / 2) else { return false };
    let clock = swarm_proto::clock::SystemClock;
    let mut r = Reporter { ws: ws.to_path_buf(), local: local.clone(), key, clock: &clock, transport: &transport };
    // Review S2b-07: the internet probe and the report together within one
    // promise_probe_timeout (each gets half), so the asking node's request
    // (promise_every) does not time out first; a probe that does not finish
    // counts as "not reached".
    let half = t.promise_probe_timeout / 2;
    let probe = async {
        let net = internet(&local.cfg.internet_probe, half).await;
        r.round(net).await
    };
    match tokio::time::timeout(t.promise_probe_timeout, probe).await {
        Ok(Ok(Round::Failed(w))) => w != "decider-unreachable",
        Ok(Ok(Round::Stored { .. } | Round::Sleeping)) => true,
        Ok(Err(_)) => true,
        Err(_) => false,
    }
}

/// The peers' node daemons (package S2b): a promise request goes over the
/// node protocol's signed route `POST /v1/swarm/promise`.
pub struct NodePeers {
    pub clients: Vec<crate::node::client::NodeClient>,
    pub timeout: Duration,
}

#[async_trait::async_trait]
impl super::outage::PeerTransport for NodePeers {
    async fn ask(&self, peer: &str, request: &Signed) -> Result<Signed, String> {
        let c = self.clients.iter().find(|c| c.peer_name() == peer).ok_or_else(|| format!("{peer} is not in [nodes] peers"))?;
        c.swarm_promise(request, self.timeout).await.map_err(|e| format!("{e:#}"))
    }
}

/// F-J2 (takeover acceptance preparation): the reporter's log writes one
/// line per change of state of each of its steps, with the time: the first
/// failure, a changed failure, and one line when a failing step works
/// again; never one line per attempt. So an old failure is never read as a
/// current one.
#[derive(Debug, Default)]
pub struct StepLog {
    last: std::collections::HashMap<&'static str, String>,
}

impl StepLog {
    /// The line to write for `step`'s result now, if its state changed.
    pub fn note(&mut self, step: &'static str, result: std::result::Result<(), String>, at: &str) -> Option<String> {
        match result {
            Err(why) => {
                if self.last.get(step) == Some(&why) {
                    return None;
                }
                self.last.insert(step, why.clone());
                Some(format!("{at} swarm report: {step}: {why}"))
            }
            Ok(()) => self.last.remove(step).map(|_| format!("{at} swarm report: {step}: works again")),
        }
    }

    /// [`Self::note`] with the wall clock, written to standard error.
    pub fn write(&mut self, step: &'static str, result: std::result::Result<(), String>) {
        let at = chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
        if let Some(line) = self.note(step, result, &at) {
            eprintln!("{line}");
        }
    }
}

/// One step of a return (package S10), after an answer: at most a few
/// seconds of records, so the reporter's rounds go on.
async fn return_step(ws: &Path, local: &Local, clients: &[crate::node::client::NodeClient], log: &mut StepLog) {
    if matches!(super::state::returning(ws), Ok(None)) {
        return;
    }
    let sender = super::changes::NodeSender { clients };
    let max = (local.cfg.reconcile_rate.max(1) as usize) * 2;
    let r = super::changes::step(ws, local, &sender, max).await;
    // Review M3: a return that fails on a tool that cannot run is recorded;
    // past `base_schema::TOOL_BOUND` the needs-you list names it, and a
    // step that gets past it clears it.
    super::base_schema::note_step(ws, r.as_ref().err().and_then(super::base_schema::tool_cause), chrono::Utc::now().timestamp_millis());
    match r {
        Ok(super::changes::Stepped::Ended) => {
            log.write("the return step", Ok(()));
            eprintln!("{} swarm report: the return ended; the next clone is accepted", chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true));
        }
        Ok(_) => log.write("the return step", Ok(())),
        Err(e) => log.write("the return step", Err(format!("{e:#}"))),
    }
}

/// Rule A: while this node has no confirmed copy, after each answer, check
/// whether every shared database of the primary was received; the
/// primary's manifest is asked at most once a minute.
async fn copy_step(ws: &Path, local: &Local, clients: &[crate::node::client::NodeClient], log: &mut StepLog, last: &mut Option<std::time::Instant>) {
    let bootstrap_problem = super::copy::before_genesis(ws, local, &swarm_proto::clock::SystemClock);
    log.write("swarm enablement", if bootstrap_problem { Err(super::copy::BEFORE_GENESIS.into()) } else { Ok(()) });
    if super::copy::state(ws, &local.node) != super::copy::State::Missing {
        return;
    }
    let fetch = super::copy::may_fetch(last, std::time::Instant::now());
    let sender = super::changes::NodeSender { clients };
    match super::copy::check(ws, local, &sender, fetch).await {
        Ok(super::copy::Checked::Confirmed { written: true }) => {
            log.write("the copy check", Ok(()));
            eprintln!(
                "{} swarm report: every shared database of the primary was received: this node's copy is confirmed and it may be named primary",
                chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true)
            );
        }
        Ok(_) => log.write("the copy check", Ok(())),
        Err(e) => log.write("the copy check", Err(format!("{e:#}"))),
    }
}

/// The resident job (`nucleus swarm report`).
pub async fn run(ws: &Path) -> Result<()> {
    let local = Local::load(ws)?;
    let url = match plan(ws, &local) {
        Plan::Idle(why) => {
            println!("swarm report: {why}");
            // A resident job: stay without doing anything, so that the
            // service manager does not restart it in a loop.
            loop {
                tokio::time::sleep(Duration::from_secs(3600)).await;
            }
        }
        Plan::Run { url } => url,
    };
    let t = local.cfg.timing()?;
    super::base_schema::whatsapp_node(ws, &local.cfg).context("Swarm WhatsApp schema Node.js")?;
    // F-R: the start check names what a return will need and lacks.
    // Review M3: with the cause and the command that repairs it.
    if let Err(e) = super::base_schema::tool_check(ws, &local.cfg) {
        eprintln!("swarm report: warning: a return cannot be compared: {e:#}");
    }
    // Review H1/L5: every database in memory/ (also those the bot creates)
    // gets the policy's mode and group; what cannot be given is named.
    for e in crate::memory_files::apply_all(ws) {
        eprintln!("swarm report: warning: {e}");
    }
    let key = SigningKey::load(&crate::config::expand_home(&local.cfg.key_file)).map_err(anyhow::Error::msg)?;
    std::fs::create_dir_all(ws.join(super::BEATS_DIR))?;
    // F-7b: open returns an earlier build left inactive are closed the
    // way a return interrupted by a new serving term is.
    match super::agent::superseded::close_at_start(ws).await {
        Ok(c) if !c.returns.is_empty() => eprintln!(
            "swarm report: closed {} return(s) left open and inactive by an earlier build (superseded){}",
            c.returns.len(),
            c.file.as_ref().map(|f| format!("; {} record(s) not applied are kept in {}", c.kept, f.display())).unwrap_or_default()
        ),
        Ok(_) => {}
        Err(e) => eprintln!("swarm report: warning: the inactive returns could not be closed: {e:#}"),
    }
    // Rule A: the one-time migration of an upgrade from a build before it
    // (the record from this node's role history), then the state.
    match super::copy::migrate(ws, &local) {
        Ok(Some(line)) => eprintln!("swarm report: {line}"),
        Ok(None) => {}
        Err(e) => eprintln!("swarm report: warning: the confirmed-copy migration failed: {e:#}"),
    }
    if super::copy::before_genesis(ws, &local, &swarm_proto::clock::SystemClock) {
        eprintln!("swarm report: {}", super::copy::BEFORE_GENESIS);
    }
    let copy = super::copy::state(ws, &local.node);
    if !copy.eligible() {
        eprintln!("swarm report: {}", super::copy::status_line(&copy));
    }
    // F-S: the start check runs the installed supervisor binary's own
    // settings check against the current file and names what it refuses.
    {
        let w = ws.to_path_buf();
        let now = swarm_proto::clock::wall_ms();
        if let Ok(Some(p)) = tokio::task::spawn_blocking(move || super::supervisor_check::check_now(&w, now)).await {
            eprintln!("swarm report: warning: {}", super::supervisor_check::line(&local.node, &p.cause));
        }
    }
    let transport = Http::new(&url, t.request_timeout)?.recording_served(ws);
    let clock = swarm_proto::clock::SystemClock;
    // The peers for the outage path (S2b): without node clients no peer
    // answers, so no outage permit is ever held (the strict case).
    let peers = NodePeers {
        clients: crate::config::Settings::load().ok().and_then(|s| crate::node::client::clients(&s).ok()).unwrap_or_default(),
        timeout: t.promise_every,
    };
    let peer_key = SigningKey::load(&crate::config::expand_home(&local.cfg.key_file)).map_err(anyhow::Error::msg)?;
    let mut r = Reporter { ws: ws.to_path_buf(), local: local.clone(), key, clock: &clock, transport: &transport };
    // A still-valid stored permit can resume durable return decisions before
    // this process receives its first new report answer.
    super::agent::spawn_step(ws, &local);
    let mut last_round: Option<std::time::Instant> = None;
    // Package S7: a sequence a crash left unfinished is completed at start.
    super::switch::kick(ws, &local);
    let mut discard_step: Option<tokio::task::JoinHandle<super::changes::DiscardRetry>> = None;
    let mut notice_step: Option<tokio::task::JoinHandle<()>> = None;
    let mut supervisor_step: Option<tokio::task::JoinHandle<Option<super::supervisor_check::SupervisorProblem>>> = None;
    let mut supervisor_seen: Option<super::supervisor_check::SupervisorProblem> = super::supervisor_check::current(ws);
    let mut log = StepLog::default();
    let mut last_manifest: Option<std::time::Instant> = None;
    let mut served_check: Option<tokio::task::JoinHandle<()>> = None;
    loop {
        let started = std::time::Instant::now();
        // F-S: when nucleus.toml or the supervisor binary changed, the
        // bounded check runs again in its own task (never in the report's
        // way); a new cause is written to the log once.
        if supervisor_step.as_ref().is_none_or(tokio::task::JoinHandle::is_finished) {
            if let Some(previous) = supervisor_step.take() {
                let now = previous.await.ok().flatten();
                if now != supervisor_seen {
                    match &now {
                        Some(p) => eprintln!("{} swarm report: {}", chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true), super::supervisor_check::line(&local.node, &p.cause)),
                        None => eprintln!("{} swarm report: the window supervisor reads nucleus.toml again", chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true)),
                    }
                    supervisor_seen = now;
                }
            }
            let w = ws.to_path_buf();
            supervisor_step = Some(tokio::task::spawn_blocking(move || super::supervisor_check::refresh(&w, swarm_proto::clock::wall_ms())));
        }
        let net = internet(&local.cfg.internet_probe, t.request_timeout).await;
        // Review M5: once a day, when no report's connection showed the
        // decider's certificate (it no longer verifies), one bounded probe
        // reads its end, in its own task (never in the report's way).
        if served_check.as_ref().is_none_or(tokio::task::JoinHandle::is_finished) {
            let (w, u, limit) = (ws.to_path_buf(), url.clone(), t.request_timeout);
            served_check = Some(tokio::spawn(async move {
                super::decider_tls::check_served_daily(&w, &u, limit, swarm_proto::clock::wall_ms()).await;
            }));
        }
        match r.round(net).await {
            Ok(Round::Stored { .. }) => {
                log.write("the report", Ok(()));
                super::outage::on_report_ok(ws);
                // Package S7: the promotion or demotion the answer asks for
                // (its own task; the demotion's wait never holds a report).
                super::switch::kick(ws, &local);
                // Package S10: the return check after every answer.
                if local.instance == swarm_proto::wire::InstanceKind::Test
                    && discard_step.as_ref().is_none_or(tokio::task::JoinHandle::is_finished)
                {
                    let mut retry = match discard_step.take() {
                        Some(previous) => previous.await.unwrap_or_default(),
                        None => super::changes::DiscardRetry::default(),
                    };
                    let (ws, local, clients) = (ws.to_path_buf(), local.clone(), peers.clients.clone());
                    discard_step = Some(tokio::spawn(async move {
                        let _ = retry.step(&ws, &local, &clients).await;
                        retry
                    }));
                }
                return_step(ws, &local, &peers.clients, &mut log).await;
                // Rule A: the record of the first complete copy.
                copy_step(ws, &local, &peers.clients, &mut log, &mut last_manifest).await;
                // Package S11 (fix round, M5): on the primary, the agent's
                // runs and the decisions of the records held for it, as its
                // own time-limited unit outside this loop.
                super::agent::spawn_step(ws, &local);
            }
            Ok(Round::Failed(w)) => {
                log.write("the report", Err(w.clone()));
                // S2b: enter the path at the first failed report, then ask
                // the peers every promise_every.
                if super::outage::on_report_failed(ws, &local, &clock) && last_round.is_none_or(|l| l.elapsed() >= t.promise_every) {
                    last_round = Some(std::time::Instant::now());
                    let r = super::outage::round(ws, &local, &clock, &peer_key, &peers).await;
                    log.write("the outage round", r.map_err(|e| format!("{e:#}")));
                }
            }
            Ok(Round::Sleeping) => log.write("the report", Err("waiting for a full system wake".into())),
            Err(e) => log.write("the report", Err(format!("{e:#}"))),
        }
        if notice_step.as_ref().is_none_or(tokio::task::JoinHandle::is_finished) {
            if let Some(previous) = notice_step.take() {
                if let Err(error) = previous.await {
                    tracing::warn!(%error, "swarm report: operator notice task ended");
                }
            }
            let (ws, local) = (ws.to_path_buf(), local.clone());
            let limit = t.act_max;
            notice_step = Some(tokio::spawn(async move {
                let clock = swarm_proto::clock::SystemClock;
                let work = async {
                    if let Err(error) = super::notices::record_events(&ws, &local, &clock).await {
                        tracing::warn!(%error, "swarm report: operator history unavailable");
                    }
                    super::notices::step(&ws, &local, &clock).await
                };
                match tokio::time::timeout(limit, work).await {
                    Ok(Ok(())) => {}
                    Ok(Err(error)) => tracing::warn!(%error, "swarm report: operator notice failed"),
                    Err(_) => tracing::warn!("swarm report: operator notices exceeded their time limit"),
                }
            }));
        }
        tokio::time::sleep(t.report_every.saturating_sub(started.elapsed())).await;
    }
}
