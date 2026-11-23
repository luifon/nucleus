//! The check window (ADR-043 §3) as a state machine without I/O.
//!
//! The supervisor asks [`Window::next`] what to do at a given time, runs
//! the checks when told to, and records each round with [`Window::record`],
//! which says which alert to send. Times are epoch seconds.

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Window {
    pub format: u32,
    /// The supervisor protocol this file was written under
    /// ([`crate::store::PROTOCOL`]); a build of another protocol does not
    /// act on it (review r3 H1).
    pub protocol: u32,
    /// Unique per install; a supervisor that finished a check round for an
    /// older id drops the result.
    pub id: String,
    /// The generation under check (the newest install).
    pub candidate: u64,
    /// The known-good generation a rollback installs.
    pub target: u64,
    /// The installs since `target`, oldest first; `candidate` is last. More
    /// than one when a fix was installed inside an open window.
    pub chain: Vec<u64>,
    pub started_at: i64,
    pub ends_at: i64,
    pub interval_secs: u64,
    pub status: Status,
    #[serde(default)]
    pub decision: Option<Decision>,
    #[serde(default)]
    pub last_round: Option<Round>,
    /// The last round failed.
    #[serde(default)]
    pub failing: bool,
    /// A failure alert was sent for this window.
    #[serde(default)]
    pub alerted: bool,
    #[serde(default)]
    pub ended_at: Option<i64>,
    #[serde(default)]
    pub outcome: Option<String>,
    /// The validated `[generations]` settings when the window opened. The
    /// supervisor uses them when `nucleus.toml` cannot be read later, so a
    /// broken settings file never stops the window (review M4).
    #[serde(default)]
    pub settings: Option<nucleus_core::config::GenerationsConfig>,
    /// The state of each service job before the install restarted anything
    /// (or, when it could not be read then, when the supervisor first
    /// looked), so a round sees the runs and exits since the window started
    /// (reviews H7, M1).
    #[serde(default)]
    pub service_baseline: Option<Vec<crate::deps::ServiceState>>,
    /// The boot the baseline was read in. launchd's counters start again at
    /// every boot; after a reboot every run counts (review M1).
    #[serde(default)]
    pub service_boot: Option<String>,
    /// An alert about unreadable settings was sent for this window.
    #[serde(default)]
    pub settings_alerted: bool,
    /// A rollback attempt that changed nothing failed (writers that did not
    /// stop, a snapshot that failed its check); the supervisor tries again
    /// at the next interval. Holds the last error.
    #[serde(default)]
    pub rollback_retry: Option<String>,
    /// When the next rollback attempt may run.
    #[serde(default)]
    pub rollback_retry_at: Option<i64>,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Status {
    Open,
    /// The candidate stays installed (checks passed at the end, or "keep it").
    Accepted,
    RolledBack,
    /// A newer install replaced this window.
    Superseded,
    /// The window cannot continue (the installed file changed outside the
    /// generations, or the rollback itself failed). No automatic action.
    Abandoned,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Decision {
    Keep,
    RollBackNow,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Round {
    pub started_at: i64,
    pub finished_at: i64,
    pub checks: Vec<CheckResult>,
}

impl Round {
    pub fn passed(&self) -> bool {
        self.checks.iter().all(|c| c.ok)
    }
    pub fn failed_names(&self) -> Vec<String> {
        self.checks.iter().filter(|c| !c.ok).map(|c| c.name.clone()).collect()
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct CheckResult {
    pub name: String,
    pub ok: bool,
    /// The end of the check's output, for the alert.
    pub detail: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EndReason {
    /// The window ran out.
    WindowEnd,
    /// The operator answered.
    Operator,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Next {
    /// The window is closed; the supervisor stops.
    Done,
    Accept(EndReason),
    RollBack(EndReason),
    /// Run a round now. `last` is the round at the end of the window.
    RunChecks { last: bool },
    /// Nothing to do before this time.
    Wait(i64),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AlertKind {
    /// A round failed after a passing round (or as the first round).
    Failed,
    /// A round passed after a failing round.
    Recovered,
}

impl Window {
    pub fn new(candidate: u64, target: u64, chain: Vec<u64>, now: i64, length_secs: u64, interval_secs: u64) -> Self {
        Self {
            format: crate::store::FORMAT,
            protocol: crate::store::PROTOCOL,
            id: format!("w-{candidate}-{now}"),
            candidate,
            target,
            chain,
            started_at: now,
            ends_at: now + length_secs as i64,
            interval_secs,
            status: Status::Open,
            decision: None,
            last_round: None,
            failing: false,
            alerted: false,
            ended_at: None,
            outcome: None,
            settings: None,
            service_baseline: None,
            service_boot: None,
            settings_alerted: false,
            rollback_retry: None,
            rollback_retry_at: None,
        }
    }

    pub fn is_open(&self) -> bool {
        self.status == Status::Open
    }

    /// Apply the current `[generations]` lengths: a changed window length
    /// moves the end of an open window (counted from its start).
    pub fn apply_lengths(&mut self, length_secs: u64, interval_secs: u64) -> bool {
        let ends_at = self.started_at + length_secs as i64;
        let changed = ends_at != self.ends_at || interval_secs != self.interval_secs;
        self.ends_at = ends_at;
        self.interval_secs = interval_secs;
        changed
    }

    pub fn next(&self, now: i64) -> Next {
        if !self.is_open() {
            return Next::Done;
        }
        match self.decision {
            Some(Decision::Keep) => return Next::Accept(EndReason::Operator),
            Some(Decision::RollBackNow) => return Next::RollBack(EndReason::Operator),
            None => {}
        }
        if now >= self.ends_at {
            // The decision at the end uses a round that started at or after
            // the end, so a fix that landed late is seen.
            return match &self.last_round {
                Some(r) if r.started_at >= self.ends_at => {
                    if r.passed() {
                        Next::Accept(EndReason::WindowEnd)
                    } else {
                        Next::RollBack(EndReason::WindowEnd)
                    }
                }
                _ => Next::RunChecks { last: true },
            };
        }
        let due = match &self.last_round {
            Some(r) => r.started_at + self.interval_secs as i64,
            // The first round waits one interval, so the services restarted
            // by the install have started.
            None => self.started_at + self.interval_secs as i64,
        };
        if now >= due { Next::RunChecks { last: false } } else { Next::Wait(due.min(self.ends_at)) }
    }

    /// Record a finished round; returns the alert it calls for.
    pub fn record(&mut self, round: Round) -> Option<AlertKind> {
        let passed = round.passed();
        let was_failing = self.failing;
        self.failing = !passed;
        self.last_round = Some(round);
        match (was_failing, passed) {
            (false, false) => {
                self.alerted = true;
                Some(AlertKind::Failed)
            }
            (true, true) => Some(AlertKind::Recovered),
            _ => None,
        }
    }

    pub fn close(&mut self, status: Status, now: i64, outcome: impl Into<String>) {
        self.status = status;
        self.ended_at = Some(now);
        self.outcome = Some(outcome.into());
    }
}

/// The service check of a round (reviews H7, M1): every job that runs the
/// binary is loaded (C-11: except one that was not loaded before the
/// install, which the operator stopped on purpose); a resident job has a process; and no job has exited
/// with a failure, or been restarted twice or more, since the window
/// started. `baseline` is the state before the install restarted anything,
/// read in the boot `base_boot`; `now` is read in `now_boot`. After a reboot,
/// or when a job's counter is lower than its baseline (launchd started
/// counting again), every run of the job counts.
pub fn evaluate_services(
    baseline: &[crate::deps::ServiceState],
    base_boot: Option<&str>,
    now: &[crate::deps::ServiceState],
    now_boot: Option<&str>,
) -> CheckResult {
    let rebooted = matches!((base_boot, now_boot), (Some(a), Some(b)) if a != b);
    let mut fails = Vec::new();
    for s in now {
        let base_runs = if rebooted { 0 } else { baseline.iter().find(|b| b.label == s.label).map(|b| b.runs).unwrap_or(0) };
        let base_runs = if s.runs < base_runs { 0 } else { base_runs };
        let new_runs = s.runs - base_runs;
        if !s.loaded {
            // C-11: a job the operator stopped before the install (not
            // loaded in the baseline) stays stopped on purpose.
            if baseline.iter().any(|b| b.label == s.label && !b.loaded) {
                continue;
            }
            fails.push(format!("{}: not loaded", s.label));
            continue;
        }
        if s.resident && s.pid.is_none() {
            fails.push(format!("{}: not running (last exit {})", s.label, s.last_exit.map(|e| e.to_string()).unwrap_or_else(|| "none".into())));
            continue;
        }
        if new_runs > 0 && s.last_exit.is_some_and(|e| e != 0) {
            fails.push(format!("{}: exited with {} since the window started", s.label, s.last_exit.unwrap_or_default()));
            continue;
        }
        if s.resident && new_runs >= 2 {
            fails.push(format!("{}: restarted {new_runs} times since the window started", s.label));
        }
    }
    CheckResult {
        name: "service-health".into(),
        ok: fails.is_empty(),
        detail: if fails.is_empty() { format!("{} jobs healthy", now.len()) } else { fails.join("; ") },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn round(at: i64, ok: bool) -> Round {
        Round { started_at: at, finished_at: at + 1, checks: vec![CheckResult { name: "self-test".into(), ok, detail: String::new() }] }
    }

    #[test]
    fn timer_runs_rounds_each_interval_and_a_last_one_at_the_end() {
        let w = Window::new(2, 1, vec![2], 1000, 1800, 60);
        assert_eq!(w.ends_at, 2800, "30 minutes");
        assert_eq!(w.next(1000), Next::Wait(1060));
        assert_eq!(w.next(1060), Next::RunChecks { last: false });
        let mut w2 = w.clone();
        w2.record(round(1060, true));
        assert_eq!(w2.next(1100), Next::Wait(1120));
        assert_eq!(w2.next(2800), Next::RunChecks { last: true }, "a round before the end does not decide");
        w2.record(round(2800, true));
        assert_eq!(w2.next(2801), Next::Accept(EndReason::WindowEnd));
    }

    #[test]
    fn a_failure_alerts_at_once_and_rolls_back_only_at_the_end() {
        let mut w = Window::new(2, 1, vec![2], 0, 1800, 60);
        assert_eq!(w.record(round(60, false)), Some(AlertKind::Failed));
        assert_eq!(w.record(round(120, false)), None, "one alert, not one per round");
        assert_eq!(w.next(150), Next::Wait(180), "no rollback inside the window");
        assert_eq!(w.next(1800), Next::RunChecks { last: true });
        w.record(round(1800, false));
        assert_eq!(w.next(1801), Next::RollBack(EndReason::WindowEnd));
    }

    #[test]
    fn checks_that_pass_again_before_the_end_keep_the_build() {
        let mut w = Window::new(2, 1, vec![2], 0, 1800, 60);
        w.record(round(60, false));
        assert_eq!(w.record(round(120, true)), Some(AlertKind::Recovered));
        w.record(round(1800, true));
        assert_eq!(w.next(1800), Next::Accept(EndReason::WindowEnd));
    }

    #[test]
    fn operator_answers_win_over_the_timer() {
        let mut w = Window::new(2, 1, vec![2], 0, 1800, 60);
        w.record(round(60, false));
        w.decision = Some(Decision::Keep);
        assert_eq!(w.next(61), Next::Accept(EndReason::Operator));
        w.decision = Some(Decision::RollBackNow);
        assert_eq!(w.next(61), Next::RollBack(EndReason::Operator));
        w.close(Status::RolledBack, 62, "operator");
        assert_eq!(w.next(63), Next::Done);
    }

    #[test]
    fn crashing_services_fail_the_service_check() {
        use crate::deps::ServiceState;
        let st = |label: &str, resident: bool, pid: Option<i64>, runs: u64, last_exit: Option<i64>| ServiceState {
            label: label.into(),
            resident,
            loaded: true,
            pid,
            runs,
            last_exit,
        };
        let base = vec![st("discord", true, Some(10), 1, None), st("tick", false, None, 5, Some(1))];
        let healthy = vec![st("discord", true, Some(10), 1, None), st("tick", false, None, 5, Some(1))];
        assert!(evaluate_services(&base, None, &healthy, None).ok, "an exit before the window does not count");
        let dead = vec![st("discord", true, None, 2, Some(101)), st("tick", false, None, 5, Some(1))];
        assert!(!evaluate_services(&base, None, &dead, None).ok, "a resident job with no process");
        let looping = vec![st("discord", true, Some(12), 3, Some(0)), st("tick", false, None, 5, Some(1))];
        assert!(!evaluate_services(&base, None, &looping, None).ok, "a resident job restarted twice");
        let tick_fails = vec![st("discord", true, Some(10), 1, None), st("tick", false, None, 6, Some(1))];
        let r = evaluate_services(&base, None, &tick_fails, None);
        assert!(!r.ok && r.detail.contains("tick: exited with 1"), "{}", r.detail);
        let mut unloaded = healthy.clone();
        unloaded[1].loaded = false;
        assert!(!evaluate_services(&base, None, &unloaded, None).ok);
    }

    /// C-11 (takeover acceptance preparation): a job the operator stopped
    /// before the install (not loaded in the baseline: its timer stopped, or
    /// its unit unloaded) does not fail the window's service check while it
    /// stays stopped; a job that was loaded and is not any more still fails
    /// it. A timer job between runs is loaded (its timer runs).
    #[test]
    fn c11_a_job_stopped_before_the_install_does_not_fail_the_window() {
        use crate::deps::ServiceState;
        let st = |label: &str, loaded: bool| ServiceState { label: label.into(), resident: false, loaded, pid: None, runs: 3, last_exit: Some(0) };
        let base = vec![st("backup", false), st("tick", true)];
        let now = vec![st("backup", false), st("tick", true)];
        let r = evaluate_services(&base, None, &now, None);
        assert!(r.ok, "{}", r.detail);
        let now = vec![st("backup", false), st("tick", false)];
        let r = evaluate_services(&base, None, &now, None);
        assert!(!r.ok && r.detail.contains("tick: not loaded") && !r.detail.contains("backup"), "{}", r.detail);
        // After a reboot the baseline still says what the operator stopped.
        assert!(evaluate_services(&base, Some("b1"), &[st("backup", false), st("tick", true)], Some("b2")).ok);
    }

    #[test]
    fn m1_a_failed_interval_run_after_a_reboot_counts() {
        // Review M1 reproduction: baseline runs=100, then a reboot; the
        // interval job runs once and exits 101.
        use crate::deps::ServiceState;
        let st = |runs: u64, last_exit: Option<i64>| ServiceState { label: "p.tick".into(), resident: false, loaded: true, pid: None, runs, last_exit };
        let base = vec![st(100, Some(0))];
        let after = vec![st(1, Some(101))];
        let r = evaluate_services(&base, Some("boot-1"), &after, Some("boot-2"));
        assert!(!r.ok && r.detail.contains("exited with 101"), "{}", r.detail);
        // Without a boot id, a counter below its baseline also counts again.
        assert!(!evaluate_services(&base, None, &after, None).ok);
        // A later successful run after the reboot passes.
        assert!(evaluate_services(&base, Some("boot-1"), &[st(2, Some(0))], Some("boot-2")).ok);
    }

    #[test]
    fn a_changed_length_moves_the_end() {
        let mut w = Window::new(2, 1, vec![2], 0, 1800, 60);
        assert!(w.apply_lengths(600, 60));
        assert_eq!(w.ends_at, 600);
        assert_eq!(w.next(600), Next::RunChecks { last: true });
        assert!(!w.apply_lengths(600, 60));
    }
}
