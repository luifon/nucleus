//! The decider's rule (ADR-049 §2.2), a pure function over the stored state,
//! what this process has seen of the reports, and the clock.
//!
//! "The primary is the highest node in the list whose last report is recent,
//! says "working", and is allowed to be primary." "It names a new primary
//! only after the validity time it gave the old primary has passed." "A
//! primary that is alive and reports "not working" loses the job like one
//! that does not report." "The first node of the list gets the job back
//! after it has reported "working" for the stable period."
//!
//! The rule's terms:
//! - recent: a report received within `takeover_after`;
//! - working: recent, and the report says working;
//! - the desired node: the highest working node that may be primary, or,
//!   when no working node may be primary, the highest working node ("not
//!   allowed" is a preference, coordinator ruling);
//! - a higher node replaces a working primary only after it has been working
//!   without a break for `stable_for` (a break: a report that says not
//!   working, or a gap between two of its reports longer than `stable_gap`);
//! - the hold: a new term only when the clock reads at least T + validity +
//!   grace, where T is the time of the last answer that named the primary to
//!   the primary itself, or, when this process has sent none, the process's
//!   start (assumption A3: after a restart no node other than the stored
//!   primary is named until validity + grace have passed);
//! - while the primary has lost the job and the next may not yet be named,
//!   answers name nobody ("withdrawn"); a withdrawn primary that works again
//!   before another is named is named again under its term;
//! - a changed node list takes effect only after the last-named primary has
//!   reported the new list's version, or at once when no primary was ever
//!   named (assumption A9).
//!
//! All times are on the decider's sleep-counting clock (`swarm_proto::clock`).

use std::collections::BTreeMap;
use std::time::Duration;

use swarm_proto::wire::{list_version, Change, NodeKey, Note};

/// The rule's timing settings.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Timing {
    pub validity: Duration,
    pub takeover_after: Duration,
    pub stable_for: Duration,
    pub stable_gap: Duration,
    pub grace: Duration,
}

/// What the rule stores (the state file's decision part).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Stored {
    pub term: u64,
    /// The node named with `term`; None only before the first term.
    pub primary: Option<String>,
    /// The primary has lost the job and answers name nobody.
    pub withdrawn: bool,
    /// The list in effect.
    pub list: Vec<NodeKey>,
    /// The validity and grace of the last answer that named the primary to
    /// the primary (review S1-01): the waits that protect its permit use
    /// these, never the current settings. None when unknown (a state file
    /// of the build before them, or one `init` wrote).
    pub held: Option<Held>,
    /// Review S2b-01r: the nodes new in the list version that applied last,
    /// not named before `until` (this decider's clock).
    pub new_nodes: Option<NewNodes>,
}

/// The nodes a list change added and how long they wait (review S2b-01r):
/// a primary on the outage path may count a peer's promise made under the
/// old list until the promise's end; every such promise was made before the
/// list applied (before the last-named primary reported the new version),
/// so it ends by the apply plus the longest promise and the grace. A later
/// report under the old version moves `until` to that report plus the same.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewNodes {
    pub names: Vec<String>,
    pub prev_version: String,
    pub until: Duration,
}

/// The longest promise a node can make (`swarm_proto::wire::MAX_PROMISE_MS`).
pub const MAX_PROMISE: Duration = Duration::from_millis(swarm_proto::wire::MAX_PROMISE_MS);

/// The validity and grace an answer was given with.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Held {
    pub validity: Duration,
    pub grace: Duration,
}

/// The largest validity the settings accept (review S1-01): the hold after
/// a start uses it when the stored state does not say which validity the
/// last answer had.
pub const MAX_VALIDITY: Duration = Duration::from_millis(swarm_proto::wire::MAX_VALIDITY_MS);

/// What this process knows that is not stored.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Live {
    /// This process's start.
    pub started_at: Duration,
    /// The last answer this process sent to the primary naming it (T), or
    /// the stored T when it is of this machine's boot.
    pub last_answer_to_primary: Option<Duration>,
    /// The stored T is of this machine's boot (review S1-02r): only then is
    /// the stored primary named again before the start hold.
    pub t_this_boot: bool,
}

/// What this process has seen of one node's reports.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Seen {
    pub last: Duration,
    pub working: bool,
    pub may_be_primary: bool,
    pub list_version: Option<String>,
    /// The start of the node's current unbroken run of "working" reports.
    pub working_since: Option<Duration>,
}

/// `prev` updated with a report received at `now`.
pub fn observe(prev: Option<&Seen>, working: bool, may_be_primary: bool, list_version: Option<String>, now: Duration, t: &Timing) -> Seen {
    let working_since = if !working {
        None
    } else {
        match prev {
            Some(p) if p.working && now.saturating_sub(p.last) <= t.stable_gap => p.working_since.or(Some(now)),
            _ => Some(now),
        }
    };
    Seen { last: now, working, may_be_primary, list_version, working_since }
}

/// The rule's result.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Decision {
    pub stored: Stored,
    /// Whom answers name now.
    pub names: Option<String>,
    pub note: Option<Note>,
    /// What changed, in order (for the history).
    pub changes: Vec<Change>,
    /// The end of the hold this decision was made under (package S3: an
    /// answer to the primary stores a held validity that reaches at least
    /// this far, so a normal answer after a long one does not shorten it).
    pub hold_until: Duration,
}

/// The end of the hold after this process's start (reviews S1-01, S1-02).
pub fn restart_hold(s: &Stored, live: &Live, t: &Timing) -> Duration {
    live.started_at
        + s.held.map_or(MAX_VALIDITY, |h| h.validity).max(t.validity)
        + s.held.map_or(t.grace, |h| h.grace).max(t.grace)
}

/// Finding 4 after the acceptance on the final build: a withdrawal the rule
/// records within the start hold while the stored primary has not reported
/// to this process yet is the restart's wait, not a withdrawal of the
/// primary (it was never told nobody). Only the name in the history, the
/// journal and the status differs; the decision is the same.
pub fn is_restart_wait(stored: &Stored, live: &Live, seen: &BTreeMap<String, Seen>, now: Duration, t: &Timing) -> bool {
    now < restart_hold(stored, live, t) && stored.primary.as_ref().is_some_and(|p| !seen.contains_key(p))
}

/// The rule.
pub fn decide(stored: &Stored, live: &Live, seen: &BTreeMap<String, Seen>, configured: &[NodeKey], now: Duration, t: &Timing) -> Decision {
    let mut s = stored.clone();
    let mut changes = Vec::new();

    // A9: the list.
    if s.list != configured {
        let reported = s.primary.as_ref().and_then(|p| seen.get(p)).and_then(|x| x.list_version.as_deref()) == Some(list_version(configured).as_str());
        if s.term == 0 || reported {
            // Review S2b-01r: the nodes this version adds wait (not before
            // the first term: no promise was made yet).
            if s.term > 0 {
                let names: Vec<String> = configured.iter().filter(|k| !s.list.iter().any(|o| o.name == k.name)).map(|k| k.name.clone()).collect();
                if !names.is_empty() {
                    s.new_nodes = Some(NewNodes { names, prev_version: list_version(&s.list), until: now + MAX_PROMISE + t.grace });
                }
            }
            s.list = configured.to_vec();
            changes.push(Change::ListApplied);
        }
    }
    // A report under the old version after the apply moves the wait on; a
    // wait that passed ends.
    if let Some(n) = s.new_nodes.as_mut() {
        for x in seen.values() {
            if x.list_version.as_deref() == Some(n.prev_version.as_str()) {
                n.until = n.until.max(x.last + MAX_PROMISE + t.grace);
            }
        }
        if now >= n.until {
            s.new_nodes = None;
        }
    }
    let waiting_new: Vec<String> = s.new_nodes.as_ref().map(|n| n.names.clone()).unwrap_or_default();

    let rank = |n: &str| s.list.iter().position(|k| k.name == n).filter(|_| !waiting_new.iter().any(|w| w == n));
    let working = |n: &str| rank(n).is_some() && seen.get(n).is_some_and(|x| x.working && now.saturating_sub(x.last) <= t.takeover_after);
    let names_in_order = s.list.iter().map(|k| k.name.as_str());
    let allowed = names_in_order.clone().find(|n| working(n) && seen[*n].may_be_primary);
    let desired = allowed.or_else(|| names_in_order.clone().find(|n| working(n))).map(String::from);
    let stable = |n: &str| seen.get(n).and_then(|x| x.working_since).is_some_and(|since| now.saturating_sub(since) >= t.stable_for);
    // Reviews S1-01, S1-02: after every start, nobody other than the stored
    // primary (and, before the first term, nobody at all) until the start
    // plus the larger of the stored and the configured validity and grace
    // (the bound when the stored values are unknown); in operation, until T
    // plus the values the answer at T was given with.
    let restart_hold = restart_hold(&s, live, t);
    let answer_hold = live.last_answer_to_primary.map(|at| at + s.held.map_or(t.validity, |h| h.validity) + s.held.map_or(t.grace, |h| h.grace));
    let hold_until = answer_hold.map_or(restart_hold, |a| a.max(restart_hold));
    let may_switch = now >= hold_until;
    // The start hold is "restart waiting"; a wait for the last answer's hold
    // after it is "handover waiting".
    let waiting_note = if live.last_answer_to_primary.is_none() || now < restart_hold { Note::RestartWaiting } else { Note::HandoverWaiting };

    let Some(p) = s.primary.clone() else {
        // Before the first term: also after a start hold (review S1-02: a
        // state file written by `init` after a lost one does not say whether
        // a permit still runs).
        return match desired {
            Some(_) if !may_switch => Decision { stored: s, names: None, note: Some(Note::RestartWaiting), changes, hold_until },
            Some(d) => {
                s.term += 1;
                s.primary = Some(d.clone());
                s.withdrawn = false;
                changes.push(Change::First);
                Decision { stored: s, names: Some(d), note: None, changes, hold_until }
            }
            None => Decision { stored: s, names: None, note: Some(Note::NoWorkingNode), changes, hold_until },
        };
    };

    let p_working = working(&p);
    let switch: Option<(String, Change)> = if !p_working {
        desired.clone().map(|d| (d, Change::Takeover))
    } else {
        match desired.as_deref() {
            Some(d) if d != p => {
                if rank(d) < rank(&p) {
                    stable(d).then(|| (d.to_string(), Change::Return))
                } else {
                    // p works but may not be primary; d is the highest
                    // working node that may.
                    Some((d.to_string(), Change::NotAllowed))
                }
            }
            _ => None,
        }
    };

    // Review S1-02r: after a start whose stored T is not of this machine's
    // boot (a restored or older state file), nobody, the stored primary
    // included, is named until the start hold has passed.
    let restored = live.last_answer_to_primary.is_none() && !live.t_this_boot && now < restart_hold;
    match switch {
        None if p_working && restored => Decision { stored: s, names: None, note: Some(Note::RestartWaiting), changes, hold_until },
        None if p_working => {
            if s.withdrawn {
                s.withdrawn = false;
                changes.push(Change::Reinstated);
            }
            Decision { stored: s, names: Some(p), note: None, changes, hold_until }
        }
        None => {
            if !s.withdrawn {
                s.withdrawn = true;
                changes.push(Change::Withdrawn);
            }
            Decision { stored: s, names: None, note: Some(Note::NoWorkingNode), changes, hold_until }
        }
        Some((d, why)) if may_switch => {
            s.term += 1;
            s.primary = Some(d.clone());
            s.withdrawn = false;
            changes.push(why);
            Decision { stored: s, names: Some(d), note: None, changes, hold_until }
        }
        Some(_) => {
            if !s.withdrawn {
                s.withdrawn = true;
                changes.push(Change::Withdrawn);
            }
            Decision { stored: s, names: None, note: Some(waiting_note), changes, hold_until }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const S: Duration = Duration::from_secs(1);
    /// Script times are offset by the start hold (62 s with the stored 60 s
    /// validity and 2 s grace): the decider started at absolute 0 and the
    /// script begins when its first naming is allowed.
    const OFFSET: Duration = Duration::from_secs(62);

    fn t() -> Timing {
        Timing { validity: 60 * S, takeover_after: 120 * S, stable_for: 1800 * S, stable_gap: 15 * S, grace: 2 * S }
    }

    fn list(names: &[&str]) -> Vec<NodeKey> {
        names.iter().map(|n| NodeKey { name: n.to_string(), public_key: format!("key-{n}") }).collect()
    }

    /// One step of a scripted run: at `at` seconds, `node` reports.
    #[derive(Clone, Copy)]
    struct R {
        at: u64,
        node: &'static str,
        working: bool,
        allowed: bool,
    }

    fn r(at: u64, node: &'static str) -> R {
        R { at, node, working: true, allowed: true }
    }

    /// A small model of the decider: the rule plus T, driven by reports.
    struct Sim {
        stored: Stored,
        live: Live,
        seen: BTreeMap<String, Seen>,
        configured: Vec<NodeKey>,
        /// (time, node, named) of every answer.
        answers: Vec<(u64, String, Option<String>, u64)>,
        changes: Vec<(u64, Change)>,
    }

    impl Sim {
        fn new(names: &[&str]) -> Sim {
            let l = list(names);
            Sim {
                stored: Stored { term: 0, primary: None, withdrawn: false, list: l.clone(), held: Some(Held { validity: 60 * S, grace: 2 * S }), new_nodes: None },
                live: Live { started_at: Duration::ZERO, last_answer_to_primary: None, t_this_boot: true },
                seen: BTreeMap::new(),
                configured: l,
                answers: vec![],
                changes: vec![],
            }
        }
        fn report(&mut self, x: R) -> Option<String> {
            self.report_v(x, None)
        }
        fn report_v(&mut self, x: R, version: Option<String>) -> Option<String> {
            let now = Duration::from_secs(x.at) + OFFSET;
            let seen = observe(self.seen.get(x.node), x.working, x.allowed, version, now, &t());
            self.seen.insert(x.node.into(), seen);
            let d = decide(&self.stored, &self.live, &self.seen, &self.configured, now, &t());
            assert!(d.stored.term >= self.stored.term, "the term never decreases");
            self.stored = d.stored;
            for c in d.changes {
                self.changes.push((x.at, c));
            }
            if d.names.as_deref() == Some(x.node) {
                self.live.last_answer_to_primary = Some(now);
            }
            self.answers.push((x.at, x.node.into(), d.names.clone(), self.stored.term));
            d.names
        }
        /// A restart of the decider process at `at` seconds: the stored
        /// state stays, the seen reports and T are gone.
        fn restart(&mut self, at: u64) {
            self.live = Live { started_at: Duration::from_secs(at) + OFFSET, last_answer_to_primary: None, t_this_boot: true };
            self.seen.clear();
        }
        /// Both report every 5 s from `from` to `to` (exclusive).
        fn both(&mut self, from: u64, to: u64, a: Option<R>, b: Option<R>) {
            let mut at = from;
            while at < to {
                if let Some(a) = a {
                    self.report(R { at, ..a });
                }
                if let Some(b) = b {
                    self.report(R { at, ..b });
                }
                at += 5;
            }
        }
        /// The safety property over every answer: the first answer that
        /// names term t's primary to itself comes at least validity + grace
        /// (62 s) after the last answer that named term t-1's primary to
        /// itself.
        fn check_no_overlap(&self) {
            let to_self = |term: u64| self.answers.iter().filter(move |(_, to, n, t2)| *t2 == term && n.as_deref() == Some(to.as_str())).map(|a| a.0);
            for term in 2..=self.stored.term {
                if let (Some(first), Some(prev_last)) = (to_self(term).next(), to_self(term - 1).last()) {
                    assert!(first >= prev_last + 62, "term {term} named at {first}, term {} answered at {prev_last}", term - 1);
                }
            }
        }
    }

    #[test]
    fn none_reporting_names_nobody() {
        let s = Sim::new(&["a", "b"]);
        let d = decide(&s.stored, &s.live, &s.seen, &s.configured, 10 * S + OFFSET, &t());
        assert_eq!((d.names, d.note, d.stored.term), (None, Some(Note::NoWorkingNode), 0));
    }

    #[test]
    fn one_or_all_reporting_names_the_highest_working_node() {
        // Only b reports: b is named at once (no earlier term).
        let mut s = Sim::new(&["a", "b"]);
        assert_eq!(s.report(r(0, "b")).as_deref(), Some("b"));
        assert_eq!(s.stored.term, 1);
        // Both report from the start: a is named.
        let mut s = Sim::new(&["a", "b"]);
        assert_eq!(s.report(r(0, "a")).as_deref(), Some("a"));
        assert_eq!(s.report(r(0, "b")).as_deref(), Some("a"));
        assert_eq!(s.stored.term, 1);
    }

    /// Acceptance (2): a stops reporting; nobody else is named before
    /// validity + grace after the last answer naming a, and b is named once
    /// a's last report is older than takeover_after.
    #[test]
    fn a_silent_primary_is_replaced_after_takeover_after_and_never_before_the_hold() {
        let mut s = Sim::new(&["a", "b"]);
        s.both(0, 100, Some(r(0, "a")), Some(r(0, "b")));
        // a's last report and answer at 95.
        s.both(100, 300, None, Some(r(0, "b")));
        let first_b = s.answers.iter().find(|(_, _, n, _)| n.as_deref() == Some("b")).unwrap().0;
        assert!(first_b > 95 + 120 && first_b <= 95 + 120 + 5, "b named at {first_b}");
        assert!(first_b >= 95 + 62);
        assert_eq!(s.stored.term, 2);
        assert!(s.changes.contains(&(first_b, Change::Takeover)));
        s.check_no_overlap();
    }

    #[test]
    fn a_primary_that_reports_not_working_loses_the_job_like_a_silent_one() {
        let mut s = Sim::new(&["a", "b"]);
        s.both(0, 100, Some(r(0, "a")), Some(r(0, "b")));
        // From 100 a reports "not working": answers to it name nobody at once.
        let down = R { working: false, ..r(0, "a") };
        assert_eq!(s.report(R { at: 100, ..down }), None);
        assert!(s.changes.contains(&(100, Change::Withdrawn)));
        s.both(105, 200, Some(down), Some(r(0, "b")));
        // b is named once the hold after a's last permit (answer at 95) passed.
        let first_b = s.answers.iter().find(|(_, _, n, _)| n.as_deref() == Some("b")).unwrap().0;
        assert_eq!(first_b, 160, "95 + 60 + 2 = 157, the next report at 160");
        s.check_no_overlap();
    }

    /// Acceptance (3) and the stable period: a returns, b stays for
    /// stable_for, then a is named with the next term after the hold.
    #[test]
    fn the_first_node_returns_after_the_stable_period() {
        let mut s = Sim::new(&["a", "b"]);
        s.both(0, 100, Some(r(0, "a")), Some(r(0, "b")));
        s.both(100, 400, None, Some(r(0, "b")));
        assert_eq!(s.stored.primary.as_deref(), Some("b"));
        // a reports working from 400 on.
        s.both(400, 400 + 1800, Some(r(0, "a")), Some(r(0, "b")));
        assert_eq!(s.stored.primary.as_deref(), Some("b"), "b stays for the stable period");
        s.both(2200, 2400, Some(r(0, "a")), Some(r(0, "b")));
        assert_eq!((s.stored.primary.as_deref(), s.stored.term), (Some("a"), 3));
        // The return withdrew b at 2200 and named a after b's last answer + 62.
        let withdrawn = s.changes.iter().find(|(_, c)| *c == Change::Withdrawn && true).map(|(at, _)| *at).filter(|at| *at >= 2200).unwrap();
        let returned = s.changes.iter().find(|(_, c)| *c == Change::Return).unwrap().0;
        assert_eq!(withdrawn, 2200);
        assert!(returned >= 2195 + 62, "{returned}");
        // b's answers now say primary a, term 3.
        assert_eq!(s.answers.last().unwrap(), &(2395, "b".to_string(), Some("a".to_string()), 3));
        s.check_no_overlap();
    }

    #[test]
    fn one_missed_report_restarts_the_stable_period() {
        let mut s = Sim::new(&["a", "b"]);
        s.both(0, 100, Some(r(0, "a")), Some(r(0, "b")));
        s.both(100, 400, None, Some(r(0, "b")));
        s.both(400, 1000, Some(r(0, "a")), Some(r(0, "b")));
        // a misses reports from 1000 to 1020 (a gap of 20 s > stable_gap 15 s).
        s.both(1000, 1020, None, Some(r(0, "b")));
        s.both(1020, 2210, Some(r(0, "a")), Some(r(0, "b")));
        assert_eq!(s.stored.primary.as_deref(), Some("b"), "400 + 1800 passed, but the run started again at 1020");
        s.both(2210, 3000, Some(r(0, "a")), Some(r(0, "b")));
        assert_eq!(s.stored.primary.as_deref(), Some("a"));
        let returned = s.changes.iter().find(|(_, c)| *c == Change::Return).unwrap().0;
        assert!(returned >= 1020 + 1800, "{returned}");
    }

    #[test]
    fn a_node_not_allowed_is_named_only_when_no_allowed_node_works() {
        // a works but is reconciling (not allowed); b allowed: b is named.
        let mut s = Sim::new(&["a", "b"]);
        let a_rec = R { allowed: false, ..r(0, "a") };
        s.both(0, 50, Some(a_rec), Some(r(0, "b")));
        // At 0 a reported first and was the only working node: named.
        assert_eq!(s.answers[0].2.as_deref(), Some("a"));
        // b allowed: a loses the job (not allowed), b after the hold.
        assert_eq!(s.stored.primary.as_deref(), Some("a"));
        s.both(50, 100, Some(a_rec), Some(r(0, "b")));
        assert_eq!(s.stored.primary.as_deref(), Some("b"));
        assert!(s.changes.iter().any(|(_, c)| *c == Change::NotAllowed));
        s.check_no_overlap();
        // Only a works, and it is not allowed: it is named anyway.
        let mut s = Sim::new(&["a", "b"]);
        assert_eq!(s.report(a_rec).as_deref(), Some("a"));
    }

    /// Acceptance (5) and A3: a restart while a is primary: a is named again
    /// at once or nobody; b only after validity + grace from the start.
    #[test]
    fn after_a_restart_only_the_stored_primary_is_named_until_the_hold_passed() {
        for restart_at in [100u64, 101, 103, 157, 158, 200] {
            let mut s = Sim::new(&["a", "b"]);
            s.both(0, 100, Some(r(0, "a")), Some(r(0, "b")));
            s.restart(restart_at);
            // b reports first after the restart: nobody is named.
            assert_eq!(s.report(r(restart_at, "b")), None, "restart at {restart_at}");
            assert_eq!(s.changes.last().unwrap().1, Change::Withdrawn);
            // a reports: named again, same term.
            assert_eq!(s.report(r(restart_at + 1, "a")).as_deref(), Some("a"));
            assert_eq!(s.stored.term, 1);
            // a goes silent at restart_at + 1; b named only after 62 s from
            // a's last answer and 120 s of silence.
            s.both(restart_at + 2, restart_at + 400, None, Some(r(0, "b")));
            let first_b = s.answers.iter().find(|(_, _, n, _)| n.as_deref() == Some("b")).unwrap().0;
            assert!(first_b >= restart_at + 1 + 120, "restart {restart_at}: b at {first_b}");
            s.check_no_overlap();
        }
    }

    #[test]
    fn after_a_restart_with_a_dead_primary_the_next_waits_for_the_hold_from_the_start() {
        let mut s = Sim::new(&["a", "b"]);
        s.both(0, 100, Some(r(0, "a")), Some(r(0, "b")));
        // a died at 95; the decider restarts at 300 (a's silence is already
        // longer than takeover_after, but this process saw nothing).
        s.restart(300);
        s.both(300, 400, None, Some(r(0, "b")));
        let first_b = s.answers.iter().filter(|(at, ..)| *at >= 300).find(|(_, _, n, _)| n.as_deref() == Some("b")).unwrap().0;
        assert_eq!(first_b, 365, "300 + 62 = 362, next report at 365");
        assert_eq!(s.answers.iter().find(|(at, ..)| *at == 300).unwrap().2, None);
    }

    /// A forward jump of the decider's sleep-counting clock (the decider's
    /// machine slept): the primary's reports are old at wake, and the next
    /// is named at once if the hold passed, which it has in real time.
    #[test]
    fn a_sleep_of_the_deciders_machine_counts_as_time() {
        let mut s = Sim::new(&["a", "b"]);
        s.both(0, 100, Some(r(0, "a")), Some(r(0, "b")));
        // The decider sleeps from 95 to 1000; both nodes kept reporting into
        // the void. At 1000 b's report arrives first.
        assert_eq!(s.report(r(1000, "b")).as_deref(), Some("b"), "a's last answer at 95: 95 + 62 has passed");
        assert_eq!(s.stored.term, 2);
        // Then a's report: a works, is higher, but must wait the stable period.
        assert_eq!(s.report(r(1000, "a")).as_deref(), Some("b"));
        s.check_no_overlap();
    }

    #[test]
    fn a_short_sleep_of_the_deciders_machine_keeps_the_primary() {
        let mut s = Sim::new(&["a", "b"]);
        s.both(0, 100, Some(r(0, "a")), Some(r(0, "b")));
        // Asleep 95 → 150: a's report arrives first at wake: still recent
        // (55 s < 120 s); named.
        assert_eq!(s.report(r(150, "a")).as_deref(), Some("a"));
        assert_eq!(s.report(r(150, "b")).as_deref(), Some("a"));
    }

    /// A9: a list change takes effect only after the last-named primary
    /// reported the new version.
    #[test]
    fn a_list_change_waits_for_the_primary_to_report_the_new_version() {
        let mut s = Sim::new(&["a", "b"]);
        s.both(0, 30, Some(r(0, "a")), Some(r(0, "b")));
        // The operator adds c first in the list.
        s.configured = list(&["c", "a", "b"]);
        let v = list_version(&s.configured);
        s.report(r(30, "c"));
        s.report(r(30, "a"));
        assert_eq!(s.stored.list, list(&["a", "b"]), "a has not reported the new version");
        // a goes silent; c works: c is not in the applied list, b is named.
        s.both(35, 300, None, Some(r(0, "b")));
        for at in (35..300).step_by(5) {
            s.report(r(at, "c"));
        }
        assert_eq!(s.stored.primary.as_deref(), Some("b"));
        assert!(s.answers.iter().all(|(_, _, n, _)| n.as_deref() != Some("c")));
        // b, now primary, reports the new version: the list applies; c is
        // higher and must work for the stable period first.
        s.report_v(r(300, "b"), Some(v.clone()));
        assert_eq!(s.stored.list, list(&["c", "a", "b"]));
        assert!(s.changes.contains(&(300, Change::ListApplied)));
    }

    #[test]
    fn before_any_term_a_list_change_applies_at_once() {
        let mut s = Sim::new(&["a"]);
        s.configured = list(&["b"]);
        assert_eq!(s.report(r(0, "b")).as_deref(), Some("b"));
        assert_eq!(s.changes[0], (0, Change::ListApplied));
    }

    /// A restart at each point of a run (every 5 s of a takeover and a
    /// return, with a forward jump of the clock in the middle): the term
    /// never decreases and no term's first answer to its primary comes
    /// within validity + grace of the previous primary's last one.
    #[test]
    fn a_restart_at_any_point_keeps_the_hold() {
        let script = |s: &mut Sim, restart_at: Option<u64>| {
            let mut at = 0;
            while at < 2600 {
                if Some(at) == restart_at {
                    s.restart(at);
                }
                // a silent from 100 to 400; the clock jumps at 1000 (the
                // decider's machine slept 300 s: no reports in between).
                if (1000..1300).contains(&at) {
                    at += 5;
                    continue;
                }
                if !(100..400).contains(&at) {
                    s.report(r(at, "a"));
                }
                s.report(r(at, "b"));
                at += 5;
            }
        };
        let mut plain = Sim::new(&["a", "b"]);
        script(&mut plain, None);
        plain.check_no_overlap();
        assert!(plain.stored.term >= 3, "takeover and return happened");
        for restart_at in (0..2600).step_by(5) {
            let mut s = Sim::new(&["a", "b"]);
            script(&mut s, Some(restart_at));
            s.check_no_overlap();
        }
    }

    #[test]
    fn a_report_of_a_node_outside_the_list_never_counts() {
        let mut s = Sim::new(&["a"]);
        assert_eq!(s.report(r(0, "x")), None);
    }

    /// Review S2b-01r, the review's timeline: P primary in term 5 with list
    /// {P, W}; X added; W named in term 6 under the old list and reports the
    /// new version at 135 (the list applies); W stops reporting. X is not
    /// named at W's hold (192) or at its takeover time (255), only after
    /// the apply plus the longest promise and the grace (437), and a stored
    /// wait survives in the state.
    #[test]
    fn a_node_new_in_the_list_waits_the_longest_promise_after_the_apply() {
        let old = list(&["node-p", "node-w"]);
        let new = list(&["node-p", "node-w", "node-x"]);
        let v_new = list_version(&new);
        let mut stored = Stored { term: 6, primary: Some("node-w".into()), withdrawn: false, list: old.clone(), held: Some(Held { validity: 60 * S, grace: 2 * S }), new_nodes: None };
        let live = Live { started_at: Duration::ZERO, last_answer_to_primary: Some(130 * S), t_this_boot: true };
        let seen_at = |w_last: u32, x_last: u32| {
            let mut m = BTreeMap::new();
            m.insert("node-w".to_string(), Seen { last: w_last * S, working: true, may_be_primary: true, list_version: Some(v_new.clone()), working_since: Some(0 * S) });
            m.insert("node-x".to_string(), Seen { last: x_last * S, working: true, may_be_primary: true, list_version: Some(v_new.clone()), working_since: Some(0 * S) });
            m
        };
        // 135: W reports the new version: the list applies, X waits.
        let d = decide(&stored, &live, &seen_at(135, 135), &new, 135 * S, &t());
        assert!(d.changes.contains(&Change::ListApplied));
        let n = d.stored.new_nodes.clone().expect("X waits");
        assert_eq!((n.names.clone(), n.until), (vec!["node-x".to_string()], 135 * S + MAX_PROMISE + 2 * S));
        stored = d.stored;
        // W stops reporting at 136. X reports on.
        for at in [192u32, 255, 300, 436] {
            let d = decide(&stored, &live, &seen_at(136, at), &new, at * S, &t());
            assert_ne!(d.names.as_deref(), Some("node-x"), "X is not named at {at}");
            stored = d.stored;
        }
        let d = decide(&stored, &live, &seen_at(136, 438), &new, 438 * S, &t());
        assert_eq!(d.names.as_deref(), Some("node-x"), "after the wait");
        assert!(d.stored.new_nodes.is_none());
    }
}
