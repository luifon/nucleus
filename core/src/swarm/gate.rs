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

/// Text-only reviews of this machine's transcripts, from every-node jobs.
/// Outputs leave this node only through the primary's forwarded filing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LocalReview { MachineSweep, OperatorKnowledge }

/// The permit of a control tick; checked again before each unit of work.
pub fn control_permit(ws: &Path) -> Result<TickPermit, Refusal> {
    let max = Local::load(ws).ok().and_then(|l| l.cfg.timing().ok()).map(|t| t.control_tick_max).unwrap_or(Duration::from_secs(40));
    permit(ws, &Action { kind: ActionKind::ControlTick, max }).map(|permit| TickPermit { permit, ws: ws.to_path_buf() })
}

/// The check before each unit of work of an interval or calendar control
/// job (ADR-049 S6, completed at the join with S3): a fresh control permit
/// that still covers one unit ([`TickPermit::covers_unit`]). A job whose
/// node is no longer primary (or whose answer ended) stops at its next
/// unit; with `[swarm]` off always Ok. Jobs whose units run longer than one
/// tick permit (the distiller's and the learner's sessions, the mail pass,
/// the news fetch) use this; the reminders tick, the work tick and intake
/// carry one [`TickPermit`] across their short units.
pub fn control_unit(ws: &Path) -> Result<(), Refusal> {
    // `covers_unit` runs the test hook (once per unit).
    control_permit(ws).and_then(|t| t.covers_unit())
}

/// [`control_unit`] for a job's loop: true when the next unit may run;
/// false after one log line naming the job and the refusal (the job then
/// ends at this step and starts nothing more).
pub fn unit_continues(ws: &Path, job: &str) -> bool {
    match control_unit(ws) {
        Ok(()) => true,
        Err(r) => {
            tracing::info!(job, why = %r.text(), "swarm: the control permit ended; the job stops before its next unit");
            false
        }
    }
}

/// A function the tests of each control job set to change the stored answer
/// between two units (it runs at the start of every [`control_unit`] call).
/// Never set in production.
#[doc(hidden)]
pub mod unit_hook {
    use std::path::Path;
    use std::sync::Mutex;

    type Hook = Box<dyn Fn(&Path, usize) + Send>;
    static HOOK: Mutex<Option<(std::path::PathBuf, Hook, usize)>> = Mutex::new(None);

    /// Set `f` for the workspace `ws` only, called with the workspace and
    /// the number of the unit (0, 1, …). Tests that use it run one at a
    /// time (`serial()`); other tests' workspaces are not affected.
    pub fn set(ws: &Path, f: impl Fn(&Path, usize) + Send + 'static) {
        *HOOK.lock().unwrap_or_else(|p| p.into_inner()) = Some((ws.to_path_buf(), Box::new(f), 0));
    }

    pub fn clear() {
        *HOOK.lock().unwrap_or_else(|p| p.into_inner()) = None;
    }

    pub(super) fn run(ws: &Path) {
        let mut h = HOOK.lock().unwrap_or_else(|p| p.into_inner());
        if let Some((w, f, n)) = h.as_mut() {
            if w.as_path() == ws {
                f(ws, *n);
                *n += 1;
            }
        }
    }

    /// The lock that serializes the tests that set the hook.
    pub fn serial() -> std::sync::MutexGuard<'static, ()> {
        static S: Mutex<()> = Mutex::new(());
        S.lock().unwrap_or_else(|p| p.into_inner())
    }
}

/// [`control_permit`] with given settings and clock (tests).
#[cfg(test)]
pub fn control_permit_with_for_tests(ws: &Path, local: &Local, clock: &dyn Clock) -> TickPermit {
    let max = local.cfg.timing().unwrap().control_tick_max;
    TickPermit { permit: permit_with(ws, local, clock, &Action { kind: ActionKind::ControlTick, max }).unwrap(), ws: ws.to_path_buf() }
}

/// The longest one unit of a control tick (an arrival, a run's step, a
/// reminder) runs on the tick's permit before the next check; its outward
/// acts take their own permits (package S3).
pub const TICK_UNIT_MAX: Duration = Duration::from_secs(5);

/// A control tick's permit (review S2-01r): it cannot be turned into a bare
/// yes; the tick asks before each unit whether it still covers one.
#[must_use]
#[derive(Debug)]
pub struct TickPermit {
    permit: Permit,
    ws: std::path::PathBuf,
}

impl TickPermit {
    /// Ok while the permit covers one more unit ([`TICK_UNIT_MAX`]) on this
    /// machine's clock; with `[swarm]` off always.
    /// The join with S6: the stored answer is read again too, so an answer
    /// that names another node (a demotion) stops the tick at its next unit
    /// before the permit's deadline.
    pub fn covers_unit(&self) -> Result<(), Refusal> {
        unit_hook::run(&self.ws);
        self.covers_unit_at(&swarm_proto::clock::SystemClock)?;
        match self.permit.deadline {
            None => Ok(()),
            Some(_) => permit(&self.ws, &Action { kind: ActionKind::ControlTick, max: TICK_UNIT_MAX }).map(|_| ()),
        }
    }

    /// `items` one unit at a time while the permit covers each
    /// ([`Self::covers_unit`]); the iteration ends (after one log line naming
    /// `job`) at the first unit it does not cover.
    pub fn units<'a, I: IntoIterator + 'a>(&'a self, items: I, job: &'static str) -> impl Iterator<Item = I::Item> + 'a {
        let mut ended = false;
        items.into_iter().map_while(move |item| {
            if ended {
                return None;
            }
            match self.covers_unit() {
                Ok(()) => Some(item),
                Err(why) => {
                    ended = true;
                    tracing::info!(job, why = %why.text(), "swarm: the control permit ends; the rest wait for the next tick");
                    None
                }
            }
        })
    }

    /// The permit's deadline (tests read it).
    #[cfg(test)]
    pub fn deadline(&self) -> Option<Duration> {
        self.permit.deadline
    }

    /// [`Self::covers_unit`] with a given clock.
    pub fn covers_unit_at(&self, clock: &dyn Clock) -> Result<(), Refusal> {
        match self.permit.deadline {
            None => Ok(()),
            Some(d) => {
                let now = clock.now();
                if now + TICK_UNIT_MAX <= d {
                    Ok(())
                } else {
                    Err(Refusal::TooShort { term: self.permit.term, remaining: d.saturating_sub(now), needed: TICK_UNIT_MAX })
                }
            }
        }
    }
}

/// What kind of outward action asks (code-owned; package S3's call sites,
/// listed with their maxima in the notes' table).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ActionKind {
    WhatsAppSend,
    DiscordSend,
    NtfyPublish,
    /// A git push to a remote (a long act).
    GitNetwork,
    /// A gh call that can create or change something (a long act).
    GitHubWrite,
    CalendarSession,
    MailSweep,
    NodeCall,
    CloneTransfer,
    /// A read that sends no state (maximum 0: "this node is primary now";
    /// the read keeps its own time limit): git fetch, clone and ls-remote
    /// of a remote, gh reads, the model list, the service checks, the
    /// dashboard's probe of its public address.
    NetworkRead,
    /// The start of a session Nucleus starts (window through the ready
    /// check, or a windowless runner's process).
    SessionStart,
    /// A prompt Nucleus types into a session it started.
    SessionPrompt,
    /// A request to the login broker (from the workspace-side client).
    BrokerRequest,
    TaskCommand,
    ReminderSchedule,
    /// S3 fix round, S3-01: an outward tool call of a session Nucleus
    /// started (the approvals hook takes it).
    SessionToolCall,
    /// S3 fix round, S3-06: a reminder's approved condition or fallback
    /// command (it can do anything): an act with its own limit as maximum.
    ReminderCommand,
    /// Package S4b: a command a worker forwarded, run on the primary.
    ForwardedCommand,
    /// `nucleus swarm status`'s question "would an action get a permit".
    StatusProbe,
    /// A control tick: intake, the work tick (review S2-01; its maximum is
    /// `[swarm] control_tick_max`).
    ControlTick,
    /// Package S11: an agent run's task start and the decisions it applies
    /// on the primary.
    ReconcileTask,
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
    max: Duration,
    /// A long act's request, removed when the act ends (the permit drops).
    long: Option<std::path::PathBuf>,
}

impl Drop for Permit {
    fn drop(&mut self) {
        if let Some(p) = &self.long {
            super::long_act::end(p);
        }
    }
}

impl Action {
    /// A read that sends no state: maximum 0.
    pub fn read() -> Action {
        Action { kind: ActionKind::NetworkRead, max: Duration::ZERO }
    }
}

/// A refused permit as an error for a call site (package S3): the act was
/// not attempted and waits. Call sites recognise it with [`waits`] and take
/// none of their failure paths (no attempt counted, no retry count, no
/// alert, no fix round).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Waits {
    pub kind: ActionKind,
    pub refusal: Refusal,
}

impl std::fmt::Display for Waits {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "waits (send gate): {}", self.refusal.text())
    }
}
impl std::error::Error for Waits {}

/// The [`Waits`] in `e`'s chain, if the error is a refused permit.
pub fn waits(e: &anyhow::Error) -> Option<&Waits> {
    e.chain().find_map(|c| c.downcast_ref::<Waits>())
}

/// [`permit`] for a call site: a refusal is a [`Waits`] error.
pub fn act(ws: &Path, action: &Action) -> anyhow::Result<Permit> {
    permit(ws, action).map_err(|refusal| anyhow::Error::new(Waits { kind: action.kind, refusal }))
}

/// [`permit_long`] for a call site: a refusal is a [`Waits`] error.
pub fn act_long(ws: &Path, action: &Action, key: &str) -> anyhow::Result<Permit> {
    permit_long(ws, action, key).map_err(|refusal| anyhow::Error::new(Waits { kind: action.kind, refusal }))
}

impl Permit {
    pub fn kind(&self) -> ActionKind {
        self.kind
    }
    /// The act's maximum: the call site's time limit (it must not run
    /// longer; package S3 sites take their timeout from here).
    pub fn max(&self) -> Duration {
        self.max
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

/// Permits built for unit tests of callers (tests only; production permits
/// come only from [`permit`]).
#[cfg(test)]
#[path = "gate_permit_for_tests.rs"]
pub(crate) mod test_support;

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
    /// A long act: the stored answer does not cover its maximum yet; the
    /// next report asks the decider for a long answer (package S3).
    LongAnswerPending { term: u64, needed: Duration },
    /// A long act during a decider outage: the peers' promises cannot cover
    /// it; it waits until the decider answers again.
    LongActWaitsForDecider,
    /// The act's maximum is above what any answer can cover (a call site
    /// that states too long a maximum, or a long act without its key).
    ActTooLong { max: Duration, limit: Duration },
}

fn secs(d: Duration) -> String {
    format!("{:.1} s", d.as_secs_f64())
}

impl Refusal {
    /// A stable code per kind (package S3: the shared permit cases compare
    /// the Rust and TypeScript gates by it).
    pub fn code(&self) -> &'static str {
        match self {
            Self::Settings => "settings",
            Self::NoDeciderKey => "no-decider-key",
            Self::NoAnswer => "no-answer",
            Self::Unreadable => "unreadable",
            Self::BadSignature => "bad-signature",
            Self::OtherNode => "other-node",
            Self::BootIdUnknown => "boot-id-unknown",
            Self::Rebooted => "rebooted",
            Self::ClockBehind => "clock-behind",
            Self::LowerTerm { .. } => "lower-term",
            Self::NamesNobody { .. } => "names-nobody",
            Self::NamesOther { .. } => "names-other",
            Self::Expired { .. } => "expired",
            Self::TooShort { .. } => "too-short",
            Self::PromiseRunning { .. } => "promise-running",
            Self::PromiseOtherBoot => "promise-other-boot",
            Self::PromiseUnreadable => "promise-unreadable",
            Self::OutageOff => "outage-off",
            Self::NotOnOutagePath => "not-on-outage-path",
            Self::PeersHaveNotPromised => "peers-have-not-promised",
            Self::OutageEnded => "outage-ended",
            Self::LongAnswerPending { .. } => "long-answer-pending",
            Self::LongActWaitsForDecider => "long-act-waits-for-decider",
            Self::ActTooLong { .. } => "act-too-long",
        }
    }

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
            Self::LongAnswerPending { term, needed } => {
                format!("term {term}: the act needs {} of validity; the next report asks the decider for a long answer", secs(*needed))
            }
            Self::LongActWaitsForDecider => "waits for the decider: a long act cannot run on the peers' promises".into(),
            Self::ActTooLong { max, limit } => format!("the act's maximum {} is above the limit {}", secs(*max), secs(*limit)),
        }
    }
}

/// The stored answer checked against this node and the clock: the answer
/// and its `until`, or why it cannot be used.
pub(super) fn evaluate(stored: &StoredAnswer, local: &Local, clock: &dyn Clock) -> Result<(Answer, Duration), Refusal> {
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

/// Package S3, reason (b): whether this node's daemon accepts a placement
/// (a session or a clone route) from `caller`. With `[swarm]` on, only from
/// the node this node's stored answer names as primary, the answer verified
/// for this node, this boot and the highest term seen (its validity is not
/// required: during a decider outage the primary continues on this node's
/// promise). With `[swarm]` off: always.
pub fn accepts_placement(ws: &Path, caller: &str) -> Result<(), Refusal> {
    let local = Local::load(ws).map_err(|_| Refusal::Settings)?;
    if !local.cfg.enabled {
        return Ok(());
    }
    accepts_placement_with(ws, &local, &swarm_proto::clock::SystemClock, caller)
}

/// [`accepts_placement`] with given settings and clock (`[swarm]` on).
pub fn accepts_placement_with(ws: &Path, local: &Local, clock: &dyn Clock, caller: &str) -> Result<(), Refusal> {
    let stored = match role::load(ws) {
        Ok(Some(s)) => s,
        Ok(None) => return Err(Refusal::NoAnswer),
        Err(_) => return Err(Refusal::Unreadable),
    };
    let (a, _) = evaluate(&stored, local, clock)?;
    match a.primary {
        Some(p) if p == caller => Ok(()),
        Some(p) => Err(Refusal::NamesOther { primary: p, term: a.term }),
        None => Err(Refusal::NamesNobody { term: a.term, note: a.note }),
    }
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
    permit_keyed(ws, action.kind, Some(action.max), None)
}

/// The permit for a long act (maximum above `[swarm] act_max`), keyed by the
/// call site's stable name of the act ([`super::long_act`]). With `[swarm]`
/// off: allowed, as [`permit`].
pub fn permit_long(ws: &Path, action: &Action, key: &str) -> Result<Permit, Refusal> {
    permit_keyed(ws, action.kind, Some(action.max), Some(key))
}

enum ProcessBinding {
    Off,
    Bound(std::path::PathBuf, std::path::PathBuf),
    Unavailable,
}

static PROCESS: std::sync::OnceLock<ProcessBinding> = std::sync::OnceLock::new();

/// Snapshot the executable's installation before a long-lived process can
/// have its executable replaced. A swarm-on installation still reloads its
/// settings at every act.
pub fn bind_process() {
    process_binding();
}

fn process_binding() -> &'static ProcessBinding {
    PROCESS.get_or_init(|| {
        let Some((ws, settings)) = crate::instance::gate_binding() else {
            return ProcessBinding::Unavailable;
        };
        if initial_swarm_is_off(&ws, &settings) {
            ProcessBinding::Off
        } else {
            ProcessBinding::Bound(ws, settings)
        }
    })
}

fn initial_swarm_is_off(ws: &Path, settings: &Path) -> bool {
    crate::config::load_swarm_at(settings, ws != settings).is_ok_and(|(cfg, _, _)| !cfg.enabled)
}

fn explicit_swarm_is_off(settings: &Path) -> bool {
    crate::config::load_swarm_at(settings, true).is_ok_and(|(cfg, _, _)| !cfg.enabled)
}

/// An executable outside managed install paths can participate in standalone
/// operation when its workspace has an explicit off setting.
pub fn off_before_hooks() -> bool {
    match process_binding() {
        ProcessBinding::Off => true,
        ProcessBinding::Bound(_, settings) => explicit_swarm_is_off(settings),
        ProcessBinding::Unavailable => std::env::current_dir().is_ok_and(|ws| explicit_swarm_is_off(&ws)),
    }
}

/// Authorize an act against the running executable's own installation.
pub fn permit_for(action: &Action) -> Result<Permit, Refusal> {
    permit_keyed(Path::new(""), action.kind, Some(action.max), None)
}

/// Use the bound installation's maximum for an ordinary act.
pub fn act_at_max(ws: &Path, kind: ActionKind) -> anyhow::Result<Permit> {
    permit_keyed(ws, kind, None, None).map_err(|refusal| anyhow::Error::new(Waits { kind, refusal }))
}

fn permit_keyed(ws: &Path, kind: ActionKind, max: Option<Duration>, key: Option<&str>) -> Result<Permit, Refusal> {
    let Some((ws, settings)) = permit_root(ws)? else {
        return Ok(Permit { kind, term: 0, deadline: None, max: max.unwrap_or_default(), long: None });
    };
    let local = load_binding(&settings).map_err(|_| Refusal::Settings)?;
    if !local.cfg.enabled {
        return Err(Refusal::Settings);
    }
    local.cfg.validate_timing().map_err(|_| Refusal::Settings)?;
    let max = match max {
        Some(max) => max,
        None => local.cfg.timing().map_err(|_| Refusal::Settings)?.act_max,
    };
    decide(&ws, &local, &swarm_proto::clock::SystemClock, &Action { kind, max }, key)
}

pub fn bootstrap_deadline_ms(ws: &Path) -> Option<u64> {
    let local = Local::load(ws).ok()?;
    super::promise::check(ws, &swarm_proto::clock::SystemClock).ok()?;
    super::copy::bootstrap_until(ws, &local, &swarm_proto::clock::SystemClock).map(|d| d.as_millis() as u64)
}

/// Whether the swarm settings of the instance of `ws` give permits at all:
/// off, or on and accepted by the loader's checks (L-1).
pub fn settings_ok(ws: &Path) -> bool {
    match permit_root(ws) {
        Ok(None) => true,
        Ok(Some((_, settings))) => load_binding(&settings).is_ok_and(|l| l.cfg.enabled && l.cfg.validate_timing().is_ok()),
        Err(_) => false,
    }
}

#[cfg(any(test, all(feature = "test-soft", debug_assertions)))]
thread_local! {
    /// Explicit instance binding for in-process fixtures.
    pub static INSTANCE_FOR_TESTS: std::cell::RefCell<Option<std::path::PathBuf>> = const { std::cell::RefCell::new(None) };
}

type Binding = (std::path::PathBuf, std::path::PathBuf);

fn permit_root(fixture: &Path) -> Result<Option<Binding>, Refusal> {
    #[cfg(any(test, all(feature = "test-soft", debug_assertions)))]
    if let Some(root) = INSTANCE_FOR_TESTS.with(|c| c.borrow().clone()) {
        return Ok(fixture_binding(&root));
    }
    match process_binding() {
        ProcessBinding::Off => Ok(None),
        ProcessBinding::Bound(ws, settings) => Ok((!explicit_swarm_is_off(settings)).then(|| (ws.clone(), settings.clone()))),
        ProcessBinding::Unavailable => {
            let cwd;
            let standalone = if fixture.as_os_str().is_empty() {
                cwd = std::env::current_dir().map_err(|_| Refusal::Settings)?;
                &cwd
            } else {
                fixture
            };
            if explicit_swarm_is_off(standalone) {
                return Ok(None);
            }
            #[cfg(any(test, all(feature = "test-soft", debug_assertions)))]
            {
                if fixture.as_os_str().is_empty() {
                    Err(Refusal::Settings)
                } else {
                    Ok(fixture_binding(fixture))
                }
            }
            #[cfg(not(any(test, all(feature = "test-soft", debug_assertions))))]
            {
                let _ = fixture;
                Err(Refusal::Settings)
            }
        }
    }
}

#[cfg(any(test, all(feature = "test-soft", debug_assertions)))]
fn fixture_binding(root: &Path) -> Option<Binding> {
    if initial_swarm_is_off(root, root) {
        None
    } else {
        Some((root.to_path_buf(), root.to_path_buf()))
    }
}

fn load_binding(settings: &Path) -> anyhow::Result<Local> {
    let required = !cfg!(any(test, all(feature = "test-soft", debug_assertions)));
    let (cfg, node, test) = crate::config::load_swarm_at(settings, required)?;
    Ok(Local { cfg, node, instance: swarm_proto::wire::InstanceKind::of(test) })
}

/// [`permit`] with given settings and clock (`[swarm]` on). An act above
/// `act_max` is refused here ([`Refusal::ActTooLong`]): it must use
/// [`permit_long_with`].
#[cfg(test)]
pub fn permit_with(ws: &Path, local: &Local, clock: &dyn Clock, action: &Action) -> Result<Permit, Refusal> {
    decide(ws, local, clock, action, None)
}

/// [`permit_long`] with given settings and clock (`[swarm]` on).
#[cfg(test)]
pub fn permit_long_with(ws: &Path, local: &Local, clock: &dyn Clock, action: &Action, key: &str) -> Result<Permit, Refusal> {
    decide(ws, local, clock, action, Some(key))
}

fn decide(ws: &Path, local: &Local, clock: &dyn Clock, action: &Action, long_key: Option<&str>) -> Result<Permit, Refusal> {
    let t = local.cfg.timing().map_err(|_| Refusal::Settings)?;
    let long = action.max > t.act_max;
    if long && (long_key.is_none() || action.max > t.long_limit()) {
        let limit = if long_key.is_none() { t.act_max } else { t.long_limit() };
        return Err(Refusal::ActTooLong { max: action.max, limit });
    }
    // A7: the promise first; it forbids every permit whatever the answer.
    super::promise::check(ws, clock)?;
    let margin = t.send_margin;
    let needed = action.max + margin;
    let grant = |term| Permit {
        kind: action.kind,
        term,
        deadline: Some(clock.now() + action.max),
        max: action.max,
        long: long_key.filter(|_| long).map(|k| super::long_act::path(ws, k)),
    };
    if !matches!(action.kind, ActionKind::CloneTransfer | ActionKind::ForwardedCommand | ActionKind::ReconcileTask)
        && super::copy::bootstrap_until(ws, local, clock).is_some_and(|until| needed < until.saturating_sub(clock.now()))
    {
        return Ok(grant(0));
    }
    match role_for_display(ws, local, clock) {
        Role::Primary { term, remaining } => {
            // n + d + m < until.
            if needed < remaining {
                Ok(grant(term))
            } else if !long && super::outage::permit_end(ws, local, clock).is_ok_and(|e| needed < e.saturating_sub(clock.now())) {
                // F-K: the answer's remaining validity does not cover the act,
                // but a running outage permit does (the peers' promises): the
                // act is allowed, as it will be once the answer expires.
                Ok(grant(term))
            } else if let (true, Some(key)) = (long, long_key) {
                // The next report asks for a validity that covers the act
                // from a fresh answer: its maximum, the margin, one report
                // interval and one request.
                super::long_act::request(ws, clock, key, action.max + t.long_overhead()).map_err(|_| Refusal::Settings)?;
                Err(Refusal::LongAnswerPending { term, needed })
            } else {
                Err(Refusal::TooShort { term, remaining, needed })
            }
        }
        // The outage permit (S2b): n + d + m < E. A long act does not run
        // on promises: it waits for the decider.
        Role::NotPrimary { why, term, .. } => match super::outage::permit_end(ws, local, clock) {
            Ok(_) if long => Err(Refusal::LongActWaitsForDecider),
            Ok(e) => {
                let remaining = e.saturating_sub(clock.now());
                if needed < remaining {
                    Ok(grant(term))
                } else {
                    Err(Refusal::TooShort { term, remaining, needed })
                }
            }
            Err(_) => Err(why),
        },
    }
}
