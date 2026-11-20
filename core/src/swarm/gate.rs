//! The permit (ADR-049 §2.3, §6): the one function every outward action
//! calls immediately before it starts (package S3 puts it at every outward
//! call site; until then only tests and `nucleus swarm status` call it).
//!
//! A node holds a permit for an action of maximum duration `d` at time `n`
//! (its sleep-counting clock) iff the stored answer verifies with the
//! decider's key, is for this node and this instance kind, names this node,
//! was stored in this boot, no stored promise runs (assumption A7, package
//! S2b), and `n + d + m < until`, where `until` is the clock's reading when
//! the report was SENT plus the answer's validity and `m` is `[swarm]
//! send_margin`. No wall clock takes part.
//!
//! With `[swarm] enabled = false` the permit is always given and nothing is
//! read: an instance without a decider acts as today.

use std::path::Path;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use swarm_proto::clock::Clock;
use swarm_proto::wire::{self, Answer, Note};

use super::role::{self, Local, Role, StoredAnswer};

/// What kind of outward action asks (code-owned; S3 adds its call sites).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ActionKind {
    WhatsAppSend,
    DiscordSend,
    NtfyPublish,
    GitNetwork,
    GitHubWrite,
    CalendarSession,
    MailSweep,
    NodeCall,
    CloneTransfer,
    /// `nucleus swarm status`'s question "would an action get a permit".
    StatusProbe,
}

/// An outward action: its kind and its hard time limit.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Action {
    pub kind: ActionKind,
    pub max: Duration,
}

/// A permit: the action may start now and must end before `deadline` on
/// the sleep-counting clock (None with `[swarm]` off).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Permit {
    pub kind: ActionKind,
    pub term: u64,
    pub deadline: Option<Duration>,
}

/// Why no permit was given (code-owned texts, [`Refusal::text`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Refusal {
    /// The swarm settings cannot be read.
    Settings,
    /// `[swarm] decider_key` is not a public key.
    NoDeciderKey,
    /// No answer has been stored.
    NoAnswer,
    /// The stored answer cannot be read.
    Unreadable,
    /// The stored answer's signature does not verify with the decider's key
    /// for this instance kind.
    BadSignature,
    /// The stored answer is for another node.
    OtherNode,
    /// This machine's boot identity cannot be read.
    BootIdUnknown,
    /// The answer was stored before this machine's last boot.
    Rebooted,
    /// The sleep-counting clock reads less than at sending (a clock that
    /// cannot be trusted).
    ClockBehind,
    /// The answer's term is lower than the highest term stored.
    LowerTerm { term: u64, highest: u64 },
    /// The answer names nobody.
    NamesNobody { term: u64, note: Option<Note> },
    /// The answer names another node.
    NamesOther { primary: String, term: u64 },
    /// The answer's validity has ended.
    Expired { term: u64 },
    /// Less validity remains than the action's limit plus the margin.
    TooShort { term: u64, remaining: Duration, needed: Duration },
    /// A promise this node made runs (package S2b).
    PromiseRunning { remaining: Duration },
    /// A promise from before this machine's last boot is stored.
    PromiseOtherBoot,
    /// A stored promise cannot be read.
    PromiseUnreadable,
}

fn secs(d: Duration) -> String {
    format!("{:.1} s", d.as_secs_f64())
}

impl Refusal {
    pub fn text(&self) -> String {
        match self {
            Self::Settings => "the [swarm] settings cannot be read".into(),
            Self::NoDeciderKey => "[swarm] decider_key is not set to the decider's public key".into(),
            Self::NoAnswer => "no answer from the decider has been stored".into(),
            Self::Unreadable => "the stored answer cannot be read".into(),
            Self::BadSignature => "the stored answer's signature does not verify with the decider's key".into(),
            Self::OtherNode => "the stored answer is for another node".into(),
            Self::BootIdUnknown => "this machine's boot identity cannot be read".into(),
            Self::Rebooted => "the stored answer is from before this machine's last boot".into(),
            Self::ClockBehind => "the clock reads less than when the report was sent".into(),
            Self::LowerTerm { term, highest } => format!("the stored answer's term {term} is lower than the highest term seen, {highest}"),
            Self::NamesNobody { term, note } => match note {
                Some(n) => format!("the decider names nobody in term {term}: {}", n.text()),
                None => format!("the decider names nobody in term {term}"),
            },
            Self::NamesOther { primary, term } => format!("the decider names {primary} as primary in term {term}"),
            Self::Expired { term } => format!("the answer of term {term} is no longer valid"),
            Self::TooShort { term, remaining, needed } => {
                format!("term {term}: {} of validity remain, the action needs {}", secs(*remaining), secs(*needed))
            }
            Self::PromiseRunning { remaining } => format!("a promise to take no permit runs for {} more", secs(*remaining)),
            Self::PromiseOtherBoot => "a promise from before this machine's last boot is stored".into(),
            Self::PromiseUnreadable => "a stored promise cannot be read".into(),
        }
    }
}

/// A promise this node made to take no permit (package S2b writes it; every
/// permit reads it, assumption A7).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PromiseRecord {
    pub format: u32,
    pub boot_id: String,
    pub made_at_boot_ms: u64,
    pub length_ms: u64,
}

/// The stored promise's effect now: Err when it forbids every permit.
pub fn promise_check(ws: &Path, clock: &dyn Clock) -> Result<(), Refusal> {
    let text = match std::fs::read_to_string(ws.join(super::PROMISE_FILE)) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(_) => return Err(Refusal::PromiseUnreadable),
    };
    let p: PromiseRecord = serde_json::from_str(&text).map_err(|_| Refusal::PromiseUnreadable)?;
    if p.format != 1 {
        return Err(Refusal::PromiseUnreadable);
    }
    // Another boot: the elapsed time is unknown (S2b decides how long it
    // waits); a boot id that cannot be read counts the same.
    if clock.boot_id().as_deref() != Some(p.boot_id.as_str()) {
        return Err(Refusal::PromiseOtherBoot);
    }
    let end = Duration::from_millis(p.made_at_boot_ms.saturating_add(p.length_ms));
    let now = clock.now();
    if now < end {
        return Err(Refusal::PromiseRunning { remaining: end - now });
    }
    Ok(())
}

/// The stored answer checked against this node and the clock: the answer
/// and its `until`, or why it cannot be used.
pub fn evaluate(stored: &StoredAnswer, local: &Local, clock: &dyn Clock) -> Result<(Answer, Duration), Refusal> {
    if !swarm_proto::keys::valid_public_key(&local.cfg.decider_key) {
        return Err(Refusal::NoDeciderKey);
    }
    let a: Answer = wire::open(&local.cfg.decider_key, local.instance, &stored.answer).map_err(|_| Refusal::BadSignature)?;
    if a.to != local.node {
        return Err(Refusal::OtherNode);
    }
    let boot = clock.boot_id().ok_or(Refusal::BootIdUnknown)?;
    if boot != stored.boot_id {
        return Err(Refusal::Rebooted);
    }
    if a.term < stored.highest_term {
        return Err(Refusal::LowerTerm { term: a.term, highest: stored.highest_term });
    }
    let sent = Duration::from_millis(stored.sent_at_boot_ms);
    if clock.now() < sent {
        return Err(Refusal::ClockBehind);
    }
    Ok((a.clone(), sent + Duration::from_millis(a.validity_ms)))
}

/// The role from the stored answer (with `[swarm]` on).
pub fn role_with(ws: &Path, local: &Local, clock: &dyn Clock) -> Role {
    let not = |primary, term, why| Role::NotPrimary { primary, term, why };
    let stored = match role::load(ws) {
        Ok(Some(s)) => s,
        Ok(None) => return not(None, 0, Refusal::NoAnswer),
        Err(_) => return not(None, 0, Refusal::Unreadable),
    };
    match evaluate(&stored, local, clock) {
        Err(why) => not(None, stored.highest_term, why),
        Ok((a, until)) => match a.primary.as_deref() {
            Some(p) if p == local.node => {
                let now = clock.now();
                if now < until {
                    Role::Primary { term: a.term, remaining: until - now }
                } else {
                    not(Some(p.to_string()), a.term, Refusal::Expired { term: a.term })
                }
            }
            Some(p) => not(Some(p.to_string()), a.term, Refusal::NamesOther { primary: p.to_string(), term: a.term }),
            None => not(None, a.term, Refusal::NamesNobody { term: a.term, note: a.note }),
        },
    }
}

/// The permit for `action`, with this machine's clocks.
pub fn permit(ws: &Path, action: &Action) -> Result<Permit, Refusal> {
    let local = Local::load(ws).map_err(|_| Refusal::Settings)?;
    if !local.cfg.enabled {
        return Ok(Permit { kind: action.kind, term: 0, deadline: None });
    }
    permit_with(ws, &local, &swarm_proto::clock::SystemClock, action)
}

/// [`permit`] with given settings and clock (`[swarm]` on).
pub fn permit_with(ws: &Path, local: &Local, clock: &dyn Clock, action: &Action) -> Result<Permit, Refusal> {
    // A7: the promise first; it forbids every permit whatever the answer.
    promise_check(ws, clock)?;
    let margin = local.cfg.timing().map_err(|_| Refusal::Settings)?.send_margin;
    match role_with(ws, local, clock) {
        Role::Primary { term, remaining } => {
            let needed = action.max + margin;
            // n + d + m < until.
            if needed < remaining {
                Ok(Permit { kind: action.kind, term, deadline: Some(clock.now() + action.max) })
            } else {
                Err(Refusal::TooShort { term, remaining, needed })
            }
        }
        Role::NotPrimary { why, .. } => Err(why),
        Role::Off => Ok(Permit { kind: action.kind, term: 0, deadline: None }),
    }
}
