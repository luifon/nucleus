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
//! promise of this boot binds for its own stored length. A promise stored in
//! another boot, or a file that cannot be read or is of an unknown format,
//! counts as running for `MAX_PROMISE` from the moment it is read (review
//! S2b-03): the boot clock started again and a setting may have changed, so
//! the elapsed time and the length are unknown (the record is rewritten with
//! this boot and now).
//!
//! Review S2b-01: Q also refuses when it has stored an answer of a higher
//! term than P's (whoever it names) and when its stored answer's list
//! version differs from the one P's request carries.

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
    // One lock for every writer of the swarm's state (`swarm::state`).
    let _lock = super::state::role_lock(ws)?;
    role::write_private(&ws.join(super::PROMISE_FILE), &serde_json::to_vec(p)?)
}

/// The stored promise's effect now (assumption A7): Err when it forbids
/// every permit. A record of this boot binds until its own end (its stored
/// length, review S2b-03). A record of another boot, or one that cannot be
/// read or is of an unknown format, binds for [`MAX_PROMISE`] from now (the
/// longest promise any setting allows: its length on the old clock cannot be
/// trusted); the record is rewritten with this boot and now, and when it
/// cannot be, the permit is refused all the same.
pub fn check(ws: &Path, clock: &dyn Clock) -> std::result::Result<(), Refusal> {
    let now = clock.now();
    let boot = clock.boot_id();
    // The one role lock (the join): the load, compare and store never
    // interleave with another writer.
    let decided = (|| -> Result<std::result::Result<(), Refusal>> {
        let _lock = super::state::role_lock(ws)?;
        let p = match binding(ws, now, boot.as_deref()) {
            Binding::None => return Ok(Ok(())),
            Binding::ThisBoot(p) => p,
            Binding::Replaced { unreadable, .. } => {
                return Ok(Err(if unreadable { Refusal::PromiseUnreadable } else { Refusal::PromiseOtherBoot }));
            }
            Binding::NoBoot => return Ok(Err(Refusal::PromiseOtherBoot)),
        };
        Ok(if now < p.end() { Err(Refusal::PromiseRunning { remaining: p.end() - now }) } else { Ok(()) })
    })();
    decided.unwrap_or(Err(Refusal::PromiseUnreadable))
}

/// The stored promise as it binds now (the one function every path uses,
/// review S2b-03r; the caller holds the role lock).
enum Binding {
    /// No promise is stored.
    None,
    /// A record of this boot: it binds until its own end.
    ThisBoot(PromiseRecord),
    /// A record of another boot, or one that cannot be read: it was
    /// replaced by a record of [`MAX_PROMISE`] from now on this clock (or,
    /// when that cannot be written, binds all the same: the caller refuses).
    Replaced { record: PromiseRecord, unreadable: bool },
    /// This machine's boot identity cannot be read.
    NoBoot,
}

fn binding(ws: &Path, now: Duration, boot: Option<&str>) -> Binding {
    let unreadable = match load(ws) {
        Ok(None) => return Binding::None,
        Ok(Some(p)) if boot == Some(p.boot_id.as_str()) => return Binding::ThisBoot(p),
        Ok(Some(_)) => false,
        Err(()) => true,
    };
    let Some(boot) = boot else { return Binding::NoBoot };
    let record = PromiseRecord {
        format: PROMISE_FORMAT,
        boot_id: boot.to_string(),
        made_at_boot_ms: now.as_millis() as u64,
        length_ms: MAX_PROMISE.as_millis() as u64,
        to: String::new(),
        to_term: 0,
    };
    let _ = store(ws, &record);
    Binding::Replaced { record, unreadable }
}

/// The longest promise (`swarm_proto::wire::MAX_PROMISE_MS`).
pub const MAX_PROMISE: Duration = Duration::from_millis(swarm_proto::wire::MAX_PROMISE_MS);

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
    // A8: store first; a running promise that ends later is kept. Under the
    // role lock (review S2b-05, one lock since the join): two requests never
    // interleave their load, compare and store.
    (|| -> Result<()> {
        let _lock = super::state::role_lock(ws)?;
        let now = clock.now();
        let mut p = PromiseRecord {
            format: PROMISE_FORMAT,
            boot_id: boot.clone(),
            made_at_boot_ms: now.as_millis() as u64,
            length_ms: t.promise_for.as_millis() as u64,
            to: req.node.clone(),
            to_term: req.term,
        };
        // Review S2b-03r: a record of another boot or an unreadable one
        // binds for the longest promise from now, as in `check`.
        match binding(ws, now, Some(&boot)) {
            Binding::ThisBoot(old) | Binding::Replaced { record: old, .. } if old.end() > p.end() => p = old,
            _ => {}
        }
        store(ws, &p)
    })()?;
    // Then the checks.
    let mine = stored_answer(ws, local);
    let refused = if probe().await {
        Some(PromiseRefusal::ReachesDecider)
    } else if names_me_at_or_above(ws, local, clock, req.term) {
        Some(PromiseRefusal::NamesMe)
    } else if mine.as_ref().is_some_and(|(_, highest)| *highest > req.term) {
        // Review S2b-01: an answer of a higher term, whoever it names.
        Some(PromiseRefusal::HigherTerm)
    } else if mine.as_ref().is_none_or(|(a, _)| a.list_version != req.list_version) {
        // Review S2b-01: the requester's list is not this node's.
        Some(PromiseRefusal::OtherList)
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

/// This node's stored, verified answer and the highest term it has stored.
fn stored_answer(ws: &Path, local: &Local) -> Option<(Answer, u64)> {
    let stored = role::load(ws).ok().flatten()?;
    let a: Answer = wire::open(&local.cfg.decider_key, local.instance, &stored.answer).ok()?;
    let highest = stored.highest_term.max(a.term);
    Some((a, highest))
}

/// A promise request from `local` to `peer` under term `term` and list
/// version `list_version` (of the answer the request serves under).
pub fn request(local: &Local, key: &SigningKey, peer: &str, term: u64, list_version: &str, clock: &dyn Clock) -> Signed {
    let nonce = {
        use ring::rand::SecureRandom;
        let mut b = [0u8; 16];
        ring::rand::SystemRandom::new().fill(&mut b).expect("system random");
        b.iter().map(|x| format!("{x:02x}")).collect::<String>()
    };
    let r = PromiseRequest {
        node: local.node.clone(),
        to: peer.into(),
        instance_kind: local.instance,
        term,
        list_version: list_version.to_string(),
        sent_at_wall: clock.wall_ms(),
        nonce,
    };
    wire::seal(key, &r)
}
