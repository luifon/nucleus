//! The outage permit (ADR-049 package S2b): continuing on the peers'
//! promises while the decider cannot be reached.
//!
//! P uses the path only when (a) its last stored answer names P, (b) it
//! entered the path while that answer was still valid (it enters as soon as
//! one report fails), and (c) it has not lapsed out of the path since that
//! answer. On the path, every `[swarm] promise_every` P sends a signed
//! request to every other node of the list in its last answer, recording its
//! sleep-counting clock at each send (`s_i`). The outage permit ends at
//! `E = min over peers of (s_i + L_i - promise_grace)` over each peer's
//! latest promise; P holds an outage permit for an action of duration `d`
//! at time `n` iff every peer has promised and `n + d + send_margin < E`.
//! A peer that refuses or does not answer gives no new promise, so the
//! permit runs out at `E`; once `E` has passed the path lapses and P is in
//! the strict case until the decider answers again. A report that reaches
//! the decider ends the path (the normal permit applies).
//!
//! This is a lease renewed by every other node of the list, used only
//! during a decider outage (ADR-049 §2.2, §2.3, §2.7 as amended): unanimity,
//! not a majority; a missing peer leads to the strict case.
//!
//! The state is `memory/swarm/outage.json` (per machine, never cloned, not
//! writable by sessions). Decision D-S2b.1: after `outage_notice_after` on
//! the path, the outage's one WhatsApp message is due; this package stores
//! the code-owned text and the "due" state, package S13 sends it.

use std::path::Path;
use std::time::Duration;

use anyhow::Result;
use serde::{Deserialize, Serialize};
use swarm_proto::clock::Clock;
use swarm_proto::keys::SigningKey;
use swarm_proto::wire::{self, Answer, PromiseRefusal, PromiseReply, Signed};

use super::gate::Refusal;
use super::role::{self, Local};

/// The format this build writes.
pub const OUTAGE_FORMAT: u32 = 1;

/// D-S2b.1's message, filled with the primary's name (code-owned).
pub const OUTAGE_NOTICE: &str = "The decider cannot be reached from any node; Nucleus continues on {primary}.";

/// A peer's latest promise to this node.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PeerPromise {
    pub node: String,
    /// This node's sleep-counting clock when it sent the request that the
    /// latest promise answered.
    pub sent_at_boot_ms: Option<u64>,
    pub length_ms: u64,
    /// The latest refusal, or "no answer" (`None` with `answered = false`).
    pub last_refusal: Option<PromiseRefusal>,
    pub answered: bool,
}

impl PeerPromise {
    /// The end this promise gives the outage permit (`s + L - g`).
    fn end(&self, grace: Duration) -> Option<Duration> {
        self.sent_at_boot_ms.map(|s| (Duration::from_millis(s) + Duration::from_millis(self.length_ms)).saturating_sub(grace))
    }
}

/// The one message of an outage (D-S2b.1).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OutageNotice {
    /// The dedup key S13 sends it under.
    pub key: String,
    pub text: String,
    pub due_at_wall: i64,
}

/// The path's state.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct OutageState {
    pub format: u32,
    pub active: bool,
    /// The answer this path continues: its term and report number.
    pub term: u64,
    pub answer_seq: u64,
    pub boot_id: String,
    pub entered_at_boot_ms: u64,
    /// The report number of an answer whose path lapsed: no re-entry on it.
    pub lapsed_seq: Option<u64>,
    pub started_wall: i64,
    pub peers: Vec<PeerPromise>,
    /// Due when the path has run `outage_notice_after` (S13 sends it).
    pub notice: Option<OutageNotice>,
}

pub fn load(ws: &Path) -> OutageState {
    std::fs::read_to_string(ws.join(super::OUTAGE_FILE)).ok().and_then(|t| serde_json::from_str(&t).ok()).unwrap_or_default()
}

pub fn save(ws: &Path, s: &OutageState) -> Result<()> {
    let mut s = s.clone();
    s.format = OUTAGE_FORMAT;
    role::write_private(&ws.join(super::OUTAGE_FILE), &serde_json::to_vec(&s)?)
}

/// Whether this node is on the outage path.
pub fn on_path(ws: &Path) -> bool {
    load(ws).active
}

/// Leave the path without re-entry on the same answer (a node that made a
/// promise, or whose path lapsed).
pub fn leave(ws: &Path) {
    let mut s = load(ws);
    if s.active {
        s.active = false;
        s.lapsed_seq = Some(s.answer_seq);
        let _ = save(ws, &s);
    }
}

/// The stored answer, verified, and its `until`.
fn answer(ws: &Path, local: &Local, clock: &dyn Clock) -> Option<(Answer, Duration)> {
    let stored = role::load(ws).ok().flatten()?;
    super::gate::evaluate(&stored, local, clock).ok()
}

/// A report reached the decider: the path ends; a message that was not due
/// yet is not needed.
pub fn on_report_ok(ws: &Path) {
    let mut s = load(ws);
    if s.active || s.notice.is_some() {
        s.active = false;
        s.notice = None;
        let _ = save(ws, &s);
    }
}

/// A report failed: enter the path when the stored answer names this node,
/// is still valid, and has not lapsed. Returns whether this node is on the
/// path now.
pub fn on_report_failed(ws: &Path, local: &Local, clock: &dyn Clock) -> bool {
    if !local.cfg.outage_path {
        return false;
    }
    let s = load(ws);
    if s.active {
        return true;
    }
    let Some((a, until)) = answer(ws, local, clock) else { return false };
    let now = clock.now();
    if a.primary.as_deref() != Some(local.node.as_str()) || now >= until || s.lapsed_seq == Some(a.seq) {
        return false;
    }
    let Some(boot) = clock.boot_id() else { return false };
    let peers = a.nodes.iter().filter(|n| n.name != local.node).map(|n| PeerPromise { node: n.name.clone(), ..Default::default() }).collect();
    let state = OutageState {
        format: OUTAGE_FORMAT,
        active: true,
        term: a.term,
        answer_seq: a.seq,
        boot_id: boot,
        entered_at_boot_ms: now.as_millis() as u64,
        lapsed_seq: None,
        started_wall: clock.wall_ms(),
        peers,
        notice: None,
    };
    save(ws, &state).is_ok()
}

/// `E` of state `s`: the earliest end of the peers' latest promises, minus
/// the grace; None while a peer has none.
pub fn end(s: &OutageState, grace: Duration) -> Option<Duration> {
    s.peers.iter().map(|p| p.end(grace)).collect::<Option<Vec<_>>>().and_then(|v| v.into_iter().min())
}

/// The outage permit's end for this node now, or why it holds none. Read by
/// the gate after the promise check (A7).
pub fn permit_end(ws: &Path, local: &Local, clock: &dyn Clock) -> std::result::Result<Duration, Refusal> {
    if !local.cfg.outage_path {
        return Err(Refusal::OutageOff);
    }
    let s = load(ws);
    if !s.active {
        return Err(Refusal::NotOnOutagePath);
    }
    if clock.boot_id().as_deref() != Some(s.boot_id.as_str()) {
        return Err(Refusal::Rebooted);
    }
    let Some((a, until)) = answer(ws, local, clock) else { return Err(Refusal::NotOnOutagePath) };
    // (a) the last answer names this node, it is the answer the path
    // continues, and (b) the path was entered while it was valid.
    if a.primary.as_deref() != Some(local.node.as_str()) || a.term != s.term || a.seq != s.answer_seq || Duration::from_millis(s.entered_at_boot_ms) >= until {
        return Err(Refusal::NotOnOutagePath);
    }
    let grace = local.cfg.timing().map_err(|_| Refusal::Settings)?.promise_grace;
    let e = end(&s, grace).ok_or(Refusal::PeersHaveNotPromised)?;
    if clock.now() >= e {
        return Err(Refusal::OutageEnded);
    }
    Ok(e)
}

/// Where promise requests go (the node daemon's route on each peer, or a
/// test's simulation).
#[async_trait::async_trait]
pub trait PeerTransport: Send + Sync {
    async fn ask(&self, peer: &str, request: &Signed) -> std::result::Result<Signed, String>;
}

/// One round on the path: lapse when `E` has passed, otherwise ask every
/// peer again and record the promises; the notice becomes due after
/// `outage_notice_after`. Does nothing when this node is not on the path.
pub async fn round(ws: &Path, local: &Local, clock: &dyn Clock, key: &SigningKey, transport: &dyn PeerTransport) -> Result<()> {
    let mut s = load(ws);
    if !s.active {
        return Ok(());
    }
    let t = local.cfg.timing()?;
    // (c) the lapse: the permit ran out (or never existed and the answer
    // expired); the strict case until the decider answers again.
    let now = clock.now();
    let lapsed = match end(&s, t.promise_grace) {
        Some(e) => now >= e,
        None => answer(ws, local, clock).is_none_or(|(_, until)| now >= until),
    };
    if lapsed {
        leave(ws);
        return Ok(());
    }
    let Some((a, _)) = answer(ws, local, clock) else {
        leave(ws);
        return Ok(());
    };
    for i in 0..s.peers.len() {
        let peer = s.peers[i].node.clone();
        let Some(peer_key) = a.nodes.iter().find(|n| n.name == peer).map(|n| n.public_key.clone()) else { continue };
        let req = super::promise::request(local, key, &peer, s.term, clock);
        let nonce = wire::claimed_node(&req).map(|_| serde_json::from_str::<serde_json::Value>(&req.body).ok()).flatten().and_then(|v| v["nonce"].as_str().map(String::from)).unwrap_or_default();
        // s_i: the send time on this node's clock (§6).
        let sent = clock.now();
        let reply = transport.ask(&peer, &req).await;
        let p = &mut s.peers[i];
        p.answered = false;
        let Ok(signed) = reply else { continue };
        let Ok(r) = wire::open::<PromiseReply>(&peer_key, local.instance, &signed) else { continue };
        if r.node != peer || r.to != local.node || r.term != s.term || r.nonce != nonce {
            continue;
        }
        p.answered = true;
        p.last_refusal = r.refused;
        if let (None, Some(ms)) = (r.refused, r.promised_ms) {
            p.sent_at_boot_ms = Some(sent.as_millis() as u64);
            p.length_ms = ms;
        }
    }
    // A message stopped by a promise this node made meanwhile.
    if !load(ws).active {
        return Ok(());
    }
    if s.notice.is_none() && now.saturating_sub(Duration::from_millis(s.entered_at_boot_ms)) >= t.outage_notice_after {
        s.notice = Some(OutageNotice {
            key: format!("swarm:decider-out:{}", s.started_wall),
            text: OUTAGE_NOTICE.replace("{primary}", &local.node),
            due_at_wall: clock.wall_ms(),
        });
    }
    save(ws, &s)
}
