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

use swarm_proto::clock::Clock;
use swarm_proto::wire::{self, Answer, Note};

use super::role::{self, Local, Role, StoredAnswer};

/// The permit of a control tick (review S2-01): `[swarm] control_tick_max`
/// through [`permit`].
pub fn control_permit(ws: &Path) -> Result<Permit, Refusal> {
    let max = Local::load(ws).ok().and_then(|l| l.cfg.timing().ok()).map(|t| t.control_tick_max).unwrap_or(Duration::from_secs(40));
    permit(ws, &Action { kind: ActionKind::ControlTick, max })
}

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
    /// A control tick: intake, the work tick (review S2-01; its maximum is
    /// `[swarm] control_tick_max`).
    ControlTick,
}

/// An outward action: its kind and its hard time limit.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Action {
    pub kind: ActionKind,
    pub max: Duration,
}

/// A permit: the action may start now and must end before its deadline on
/// the sleep-counting clock (none with `[swarm]` off). Built only by this
/// module (review S2-04): private fields, no `Clone`, so holding one means
/// the check ran.
#[derive(Debug, PartialEq, Eq)]
pub struct Permit {
    kind: ActionKind,
    term: u64,
    deadline: Option<Duration>,
}

impl Permit {
    pub fn kind(&self) -> ActionKind {
        self.kind
    }
    pub fn term(&self) -> u64 {
        self.term
    }
    /// The sleep-counting clock's reading the action must end before; None
    /// only with `[swarm]` off ("not in a swarm: allowed").
    pub fn deadline(&self) -> Option<Duration> {
        self.deadline
    }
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
    /// `[swarm] outage_path = false`: the strict case only.
    OutageOff,
    /// This node is not on the outage path (S2b).
    NotOnOutagePath,
    /// Not every other node of the list has promised yet.
    PeersHaveNotPromised,
    /// The outage permit's end E has passed.
    OutageEnded,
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
            Self::OutageOff => "the outage path is off ([swarm] outage_path = false)".into(),
            Self::NotOnOutagePath => "this node is not continuing on promises".into(),
            Self::PeersHaveNotPromised => "not every other node of the list has promised".into(),
            Self::OutageEnded => "the outage permit's end has passed".into(),
        }
    }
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
pub fn role_for_display(ws: &Path, local: &Local, clock: &dyn Clock) -> Role {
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

/// The permit for `action`, with this machine's clocks. With `[swarm]` off
/// the answer is "not in a swarm: allowed" (no deadline); this is the only
/// path to a permit without a deadline, and it is not reachable with
/// `[swarm]` on.
pub fn permit(ws: &Path, action: &Action) -> Result<Permit, Refusal> {
    let local = Local::load(ws).map_err(|_| Refusal::Settings)?;
    if !local.cfg.enabled {
        return Ok(Permit { kind: action.kind, term: 0, deadline: None });
    }
    permit_with(ws, &local, &swarm_proto::clock::SystemClock, action)
}

/// [`permit`] with given settings and clock (`[swarm]` on).
pub fn permit_with(ws: &Path, local: &Local, clock: &dyn Clock, action: &Action) -> Result<Permit, Refusal> {
    let t = local.cfg.timing().map_err(|_| Refusal::Settings)?;
    // A7: the promise first; it forbids every permit whatever the answer.
    super::promise::check(ws, clock, t.promise_for)?;
    let margin = t.send_margin;
    let needed = action.max + margin;
    match role_for_display(ws, local, clock) {
        Role::Primary { term, remaining } => {
            // n + d + m < until.
            if needed < remaining {
                Ok(Permit { kind: action.kind, term, deadline: Some(clock.now() + action.max) })
            } else {
                Err(Refusal::TooShort { term, remaining, needed })
            }
        }
        // The outage permit (S2b): n + d + m < E.
        Role::NotPrimary { why, term, .. } => match super::outage::permit_end(ws, local, clock) {
            Ok(e) => {
                let remaining = e.saturating_sub(clock.now());
                if needed < remaining {
                    Ok(Permit { kind: action.kind, term, deadline: Some(clock.now() + action.max) })
                } else {
                    Err(Refusal::TooShort { term, remaining, needed })
                }
            }
            Err(_) => Err(why),
        },
    }
}
