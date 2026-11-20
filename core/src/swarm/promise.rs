//! The promise (ADR-049 package S2b): a node Q promises, at the request of
//! the node P that continues on promises during a decider outage, to take no
//! permit of any kind for `[swarm] promise_for` (L).
//!
//! Order (assumption A8): Q stores the promise first
//! (`memory/swarm/promise.json`, written whole: a temporary file, flushed,
//! renamed, the folder flushed), and only then checks whether it may make
//! it. It answers "promised" only when (1) its own probe of the decider
//! fails, (2) its last stored answer does not name it with a term equal to or
//! higher than P's (the term rule of the plan, replacing "holds no answer
//! that names it"), and (3) it is not itself continuing on promises.
//! Otherwise it answers with the reason. The stored promise stays in force in
//! both cases until its end, so a permit taken between the check and the
//! store is impossible.
//!
//! Every permit reads the promise first ([`check`], assumption A7). A
//! promise stored in another boot, or a file that cannot be read, counts as
//! running for a full L from the moment it is read: the boot clock started
//! again, so the elapsed time is unknown (the record is rewritten with this
//! boot and now).

use std::path::Path;
use std::time::Duration;

use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use swarm_proto::clock::Clock;
use swarm_proto::keys::SigningKey;
use swarm_proto::wire::{self, Answer, PromiseRefusal, PromiseReply, PromiseRequest, Signed};

use super::gate::Refusal;
use super::role::{self, Local};

/// The format this build writes.
pub const PROMISE_FORMAT: u32 = 1;

/// A stored promise.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PromiseRecord {
    pub format: u32,
    pub boot_id: String,
    pub made_at_boot_ms: u64,
    pub length_ms: u64,
    /// The node it was made to, and that node's term (empty when it was
    /// written because the earlier record could not be used).
    #[serde(default)]
    pub to: String,
    #[serde(default)]
    pub to_term: u64,
}

impl PromiseRecord {
    pub fn end(&self) -> Duration {
        Duration::from_millis(self.made_at_boot_ms.saturating_add(self.length_ms))
    }
}

fn load(ws: &Path) -> std::result::Result<Option<PromiseRecord>, ()> {
    match std::fs::read_to_string(ws.join(super::PROMISE_FILE)) {
        Ok(t) => serde_json::from_str::<PromiseRecord>(&t).ok().filter(|p| p.format == PROMISE_FORMAT).map(Some).ok_or(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(_) => Err(()),
    }
}

/// Store `p` (A8: flushed before anything else happens).
pub fn store(ws: &Path, p: &PromiseRecord) -> Result<()> {
    role::write_private(&ws.join(super::PROMISE_FILE), &serde_json::to_vec(p)?)
}

/// The stored promise's effect now (assumption A7): Err when it forbids
/// every permit. `length` is L, for a promise of another boot or an
/// unreadable record, which then runs a full L from now (the record is
/// rewritten; when it cannot be, the permit is refused all the same).
pub fn check(ws: &Path, clock: &dyn Clock, length: Duration) -> std::result::Result<(), Refusal> {
    let now = clock.now();
    let boot = clock.boot_id();
    let usable = match load(ws) {
        Ok(None) => return Ok(()),
        Ok(Some(p)) if boot.as_deref() == Some(p.boot_id.as_str()) => Some(p),
        _ => None,
    };
    let p = match usable {
        Some(p) => p,
        None => {
            // Another boot, an unreadable record, or no boot id: a full L
            // from now.
            let Some(boot) = boot else { return Err(Refusal::PromiseOtherBoot) };
            let p = PromiseRecord {
                format: PROMISE_FORMAT,
                boot_id: boot,
                made_at_boot_ms: now.as_millis() as u64,
                length_ms: length.as_millis() as u64,
                to: String::new(),
                to_term: 0,
            };
            let _ = store(ws, &p);
            return Err(Refusal::PromiseOtherBoot);
        }
    };
    if now < p.end() {
        return Err(Refusal::PromiseRunning { remaining: p.end() - now });
    }
    Ok(())
}

/// The decider-signed answer this node holds and the public key it lists
/// for `node` (the one source of the peers' keys).
fn key_from_answer(ws: &Path, local: &Local, node: &str) -> Result<(Answer, String)> {
    let stored = role::load(ws).map_err(anyhow::Error::msg)?.context("no stored answer: no list of the nodes' keys")?;
    let a: Answer = wire::open(&local.cfg.decider_key, local.instance, &stored.answer).map_err(|e| anyhow::anyhow!("the stored answer: {e}"))?;
    let key = a.nodes.iter().find(|n| n.name == node).map(|n| n.public_key.clone()).with_context(|| format!("{node} is not in the list"))?;
    Ok((a, key))
}

/// The replay window of a promise request (as the node protocol's).
pub const REQUEST_WINDOW_MS: i64 = 60_000;

/// Answer a promise request (the node daemon's route runs this, D-S2b.2).
/// `probe` tries one report to the decider and says whether it reached it.
/// `on_path`: whether this node is continuing on promises itself.
pub async fn answer_request<F, Fut>(ws: &Path, local: &Local, clock: &dyn Clock, key: &SigningKey, signed: &Signed, probe: F) -> Result<Signed>
where
    F: FnOnce() -> Fut,
    Fut: std::future::Future<Output = bool>,
{
    if !local.cfg.enabled {
        bail!("[swarm] is off on this node; it makes no promise");
    }
    let t = local.cfg.timing()?;
    let from = wire::claimed_node(signed).context("not a promise request")?;
    let (_, from_key) = key_from_answer(ws, local, &from)?;
    let req: PromiseRequest = wire::open(&from_key, local.instance, signed).map_err(|e| anyhow::anyhow!("the promise request: {e}"))?;
    if req.to != local.node {
        bail!("the promise request is for {}", req.to);
    }
    if (clock.wall_ms() - req.sent_at_wall).abs() > REQUEST_WINDOW_MS {
        bail!("the promise request is outside the time window");
    }
    let boot = clock.boot_id().context("this machine's boot identity cannot be read")?;
    // A8: store first; a running promise that ends later is kept.
    let now = clock.now();
    let mut p = PromiseRecord {
        format: PROMISE_FORMAT,
        boot_id: boot.clone(),
        made_at_boot_ms: now.as_millis() as u64,
        length_ms: t.promise_for.as_millis() as u64,
        to: req.node.clone(),
        to_term: req.term,
    };
    if let Ok(Some(old)) = load(ws) {
        if old.boot_id == boot && old.end() > p.end() {
            p = old;
        }
    }
    store(ws, &p)?;
    // Then the checks.
    let refused = if probe().await {
        Some(PromiseRefusal::ReachesDecider)
    } else if names_me_at_or_above(ws, local, clock, req.term) {
        Some(PromiseRefusal::NamesMe)
    } else if super::outage::on_path(ws) {
        Some(PromiseRefusal::OnPath)
    } else {
        None
    };
    // A node that promised ends its own path (the promise blocks every
    // permit, A7); the record says so for its reporter.
    super::outage::leave(ws);
    let reply = PromiseReply {
        node: local.node.clone(),
        to: req.node,
        instance_kind: local.instance,
        term: req.term,
        nonce: req.nonce,
        promised_ms: refused.is_none().then_some(t.promise_for.as_millis() as u64),
        refused,
    };
    Ok(wire::seal(key, &reply))
}

/// Whether this node's last stored answer names it with a term at or above
/// `term` (the term rule, D-S2b.4). The answer's validity does not matter.
fn names_me_at_or_above(ws: &Path, local: &Local, clock: &dyn Clock, term: u64) -> bool {
    let Ok(Some(stored)) = role::load(ws) else { return false };
    let _ = clock;
    match wire::open::<Answer>(&local.cfg.decider_key, local.instance, &stored.answer) {
        Ok(a) => a.to == local.node && a.primary.as_deref() == Some(local.node.as_str()) && a.term >= term,
        Err(_) => false,
    }
}

/// A promise request from `local` to `peer` under term `term`.
pub fn request(local: &Local, key: &SigningKey, peer: &str, term: u64, clock: &dyn Clock) -> Signed {
    let nonce = {
        use ring::rand::SecureRandom;
        let mut b = [0u8; 16];
        ring::rand::SystemRandom::new().fill(&mut b).expect("system random");
        b.iter().map(|x| format!("{x:02x}")).collect::<String>()
    };
    let r = PromiseRequest { node: local.node.clone(), to: peer.into(), instance_kind: local.instance, term, sent_at_wall: clock.wall_ms(), nonce };
    wire::seal(key, &r)
}
