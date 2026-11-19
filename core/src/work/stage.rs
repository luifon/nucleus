//! Pipeline stages, their transitions, and the pure decisions the pipeline
//! makes from agent output (ADR-036). Everything here is pure and
//! unit-tested; `pipeline.rs` applies it. Operator messages are read in
//! `decide.rs`.

use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};

/// Where a run is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RunState {
    /// Accepted; the eval agent has not started.
    Queued,
    /// The eval agent runs.
    Eval,
    /// Discussion with the operator until a plan is approved.
    Refinement,
    /// The implementation agent runs, then Nucleus runs the tests.
    Implementation,
    /// Nucleus pushes the branch, opens the draft pull request and posts
    /// its link on the issue; the run then waits for the review.
    Pr,
    /// The draft pull request is open and waits for a review; the poll
    /// reads its state at the repo's poll interval.
    InReview,
    /// The pull request was merged. Terminal.
    Merged,
    /// The pull request was closed without being merged. Terminal.
    NotMerged,
    /// Closed at its source before a pull request existed (the issue was
    /// closed), or closed before the review stages existed.
    Closed,
    /// A step failed; `nucleus work retry` or the dashboard resumes it.
    Failed,
    Cancelled,
    /// The source changed after the gate was satisfied (the issue text, a
    /// comment the run used, the label event): the run stops for good.
    /// Re-adding the label starts a new run from the current text.
    Stale,
    /// A check before a privileged step stopped it: the secret guard found
    /// something in what was about to be published, or a pinned executable
    /// changed. Nothing was published; `retry` checks again, `cancel` stops
    /// the run.
    Blocked,
    /// The issue text or a comment the run uses has content that GitHub's
    /// page does not show (an HTML comment, invisible characters, …). No
    /// agent runs until the operator releases the run or cancels it.
    Held,
}

impl RunState {
    pub const ALL: [RunState; 14] = [
        RunState::Queued,
        RunState::Eval,
        RunState::Refinement,
        RunState::Implementation,
        RunState::Pr,
        RunState::InReview,
        RunState::Merged,
        RunState::NotMerged,
        RunState::Closed,
        RunState::Failed,
        RunState::Cancelled,
        RunState::Stale,
        RunState::Blocked,
        RunState::Held,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            RunState::Queued => "queued",
            RunState::Eval => "eval",
            RunState::Refinement => "refinement",
            RunState::Implementation => "implementation",
            RunState::Pr => "pr",
            RunState::InReview => "in_review",
            RunState::Merged => "merged",
            RunState::NotMerged => "not_merged",
            RunState::Closed => "closed",
            RunState::Failed => "failed",
            RunState::Cancelled => "cancelled",
            RunState::Stale => "stale",
            RunState::Blocked => "blocked",
            RunState::Held => "held",
        }
    }

    pub fn parse(s: &str) -> Option<RunState> {
        RunState::ALL.into_iter().find(|st| st.as_str() == s)
    }

    /// No further work and no retry.
    pub fn is_terminal(self) -> bool {
        matches!(self, RunState::Closed | RunState::Cancelled | RunState::Stale | RunState::Merged | RunState::NotMerged)
    }

    /// The terminal stages as an SQL list: `('merged','not_merged',...)`,
    /// together with the terminal states of the run states
    /// ([`super::run_state::RunState`], ADR-049): a query over every run
    /// leaves out the finished ones of both machines.
    pub fn terminal_sql() -> String {
        let mut names: Vec<&str> = RunState::ALL.into_iter().filter(|s| s.is_terminal()).map(|s| s.as_str()).collect();
        for s in super::run_state::RunState::ALL.into_iter().filter(|s| s.is_terminal()) {
            if !names.contains(&s.as_str()) {
                names.push(s.as_str());
            }
        }
        let quoted: Vec<String> = names.iter().map(|n| format!("'{n}'")).collect();
        format!("({})", quoted.join(","))
    }
}

/// What happened to a run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RunEvent {
    EvalStarted,
    /// The eval decided the run goes straight to implementation.
    EvalSimple,
    /// The eval decided the run needs a plan first.
    EvalNeedsPlan,
    PlanApproved,
    ImplementationDone,
    /// The pull request stage ended: the draft PR is open and its link is
    /// posted on the issue (or the source has no reply channel).
    Finished,
    /// The poll read the run's pull request as merged.
    PrMerged,
    /// The poll read the run's pull request as closed without a merge.
    PrClosed,
    /// The poll read a pull request it had seen closed as open again.
    PrReopened,
    Failed,
    Cancel,
    /// The event was closed at its source (the issue was closed).
    SourceClosed,
    /// The source no longer matches what the run is bound to.
    Stale,
    /// The secret guard stopped a publishing step.
    Blocked,
    /// Resume a failed run at the stage it failed in.
    Retry { failed_in: RunState },
    /// Hidden content was found before an agent step: the run waits for
    /// the operator.
    Hold,
    /// The operator released a held run; it continues at the stage it was
    /// held in.
    Release { held_in: RunState },
}

/// The stage `from` moves to on `ev`, or an error when the event does not
/// apply to that stage. The only place stage changes are decided.
pub fn transition(from: RunState, ev: &RunEvent) -> Result<RunState> {
    use RunState::*;
    use RunEvent as E;
    let to = match (from, ev) {
        // A pull request closed without a merge can be reopened or merged
        // later: the review poll keeps reading it for a while.
        (NotMerged, E::PrReopened) => InReview,
        (NotMerged, E::PrMerged) => Merged,
        (s, _) if s.is_terminal() => bail!("item is {}; it does not change any more", s.as_str()),
        (Queued, E::EvalStarted) => Eval,
        (Eval, E::EvalSimple) => Implementation,
        (Eval, E::EvalNeedsPlan) => Refinement,
        (Refinement, E::PlanApproved) => Implementation,
        (Implementation, E::ImplementationDone) => Pr,
        (Pr, E::Finished) => InReview,
        (InReview, E::PrMerged) => Merged,
        (InReview, E::PrClosed) => NotMerged,
        // The work is done: only the pull request's state and the operator
        // (cancel) move a run in review.
        (InReview, E::Cancel) => Cancelled,
        (InReview, e) => bail!("{e:?} does not apply to an item in review"),
        (Failed, E::Failed) => bail!("item already failed"),
        (Queued | Eval | Refinement | Implementation | Pr, E::Blocked) => Blocked,
        (Blocked, E::Retry { failed_in: Queued | Eval }) => Queued,
        (Blocked, E::Retry { failed_in: failed_in @ (Refinement | Implementation | Pr) }) => *failed_in,
        (Queued | Eval | Refinement | Implementation, E::Hold) => Held,
        (Held, E::Release { held_in: held_in @ (Queued | Eval | Refinement | Implementation) }) => *held_in,
        (_, E::Failed) => Failed,
        (_, E::Cancel) => Cancelled,
        (_, E::SourceClosed) => Closed,
        (_, E::Stale) => Stale,
        (Failed, E::Retry { failed_in }) => match failed_in {
            // An eval is run again from the start.
            Queued | Eval => Queued,
            Refinement | Implementation | Pr | Held => *failed_in,
            Closed | Failed | Cancelled | Stale | Blocked | InReview | Merged | NotMerged => {
                bail!("nothing to retry in stage {}", failed_in.as_str())
            }
        },
        (s, e) => bail!("{e:?} does not apply to an item in the {} stage", s.as_str()),
    };
    Ok(to)
}

// ── eval ─────────────────────────────────────────────────────────────────

/// The eval agent's classes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Classification {
    Simple,
    Complex,
    Feature,
}

impl Classification {
    pub fn as_str(self) -> &'static str {
        match self {
            Classification::Simple => "simple",
            Classification::Complex => "complex",
            Classification::Feature => "feature",
        }
    }
}

/// The criteria the eval agent reports.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, ts_rs::TS)]
#[ts(export, rename = "WorkEvalCriteria")]
pub struct Criteria {
    /// `small` | `medium` | `large`.
    pub change_size: String,
    pub schema_impact: bool,
    pub security_impact: bool,
    pub public_api_impact: bool,
    /// 0.0 – 1.0.
    pub confidence: f64,
}

/// The eval result as stored (`items.eval_json`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, ts_rs::TS)]
#[ts(export, rename = "WorkEval")]
pub struct EvalResult {
    /// What the agent said: `simple` | `complex` | `feature`.
    pub classification: String,
    /// What the pipeline does: `simple` (straight to implementation) or the
    /// agent's class, raised to `complex` by [`decide`].
    pub effective: String,
    pub summary: String,
    pub reasons: Vec<String>,
    pub criteria: Criteria,
    /// Why the pipeline raised a `simple` to `complex`; empty otherwise.
    pub escalations: Vec<String>,
}

#[derive(Deserialize)]
struct RawEval {
    classification: Classification,
    #[serde(default)]
    summary: String,
    #[serde(default)]
    reasons: Vec<String>,
    criteria: Criteria,
}

pub const EVAL_OPEN: &str = "===EVAL===";
pub const EVAL_CLOSE: &str = "===END EVAL===";

/// The text between the last `open` line and the following `close` line.
fn last_block<'a>(text: &'a str, open: &str, close: &str) -> Option<&'a str> {
    let start = text.rfind(open)? + open.len();
    let rest = &text[start..];
    let end = rest.find(close)?;
    Some(rest[..end].trim())
}

/// Parse the eval agent's final message and apply the escalation policy.
pub fn parse_eval(text: &str, min_confidence: f64) -> Result<EvalResult> {
    let block = last_block(text, EVAL_OPEN, EVAL_CLOSE)
        .with_context(|| format!("the eval output has no {EVAL_OPEN} … {EVAL_CLOSE} block"))?;
    let json = block.trim().trim_start_matches("```json").trim_start_matches("```").trim_end_matches("```").trim();
    let raw: RawEval = serde_json::from_str(json).context("the eval block is not the expected JSON")?;
    if !(0.0..=1.0).contains(&raw.criteria.confidence) {
        bail!("the eval confidence {} is outside 0–1", raw.criteria.confidence);
    }
    if !matches!(raw.criteria.change_size.as_str(), "small" | "medium" | "large") {
        bail!("the eval change_size {:?} is not small, medium or large", raw.criteria.change_size);
    }
    if raw.reasons.is_empty() {
        bail!("the eval gives no reasons");
    }
    let (effective, escalations) = decide(raw.classification, &raw.criteria, min_confidence);
    Ok(EvalResult {
        classification: raw.classification.as_str().into(),
        effective: effective.as_str().into(),
        summary: raw.summary,
        reasons: raw.reasons,
        criteria: raw.criteria,
        escalations,
    })
}

/// The pipeline's own rule on top of the agent's class: a run goes
/// straight to implementation only when the agent says `simple` AND none of
/// the risk criteria holds. Otherwise it goes to refinement, where the
/// operator approves a plan. Returns the effective class and the reasons
/// for raising it.
pub fn decide(agent: Classification, c: &Criteria, min_confidence: f64) -> (Classification, Vec<String>) {
    if agent != Classification::Simple {
        return (agent, vec![]);
    }
    let mut why = Vec::new();
    if c.schema_impact {
        why.push("the change touches a schema".to_string());
    }
    if c.security_impact {
        why.push("the change has security impact".to_string());
    }
    if c.public_api_impact {
        why.push("the change touches a public API".to_string());
    }
    if c.change_size == "large" {
        why.push("the change is large".to_string());
    }
    if c.confidence < min_confidence {
        why.push(format!("the confidence {:.2} is below {:.2}", c.confidence, min_confidence));
    }
    if why.is_empty() {
        (Classification::Simple, why)
    } else {
        (Classification::Complex, why)
    }
}

// ── refinement ───────────────────────────────────────────────────────────

pub const PLAN_OPEN: &str = "===PLAN===";
pub const PLAN_CLOSE: &str = "===END PLAN===";

/// Split a refinement reply into the text for the operator and the plan it
/// proposes, if any. The plan markers are replaced by visible headings
/// (`label` names the plan version).
pub fn split_plan(reply: &str, label: &str) -> (String, Option<String>) {
    let Some(plan) = last_block(reply, PLAN_OPEN, PLAN_CLOSE) else {
        return (reply.trim().to_string(), None);
    };
    let plan = plan.to_string();
    let (open, close) = shown_markers(label);
    let shown = reply.replace(PLAN_OPEN, &open).replace(PLAN_CLOSE, &close);
    (shown.trim().to_string(), (!plan.is_empty()).then_some(plan))
}

/// The label of plan version `v` in a shown reply: `plan v<v>`.
pub fn plan_label(v: i64) -> String {
    format!("plan v{v}")
}

/// The lines [`split_plan`] puts in place of the plan markers:
/// `── <label> ──` and `── end of <label> ──`.
pub fn shown_markers(label: &str) -> (String, String) {
    (format!("── {label} ──"), format!("── end of {label} ──"))
}

/// Where the plan labelled `label` lies in a reply [`split_plan`] showed:
/// from the last start line to the first end line after it, as
/// [`split_plan`] took it. (start of the start line, end of the end line).
fn shown_plan_span(shown: &str, label: &str) -> Option<(usize, usize)> {
    let (open, close) = shown_markers(label);
    let start = shown.rfind(&open)?;
    let end = start + shown[start..].find(&close)? + close.len();
    Some((start, end))
}

/// The plan labelled `label` in a reply [`split_plan`] showed, trimmed.
pub fn shown_plan<'a>(shown: &'a str, label: &str) -> Option<&'a str> {
    let (start, end) = shown_plan_span(shown, label)?;
    let (open, close) = shown_markers(label);
    Some(shown[start + open.len()..end - close.len()].trim())
}

/// `shown` with the plan labelled `label`, markers included, replaced by
/// `with`. Unchanged when the markers are not there.
pub fn replace_shown_plan(shown: &str, label: &str, with: &str) -> String {
    match shown_plan_span(shown, label) {
        Some((start, end)) => format!("{}{with}{}", &shown[..start], &shown[end..]),
        None => shown.to_string(),
    }
}

/// Branch name for a run: `nucleus/item-<n>`. Code-owned: no part of
/// the issue title goes into it, because the branch name is written into
/// the implementation agent's brief outside the data fence.
pub fn branch_name(n: i64) -> String {
    format!("nucleus/item-{n}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stage_names_round_trip() {
        for s in RunState::ALL {
            assert_eq!(RunState::parse(s.as_str()), Some(s));
        }
        assert_eq!(RunState::parse("nope"), None);
    }

    #[test]
    fn transitions_follow_the_pipeline() {
        use RunState::*;
        use RunEvent as E;
        let ok = |from, ev: E, to| assert_eq!(transition(from, &ev).unwrap(), to, "{from:?} + {ev:?}");
        ok(Queued, E::EvalStarted, Eval);
        ok(Eval, E::EvalSimple, Implementation);
        ok(Eval, E::EvalNeedsPlan, Refinement);
        ok(Refinement, E::PlanApproved, Implementation);
        ok(Implementation, E::ImplementationDone, Pr);
        ok(Pr, E::Finished, InReview);
        ok(InReview, E::PrMerged, Merged);
        ok(InReview, E::PrClosed, NotMerged);
        ok(InReview, E::Cancel, Cancelled);
        ok(NotMerged, E::PrReopened, InReview);
        ok(NotMerged, E::PrMerged, Merged);
        for s in [Queued, Eval, Refinement, Implementation, Pr] {
            ok(s, E::Failed, Failed);
            ok(s, E::Cancel, Cancelled);
            ok(s, E::SourceClosed, Closed);
            ok(s, E::Stale, Stale);
        }
        ok(Failed, E::Stale, Stale);
        ok(Pr, E::Blocked, Blocked);
        ok(Blocked, E::Retry { failed_in: Pr }, Pr);
        ok(Queued, E::Blocked, Blocked);
        ok(Implementation, E::Blocked, Blocked);
        ok(Blocked, E::Retry { failed_in: Queued }, Queued);
        ok(Blocked, E::Cancel, Cancelled);
        ok(Blocked, E::Stale, Stale);
        ok(Failed, E::Cancel, Cancelled);
        ok(Failed, E::SourceClosed, Closed);
        ok(Failed, E::Retry { failed_in: Eval }, Queued);
        ok(Failed, E::Retry { failed_in: Queued }, Queued);
        ok(Failed, E::Retry { failed_in: Refinement }, Refinement);
        ok(Failed, E::Retry { failed_in: Implementation }, Implementation);
        ok(Failed, E::Retry { failed_in: Pr }, Pr);
        for s in [Queued, Eval, Refinement, Implementation] {
            ok(s, E::Hold, Held);
            ok(Held, E::Release { held_in: s }, s);
        }
        ok(Held, E::Cancel, Cancelled);
        ok(Held, E::Stale, Stale);
        ok(Held, E::SourceClosed, Closed);
        ok(Failed, E::Retry { failed_in: Held }, Held);
    }

    #[test]
    fn transitions_refuse_what_does_not_apply() {
        use RunState::*;
        use RunEvent as E;
        let bad = |from, ev: E| assert!(transition(from, &ev).is_err(), "{from:?} + {ev:?} must fail");
        // No skipping: a simple eval cannot come from refinement, a plan
        // cannot be approved before refinement, a PR not before the work.
        bad(Queued, E::EvalSimple);
        bad(Queued, E::PlanApproved);
        bad(Eval, E::PlanApproved);
        bad(Refinement, E::EvalSimple);
        bad(Refinement, E::ImplementationDone);
        bad(Implementation, E::PlanApproved);
        bad(Implementation, E::Finished);
        bad(Refinement, E::Finished);
        bad(Pr, E::PlanApproved);
        bad(Failed, E::Failed);
        bad(Refinement, E::Retry { failed_in: Eval });
        bad(Failed, E::Retry { failed_in: Closed });
        bad(Failed, E::Blocked);
        bad(Blocked, E::Blocked);
        bad(Blocked, E::Retry { failed_in: Closed });
        // Only a stage before an agent step holds; a release returns there.
        bad(Pr, E::Hold);
        bad(Held, E::Hold);
        bad(Refinement, E::Release { held_in: Refinement });
        bad(Held, E::Release { held_in: Pr });
        bad(Held, E::PlanApproved);
        // A run in review moves only on its pull request (or a cancel):
        // the issue closing, the label or an edit do not change it.
        for ev in [E::SourceClosed, E::Stale, E::Failed, E::Blocked, E::Hold, E::Finished, E::Retry { failed_in: Pr }] {
            bad(InReview, ev);
        }
        bad(Pr, E::PrMerged);
        bad(Implementation, E::PrClosed);
        bad(Failed, E::Retry { failed_in: InReview });
        // Terminal stages never change, except that a not-merged PR can be
        // reopened or merged later.
        for s in [Closed, Cancelled, Stale, Merged, NotMerged] {
            assert!(s.is_terminal());
            for ev in [E::Cancel, E::Failed, E::SourceClosed, E::Stale, E::Retry { failed_in: Eval }, E::PrClosed] {
                bad(s, ev);
            }
            if s != NotMerged {
                bad(s, E::PrMerged);
                bad(s, E::PrReopened);
            }
        }
        assert!(!InReview.is_terminal());
        // The run states' `finished` too (ADR-049 P3).
        assert_eq!(RunState::terminal_sql(), "('merged','not_merged','closed','cancelled','stale','finished')");
    }

    fn eval_text(class: &str, conf: f64, size: &str, schema: bool) -> String {
        format!(
            "Thinking out loud.\n{EVAL_OPEN}\n{{\"classification\":\"{class}\",\"summary\":\"s\",\
             \"reasons\":[\"r1\"],\"criteria\":{{\"change_size\":\"{size}\",\"schema_impact\":{schema},\
             \"security_impact\":false,\"public_api_impact\":false,\"confidence\":{conf}}}}}\n{EVAL_CLOSE}\n"
        )
    }

    #[test]
    fn eval_parsing_and_escalation() {
        let e = parse_eval(&eval_text("simple", 0.9, "small", false), 0.7).unwrap();
        assert_eq!((e.classification.as_str(), e.effective.as_str()), ("simple", "simple"));
        assert!(e.escalations.is_empty());

        let e = parse_eval(&eval_text("simple", 0.5, "small", false), 0.7).unwrap();
        assert_eq!(e.effective, "complex");
        assert!(e.escalations[0].contains("confidence"), "{:?}", e.escalations);

        let e = parse_eval(&eval_text("simple", 0.95, "large", true), 0.7).unwrap();
        assert_eq!(e.effective, "complex");
        assert_eq!(e.escalations.len(), 2);

        // Feature and complex are never lowered.
        let e = parse_eval(&eval_text("feature", 0.99, "small", false), 0.7).unwrap();
        assert_eq!(e.effective, "feature");

        // The last block wins, and a code fence inside it is accepted.
        let fenced = eval_text("simple", 0.9, "small", false)
            .replace(&format!("{EVAL_OPEN}\n"), &format!("{EVAL_OPEN}\n```json\n"))
            .replace(&format!("\n{EVAL_CLOSE}"), &format!("\n```\n{EVAL_CLOSE}"));
        let t = format!("{}\n{fenced}", eval_text("complex", 0.9, "small", false));
        let e = parse_eval(&t, 0.7).unwrap();
        assert_eq!(e.classification, "simple");

        assert!(parse_eval("no block", 0.7).is_err());
        assert!(parse_eval(&eval_text("simple", 1.5, "small", false), 0.7).is_err());
        assert!(parse_eval(&eval_text("simple", 0.9, "huge", false), 0.7).is_err());
        assert!(parse_eval(&eval_text("trivial", 0.9, "small", false), 0.7).is_err());
        assert!(parse_eval(&eval_text("simple", 0.9, "small", false).replace("[\"r1\"]", "[]"), 0.7).is_err());
    }

    #[test]
    fn plan_extraction() {
        let (shown, plan) = split_plan("Here is the plan.\n===PLAN===\n1. a\n2. b\n===END PLAN===\nOK?", "plan v2");
        assert_eq!(plan.as_deref(), Some("1. a\n2. b"));
        assert!(shown.contains("── plan v2 ──") && shown.contains("── end of plan v2 ──") && !shown.contains("==="));
        let (shown, plan) = split_plan("Two questions first.", "plan v1");
        assert_eq!((shown.as_str(), plan), ("Two questions first.", None));
        let (_, plan) = split_plan("===PLAN===\n\n===END PLAN===", "plan v1");
        assert_eq!(plan, None, "an empty plan is not a plan");
    }

    #[test]
    fn a_shown_plan_is_found_and_replaced_as_split_plan_took_it() {
        let reply = "Draft:\n===PLAN===\nold\n===END PLAN===\nBetter:\n===PLAN===\n1. a\n2. b\n===END PLAN===\nOK?";
        let (shown, plan) = split_plan(reply, &plan_label(3));
        assert_eq!(plan.as_deref(), Some("1. a\n2. b"));
        assert_eq!(shown_plan(&shown, "plan v3"), plan.as_deref(), "the same text split_plan took");
        let r = replace_shown_plan(&shown, "plan v3", "(plan v3, see the dashboard)");
        assert!(r.ends_with("Better:\n(plan v3, see the dashboard)\nOK?"), "{r}");
        assert!(r.contains("── plan v3 ──\nold\n"), "an earlier block is left as written: {r}");
        assert_eq!(replace_shown_plan("no plan here", "plan v1", "x"), "no plan here");
        assert_eq!(shown_plan("no plan here", "plan v1"), None);
    }

    #[test]
    fn branches() {
        assert_eq!(branch_name(3), "nucleus/item-3");
    }
}
