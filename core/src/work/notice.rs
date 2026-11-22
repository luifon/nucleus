//! The closed lists a WhatsApp notice is built from (ADR-049 P13 fix
//! round, finding P13-01). A notice contains only code-owned words: the
//! run's number, the dashboard link, and one text per kind from
//! `[work.texts]`. No part comes from a command's output, a file, path or
//! branch name, an error message of git, gh or a task, an agent or an
//! issue: the detail stays in the stored reason and on the run page.

use super::run_state::{RunEventKind, RunState};
use serde::{Deserialize, Serialize};

/// Why a run stopped (held, failed or blocked): one kind per stop event of
/// the run table.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StopReason {
    /// Content GitHub's page does not show (`hidden_found`).
    Hidden,
    /// A step failed (`step_failed`: three errors in a row, a fatal error,
    /// a lead turn without an answer).
    StepFailed,
    /// The lead's turn could not continue (`lead_blocked`).
    LeadBlocked,
    /// The lead's plan was refused and no retry is left.
    PlanRefused,
    /// An item could not be built or joined.
    ItemFailed,
    /// The tests failed and no fix round is left.
    TestsFailed,
    /// The review found a high finding and no fix round is left.
    ReviewHigh,
    /// The reviewer's output was refused and no return is left.
    ReviewInvalid,
    /// A publishing check refused.
    PublishRefused,
    /// The secrets check found something.
    SecretsFound,
    /// The command sandbox's setup made a build check or the test run fail.
    SandboxSetup,
    /// An earlier publication could not be checked.
    PublicationUnclear,
    TakeoverJoinLost,
    /// The joined work changes a configuration path (`repo_config_changed`).
    RepoConfig,
}

impl StopReason {
    /// The kind of a stop event; `None` for an event that does not stop a
    /// run. A new stop event without a kind fails
    /// `every_stop_event_has_a_reason_kind`.
    pub fn of(kind: RunEventKind) -> Option<StopReason> {
        use RunEventKind as K;
        Some(match kind {
            K::HiddenFound => StopReason::Hidden,
            K::StepFailed => StopReason::StepFailed,
            K::LeadBlocked => StopReason::LeadBlocked,
            K::PlanRefusedNoRetryLeft => StopReason::PlanRefused,
            K::ItemFailed => StopReason::ItemFailed,
            K::TestsFailedNoRound => StopReason::TestsFailed,
            K::ReviewHighNoRound => StopReason::ReviewHigh,
            K::ReviewInvalidNoRetry => StopReason::ReviewInvalid,
            K::PublishRefused => StopReason::PublishRefused,
            K::SecretsFound => StopReason::SecretsFound,
            K::SandboxSetup => StopReason::SandboxSetup,
            K::PublicationUnclear => StopReason::PublicationUnclear,
            K::TakeoverJoinLost => StopReason::TakeoverJoinLost,
            K::RepoConfigChanged => StopReason::RepoConfig,
            _ => return None,
        })
    }

    pub const ALL: [StopReason; 14] = [
        StopReason::Hidden,
        StopReason::StepFailed,
        StopReason::LeadBlocked,
        StopReason::PlanRefused,
        StopReason::ItemFailed,
        StopReason::TestsFailed,
        StopReason::ReviewHigh,
        StopReason::ReviewInvalid,
        StopReason::PublishRefused,
        StopReason::SecretsFound,
        StopReason::SandboxSetup,
        StopReason::PublicationUnclear,
        StopReason::TakeoverJoinLost,
        StopReason::RepoConfig,
    ];

    /// The kind's text in `[work.texts.notice_reasons]`.
    pub fn text(self, t: &NoticeReasons) -> &str {
        match self {
            StopReason::Hidden => &t.hidden,
            StopReason::StepFailed => &t.step_failed,
            StopReason::LeadBlocked => &t.lead_blocked,
            StopReason::PlanRefused => &t.plan_refused,
            StopReason::ItemFailed => &t.item_failed,
            StopReason::TestsFailed => &t.tests_failed,
            StopReason::ReviewHigh => &t.review_high,
            StopReason::ReviewInvalid => &t.review_invalid,
            StopReason::PublishRefused => &t.publish_refused,
            StopReason::SecretsFound => &t.secrets_found,
            StopReason::SandboxSetup => &t.sandbox_setup,
            StopReason::PublicationUnclear => &t.publication_unclear,
            StopReason::TakeoverJoinLost => &t.takeover_join_lost,
            StopReason::RepoConfig => &t.repo_config,
        }
    }
}

/// The state of a stopped run in words: held, or failed or blocked in a
/// run state (the stage names of the run table, a closed list).
pub fn stop_state(state: Option<RunState>, stopped_in: Option<&str>) -> String {
    let stage = stopped_in.and_then(RunState::parse).map(RunState::as_str);
    match (state, stage) {
        (Some(RunState::Held), _) => "held".into(),
        (Some(RunState::Failed), Some(s)) => format!("failed in {s}"),
        (Some(RunState::Failed), None) => "failed".into(),
        (_, Some(s)) => format!("blocked in {s}"),
        (_, None) => "blocked".into(),
    }
}

/// A run's result for the finished notice.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResultKind {
    BranchPushed,
    DraftPrOpened,
    Merged,
    EarlierPrFound,
}

impl ResultKind {
    pub fn text(self, t: &NoticeResults) -> &str {
        match self {
            ResultKind::BranchPushed => &t.branch_pushed,
            ResultKind::DraftPrOpened => &t.draft_pr_opened,
            ResultKind::Merged => &t.merged,
            ResultKind::EarlierPrFound => &t.earlier_pr_found,
        }
    }
}

/// What a run waits for in planning.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WaitKind {
    Plan,
    Question,
}

impl WaitKind {
    pub fn text(self, t: &NoticeWaits) -> &str {
        match self {
            WaitKind::Plan => &t.plan,
            WaitKind::Question => &t.question,
        }
    }
}

/// `[work.texts.notice_reasons]`: one short text per stop reason (the
/// blocked notice's `{reason}`).
#[derive(Debug, Clone, PartialEq, Deserialize, Serialize)]
#[serde(default)]
pub struct NoticeReasons {
    pub hidden: String,
    pub step_failed: String,
    pub lead_blocked: String,
    pub plan_refused: String,
    pub item_failed: String,
    pub tests_failed: String,
    pub review_high: String,
    pub review_invalid: String,
    pub publish_refused: String,
    pub secrets_found: String,
    pub sandbox_setup: String,
    pub publication_unclear: String,
    pub takeover_join_lost: String,
    pub repo_config: String,
}

impl Default for NoticeReasons {
    fn default() -> Self {
        NoticeReasons {
            hidden: "the issue has content GitHub's page does not show; release or cancel it".into(),
            step_failed: "a step failed".into(),
            lead_blocked: "the lead's turn could not continue".into(),
            plan_refused: "the lead's plan was refused and no retry is left".into(),
            item_failed: "an item could not be built".into(),
            tests_failed: "the tests failed and no fix round is left".into(),
            review_high: "the review found a high finding and no fix round is left".into(),
            review_invalid: "the reviewer's output was refused".into(),
            publish_refused: "a publishing check refused".into(),
            secrets_found: "the secrets check found something".into(),
            sandbox_setup: "the command sandbox is not set up for this repository".into(),
            publication_unclear: "an earlier publication could not be checked".into(),
            takeover_join_lost: "the new primary could not reconstruct the join".into(),
            repo_config: "the change adds or changes Claude Code or Nucleus settings; read it, then retry or cancel".into(),
        }
    }
}

/// `[work.texts.notice_results]`: the finished notice's `{result}`.
#[derive(Debug, Clone, PartialEq, Deserialize, Serialize)]
#[serde(default)]
pub struct NoticeResults {
    pub branch_pushed: String,
    pub draft_pr_opened: String,
    pub merged: String,
    pub earlier_pr_found: String,
}

impl Default for NoticeResults {
    fn default() -> Self {
        NoticeResults {
            branch_pushed: "its branch is pushed".into(),
            draft_pr_opened: "its draft pull request is open".into(),
            merged: "it is merged into the default branch".into(),
            earlier_pr_found: "the draft pull request an earlier build opened is in review".into(),
        }
    }
}

/// `[work.texts.notice_waits]`: the plan-ready notice's `{waiting}`.
#[derive(Debug, Clone, PartialEq, Deserialize, Serialize)]
#[serde(default)]
pub struct NoticeWaits {
    pub plan: String,
    pub question: String,
}

impl Default for NoticeWaits {
    fn default() -> Self {
        NoticeWaits { plan: "a plan is ready to approve".into(), question: "the lead asked you a question".into() }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::work::run_state::{Next, RUN_TRANSITIONS};

    /// Every event of the run table that leads to held, failed or blocked
    /// has a reason kind (a new stop event without one fails here).
    #[test]
    fn every_stop_event_has_a_reason_kind() {
        let mut stops = 0;
        for row in RUN_TRANSITIONS {
            let to = match row.next {
                Next::To(s) => vec![s],
                Next::Named(states) => states.to_vec(),
            };
            if to.iter().any(|s| matches!(s, RunState::Held | RunState::Failed | RunState::Blocked)) {
                stops += 1;
                assert!(StopReason::of(row.event).is_some(), "{:?} stops a run and has no reason kind", row.event);
            }
        }
        assert!(stops >= 12, "{stops}");
        // Each kind has a text.
        let t = NoticeReasons::default();
        for k in StopReason::ALL {
            assert!(!k.text(&t).trim().is_empty(), "{k:?}");
        }
    }

    #[test]
    fn the_state_comes_from_the_run_states() {
        assert_eq!(stop_state(Some(RunState::Held), Some("building")), "held");
        assert_eq!(stop_state(Some(RunState::Failed), Some("testing")), "failed in testing");
        assert_eq!(stop_state(Some(RunState::Blocked), Some("publishing")), "blocked in publishing");
        // A stored stage that is not a run state never reaches the text.
        assert_eq!(stop_state(Some(RunState::Blocked), Some("sandbox-exec: x")), "blocked");
    }
}
