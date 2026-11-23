//! The signer broker's own proof of the role (takeover acceptance
//! preparation, F-B; the design is in the ADR-049 implementation notes,
//! "The broker's own proof of the role").
//!
//! The broker runs as its own OS user and cannot read the workspace's
//! settings, stored answer or outage state (each mode 0600). It decides
//! whether this node is the primary from what it can verify itself:
//!
//! - its root-owned configuration copy (`[swarm]` with the decider's key
//!   and the timing, `[nodes] name`, `[instance] test`);
//! - its own sleep-counting clock and boot identity;
//! - what it recorded itself: each report's notice (the reporter tells the
//!   broker the report's number immediately before it sends the report)
//!   and each promise request it signed;
//! - the proof a primary-only request carries: the decider's signed answer
//!   and, on the outage path, the other nodes' signed promise replies.
//!
//! An answer counts from its report's notice, never from when the broker
//! first sees it, so an answer held back gains nothing. The state survives
//! a broker restart in `role-state.json` beside the key (the signer user's
//! 0700 folder); after a reboot only the highest term and the highest
//! noticed report number are kept.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use swarm_proto::clock::Clock;
use swarm_proto::wire::{self, Answer, PromiseReply, PromiseRequest, Signed};

use crate::config::SwarmTiming;
use crate::swarm::role::Local;

/// The state file's name, beside the broker's key.
pub const STATE_FILE: &str = "role-state.json";
const STATE_FORMAT: u32 = 1;
/// The notices and promise records kept (the newest).
const KEEP: usize = 64;
/// How far ahead of the broker's wall clock a report number may be noticed
/// (report numbers follow the wall clock in milliseconds; the bound only
/// stops a far-future number from blocking every later notice).
const NOTICE_AHEAD_MS: u64 = 24 * 60 * 60 * 1000;

/// What a primary-only request carries: the stored answer exactly as the
/// decider signed it, and on the outage path the latest counted promise
/// reply of every other node.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RoleProof {
    pub answer: Signed,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub promises: Vec<Signed>,
}

impl RoleProof {
    /// The proof of the workspace at `ws` (read by the client, a process of
    /// the workspace user): None when no answer is stored.
    pub fn of_workspace(ws: &Path) -> Option<RoleProof> {
        let stored = crate::swarm::role::load(ws).ok().flatten()?;
        let outage = crate::swarm::outage::load(ws);
        let promises = if outage.active { outage.peers.iter().filter_map(|p| p.reply.clone()).collect() } else { Vec::new() };
        Some(RoleProof { answer: stored.answer, promises })
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
struct PromiseRecord {
    peer: String,
    nonce: String,
    term: u64,
    at_ms: u64,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
struct State {
    format: u32,
    /// The boot the clock readings below belong to.
    boot_id: String,
    highest_term: u64,
    highest_noticed: u64,
    /// (report number, clock reading in ms) of this boot.
    notices: Vec<(u64, u64)>,
    promise_requests: Vec<PromiseRecord>,
}

/// The broker's role check (`[swarm] enabled` in its own copy).
pub struct BrokerRole {
    local: Local,
    timing: SwarmTiming,
    state_path: PathBuf,
    clock: Arc<dyn Clock>,
    state: Mutex<State>,
}

impl BrokerRole {
    /// The role check from the broker's own configuration folder (its
    /// `nucleus.toml` copy): None with `[swarm]` off there (the broker then
    /// signs as before the swarm).
    pub fn open(config_dir: &Path, state_path: PathBuf, clock: Arc<dyn Clock>) -> Result<Option<Arc<BrokerRole>>> {
        let local = Local::load(config_dir).context("reading the broker's own [swarm] settings")?;
        if !local.cfg.enabled {
            return Ok(None);
        }
        Ok(Some(Arc::new(Self::with(local, state_path, clock)?)))
    }

    /// With given settings (`[swarm]` on).
    pub fn with(local: Local, state_path: PathBuf, clock: Arc<dyn Clock>) -> Result<BrokerRole> {
        let timing = local.cfg.timing()?;
        let boot = clock.boot_id().unwrap_or_default();
        let state = match std::fs::read(&state_path).ok().and_then(|b| serde_json::from_slice::<State>(&b).ok()).filter(|s| s.format == STATE_FORMAT) {
            Some(mut s) => {
                if s.boot_id != boot {
                    // Another boot: the clock readings mean nothing now.
                    s.boot_id = boot;
                    s.notices.clear();
                    s.promise_requests.clear();
                }
                s
            }
            // A missing or unreadable state: no report sent before this
            // start can be noticed (report numbers are at least the wall
            // clock in milliseconds at sending).
            None => State { format: STATE_FORMAT, boot_id: boot, highest_noticed: clock.wall_ms().max(0) as u64, ..Default::default() },
        };
        let r = BrokerRole { local, timing, state_path, clock, state: Mutex::new(state) };
        r.save(&r.state.lock().unwrap_or_else(|p| p.into_inner()))?;
        Ok(r)
    }

    fn save(&self, s: &State) -> Result<()> {
        crate::swarm::role::write_private(&self.state_path, &serde_json::to_vec(s)?)
    }

    fn now_ms(&self) -> u64 {
        self.clock.now().as_millis() as u64
    }

    /// A report's notice: the reporter sends report `seq` now.
    pub fn notice(&self, seq: u64) -> Result<(), String> {
        let mut s = self.state.lock().unwrap_or_else(|p| p.into_inner());
        if self.clock.boot_id().as_deref() != Some(s.boot_id.as_str()) {
            return Err("this machine's boot identity cannot be read or changed".into());
        }
        if seq <= s.highest_noticed {
            return Err(format!("report {seq} is not above the highest noticed report"));
        }
        if seq > (self.clock.wall_ms().max(0) as u64).saturating_add(NOTICE_AHEAD_MS) {
            return Err(format!("report {seq} is too far ahead of this machine's clock"));
        }
        s.highest_noticed = seq;
        let at = self.now_ms();
        s.notices.push((seq, at));
        let n = s.notices.len();
        if n > KEEP {
            s.notices.drain(..n - KEEP);
        }
        self.save(&s).map_err(|e| format!("{e:#}"))
    }

    /// A promise request this broker signs now (its body: the signed
    /// request the asked node verifies).
    pub fn record_promise_request(&self, target: &str, body: &str) -> Result<(), String> {
        let env: Signed = serde_json::from_str(body).map_err(|_| "not a signed promise request".to_string())?;
        let r: PromiseRequest = serde_json::from_str(&env.body).map_err(|_| "not a promise request".to_string())?;
        let mut s = self.state.lock().unwrap_or_else(|p| p.into_inner());
        let at = self.now_ms();
        s.promise_requests.push(PromiseRecord { peer: target.to_string(), nonce: r.nonce, term: r.term, at_ms: at });
        let n = s.promise_requests.len();
        if n > KEEP {
            s.promise_requests.drain(..n - KEEP);
        }
        self.save(&s).map_err(|e| format!("{e:#}"))
    }

    /// Whether this node is the primary now, from `proof` alone: its term,
    /// or why not (code-owned words).
    pub fn verify(&self, proof: Option<&RoleProof>) -> Result<u64, String> {
        let Some(proof) = proof else { return Err("the request carries no proof of the role".into()) };
        let local = &self.local;
        if !swarm_proto::keys::valid_public_key(&local.cfg.decider_key) {
            return Err("[swarm] decider_key is not set to the decider's public key".into());
        }
        let a: Answer = wire::open(&local.cfg.decider_key, local.instance, &proof.answer)
            .map_err(|_| "the answer's signature does not verify with the decider's key".to_string())?;
        if a.to != local.node {
            return Err("the answer is for another node".into());
        }
        match a.primary.as_deref() {
            Some(p) if p == local.node => {}
            Some(p) => return Err(format!("the decider names {p} in term {}", a.term)),
            None => return Err(format!("the decider names nobody in term {}", a.term)),
        }
        let mut s = self.state.lock().unwrap_or_else(|p| p.into_inner());
        if self.clock.boot_id().as_deref() != Some(s.boot_id.as_str()) {
            return Err("this machine's boot identity cannot be read or changed".into());
        }
        if a.term < s.highest_term {
            return Err(format!("the answer's term {} is lower than the highest term seen, {}", a.term, s.highest_term));
        }
        if a.term > s.highest_term {
            s.highest_term = a.term;
            self.save(&s).map_err(|e| format!("{e:#}"))?;
        }
        let Some(&(_, n)) = s.notices.iter().find(|(seq, _)| *seq == a.seq) else {
            return Err(format!("report {} was not noticed in this boot", a.seq));
        };
        let now = self.clock.now();
        let margin = self.timing.send_margin;
        let until = Duration::from_millis(n) + Duration::from_millis(a.validity_ms);
        if now + margin < until {
            return Ok(a.term);
        }
        // Decision B: the decider is out; the primary continues on every
        // other node's promise.
        if !local.cfg.outage_path {
            return Err(format!("the answer of term {} is no longer valid", a.term));
        }
        let e = self.outage_end(&a, n, &proof.promises, &s)?;
        if now + margin < e {
            Ok(a.term)
        } else {
            Err(format!("the answer of term {} is no longer valid and the promises' end has passed", a.term))
        }
    }

    /// `E = min(s_i + min(promised, promise_for) - promise_grace)` over every
    /// other node of the answer's list, each from a verified promise.
    fn outage_end(&self, a: &Answer, noticed_ms: u64, promises: &[Signed], s: &State) -> Result<Duration, String> {
        let peers: Vec<_> = a.nodes.iter().filter(|n| n.name != self.local.node).collect();
        if peers.is_empty() {
            return Err("no other node can promise".into());
        }
        let mut end: Option<Duration> = None;
        for peer in peers {
            let reply = promises
                .iter()
                .filter(|p| wire::claimed_node(p).as_deref() == Some(peer.name.as_str()))
                .find_map(|p| wire::open::<PromiseReply>(&peer.public_key, self.local.instance, p).ok())
                .ok_or_else(|| format!("no verified promise of {}", peer.name))?;
            if reply.node != peer.name || reply.to != self.local.node || reply.term != a.term || reply.refused.is_some() {
                return Err(format!("{}'s reply is not a promise to this node in term {}", peer.name, a.term));
            }
            let Some(promised) = reply.promised_ms else { return Err(format!("{} promised nothing", peer.name)) };
            let Some(rec) = s.promise_requests.iter().find(|r| r.peer == peer.name && r.nonce == reply.nonce && r.term == a.term) else {
                return Err(format!("{}'s promise answers no request this broker signed in this boot", peer.name));
            };
            if rec.at_ms < noticed_ms {
                return Err(format!("{}'s promise answers a request from before the answer's report", peer.name));
            }
            let len = Duration::from_millis(promised).min(self.timing.promise_for);
            let e = (Duration::from_millis(rec.at_ms) + len).saturating_sub(self.timing.promise_grace);
            end = Some(end.map_or(e, |x| x.min(e)));
        }
        end.ok_or_else(|| "no promise".into())
    }
}

/// A report's notice line on the broker's socket.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReportNotice {
    pub seq: u64,
}

/// Tell the broker at `socket` that report `seq` is sent now (the reporter,
/// immediately before the send). Blocking, with a short time limit.
pub fn send_report_notice(socket: &Path, seq: u64) -> Result<()> {
    use std::io::{BufRead, Write};
    let s = std::os::unix::net::UnixStream::connect(socket).with_context(|| format!("connecting to the signer broker at {}", socket.display()))?;
    s.set_read_timeout(Some(Duration::from_secs(2)))?;
    s.set_write_timeout(Some(Duration::from_secs(2)))?;
    let mut line = serde_json::to_vec(&serde_json::json!({ "report_notice": ReportNotice { seq } }))?;
    line.push(b'\n');
    (&s).write_all(&line)?;
    let mut out = String::new();
    std::io::BufReader::new(&s).read_line(&mut out)?;
    let v: serde_json::Value = serde_json::from_str(out.trim()).context("the signer broker's answer is not JSON")?;
    if let Some(e) = v.get("error").and_then(|e| e.as_str()) {
        anyhow::bail!("the signer broker refused the notice: {e}");
    }
    Ok(())
}

/// The reporter's notice for the workspace at `ws`: to the broker its
/// `[nodes] signer_socket` names; nothing without one. A failure is logged:
/// the report still goes (the broker then refuses primary-only requests
/// that rest on that report's answer).
pub fn notice_for_workspace(ws: &Path, seq: u64) {
    let Ok((nodes, _)) = crate::config::load_vault_sync(ws) else { return };
    let Some(socket) = nodes.signer_socket.as_deref() else { return };
    if let Err(e) = send_report_notice(&crate::config::expand_home(socket), seq) {
        tracing::warn!(err = %format!("{e:#}"), "swarm report: the signer broker did not take the report's notice");
    }
}
