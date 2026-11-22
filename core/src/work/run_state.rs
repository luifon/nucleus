//! The two state machines of ADR-049 §3: the states of a run and the
//! states of an item (one part of a run). Pure: the tables below are the
//! only place that decides a state change, and each row names who may cause
//! it. An event that no row allows, a state named in an event that its row
//! does not accept, or an actor the row does not list, is an error.
//!
//! Every run is on these machines: issue runs and runs started from the
//! terminal alike (package P11 removed the issue pipeline's old stages).

use std::fmt;

/// Who causes a state change.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Who {
    /// Nucleus's own code (a tick, a check, a poll).
    Code,
    /// The lead agent of the run.
    Lead,
    /// The operator (terminal, dashboard, WhatsApp words).
    Operator,
}

impl Who {
    pub const ALL: [Who; 3] = [Who::Code, Who::Lead, Who::Operator];

    pub fn as_str(self) -> &'static str {
        match self {
            Who::Code => "code",
            Who::Lead => "lead",
            Who::Operator => "operator",
        }
    }
}

/// Why a state machine refused an event.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Refusal {
    /// No row of the table has this state and event.
    NotApplicable { state: &'static str, event: &'static str },
    /// The row needs a state in the event (the state a run was held or
    /// stopped in), and the one given is not one it accepts.
    BadState { state: &'static str, event: &'static str, named: &'static str },
    /// The row exists, and the actor is not one it lists.
    WrongActor { state: &'static str, event: &'static str, who: Who, allowed: &'static [Who] },
}

impl fmt::Display for Refusal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Refusal::NotApplicable { state, event } => write!(f, "{event} does not apply in state {state}"),
            Refusal::BadState { state, event, named } => write!(f, "{event} cannot return a run in state {state} to {named}"),
            Refusal::WrongActor { state, event, who, allowed } => {
                let a: Vec<&str> = allowed.iter().map(|w| w.as_str()).collect();
                write!(f, "{event} in state {state} is caused by {}, not by {}", a.join(" or "), who.as_str())
            }
        }
    }
}

impl std::error::Error for Refusal {}

/// Where a row leads: a fixed state, or the state the event names (the
/// state a held run was held in, or a stopped run stopped in).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Next<S: 'static> {
    To(S),
    Named(&'static [S]),
}

/// One row of a transition table.
#[derive(Debug, Clone, Copy)]
pub struct Row<S: 'static, K: 'static> {
    pub from: &'static [S],
    pub event: K,
    pub next: Next<S>,
    pub who: &'static [Who],
    /// What happens, for the documentation and the dashboard.
    pub note: &'static str,
}

// ── runs ─────────────────────────────────────────────────────────────────

/// The state of a run (`runs.stage` once the run driver writes it).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum RunState {
    Queued,
    Planning,
    Building,
    Testing,
    Reviewing,
    Publishing,
    InReview,
    Held,
    Blocked,
    Failed,
    Cancelled,
    Closed,
    Stale,
    Merged,
    NotMerged,
    Finished,
}

impl RunState {
    pub const ALL: [RunState; 16] = [
        RunState::Queued,
        RunState::Planning,
        RunState::Building,
        RunState::Testing,
        RunState::Reviewing,
        RunState::Publishing,
        RunState::InReview,
        RunState::Held,
        RunState::Blocked,
        RunState::Failed,
        RunState::Cancelled,
        RunState::Closed,
        RunState::Stale,
        RunState::Merged,
        RunState::NotMerged,
        RunState::Finished,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            RunState::Queued => "queued",
            RunState::Planning => "planning",
            RunState::Building => "building",
            RunState::Testing => "testing",
            RunState::Reviewing => "reviewing",
            RunState::Publishing => "publishing",
            RunState::InReview => "in_review",
            RunState::Held => "held",
            RunState::Blocked => "blocked",
            RunState::Failed => "failed",
            RunState::Cancelled => "cancelled",
            RunState::Closed => "closed",
            RunState::Stale => "stale",
            RunState::Merged => "merged",
            RunState::NotMerged => "not_merged",
            RunState::Finished => "finished",
        }
    }

    pub fn parse(s: &str) -> Option<RunState> {
        RunState::ALL.into_iter().find(|st| st.as_str() == s)
    }

    /// No further work. `not_merged` still follows its pull request (the
    /// poll may read it reopened or merged).
    pub fn is_terminal(self) -> bool {
        matches!(
            self,
            RunState::Cancelled | RunState::Closed | RunState::Stale | RunState::Merged | RunState::NotMerged | RunState::Finished
        )
    }

    /// The terminal states as an SQL list: `('cancelled','closed',...)`.
    pub fn terminal_sql() -> String {
        let quoted: Vec<String> = RunState::ALL.into_iter().filter(|s| s.is_terminal()).map(|s| format!("'{}'", s.as_str())).collect();
        format!("({})", quoted.join(","))
    }
}

/// What happened to a run.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum RunEvent {
    /// The hidden-content check passed, the mirror was fetched and the
    /// read-only clone made.
    Prepared,
    /// Hidden content was found before an agent start.
    HiddenFound,
    /// The operator released the hold, bound to the hold hash; the run
    /// returns to the state it was held in.
    Released { held_in: RunState },
    /// A lead turn ended with a valid plan version.
    PlanProposed,
    /// A lead turn ended with a question or text.
    LeadReplied,
    /// The operator wrote in the run's thread.
    OperatorWrote,
    /// A plan was refused (length, JSON, validation) and the lead is asked
    /// again (at most `MAX_PLAN_RETRIES` times in a row).
    PlanRefused,
    /// A plan was refused and no retry is left: the operator must act.
    PlanRefusedNoRetryLeft,
    /// A plan version was approved (bound to the version, no running
    /// turn); the items are inserted in the same transaction.
    PlanApproved,
    /// The operator asked for a change to the approved plan before any
    /// item started (ruling Q10): the run plans again, and a new version
    /// needs a new approval.
    ChangeRequested,
    /// Every item is joined.
    AllItemsJoined,
    /// An item failed.
    ItemFailed,
    /// The lead declared the run blocked.
    LeadBlocked,
    /// The tests passed on the integration commit.
    TestsPassed,
    /// The tests failed and a fix round is left (a fix item is added).
    TestsFailedRoundLeft,
    /// The tests failed and no fix round is left.
    TestsFailedNoRound,
    /// The review of the integration commit has no high finding.
    ReviewClean,
    /// The review has a high finding and a fix round is left.
    ReviewHighRoundLeft,
    /// The review has a high finding and no fix round is left.
    ReviewHighNoRound,
    /// Publishing was refused by a code check (the live-folder rule, the
    /// gate's commit not under the integration ref, a remote branch this run
    /// did not record, no rejoin left; added in P10).
    PublishRefused,
    /// The reviewer's output failed validation and no return is left
    /// (`review::MAX_REVIEW_RETURNS` in a row; added in P9).
    ReviewInvalidNoRetry,
    /// The secrets check found something in what would be published.
    SecretsFound,
    /// Mode merge: the default branch moved since the tested base; the run
    /// is joined again onto the new tip.
    DefaultBranchMoved,
    /// The joined work adds or changes a Claude Code or Nucleus
    /// configuration path (`.claude/`, `.mcp.json`, `.nucleus/`): held for
    /// the operator before the tests and the reviewer (review of the first
    /// real run, H2). A retry after it accepts that commit.
    RepoConfigChanged,
    /// Mode branch: the run's branch was pushed.
    BranchPushed,
    /// Mode draft_pr: the branch was pushed, the draft pull request is open
    /// and the issue comment posted.
    DraftPrOpened,
    /// A build check or the test run failed because of the command
    /// sandbox's setup, recognized by code (review P11-05): no builder gets
    /// it; the operator sets the repository's sandbox paths and retries.
    SandboxSetup,
    /// Migration 26's lookup (review P11-02): the pull request an earlier
    /// build opened on the run's old branch exists; the run is in review on
    /// it and nothing is published again.
    EarlierPrFound,
    /// Migration 26's lookup could not show that nothing was published
    /// earlier (the old branch exists without a pull request, or the lookup
    /// failed): nothing is published.
    PublicationUnclear,
    TakeoverJoinLost,
    TakeoverJoinRebuilt,
    /// Mode merge: the fast-forward push of the tested commit is done.
    MergePushed,
    /// The poll read the pull request as merged.
    PrMerged,
    /// The poll read the pull request as closed without a merge.
    PrClosed,
    /// The poll read a closed pull request as open again.
    PrReopened,
    Cancel,
    /// The issue was closed.
    SourceClosed,
    /// The gate label was removed.
    LabelRemoved,
    /// The issue text, or a comment the run used, changed.
    TextChanged,
    /// The operator resumes a failed or blocked run in the state it
    /// stopped in.
    Retry { stopped_in: RunState },
    /// A step failed three times in a row.
    StepFailed,
}

/// [`RunEvent`] without its data: the key of the table.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum RunEventKind {
    Prepared,
    HiddenFound,
    Released,
    PlanProposed,
    LeadReplied,
    OperatorWrote,
    PlanRefused,
    PlanRefusedNoRetryLeft,
    PlanApproved,
    ChangeRequested,
    AllItemsJoined,
    ItemFailed,
    LeadBlocked,
    TestsPassed,
    TestsFailedRoundLeft,
    TestsFailedNoRound,
    ReviewClean,
    ReviewHighRoundLeft,
    ReviewHighNoRound,
    ReviewInvalidNoRetry,
    PublishRefused,
    SecretsFound,
    DefaultBranchMoved,
    RepoConfigChanged,
    BranchPushed,
    DraftPrOpened,
    SandboxSetup,
    EarlierPrFound,
    PublicationUnclear,
    TakeoverJoinLost,
    TakeoverJoinRebuilt,
    MergePushed,
    PrMerged,
    PrClosed,
    PrReopened,
    Cancel,
    SourceClosed,
    LabelRemoved,
    TextChanged,
    Retry,
    StepFailed,
}

impl RunEvent {
    pub fn kind(&self) -> RunEventKind {
        use RunEvent as E;
        use RunEventKind as K;
        match self {
            E::Prepared => K::Prepared,
            E::HiddenFound => K::HiddenFound,
            E::Released { .. } => K::Released,
            E::PlanProposed => K::PlanProposed,
            E::LeadReplied => K::LeadReplied,
            E::OperatorWrote => K::OperatorWrote,
            E::PlanRefused => K::PlanRefused,
            E::PlanRefusedNoRetryLeft => K::PlanRefusedNoRetryLeft,
            E::PlanApproved => K::PlanApproved,
            E::ChangeRequested => K::ChangeRequested,
            E::AllItemsJoined => K::AllItemsJoined,
            E::ItemFailed => K::ItemFailed,
            E::LeadBlocked => K::LeadBlocked,
            E::TestsPassed => K::TestsPassed,
            E::TestsFailedRoundLeft => K::TestsFailedRoundLeft,
            E::TestsFailedNoRound => K::TestsFailedNoRound,
            E::ReviewClean => K::ReviewClean,
            E::ReviewHighRoundLeft => K::ReviewHighRoundLeft,
            E::ReviewHighNoRound => K::ReviewHighNoRound,
            E::ReviewInvalidNoRetry => K::ReviewInvalidNoRetry,
            E::PublishRefused => K::PublishRefused,
            E::SecretsFound => K::SecretsFound,
            E::DefaultBranchMoved => K::DefaultBranchMoved,
            E::RepoConfigChanged => K::RepoConfigChanged,
            E::BranchPushed => K::BranchPushed,
            E::DraftPrOpened => K::DraftPrOpened,
            E::SandboxSetup => K::SandboxSetup,
            E::EarlierPrFound => K::EarlierPrFound,
            E::PublicationUnclear => K::PublicationUnclear,
            E::TakeoverJoinLost => K::TakeoverJoinLost,
            E::TakeoverJoinRebuilt => K::TakeoverJoinRebuilt,
            E::MergePushed => K::MergePushed,
            E::PrMerged => K::PrMerged,
            E::PrClosed => K::PrClosed,
            E::PrReopened => K::PrReopened,
            E::Cancel => K::Cancel,
            E::SourceClosed => K::SourceClosed,
            E::LabelRemoved => K::LabelRemoved,
            E::TextChanged => K::TextChanged,
            E::Retry { .. } => K::Retry,
            E::StepFailed => K::StepFailed,
        }
    }

    /// The state the event names, for the rows that lead there.
    pub fn named(&self) -> Option<RunState> {
        match self {
            RunEvent::Released { held_in } => Some(*held_in),
            RunEvent::Retry { stopped_in } => Some(*stopped_in),
            _ => None,
        }
    }
}

impl RunEventKind {
    pub fn as_str(self) -> &'static str {
        use RunEventKind as K;
        match self {
            K::Prepared => "prepared",
            K::HiddenFound => "hidden_found",
            K::Released => "released",
            K::PlanProposed => "plan_proposed",
            K::LeadReplied => "lead_replied",
            K::OperatorWrote => "operator_wrote",
            K::PlanRefused => "plan_refused",
            K::PlanRefusedNoRetryLeft => "plan_refused_no_retry_left",
            K::PlanApproved => "plan_approved",
            K::ChangeRequested => "change_requested",
            K::AllItemsJoined => "all_items_joined",
            K::ItemFailed => "item_failed",
            K::LeadBlocked => "lead_blocked",
            K::TestsPassed => "tests_passed",
            K::TestsFailedRoundLeft => "tests_failed_round_left",
            K::TestsFailedNoRound => "tests_failed_no_round",
            K::ReviewClean => "review_clean",
            K::ReviewHighRoundLeft => "review_high_round_left",
            K::ReviewHighNoRound => "review_high_no_round",
            K::ReviewInvalidNoRetry => "review_invalid_no_retry",
            K::PublishRefused => "publish_refused",
            K::SecretsFound => "secrets_found",
            K::DefaultBranchMoved => "default_branch_moved",
            K::RepoConfigChanged => "repo_config_changed",
            K::BranchPushed => "branch_pushed",
            K::DraftPrOpened => "draft_pr_opened",
            K::SandboxSetup => "sandbox_setup",
            K::EarlierPrFound => "earlier_pr_found",
            K::PublicationUnclear => "publication_unclear",
            K::TakeoverJoinLost => "takeover_join_lost",
            K::TakeoverJoinRebuilt => "takeover_join_rebuilt",
            K::MergePushed => "merge_pushed",
            K::PrMerged => "pr_merged",
            K::PrClosed => "pr_closed",
            K::PrReopened => "pr_reopened",
            K::Cancel => "cancel",
            K::SourceClosed => "source_closed",
            K::LabelRemoved => "label_removed",
            K::TextChanged => "text_changed",
            K::Retry => "retry",
            K::StepFailed => "step_failed",
        }
    }
}

use RunState as S;

const CODE: &[Who] = &[Who::Code];
const LEAD: &[Who] = &[Who::Lead];
const OPERATOR: &[Who] = &[Who::Operator];
/// An approval comes from the operator, or from code under the auto-start
/// rule (ruling Q5: one item, level simple, result mode draft_pr, none of
/// the eval risk criteria).
const OPERATOR_OR_CODE: &[Who] = &[Who::Operator, Who::Code];
/// Every state that is not terminal, `not_merged` excluded (a cancel does
/// not apply to a finished pull request).
const NON_TERMINAL: &[RunState] =
    &[S::Queued, S::Planning, S::Building, S::Testing, S::Reviewing, S::Publishing, S::InReview, S::Held, S::Blocked, S::Failed];
/// The states before publishing in which a change at the source stops the
/// run. `blocked` and `failed` count: they wait for the operator and
/// nothing was published while they wait (as the issue pipeline does today).
const BEFORE_PUBLISHING: &[RunState] =
    &[S::Queued, S::Planning, S::Building, S::Testing, S::Reviewing, S::Held, S::Blocked, S::Failed];
/// The states in which a step runs (and can fail three times).
const STEPPING: &[RunState] = &[S::Queued, S::Planning, S::Building, S::Testing, S::Reviewing, S::Publishing];
/// A hold happens before an agent starts.
// Reviewing and publishing since the P11 fix round (review P11-08): the
// reviewer's and the independent reviewer's input gets the hidden-content
// check too.
const HOLDABLE: &[RunState] = &[S::Queued, S::Planning, S::Building, S::Reviewing, S::Publishing];

/// The run table (ADR-049 §3, plan §2.5).
pub const RUN_TRANSITIONS: &[Row<RunState, RunEventKind>] = &[
    Row { from: &[S::Queued], event: RunEventKind::Prepared, next: Next::To(S::Planning), who: CODE,
          note: "hidden check passes, mirror fetched, read-only clone made" },
    Row { from: HOLDABLE, event: RunEventKind::HiddenFound, next: Next::To(S::Held), who: CODE,
          note: "hidden content found before an agent start" },
    Row { from: &[S::Held], event: RunEventKind::Released, next: Next::Named(HOLDABLE), who: OPERATOR,
          note: "release bound to the hold hash: back to the state it was held in" },
    Row { from: &[S::Planning], event: RunEventKind::PlanProposed, next: Next::To(S::Planning), who: LEAD,
          note: "lead turn ends with a valid plan vN; waits for the operator" },
    Row { from: &[S::Planning], event: RunEventKind::LeadReplied, next: Next::To(S::Planning), who: LEAD,
          note: "lead turn ends with a question or text; waits for the operator" },
    Row { from: &[S::Planning], event: RunEventKind::OperatorWrote, next: Next::To(S::Planning), who: OPERATOR,
          note: "the operator writes; the next lead turn reads it" },
    Row { from: &[S::Planning], event: RunEventKind::PlanRefused, next: Next::To(S::Planning), who: CODE,
          note: "plan refused (length, JSON, validation) with a retry left: the lead is asked again with the reason" },
    Row { from: &[S::Planning], event: RunEventKind::PlanRefusedNoRetryLeft, next: Next::To(S::Blocked), who: CODE,
          note: "plan refused and no retry left: blocked, so the operator is told (changed in P3)" },
    Row { from: &[S::Planning], event: RunEventKind::PlanApproved, next: Next::To(S::Building), who: OPERATOR_OR_CODE,
          note: "approve vN (bound to the version, no running turn); items inserted in the same transaction; code only under the auto-start rule" },
    Row { from: &[S::Building], event: RunEventKind::ChangeRequested, next: Next::To(S::Planning), who: OPERATOR,
          note: "a change to the approved plan while no item started: plan again, new approval (ruling Q10; added in P3)" },
    Row { from: &[S::Building], event: RunEventKind::AllItemsJoined, next: Next::To(S::Testing), who: CODE,
          note: "every item joined" },
    Row { from: &[S::Building], event: RunEventKind::ItemFailed, next: Next::To(S::Blocked), who: CODE,
          note: "an item failed" },
    Row { from: &[S::Building], event: RunEventKind::LeadBlocked, next: Next::To(S::Blocked), who: LEAD,
          note: "the lead declares the run blocked" },
    Row { from: &[S::Testing], event: RunEventKind::TestsPassed, next: Next::To(S::Reviewing), who: CODE,
          note: "tests pass on integration_sha" },
    Row { from: &[S::Testing], event: RunEventKind::TestsFailedRoundLeft, next: Next::To(S::Building), who: CODE,
          note: "tests fail and fix_rounds < max_fix_rounds: a fix item is added" },
    Row { from: &[S::Testing], event: RunEventKind::TestsFailedNoRound, next: Next::To(S::Blocked), who: CODE,
          note: "tests fail, no round left" },
    Row { from: &[S::Reviewing], event: RunEventKind::ReviewClean, next: Next::To(S::Publishing), who: CODE,
          note: "review on integration_sha has no high finding" },
    Row { from: &[S::Reviewing], event: RunEventKind::ReviewHighRoundLeft, next: Next::To(S::Building), who: CODE,
          note: "high finding and a round left: a fix item is added (from the reviewer's findings)" },
    Row { from: &[S::Reviewing], event: RunEventKind::ReviewInvalidNoRetry, next: Next::To(S::Blocked), who: CODE,
          note: "the reviewer's output failed validation and no return is left (added in P9)" },
    Row { from: &[S::Reviewing], event: RunEventKind::ReviewHighNoRound, next: Next::To(S::Blocked), who: CODE,
          note: "high finding, no round left" },
    Row { from: &[S::Publishing], event: RunEventKind::PublishRefused, next: Next::To(S::Blocked), who: CODE,
          note: "a publishing check refused (added in P10)" },
    Row { from: &[S::Publishing], event: RunEventKind::SecretsFound, next: Next::To(S::Blocked), who: CODE,
          note: "the secrets check finds something" },
    Row { from: &[S::Publishing], event: RunEventKind::DefaultBranchMoved, next: Next::To(S::Building), who: CODE,
          note: "mode merge: the default branch moved since the tested base; rejoin, then tests and review again" },
    Row { from: &[S::Publishing], event: RunEventKind::BranchPushed, next: Next::To(S::Finished), who: CODE,
          note: "mode branch: run branch pushed" },
    Row { from: &[S::Publishing], event: RunEventKind::DraftPrOpened, next: Next::To(S::InReview), who: CODE,
          note: "mode draft_pr: branch pushed, draft PR open, issue comment posted" },
    Row { from: &[S::Testing, S::Reviewing], event: RunEventKind::RepoConfigChanged, next: Next::To(S::Blocked), who: CODE,
          note: "the joined work adds or changes .claude/, .mcp.json or .nucleus/: the operator reads it, then retries or cancels (first real run fix round)" },
    Row { from: &[S::Building, S::Testing], event: RunEventKind::SandboxSetup, next: Next::To(S::Blocked), who: CODE,
          note: "a build check or the test run failed because of the sandbox's setup (added in the P11 fix round)" },
    Row { from: &[S::Queued, S::Planning, S::Building, S::Testing, S::Reviewing, S::Publishing], event: RunEventKind::EarlierPrFound,
          next: Next::To(S::InReview), who: CODE,
          note: "migration 26's lookup found the pull request an earlier build opened (added in the P11 fix round)" },
    Row { from: &[S::Queued, S::Planning, S::Building, S::Testing, S::Reviewing, S::Publishing], event: RunEventKind::PublicationUnclear,
          next: Next::To(S::Blocked), who: CODE,
          note: "migration 26's lookup could not show that nothing was published earlier (added in the P11 fix round)" },
    Row { from: &[S::Building, S::Testing, S::Reviewing, S::Publishing], event: RunEventKind::TakeoverJoinLost,
          next: Next::To(S::Blocked), who: CODE,
          note: "the new primary cannot reconstruct a missing join" },
    Row { from: &[S::Building], event: RunEventKind::TakeoverJoinRebuilt,
          next: Next::To(S::Building), who: CODE, note: "the new primary reconstructed the joined items" },
    Row { from: &[S::Testing, S::Reviewing, S::Publishing], event: RunEventKind::TakeoverJoinRebuilt,
          next: Next::To(S::Testing), who: CODE, note: "the new primary reconstructed the joined items and will test the resulting commit" },
    Row { from: &[S::Publishing], event: RunEventKind::MergePushed, next: Next::To(S::Merged), who: CODE,
          note: "mode merge: fast-forward push of the tested commit done" },
    Row { from: &[S::InReview, S::NotMerged], event: RunEventKind::PrMerged, next: Next::To(S::Merged), who: CODE,
          note: "the poll reads the pull request as merged" },
    Row { from: &[S::InReview], event: RunEventKind::PrClosed, next: Next::To(S::NotMerged), who: CODE,
          note: "the poll reads the pull request as closed without a merge" },
    Row { from: &[S::NotMerged], event: RunEventKind::PrReopened, next: Next::To(S::InReview), who: CODE,
          note: "the poll reads the pull request as open again" },
    Row { from: NON_TERMINAL, event: RunEventKind::Cancel, next: Next::To(S::Cancelled), who: OPERATOR,
          note: "running tasks cancelled, node clones deleted" },
    Row { from: BEFORE_PUBLISHING, event: RunEventKind::SourceClosed, next: Next::To(S::Closed), who: CODE,
          note: "the issue was closed" },
    Row { from: BEFORE_PUBLISHING, event: RunEventKind::LabelRemoved, next: Next::To(S::Cancelled), who: CODE,
          note: "the gate label was removed" },
    Row { from: BEFORE_PUBLISHING, event: RunEventKind::TextChanged, next: Next::To(S::Stale), who: CODE,
          note: "the issue text or a used comment changed" },
    Row { from: &[S::Failed], event: RunEventKind::Retry, next: Next::Named(STEPPING), who: OPERATOR,
          note: "back to the state it stopped in" },
    Row { from: &[S::Blocked], event: RunEventKind::Retry, next: Next::Named(&[S::Planning, S::Building, S::Testing, S::Reviewing, S::Publishing]), who: OPERATOR,
          note: "back to the state it stopped in (planning since P3); its failed items go back to ready" },
    Row { from: STEPPING, event: RunEventKind::StepFailed, next: Next::To(S::Failed), who: CODE,
          note: "a step failed three times" },
];

/// The state `from` moves to on `ev` caused by `who`.
pub fn run_transition(from: RunState, ev: &RunEvent, who: Who) -> Result<RunState, Refusal> {
    decide(RUN_TRANSITIONS, from, ev.kind(), ev.named(), who, RunState::as_str, RunEventKind::as_str)
}

// ── items ────────────────────────────────────────────────────────────────

/// The state of an item (`items.state`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ItemState {
    /// Waits for its dependencies, or for the run to be building.
    Waiting,
    /// May start: a clone is to be prepared and a builder started.
    Ready,
    /// Its builder task runs.
    Building,
    /// Its commit was imported into the mirror.
    Collected,
    /// The build command passed on its commit.
    Built,
    /// Its commit is in the integration ref.
    Joined,
    /// `merge-tree` reported a conflict; the lead resolves it.
    Conflict,
    Failed,
    Cancelled,
}

impl ItemState {
    pub const ALL: [ItemState; 9] = [
        ItemState::Waiting,
        ItemState::Ready,
        ItemState::Building,
        ItemState::Collected,
        ItemState::Built,
        ItemState::Joined,
        ItemState::Conflict,
        ItemState::Failed,
        ItemState::Cancelled,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            ItemState::Waiting => "waiting",
            ItemState::Ready => "ready",
            ItemState::Building => "building",
            ItemState::Collected => "collected",
            ItemState::Built => "built",
            ItemState::Joined => "joined",
            ItemState::Conflict => "conflict",
            ItemState::Failed => "failed",
            ItemState::Cancelled => "cancelled",
        }
    }

    pub fn parse(s: &str) -> Option<ItemState> {
        ItemState::ALL.into_iter().find(|st| st.as_str() == s)
    }
}

/// What happened to an item.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ItemEvent {
    /// Every dependency is joined and the run is building.
    DependenciesJoined,
    /// Its clone was prepared on the chosen node and its builder started.
    BuilderStarted,
    /// The builder task is done; its commit was imported into the mirror.
    TaskDone,
    /// The builder task ended or failed, and attempts are left.
    TaskEndedAttemptsLeft,
    TakeoverArtifactsLost,
    /// Attempts used up, or the import was refused (limits, submodule).
    GaveUp,
    /// The build command passed.
    BuildPassed,
    /// The build command failed and attempts are left; the next builder
    /// turn gets the build output.
    BuildFailedAttemptsLeft,
    /// `merge-tree` was clean and the integration ref moved
    /// (compare-and-swap).
    JoinedClean,
    /// `merge-tree` reported a conflict.
    JoinConflict,
    /// The lead's resolution commit builds and moved the integration ref.
    ResolutionJoined,
    /// The lead declares it cannot resolve the conflict.
    CannotResolve,
    /// The run was cancelled.
    RunCancelled,
    /// The operator retried the run: its failed items start again with
    /// their attempts reset.
    RunRetried,
}

impl ItemEvent {
    pub const ALL: [ItemEvent; 14] = [
        ItemEvent::DependenciesJoined,
        ItemEvent::BuilderStarted,
        ItemEvent::TaskDone,
        ItemEvent::TaskEndedAttemptsLeft,
        ItemEvent::TakeoverArtifactsLost,
        ItemEvent::GaveUp,
        ItemEvent::BuildPassed,
        ItemEvent::BuildFailedAttemptsLeft,
        ItemEvent::JoinedClean,
        ItemEvent::JoinConflict,
        ItemEvent::ResolutionJoined,
        ItemEvent::CannotResolve,
        ItemEvent::RunCancelled,
        ItemEvent::RunRetried,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            ItemEvent::DependenciesJoined => "dependencies_joined",
            ItemEvent::BuilderStarted => "builder_started",
            ItemEvent::TaskDone => "task_done",
            ItemEvent::TaskEndedAttemptsLeft => "task_ended_attempts_left",
            ItemEvent::TakeoverArtifactsLost => "takeover_artifacts_lost",
            ItemEvent::GaveUp => "gave_up",
            ItemEvent::BuildPassed => "build_passed",
            ItemEvent::BuildFailedAttemptsLeft => "build_failed_attempts_left",
            ItemEvent::JoinedClean => "joined_clean",
            ItemEvent::JoinConflict => "join_conflict",
            ItemEvent::ResolutionJoined => "resolution_joined",
            ItemEvent::CannotResolve => "cannot_resolve",
            ItemEvent::RunCancelled => "run_cancelled",
            ItemEvent::RunRetried => "run_retried",
        }
    }
}

use ItemState as I;

/// The item table (ADR-049 §3, plan §2.5).
pub const ITEM_TRANSITIONS: &[Row<ItemState, ItemEvent>] = &[
    Row { from: &[I::Waiting], event: ItemEvent::DependenciesJoined, next: Next::To(I::Ready), who: CODE,
          note: "every dependency joined and the run in building" },
    Row { from: &[I::Ready], event: ItemEvent::BuilderStarted, next: Next::To(I::Building), who: CODE,
          note: "clone prepared (on the chosen node) and builder task started" },
    Row { from: &[I::Building], event: ItemEvent::TaskDone, next: Next::To(I::Collected), who: CODE,
          note: "task done; imported commit in the mirror" },
    Row { from: &[I::Building], event: ItemEvent::TaskEndedAttemptsLeft, next: Next::To(I::Ready), who: CODE,
          note: "task ended or failed, attempts left" },
    Row { from: &[I::Building, I::Collected, I::Built], event: ItemEvent::TakeoverArtifactsLost,
          next: Next::To(I::Ready), who: CODE, note: "the new primary has no clone or required commit; no attempt counted" },
    Row { from: &[I::Building, I::Collected], event: ItemEvent::GaveUp, next: Next::To(I::Failed), who: CODE,
          note: "attempts used up, or import refused (limits, submodule)" },
    Row { from: &[I::Collected], event: ItemEvent::BuildPassed, next: Next::To(I::Built), who: CODE,
          note: "build command passes" },
    Row { from: &[I::Collected], event: ItemEvent::BuildFailedAttemptsLeft, next: Next::To(I::Ready), who: CODE,
          note: "build command fails, attempts left; the next builder turn gets the build output" },
    Row { from: &[I::Built], event: ItemEvent::JoinedClean, next: Next::To(I::Joined), who: CODE,
          note: "merge-tree clean and the integration ref moved (compare-and-swap)" },
    Row { from: &[I::Built], event: ItemEvent::JoinConflict, next: Next::To(I::Conflict), who: CODE,
          note: "merge-tree reports a conflict" },
    Row { from: &[I::Conflict], event: ItemEvent::ResolutionJoined, next: Next::To(I::Joined), who: LEAD,
          note: "the lead's resolution commit; code checks that it builds and moves the ref" },
    Row { from: &[I::Conflict], event: ItemEvent::CannotResolve, next: Next::To(I::Failed), who: LEAD,
          note: "the lead declares it cannot resolve" },
    Row { from: &[I::Waiting, I::Ready, I::Building, I::Collected, I::Built, I::Joined, I::Conflict, I::Failed],
          event: ItemEvent::RunCancelled, next: Next::To(I::Cancelled), who: OPERATOR,
          note: "the run was cancelled" },
    Row { from: &[I::Failed], event: ItemEvent::RunRetried, next: Next::To(I::Ready), who: OPERATOR,
          note: "retry of the run: attempts reset" },
];

/// The state item state `from` moves to on `ev` caused by `who`.
pub fn item_transition(from: ItemState, ev: ItemEvent, who: Who) -> Result<ItemState, Refusal> {
    decide(ITEM_TRANSITIONS, from, ev, None, who, ItemState::as_str, ItemEvent::as_str)
}

fn decide<S: Copy + PartialEq, K: Copy + PartialEq>(
    table: &'static [Row<S, K>],
    from: S,
    kind: K,
    named: Option<S>,
    who: Who,
    state_name: fn(S) -> &'static str,
    event_name: fn(K) -> &'static str,
) -> Result<S, Refusal> {
    let row = table
        .iter()
        .find(|r| r.event == kind && r.from.contains(&from))
        .ok_or(Refusal::NotApplicable { state: state_name(from), event: event_name(kind) })?;
    let next = match (row.next, named) {
        (Next::To(s), _) => s,
        (Next::Named(allowed), Some(n)) if allowed.contains(&n) => n,
        (Next::Named(_), Some(n)) => {
            return Err(Refusal::BadState { state: state_name(from), event: event_name(kind), named: state_name(n) })
        }
        (Next::Named(_), None) => return Err(Refusal::NotApplicable { state: state_name(from), event: event_name(kind) }),
    };
    if !row.who.contains(&who) {
        return Err(Refusal::WrongActor { state: state_name(from), event: event_name(kind), who, allowed: row.who });
    }
    Ok(next)
}

#[cfg(test)]
mod tests;
