//! The outage permit (ADR-049 package S2b): continuing on the peers'
//! promises while the decider cannot be reached.
//!
//! P uses the path only when (a) its last stored answer names P, (b) it
//! entered the path while that answer was still valid (it enters as soon as
//! one report fails), and (c) it has not lapsed out of the path since that
//! answer. On the path, every `[swarm] promise_every` P sends a signed
//! request (its term and its answer's list version) to every other node of
//! the list in its last answer, all at the same time, recording its
//! sleep-counting clock immediately before each send (`s_i`).
//!
//! Review S2b-02: the path continues only when a complete set of promises of
//! a round has ARRIVED before the current deadline, on P's own clock: the
//! stored answer's `until` for the first round, the committed end `E` after
//! it. Then `E = min over the round's promises of (s_i + L_i - promise_grace)`
//! is committed, where `L_i` is the smaller of the peer's stated length and
//! P's own `promise_for` (review S2b-04); a stated length below what an act
//! needs (`act_max + send_margin + promise_every + promise_grace`) counts as a
//! refusal. A promise that arrives at or after the deadline ends the path at
//! once, and a refusal ends the renewals: the path runs to the committed `E`
//! and then lapses. Once lapsed, the path is not entered again until a new
//! answer from the decider names P. P holds an outage permit for an action
//! of duration `d` at time `n` iff a committed `E` exists and `n + d +
//! send_margin < E`; `n >= E` ends the path (checked when each promise
//! arrives and again when a permit is computed). A report that reaches the
//! decider ends the path (the normal permit applies).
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

/// The format this build writes (2: the round rule of review S2b-02; a
/// state of format 1 reads as no path).
pub const OUTAGE_FORMAT: u32 = 2;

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
    /// The round of the latest promise (review S2b-02).
    #[serde(default)]
    pub round: u64,
    /// The latest counted promise exactly as the peer signed it: the
    /// signer broker verifies it itself (F-B, `node::signer_role`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reply: Option<Signed>,
}

impl PeerPromise {
    /// The end this promise gives the outage permit (`s + L - g`).
    fn end(&self, grace: Duration) -> Option<Duration> {
        self.sent_at_boot_ms.map(|s| (Duration::from_millis(s) + Duration::from_millis(self.length_ms)).saturating_sub(grace))
    }
}

/// The deadline the next complete set of promises must arrive before: the
/// committed `E`, or the answer's `until` before the first set.
fn deadline(s: &OutageState) -> Duration {
    Duration::from_millis(s.end_ms.unwrap_or(s.until_boot_ms))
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
    #[serde(default)]
    pub notice_started_wall: Option<i64>,
    #[serde(default)]
    pub clear_since_wall: Option<i64>,
    #[serde(default)]
    pub clear_last_wall: Option<i64>,
    #[serde(default)]
    pub notice_clear_complete: bool,
    pub format: u32,
    pub active: bool,
    /// The answer this path continues: its term and report number.
    pub term: u64,
    pub answer_seq: u64,
    pub boot_id: String,
    pub entered_at_boot_ms: u64,
    /// The stored answer's `until` at the entry: the first round's deadline.
    #[serde(default)]
    pub until_boot_ms: u64,
    /// The committed end `E` of the outage permit (review S2b-02).
    #[serde(default)]
    pub end_ms: Option<u64>,
    /// The round number.
    #[serde(default)]
    pub round: u64,
    /// A peer refused: no later promise of this path is counted.
    #[serde(default)]
    pub renewals_ended: bool,
    /// The report number of an answer whose path lapsed: no re-entry on it.
    pub lapsed_seq: Option<u64>,
    pub started_wall: i64,
    pub peers: Vec<PeerPromise>,
    /// Due when the path has run `outage_notice_after` (S13 sends it).
    pub notice: Option<OutageNotice>,
}

pub fn load(ws: &Path) -> OutageState {
    std::fs::read_to_string(ws.join(super::OUTAGE_FILE))
        .ok()
        .and_then(|t| serde_json::from_str::<OutageState>(&t).ok())
        .filter(|s| s.format == OUTAGE_FORMAT)
        .unwrap_or_default()
}

pub fn save(ws: &Path, s: &OutageState) -> Result<()> {
    let mut s = s.clone();
    s.format = OUTAGE_FORMAT;
    // The join of S4/S5 with S2b: one lock for every writer of the swarm's
    // state (`swarm::state::role_lock`).
    let _lock = super::state::role_lock(ws)?;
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
pub fn on_report_ok(ws: &Path) {on_report_ok_with(ws,&swarm_proto::clock::SystemClock)}
pub fn on_report_ok_with(ws: &Path, clock: &dyn Clock) {
    let mut s = load(ws);
    if s.started_wall!=0 && !s.notice_clear_complete {
        let local=Local::load(ws).ok();
        let hold=local.as_ref().and_then(|l|crate::config::parse_duration(&l.cfg.decider_outage_clear_hold).ok()).unwrap_or(Duration::from_secs(3600));
        let gap=local.as_ref().and_then(|l|l.cfg.timing().ok()).map(|t|3*(t.report_every+t.request_timeout)).unwrap_or(Duration::from_secs(30));
        if s.clear_last_wall.is_none_or(|last|clock.wall_ms().saturating_sub(last)>gap.as_millis() as i64) {
            s.clear_since_wall=Some(clock.wall_ms());
        }
        s.clear_last_wall=Some(clock.wall_ms());
        s.notice_clear_complete=s.clear_since_wall.is_some_and(|start|clock.wall_ms().saturating_sub(start)>=hold.as_millis() as i64);
        let _=save(ws,&s);
    }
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
    let same=s.started_wall!=0 && !s.notice_clear_complete;
    let notice_started_wall=Some(if same {s.notice_started_wall.unwrap_or(s.started_wall)} else {clock.wall_ms()});
    let state = OutageState {
        notice_started_wall,clear_since_wall:None,clear_last_wall:None,notice_clear_complete:false,
        format: OUTAGE_FORMAT,
        active: true,
        term: a.term,
        answer_seq: a.seq,
        boot_id: boot,
        entered_at_boot_ms: now.as_millis() as u64,
        until_boot_ms: until.as_millis() as u64,
        end_ms: None,
        round: 0,
        renewals_ended: false,
        lapsed_seq: None,
        started_wall: clock.wall_ms(),
        peers,
        notice: None,
    };
    save(ws, &state).is_ok()
}

/// The committed `E` of state `s` (review S2b-02); None before the first
/// complete set of promises.
pub fn end(s: &OutageState) -> Option<Duration> {
    s.end_ms.map(Duration::from_millis)
}

/// The outage permit's end for this node now, or why it holds none. Read by
/// the gate after the promise check (A7).
pub(super) fn permit_end(ws: &Path, local: &Local, clock: &dyn Clock) -> std::result::Result<Duration, Refusal> {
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
    let e = end(&s).ok_or(Refusal::PeersHaveNotPromised)?;
    if clock.now() >= e {
        // The committed end passed: the path lapses (S2b-02).
        leave(ws);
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

/// One round on the path: lapse when the deadline has passed or the
/// renewals ended; otherwise ask every peer at once, each `s_i` read
/// immediately before its own send, and commit a new `E` only when the
/// round's complete set of promises arrived before the deadline (S2b-02);
/// a promise that arrives at or after the deadline ends the path. The
/// notice becomes due after `outage_notice_after`. Does nothing when this
/// node is not on the path.
pub async fn round(ws: &Path, local: &Local, clock: &dyn Clock, key: &SigningKey, transport: &dyn PeerTransport) -> Result<()> {
    let mut s = load(ws);
    if !s.active {
        return Ok(());
    }
    let t = local.cfg.timing()?;
    let now = clock.now();
    if now >= deadline(&s) || s.renewals_ended {
        // (c) the lapse: the deadline passed, or a peer refused and the
        // committed end is all there is; the strict case until the decider
        // answers again (a still-running E is kept by the gate until then
        // only if renewals ended before it: leave at E).
        if now >= deadline(&s) {
            leave(ws);
            return Ok(());
        }
        return Ok(());
    }
    let Some((a, _)) = answer(ws, local, clock) else {
        leave(ws);
        return Ok(());
    };
    let due = deadline(&s);
    s.round += 1;
    let r = s.round;
    // What an ordinary act needs of a promise (review S2b-04).
    let needed = t.act_max + t.send_margin + t.promise_every + t.promise_grace;
    let asks = s.peers.iter().map(|p| p.node.clone()).collect::<Vec<_>>().into_iter().map(|peer| {
        let peer_key = a.nodes.iter().find(|n| n.name == peer).map(|n| n.public_key.clone());
        let req = super::promise::request(local, key, &peer, s.term, &a.list_version, clock);
        let nonce = serde_json::from_str::<serde_json::Value>(&req.body).ok().and_then(|v| v["nonce"].as_str().map(String::from)).unwrap_or_default();
        async move {
            // s_i: this peer's send time on this node's clock (§6), read
            // immediately before its own send.
            let sent = clock.now();
            let reply = transport.ask(&peer, &req).await;
            let arrived = clock.now();
            (peer, peer_key, nonce, sent, arrived, reply)
        }
    });
    let results = futures::future::join_all(asks).await;
    for (peer, peer_key, nonce, sent, arrived, reply) in results {
        let Some(p) = s.peers.iter_mut().find(|p| p.node == peer) else { continue };
        p.answered = false;
        let (Some(peer_key), Ok(signed)) = (peer_key, reply) else { continue };
        let Ok(rep) = wire::open::<PromiseReply>(&peer_key, local.instance, &signed) else { continue };
        if rep.node != peer || rep.to != local.node || rep.term != s.term || rep.nonce != nonce {
            continue;
        }
        p.answered = true;
        p.last_refusal = rep.refused;
        match (rep.refused, rep.promised_ms) {
            (None, Some(ms)) if Duration::from_millis(ms) >= needed => {
                // A promise that arrived at or after the deadline: the round
                // cannot complete in time; the path ends (S2b-02).
                if arrived >= due {
                    leave(ws);
                    return Ok(());
                }
                p.round = r;
                p.reply = Some(signed.clone());
                p.sent_at_boot_ms = Some(sent.as_millis() as u64);
                p.length_ms = ms.min(t.promise_for.as_millis() as u64);
            }
            // A refusal, or a promise too short to cover an act: no later
            // promise of this path counts.
            _ => s.renewals_ended = true,
        }
    }
    // A message stopped by a promise this node made meanwhile.
    if !load(ws).active {
        return Ok(());
    }
    if !s.renewals_ended && !s.peers.is_empty() && s.peers.iter().all(|p| p.round == r) {
        let e = s.peers.iter().filter_map(|p| p.end(t.promise_grace)).min();
        s.end_ms = e.map(|e| e.as_millis() as u64);
    }
    if s.notice.is_none() && now.saturating_sub(Duration::from_millis(s.entered_at_boot_ms)) >= t.outage_notice_after {
        s.notice = Some(OutageNotice {
            key: format!("swarm:decider-out:{}", s.notice_started_wall.unwrap_or(s.started_wall)),
            text: OUTAGE_NOTICE.replace("{primary}", &local.node),
            due_at_wall: clock.wall_ms(),
        });
    }
    save(ws, &s)
}
