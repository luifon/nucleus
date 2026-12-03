//! "What needs you" (ADR-046): one list, built by code, of everything that
//! waits on the operator, and the daily WhatsApp message that carries it.
//!
//! Each [`Source`] reads its own store and reports [`Pending`] facts: the
//! item kind, its number, and the few code-owned fields its line needs (a
//! plan version, a stage, a count). The line and its recommendation are
//! written here, per item kind ([`Pending::line`]); a source cannot add text
//! to a line, so no model output or outside text reaches one. A source may
//! attach the text its store already holds as a recommendation (a
//! suggestion's rationale, a review's recommendation): that text is shown
//! only on the dashboard, labelled as the source's, after the secret filter
//! and [`SOURCE_TEXT_CHARS`] ([`Entry::with_source_text`]). The WhatsApp
//! message never carries it.
//!
//! Sources read the work items (ADR-036), the skill suggestions (ADR-038),
//! the lead questions of work runs in planning, the approval requests
//! (ADR-040, ADR-041 delete escalations included), the knowledge
//! suggestions that wait, monthly agent reviews and learned changes reverted
//! after a failed item (ADR-042, ADR-049 C10); the reminders crate adds the failed reminder fires
//! (ADR-006), and the ADR-045 login items come from the locked-broker store
//! (`broker::alert`) and the login client's record
//! ([`sources::BrokerLogins`]). Job applications
//! have their [`Pending`] variant and line here already; until their store
//! exists they are [`NotBuilt`] and report nothing. A branch that builds one
//! implements [`Source`] for its store and replaces the [`NotBuilt`] entry
//! in [`core_sources`].

pub mod daily;
pub mod sources;

use anyhow::Result;
use serde::Serialize;

/// Longest source text (a rationale, a reviewer's recommendation) the
/// dashboard shows, in characters, after the secret filter.
pub const SOURCE_TEXT_CHARS: usize = 280;

/// Review M3: the route of the return-tool line, which (unlike the other
/// swarm lines, whose problems have their own notices) the daily message
/// carries too.
pub const RETURN_TOOL_ROUTE: &str = "/swarm?return-tool";

/// What kind of thing waits. The dashboard groups and labels lines by it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, ts_rs::TS)]
#[serde(rename_all = "snake_case")]
#[ts(export, rename = "NeedsYouKind")]
pub enum Kind {
    /// ADR-040 approval requests, ADR-041 delete escalations included.
    ApprovalRequest,
    /// ADR-045 login steps and a locked broker with a waiting consumer.
    LoginStep,
    /// A session start that fails on a screen only the operator can clear
    /// (review of the first real run, M5; `runner::start_problems`).
    SessionStart,
    /// ADR-036 work items waiting for a decision.
    WorkItem,
    /// A session's open question to the operator.
    SessionQuestion,
    /// ADR-038 skill suggestions.
    SkillSuggestion,
    /// ADR-042 knowledge suggestions.
    KnowledgeSuggestion,
    /// ADR-042 monthly agent track-record reviews.
    AgentReview,
    /// ADR-049 C10: learned changes reverted after a failed item (or that
    /// could not be reverted), for a few days.
    AutoEdit,
    /// ADR-047 §5 vault sync conflicts the resolver could not merge.
    VaultConflict,
    /// ADR-039 amendment: the off-site backup copy failed, is near its size
    /// limit, or has not run.
    Backup,
    /// ADR-006 reminders whose last fire failed.
    FailedFire,
    ReminderAuthorization,
    /// Job applications that need action.
    JobApplication,
    /// ADR-049 C2: a model that answered for an entry without `model` and
    /// is not in its provider's `allowed` list; ADR-049 C6: the monthly
    /// comparison's open recommendation.
    Model,
    /// ADR-049 C6: a pin of the table whose review date has come.
    ModelPin,
    /// ADR-049 C6: a level that has run on its fallback for more than 7 days.
    ModelFallback,
    /// ADR-049 S11: records of a node's return that wait for the operator
    /// (one line per return).
    SwarmReturn,
    /// ADR-049 fix round of S11, M7: learner windows of a worker that the
    /// primary refused and that were skipped.
    LearnerSkipped,
    UnownedTranscripts,
    Swarm,
}

impl Kind {
    /// The kind's short label, the first word of its line.
    pub fn label(self) -> &'static str {
        match self {
            Kind::ApprovalRequest => "approval",
            Kind::LoginStep => "login",
            Kind::SessionStart => "session start",
            Kind::WorkItem => "work",
            Kind::SessionQuestion => "question",
            Kind::SkillSuggestion => "skill suggestion",
            Kind::KnowledgeSuggestion => "knowledge suggestion",
            Kind::AgentReview => "agent review",
            Kind::AutoEdit => "learned change",
            Kind::VaultConflict => "vault conflict",
            Kind::Backup => "backup",
            Kind::FailedFire | Kind::ReminderAuthorization => "reminder",
            Kind::JobApplication => "job application",
            Kind::Model => "model",
            Kind::ModelPin => "model pin",
            Kind::ModelFallback => "model fallback",
            Kind::Swarm => "swarm",
            Kind::SwarmReturn => "node return",
            Kind::LearnerSkipped => "learner window",
            Kind::UnownedTranscripts => "session transcripts",
        }
    }
}

/// Why a work item stopped and waits for retry or cancel.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WorkStop {
    Failed,
    /// A check before a privileged step stopped it.
    Blocked,
}

/// What an ADR-045 login needs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LoginNeed {
    /// The broker is locked and refused `waiting` secret requests in this
    /// locked period: row `wait` of `memory/broker_waits.db`
    /// (`broker::alert`), the line's number. One WhatsApp alert went out
    /// for it.
    /// `failed`: unlocks that failed in the period (a wrong master
    /// password; review M3), alerted once on WhatsApp too.
    BrokerLocked { wait: i64, waiting: u64, failed: u64 },
    /// The last `nucleus broker login` stopped at a step only the operator
    /// can do (a one-time code, a CAPTCHA, a phone approval), and no login
    /// succeeded since. The broker holds the page for the dashboard's live
    /// login view (ADR-045 §6). The step's id is not stored, so this line
    /// carries no number.
    OperatorStep,
}

/// An ADR-042 monthly review's recommendation for one agent.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReviewVerdict {
    Keep,
    Split,
    Merge,
    Retire,
}

impl ReviewVerdict {
    fn as_str(self) -> &'static str {
        match self {
            ReviewVerdict::Keep => "keep",
            ReviewVerdict::Split => "split",
            ReviewVerdict::Merge => "merge",
            ReviewVerdict::Retire => "retire",
        }
    }
}

/// What an ADR-042 automatic edit changed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AutoEditTarget {
    Skill,
    Knowledge,
}

/// One thing that waits, as code-owned facts. Numbers are the source's own
/// ids (the work item number, the request number, the suggestion id …).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Pending {
    /// ADR-040: an approval request; `delete` for an ADR-041 escalation.
    Approval { request: i64, delete: bool },
    /// ADR-045: a login that needs the operator.
    Login { need: LoginNeed },
    /// ADR-036: plan version `version` waits for approval.
    WorkPlan { item: i64, version: i64 },
    /// ADR-036: held for `findings` hidden-content findings.
    WorkHeld { item: i64, findings: usize },
    /// ADR-036: failed or blocked; waits for retry or cancel.
    WorkStopped { item: i64, stop: WorkStop },
    /// The lead of a work run asked and waits for the
    /// operator's reply (ADR-036): a session's open question.
    WorkQuestion { item: i64 },
    /// ADR-038, ADR-049 C10 fix round: the learned skill changes that wait
    /// for the operator, as one line with their number (`patches` of them
    /// patch an existing skill). Before C10 the list had one line per
    /// pending suggestion; now it has one line in all.
    SkillSuggestion { waiting: i64, patches: i64 },
    /// ADR-042, ADR-049 C10 fix round: the learned knowledge changes that
    /// wait, as one line with their number.
    KnowledgeSuggestion { waiting: i64 },
    /// ADR-042: a monthly review recommendation waiting for a decision.
    AgentReview { id: i64, verdict: ReviewVerdict },
    /// ADR-049 C10 (rule D10.3): learned change `id` was reverted after a
    /// failed item (`reverted`), or a failure is linked to it and the
    /// revert could not be done (`!reverted`). Shown for a few days, once
    /// per change.
    AutoEdit { id: i64, target: AutoEditTarget, reverted: bool },
    /// ADR-047 §5: open row `id` of `vault_sync.db` `conflicts`. The note's
    /// path never reaches the line.
    VaultConflict { id: i64 },
    /// ADR-039 amendment: open row `id` of `backup_offsite.db`
    /// `offsite_items`.
    OffsiteBackup { id: i64, problem: crate::backup_offsite::Problem },
    /// ADR-006: the reminder's last `failures` occurrences in a row failed
    /// (a delivery that used up its retries, or a broken watcher), read from
    /// its fire log. `paused` when it was paused for it (a broken watcher of
    /// a one-shot); `one_shot` when it will not fire again on its own.
    ReminderAuthorization { reminder: i64 },
    FailedFire { reminder: i64, failures: i64, paused: bool, one_shot: bool },
    /// A job application that needs action.
    JobApplication { id: i64 },
    /// ADR-049 C2 (review C2-01): a session of run `item` waits because no
    /// entry of its level can start (`level`: a level name of the closed
    /// list).
    WorkModelWait { item: i64, level: &'static str },
    /// ADR-049 C6: the pin at `position` of `level` reached its review
    /// date `days_over` days ago (one line per pin).
    ModelPin { level: &'static str, position: i64, days_over: i64 },
    /// ADR-049 C6: `level` has chosen only fallback entries for `days` days
    /// (one line per level).
    ModelFallback { level: &'static str, days: i64 },
    /// ADR-049 C6: the monthly comparison's open recommendation `id` (its
    /// text is source text, dashboard only).
    ModelRecommendation { id: i64 },
    /// ADR-049 C5: a session of run `item` waits for the usage guard (one
    /// line per run, not per item or tick; the run page shows the share).
    /// C5 fix round: `cause`, the guard has no reading and its last usage
    /// probe gave none for this reason (a wait only the operator can end).
    WorkUsageWait { item: i64, cause: Option<crate::usage::guard::ProbeCause> },
    /// ADR-049 C2 (review C2-05): unlisted model `id` (`unlisted_models`)
    /// answered for an entry without `model`.
    UnlistedModel { id: i64 },
    /// ADR-049 C11 (review C11-04): intake arrival `id` whose start failed
    /// three times.
    IntakeFailed { id: i64 },
    /// ADR-049 S11: return `id` of a node: `records` records wait for the
    /// operator's decision and `kept` versions the return kept from the
    /// primary are not marked seen (one line per return for its whole life,
    /// not per record or per agent run). The node's name is the entry's
    /// source text.
    SwarmReturn { id: i64, records: i64, kept: i64, problems: Vec<String> },
    /// ADR-049 fix round of S11, M7: `windows` learner windows of other
    /// nodes were skipped in the last 7 days (refused by this node).
    LearnerSkipped { windows: i64 },
    UnownedTranscripts { count: i64 },
    /// A standing session start problem: its cause and how many starts
    /// failed on it (`runner::start_problems`).
    StartProblem { cause: crate::runner::StartError, count: u64 },
    Swarm { state: String },
    /// Review M3: this node's return has failed for at least
    /// `swarm::base_schema::TOOL_BOUND` because the bot's schema tool
    /// cannot run (one line, until a step gets past it).
    ReturnTool { cause: crate::swarm::base_schema::ToolCause, minutes: i64 },
}

/// A line's code-written parts.
struct Written {
    kind: Kind,
    number: i64,
    /// The line shows `#<number>` (false for items without an id).
    numbered: bool,
    state: String,
    recommendation: String,
    route: String,
}

fn plural(n: impl Into<i64>, one: &str, many: &str) -> String {
    let n = n.into();
    if n == 1 {
        format!("1 {one}")
    } else {
        format!("{n} {many}")
    }
}

impl Pending {
    pub fn kind(&self) -> Kind {
        match self {
            Pending::Approval { .. } => Kind::ApprovalRequest,
            Pending::Login { .. } => Kind::LoginStep,
            Pending::WorkPlan { .. } | Pending::WorkHeld { .. } | Pending::WorkStopped { .. } => Kind::WorkItem,
            Pending::WorkQuestion { .. } => Kind::SessionQuestion,
            Pending::SkillSuggestion { .. } => Kind::SkillSuggestion,
            Pending::KnowledgeSuggestion { .. } => Kind::KnowledgeSuggestion,
            Pending::AgentReview { .. } => Kind::AgentReview,
            Pending::AutoEdit { .. } => Kind::AutoEdit,
            Pending::VaultConflict { .. } => Kind::VaultConflict,
            Pending::OffsiteBackup { .. } => Kind::Backup,
            Pending::FailedFire { .. } => Kind::FailedFire,
            Pending::ReminderAuthorization { .. } => Kind::ReminderAuthorization,
            Pending::JobApplication { .. } => Kind::JobApplication,
            Pending::WorkModelWait { .. } | Pending::WorkUsageWait { .. } => Kind::WorkItem,
            Pending::ModelPin { .. } => Kind::ModelPin,
            Pending::ModelFallback { .. } => Kind::ModelFallback,
            Pending::Swarm { .. } | Pending::ReturnTool { .. } => Kind::Swarm,
            Pending::SwarmReturn { .. } => Kind::SwarmReturn,
            Pending::LearnerSkipped { .. } => Kind::LearnerSkipped,
            Pending::UnownedTranscripts { .. } => Kind::UnownedTranscripts,
            Pending::StartProblem { .. } => Kind::SessionStart,
            Pending::ModelRecommendation { .. } => Kind::Model,
            Pending::UnlistedModel { .. } => Kind::Model,
            Pending::IntakeFailed { .. } => Kind::WorkItem,
        }
    }

    /// The code-written state, recommendation and dashboard route of this
    /// item kind. Every word here is code; only numbers come from stores.
    fn written(&self) -> Written {
        let w = |number: i64, state: String, recommendation: String, route: String| Written {
            kind: self.kind(),
            number,
            numbered: true,
            state,
            recommendation,
            route,
        };
        match *self {
            Pending::Approval { request, delete } => w(
                request,
                if delete { "delete escalation waits".into() } else { "request waits".into() },
                format!("approve or deny #{request}"),
                format!("/approvals?request={request}"),
            ),
            Pending::Login { need: LoginNeed::BrokerLocked { wait, waiting, failed: 0 } } => w(
                wait,
                format!(
                    "the login broker is locked and refused {} since it was locked",
                    plural(waiting.min(i64::MAX as u64) as i64, "request", "requests")
                ),
                "unlock it with `nucleus broker unlock` in a terminal of your account on this machine".into(),
                format!("/logins?wait={wait}"),
            ),
            Pending::Login { need: LoginNeed::BrokerLocked { wait, waiting, failed } } => w(
                wait,
                format!(
                    "the login broker is locked; {} failed and it refused {} since it was locked",
                    plural(failed.min(i64::MAX as u64) as i64, "unlock", "unlocks"),
                    plural(waiting.min(i64::MAX as u64) as i64, "request", "requests")
                ),
                "if those unlocks were not yours, someone is trying the master password: check the broker log, then unlock it yourself".into(),
                format!("/logins?wait={wait}"),
            ),
            Pending::Login { need: LoginNeed::OperatorStep } => Written {
                numbered: false,
                ..w(
                    2,
                    "a login stopped at a step only you can do".into(),
                    "finish it in the live login view, or log in with tools/playwright-auth and run the waiting task again".into(),
                    "/logins".into(),
                )
            },
            Pending::WorkPlan { item, version } => w(
                item,
                format!("plan v{version} ready"),
                format!("approve plan v{version} of #{item} or discuss it"),
                format!("/work?item={item}"),
            ),
            Pending::WorkHeld { item, findings } => w(
                item,
                format!("held for {}", plural(findings as i64, "hidden-content finding", "hidden-content findings")),
                format!("review the findings, then release or cancel #{item}"),
                format!("/work?item={item}"),
            ),
            Pending::WorkStopped { item, stop: WorkStop::Failed } => w(
                item,
                "failed".into(),
                format!("retry or cancel #{item}"),
                format!("/work?item={item}"),
            ),
            Pending::WorkStopped { item, stop: WorkStop::Blocked } => w(
                item,
                "blocked by a check".into(),
                format!("check the block, then retry or cancel #{item}"),
                format!("/work?item={item}"),
            ),
            Pending::WorkQuestion { item } => w(
                item,
                "the lead waits for your reply".into(),
                format!("answer on work item #{item}"),
                format!("/work?item={item}"),
            ),
            Pending::SkillSuggestion { waiting, patches } => Written {
                numbered: false,
                ..w(
                    waiting,
                    format!(
                        "{} {} for you ({}, {})",
                        plural(waiting, "learned skill change", "learned skill changes"),
                        if waiting == 1 { "waits" } else { "wait" },
                        plural(patches, "patch", "patches"),
                        plural(waiting - patches, "new skill", "new skills")
                    ),
                    "accept or reject them on the skills page".into(),
                    "/skills".into(),
                )
            },
            Pending::KnowledgeSuggestion { waiting } => Written {
                numbered: false,
                ..w(
                    waiting,
                    format!("{} {} for you", plural(waiting, "learned knowledge change", "learned knowledge changes"), if waiting == 1 { "waits" } else { "wait" }),
                    "accept or reject them on the agents page".into(),
                    "/agents".into(),
                )
            },
            Pending::AgentReview { id, verdict } => w(
                id,
                format!("monthly review recommends {}", verdict.as_str()),
                format!("decide on review #{id}"),
                format!("/agents?review={id}"),
            ),
            Pending::AutoEdit { id, target, reverted } => w(
                id,
                match (target, reverted) {
                    (AutoEditTarget::Skill, true) => "a learned skill change was reverted after a failed item".into(),
                    (AutoEditTarget::Knowledge, true) => "a learned knowledge change was reverted after a failed item".into(),
                    (AutoEditTarget::Skill, false) => "a learned skill change linked to a failed item could not be reverted".into(),
                    (AutoEditTarget::Knowledge, false) => "a learned knowledge change linked to a failed item could not be reverted".into(),
                },
                if reverted { "nothing to do; a new change of it will wait for you".to_string() } else { format!("check the file, then undo it with `nucleus skills revert {id}`") },
                format!("/agents?auto_edit={id}"),
            ),
            Pending::VaultConflict { id } => w(
                id,
                "a sync conflict the resolver could not merge".into(),
                format!("merge it by hand; `nucleus vault-sync conflicts` shows #{id}"),
                format!("/vault?conflict={id}"),
            ),
            Pending::OffsiteBackup { id, problem } => {
                use crate::backup_offsite::Problem;
                let (state, recommendation) = match problem {
                    Problem::Failed { runs } => (
                        format!("the off-site backup copy failed ({runs} in a row)"),
                        "read the job's journal on the homelab (journalctl -u nucleus-backup-offsite); unlock the broker if it is locked".to_string(),
                    ),
                    Problem::NearLimit { percent } => (
                        format!("the off-site copy is at {percent}% of its size limit"),
                        "decide which repositories go off-site, or raise the limit".to_string(),
                    ),
                    Problem::Overdue => (
                        "no off-site backup run was reported recently".to_string(),
                        "check the off-site timer on the homelab".to_string(),
                    ),
                };
                w(id, state, recommendation, format!("/needs-you?backup={id}"))
            }
            Pending::ReminderAuthorization { reminder } => w(
                reminder,
                "command authorization required".into(),
                format!("run nucleus reminders authorize {reminder} in your terminal"),
                format!("/reminders?reminder={reminder}"),
            ),
            Pending::FailedFire { reminder, failures, paused, one_shot } => {
                let state = if paused {
                    format!("paused after {}", plural(failures, "failed fire", "failed fires in a row"))
                } else {
                    format!("last fire failed ({} in a row)", failures)
                };
                let recommendation = if paused {
                    format!("fix reminder #{reminder}, then resume or cancel it")
                } else if one_shot {
                    format!("check reminder #{reminder}; it will not fire again on its own")
                } else {
                    format!("check reminder #{reminder} before its next fire")
                };
                w(reminder, state, recommendation, format!("/reminders?reminder={reminder}"))
            }
            // The dashboard has no page for job applications: the line
            // links to its own mark on the "what needs you" page.
            Pending::JobApplication { id } => w(
                id,
                "needs action".into(),
                format!("act on application #{id}"),
                format!("/needs-you?application={id}"),
            ),
            Pending::WorkModelWait { item, level } => w(
                item,
                format!("no model of level {level} can start for it"),
                format!("change the [models] entries of level {level}, or cancel #{item}"),
                format!("/work?item={item}"),
            ),
            Pending::ModelPin { level, position, days_over } => Written {
                numbered: false,
                ..w(
                    position,
                    format!(
                        "the pin at entry {position} of level {level} reached its review date{}",
                        if days_over == 0 { " today".to_string() } else { format!(" {} ago", plural(days_over, "day", "days")) }
                    ),
                    format!(
                        "review it in [models] of nucleus.toml: keep it with a new review_on (the default period is {} days) or remove the pin",
                        crate::models::check::DEFAULT_PIN_REVIEW_DAYS
                    ),
                    "/needs-you".into(),
                )
            },
            Pending::ModelFallback { level, days } => Written {
                numbered: false,
                ..w(
                    days,
                    format!("level {level} has run only on fallback entries for {}", plural(days, "day", "days")),
                    format!("check why its first entry cannot start (`nucleus models show`) and fix or change the [models] entries of level {level}"),
                    "/needs-you".into(),
                )
            },
            Pending::ModelRecommendation { id } => w(
                id,
                "the monthly model comparison recommends a change".into(),
                "read it on the dashboard; apply it yourself in nucleus.toml, or dismiss it with `nucleus models recommendation dismiss`".into(),
                format!("/needs-you?model_recommendation={id}"),
            ),
            Pending::WorkUsageWait { item, cause: Some(c) } => w(
                item,
                format!("waits for the weekly usage guard, which has no reading: {}", c.text()),
                format!("fix that (`nucleus usage limits` shows it), set usage_guard = false on the provider, add an entry of another provider, or cancel #{item}"),
                format!("/work?item={item}"),
            ),
            Pending::WorkUsageWait { item, cause: None } => w(
                item,
                "waits for the weekly usage guard".into(),
                format!("it starts when the share allowed now is above the usage; to start it sooner, raise [usage.guard], add an entry of another provider, or cancel #{item}"),
                format!("/work?item={item}"),
            ),
            Pending::ReturnTool { cause, minutes } => Written {
                numbered: false,
                ..w(
                    0,
                    format!("this node's return has waited {minutes} min: {}; it stays returning and may not be primary", cause.words()),
                    cause.repair().into(),
                    RETURN_TOOL_ROUTE.into(),
                )
            },
            Pending::Swarm { ref state } => Written {
                numbered: false, ..w(0, state.clone(), "open the swarm page on the primary and review this node".into(), "/swarm".into())
            },
            Pending::SwarmReturn { id, records, kept, ref problems } => Written {
                numbered: false,
                ..w(
                    id,
                    if records > 0 {
                        format!(
                            "{} of a node's return wait for your decision; the node stays returning until they are decided{}{}",
                            plural(records, "record", "records"),
                            if kept > 0 { format!("; {} of the returning node kept from the primary", plural(kept, "version", "versions")) } else { String::new() },
                            if problems.is_empty() { String::new() } else { format!("; {}", problems.join(", ")) }
                        )
                    } else if !problems.is_empty() {
                        format!("a node's return needs review: {}", problems.join(", "))
                    } else {
                        format!("a node's return kept {} of the primary over the returning node's; read the facts", plural(kept, "version", "versions"))
                    },
                    if problems.is_empty() {
                        format!("nucleus swarm return list on the primary; decide a record with nucleus swarm return decide <record> <action>; after reading the kept versions, nucleus swarm return seen {id}")
                    } else {
                        format!("run nucleus swarm return list on the primary for details; acknowledge reviewed transfer issues with nucleus swarm return seen {id}")
                    },
                    "/swarm/returns".into(),
                )
            },
            Pending::LearnerSkipped { windows } => Written {
                numbered: false,
                ..w(
                    0,
                    format!("{} of another node's learner refused 3 times and skipped in the last 7 days", plural(windows, "window was", "windows were")),
                    "their sessions are not reviewed; learner_skipped_windows in skill_learner.db names each window and why it was refused".into(),
                    "/needs-you".into(),
                )
            },
            Pending::UnownedTranscripts { count } => Written {
                numbered: false,
                ..w(
                    0,
                    format!("{} await ownership evidence", plural(count, "transcript", "transcripts")),
                    "run nucleus session-search --unowned, then use --assign SESSION MACHINE or --dismiss SESSION".into(),
                    "/needs-you".into(),
                )
            },
            Pending::StartProblem { ref cause, count } => Written {
                numbered: false,
                ..w(
                    0,
                    format!("sessions do not start ({}; {})", cause.name(), plural(count as i64, "failed start", "failed starts")),
                    cause.operator_text(),
                    "/needs-you".into(),
                )
            },
            Pending::IntakeFailed { id } => w(
                id,
                "intake could not start this work".into(),
                "check the profile and the repository, then give the work again (nucleus intake show)".into(),
                "/needs-you".into(),
            ),
            Pending::UnlistedModel { id } => w(
                id,
                "a model outside its provider's allowed list answered".into(),
                format!("add it to allowed or name the model in the level (nucleus models show lists #{id})"),
                format!("/needs-you?model={id}"),
            ),
        }
    }

    /// The line's full text: `<kind> #<n> · <state> → <recommendation>`.
    pub fn text(&self) -> String {
        let w = self.written();
        if w.numbered {
            format!("{} #{} · {} → {}", w.kind.label(), w.number, w.state, w.recommendation)
        } else {
            format!("{} · {} → {}", w.kind.label(), w.state, w.recommendation)
        }
    }

    /// The dashboard line, without source text.
    pub fn line(&self) -> Line {
        let w = self.written();
        Line {
            kind: w.kind,
            number: w.number,
            text: self.text(),
            state: w.state,
            recommendation: w.recommendation,
            route: w.route,
            source_label: None,
            source_text: None,
            since: None,
        }
    }

    /// The label of the source text this kind may carry on the dashboard.
    fn source_label(&self) -> Option<&'static str> {
        match self {
            Pending::SkillSuggestion { .. } | Pending::KnowledgeSuggestion { .. } => {
                Some("the suggestion's rationale (reviewer text)")
            }
            Pending::ReminderAuthorization { .. } => Some("reminder title"),
            Pending::AgentReview { .. } => Some("the monthly review's recommendation (reviewer text)"),
            Pending::ModelRecommendation { .. } => Some("the model comparison's recommendation (model text)"),
            _ => None,
        }
    }
}

/// What a source reports: one pending item, optionally with the text its
/// store holds as a recommendation and when it started waiting.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Entry {
    pub pending: Pending,
    /// Raw source text (a rationale, a reviewer's recommendation): shown on
    /// the dashboard only, labelled, after the secret filter and the cap.
    /// Ignored for kinds that carry none.
    pub source_text: Option<String>,
    /// When the item started waiting (RFC 3339), when the store knows.
    pub since: Option<String>,
}

impl Entry {
    pub fn new(pending: Pending) -> Self {
        Entry { pending, source_text: None, since: None }
    }

    pub fn with_source_text(mut self, text: impl Into<String>) -> Self {
        self.source_text = Some(text.into());
        self
    }

    pub fn since(mut self, at: impl Into<String>) -> Self {
        self.since = Some(at.into());
        self
    }
}

/// One line of the view, as the dashboard receives it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, ts_rs::TS)]
#[ts(export, rename = "NeedsYouLine")]
pub struct Line {
    pub kind: Kind,
    /// The source's own number of the item.
    #[ts(type = "number")]
    pub number: i64,
    /// The whole code-written line, as the daily message carries it.
    pub text: String,
    /// The code-written state.
    pub state: String,
    /// The code-written default recommendation.
    pub recommendation: String,
    /// The dashboard page where the operator acts on the item.
    pub route: String,
    /// Whose text `source_text` is. Set only together with it.
    pub source_label: Option<String>,
    /// The source's own recommendation, after the secret filter and the
    /// length cap. Dashboard only.
    pub source_text: Option<String>,
    /// When the item started waiting (RFC 3339), when the store knows.
    pub since: Option<String>,
}

/// The whole view.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, ts_rs::TS)]
#[ts(export, rename = "NeedsYouList")]
pub struct List {
    pub lines: Vec<Line>,
    /// Sources whose store could not be read: the list may be incomplete.
    pub unreadable: Vec<String>,
}

impl List {
    pub fn is_empty(&self) -> bool {
        self.lines.is_empty() && self.unreadable.is_empty()
    }
}

/// One store of pending work. An implementation reads its store and
/// reports what waits; it never writes text into a line.
#[async_trait::async_trait]
pub trait Source: Send + Sync {
    /// The source's name, for logs and the unreadable list (code-owned).
    fn name(&self) -> &'static str;
    /// Everything that waits now. A store that does not exist yet is an
    /// empty list, not an error.
    async fn pending(&self) -> Result<Vec<Entry>>;
}

/// A source whose store is built on another branch: reports nothing until
/// that branch replaces it with a reader of its store.
pub struct NotBuilt {
    pub name: &'static str,
}

#[async_trait::async_trait]
impl Source for NotBuilt {
    fn name(&self) -> &'static str {
        self.name
    }
    async fn pending(&self) -> Result<Vec<Entry>> {
        Ok(Vec::new())
    }
}

/// The source text as the dashboard shows it: credentials redacted, on one
/// line, at most [`SOURCE_TEXT_CHARS`] characters (cut with `…`). `None`
/// when nothing is left.
pub fn clean_source_text(rules: &crate::secret_filter::CredentialRules, text: &str) -> Option<String> {
    let redacted = rules.redact(text).text;
    let line = redacted.split_whitespace().collect::<Vec<_>>().join(" ");
    if line.is_empty() {
        return None;
    }
    if line.chars().count() <= SOURCE_TEXT_CHARS {
        return Some(line);
    }
    let cut: String = line.chars().take(SOURCE_TEXT_CHARS - 1).collect();
    Some(format!("{}…", cut.trim_end()))
}

/// Build the list from `sources`, in kind order then number order. A source
/// that fails is named in `unreadable`; the others still report.
pub async fn collect(sources: &[Box<dyn Source>], rules: &crate::secret_filter::CredentialRules) -> List {
    let mut entries = Vec::new();
    let mut unreadable = Vec::new();
    for s in sources {
        match s.pending().await {
            Ok(found) => entries.extend(found),
            Err(e) => {
                tracing::warn!(source = s.name(), "needs-you: a source could not be read: {e:#}");
                unreadable.push(s.name().to_string());
            }
        }
    }
    let mut lines: Vec<Line> = entries
        .into_iter()
        .map(|e| {
            let mut line = e.pending.line();
            if let (Some(label), Some(raw)) = (e.pending.source_label(), e.source_text.as_deref()) {
                if let Some(text) = clean_source_text(rules, raw) {
                    line.source_label = Some(label.to_string());
                    line.source_text = Some(text);
                }
            }
            line.since = e.since;
            line
        })
        .collect();
    lines.sort_by_key(|l| (l.kind, l.number));
    lines.dedup_by(|a, b| a.kind == b.kind && a.number == b.number && a.text == b.text);
    List { lines, unreadable }
}

/// The sources core reads, plus the not-yet-built ones. The reminders crate
/// adds the failed-fire source (`reminders::needs_you::sources`).
pub fn core_sources(workspace_root: &std::path::Path) -> Vec<Box<dyn Source>> {
    vec![
        Box::new(sources::ApprovalRequests { workspace_root: workspace_root.to_path_buf() }),
        Box::new(sources::BrokerLogins { workspace_root: workspace_root.to_path_buf() }),
        Box::new(sources::WorkRuns { workspace_root: workspace_root.to_path_buf() }),
        Box::new(sources::SkillSuggestions { workspace_root: workspace_root.to_path_buf() }),
        Box::new(sources::KnowledgeSuggestions { workspace_root: workspace_root.to_path_buf() }),
        Box::new(sources::AgentReviews { workspace_root: workspace_root.to_path_buf() }),
        Box::new(sources::AutoEdits { workspace_root: workspace_root.to_path_buf() }),
        Box::new(sources::VaultConflicts { workspace_root: workspace_root.to_path_buf() }),
        Box::new(sources::OffsiteBackup { workspace_root: workspace_root.to_path_buf() }),
        Box::new(sources::ModelTable { workspace_root: workspace_root.to_path_buf() }),
        Box::new(sources::SwarmProblems { workspace_root: workspace_root.to_path_buf() }),
        Box::new(sources::SwarmReturns { workspace_root: workspace_root.to_path_buf() }),
        Box::new(sources::LearnerSkipped { workspace_root: workspace_root.to_path_buf() }),
        Box::new(sources::UnownedTranscripts { workspace_root: workspace_root.to_path_buf() }),
        Box::new(sources::StartProblems { workspace_root: workspace_root.to_path_buf() }),
        Box::new(sources::ReturnTool { workspace_root: workspace_root.to_path_buf() }),
        Box::new(NotBuilt { name: "job applications" }),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::secret_filter::CredentialRules;

    /// Review T5: the kinds whose stores are not built yet are each one
    /// named source that reports nothing; the built ones read their stores
    /// and report nothing (and create nothing) for an empty workspace.
    #[tokio::test]
    async fn each_not_built_kind_is_a_named_source_that_reports_nothing() {
        let tmp = tempfile::tempdir().unwrap();
        let all = core_sources(tmp.path());
        let names: Vec<&str> = all.iter().map(|s| s.name()).collect();
        assert_eq!(
            names,
            [
                "approval requests",
                "login steps",
                "work items",
                "skill suggestions",
                "knowledge suggestions",
                "agent reviews",
                "learned changes",
                "vault conflicts",
                "off-site backup",
                "model table",
                "swarm",
                "node returns",
                "skipped learner windows",
                "unowned session transcripts",
                "session start problems",
                "return tool",
                "job applications"
            ]
        );
        for s in &all {
            assert!(s.pending().await.unwrap().is_empty(), "{} reported something", s.name());
        }
        let list = collect(&all, &CredentialRules::default()).await;
        assert!(list.is_empty());
        assert_eq!(std::fs::read_dir(tmp.path()).unwrap().count(), 0, "no store is created");
    }

    /// One fixture per item kind: each gives exactly one line, with its
    /// code-written recommendation.
    pub(crate) fn fixtures() -> Vec<(Pending, &'static str)> {
        vec![
            (Pending::Approval { request: 4, delete: false }, "approval #4 · request waits → approve or deny #4"),
            (
                Pending::Approval { request: 5, delete: true },
                "approval #5 · delete escalation waits → approve or deny #5",
            ),
            (
                Pending::Login { need: LoginNeed::BrokerLocked { wait: 3, waiting: 2, failed: 0 } },
                "login #3 · the login broker is locked and refused 2 requests since it was locked → unlock it with `nucleus broker unlock` in a terminal of your account on this machine",
            ),
            (
                Pending::Login { need: LoginNeed::BrokerLocked { wait: 4, waiting: 0, failed: 1 } },
                "login #4 · the login broker is locked; 1 unlock failed and it refused 0 requests since it was locked → if those unlocks were not yours, someone is trying the master password: check the broker log, then unlock it yourself",
            ),
            (
                Pending::Login { need: LoginNeed::OperatorStep },
                "login · a login stopped at a step only you can do → finish it in the live login view, or log in with tools/playwright-auth and run the waiting task again",
            ),
            (
                Pending::WorkPlan { item: 12, version: 2 },
                "work #12 · plan v2 ready → approve plan v2 of #12 or discuss it",
            ),
            (
                Pending::WorkHeld { item: 13, findings: 1 },
                "work #13 · held for 1 hidden-content finding → review the findings, then release or cancel #13",
            ),
            (
                Pending::WorkStopped { item: 14, stop: WorkStop::Failed },
                "work #14 · failed → retry or cancel #14",
            ),
            (
                Pending::WorkStopped { item: 15, stop: WorkStop::Blocked },
                "work #15 · blocked by a check → check the block, then retry or cancel #15",
            ),
            (
                Pending::WorkQuestion { item: 16 },
                "question #16 · the lead waits for your reply → answer on work item #16",
            ),
            (
                Pending::SkillSuggestion { waiting: 3, patches: 2 },
                "skill suggestion · 3 learned skill changes wait for you (2 patches, 1 new skill) → accept or reject them on the skills page",
            ),
            (
                Pending::KnowledgeSuggestion { waiting: 1 },
                "knowledge suggestion · 1 learned knowledge change waits for you → accept or reject them on the agents page",
            ),
            (
                Pending::AgentReview { id: 9, verdict: ReviewVerdict::Merge },
                "agent review #9 · monthly review recommends merge → decide on review #9",
            ),
            (
                Pending::AutoEdit { id: 11, target: AutoEditTarget::Skill, reverted: true },
                "learned change #11 · a learned skill change was reverted after a failed item → nothing to do; a new change of it will wait for you",
            ),
            (
                Pending::AutoEdit { id: 12, target: AutoEditTarget::Knowledge, reverted: false },
                "learned change #12 · a learned knowledge change linked to a failed item could not be reverted → check the file, then undo it with `nucleus skills revert 12`",
            ),
            (
                Pending::VaultConflict { id: 6 },
                "vault conflict #6 · a sync conflict the resolver could not merge → merge it by hand; `nucleus vault-sync conflicts` shows #6",
            ),
            (
                Pending::OffsiteBackup { id: 7, problem: crate::backup_offsite::Problem::Failed { runs: 2 } },
                "backup #7 · the off-site backup copy failed (2 in a row) → read the job's journal on the homelab (journalctl -u nucleus-backup-offsite); unlock the broker if it is locked",
            ),
            (
                Pending::OffsiteBackup { id: 8, problem: crate::backup_offsite::Problem::NearLimit { percent: 84 } },
                "backup #8 · the off-site copy is at 84% of its size limit → decide which repositories go off-site, or raise the limit",
            ),
            (
                Pending::OffsiteBackup { id: 9, problem: crate::backup_offsite::Problem::Overdue },
                "backup #9 · no off-site backup run was reported recently → check the off-site timer on the homelab",
            ),
            (
                Pending::FailedFire { reminder: 21, failures: 2, paused: false, one_shot: false },
                "reminder #21 · last fire failed (2 in a row) → check reminder #21 before its next fire",
            ),
            (
                Pending::JobApplication { id: 3 },
                "job application #3 · needs action → act on application #3",
            ),
            (
                Pending::ModelPin { level: "hard", position: 1, days_over: 3 },
                "model pin · the pin at entry 1 of level hard reached its review date 3 days ago → review it in [models] of nucleus.toml: keep it with a new review_on (the default period is 90 days) or remove the pin",
            ),
            (
                Pending::ModelFallback { level: "simple", days: 8 },
                "model fallback · level simple has run only on fallback entries for 8 days → check why its first entry cannot start (`nucleus models show`) and fix or change the [models] entries of level simple",
            ),
            (
                Pending::ModelRecommendation { id: 4 },
                "model #4 · the monthly model comparison recommends a change → read it on the dashboard; apply it yourself in nucleus.toml, or dismiss it with `nucleus models recommendation dismiss`",
            ),
            (
                Pending::StartProblem { cause: crate::runner::StartError::AddedFolderConfirmation, count: 3 },
                "session start · sessions do not start (added-folder-confirmation; 3 failed starts) → Claude Code asks to confirm a directory added with --add-dir, and an answer there holds for one session only; start Claude Code once in that directory with this session's configuration folder and trust it there, answer \"Continue without using this MCP server\" if it asks about a new MCP server, then /exit",
            ),
            (
                Pending::WorkUsageWait { item: 17, cause: None },
                "work #17 · waits for the weekly usage guard → it starts when the share allowed now is above the usage; to start it sooner, raise [usage.guard], add an entry of another provider, or cancel #17",
            ),
        ]
    }

    struct Fixed(&'static str, Vec<Entry>);

    #[async_trait::async_trait]
    impl Source for Fixed {
        fn name(&self) -> &'static str {
            self.0
        }
        async fn pending(&self) -> Result<Vec<Entry>> {
            Ok(self.1.clone())
        }
    }

    struct Broken;

    #[async_trait::async_trait]
    impl Source for Broken {
        fn name(&self) -> &'static str {
            "broken store"
        }
        async fn pending(&self) -> Result<Vec<Entry>> {
            anyhow::bail!("disk on fire")
        }
    }

    #[test]
    fn every_kind_has_its_code_written_line() {
        for (p, want) in fixtures() {
            assert_eq!(p.text(), want);
            let line = p.line();
            assert!(line.route.starts_with('/'), "{}", line.route);
            if line.text.contains(&format!("#{}", line.number)) {
                assert!(line.route.ends_with(&line.number.to_string()), "{}", line.route);
            }
        }
    }

    #[tokio::test]
    async fn each_fixture_gives_exactly_one_line_and_an_empty_source_none() {
        let rules = CredentialRules::default();
        for (p, want) in fixtures() {
            let sources: Vec<Box<dyn Source>> =
                vec![Box::new(Fixed("one", vec![Entry::new(p.clone())])), Box::new(Fixed("empty", vec![])), Box::new(NotBuilt { name: "later" })];
            let list = collect(&sources, &rules).await;
            assert_eq!(list.lines.len(), 1);
            assert_eq!(list.lines[0].text, want);
            assert!(list.unreadable.is_empty());
        }
        let none: Vec<Box<dyn Source>> = vec![Box::new(NotBuilt { name: "a" }), Box::new(Fixed("b", vec![]))];
        assert!(collect(&none, &rules).await.is_empty());
    }

    #[tokio::test]
    async fn source_text_is_dashboard_only_filtered_capped_and_labelled() {
        let rules = CredentialRules::from_env_text("API_TOKEN=supersecretvalue123\n");
        let long = format!("Use it daily with supersecretvalue123. {}", "word ".repeat(200));
        let sources: Vec<Box<dyn Source>> = vec![Box::new(Fixed(
            "s",
            vec![
                Entry::new(Pending::AgentReview { id: 3, verdict: ReviewVerdict::Merge }).with_source_text(long),
                // A kind without a source label never shows source text.
                Entry::new(Pending::WorkStopped { item: 2, stop: WorkStop::Failed }).with_source_text("MODEL TEXT"),
            ],
        ))];
        let list = collect(&sources, &rules).await;
        let skill = list.lines.iter().find(|l| l.kind == Kind::AgentReview).unwrap();
        let text = skill.source_text.as_deref().unwrap();
        assert!(!text.contains("supersecretvalue123"));
        assert!(text.contains("[redacted]"));
        assert!(text.chars().count() <= SOURCE_TEXT_CHARS);
        assert!(text.ends_with('…'));
        assert!(skill.source_label.as_deref().unwrap().contains("recommendation"));
        assert!(!skill.text.contains("Use it daily"), "the line never carries source text");
        let work = list.lines.iter().find(|l| l.kind == Kind::WorkItem).unwrap();
        assert_eq!((work.source_text.as_deref(), work.source_label.as_deref()), (None, None));
    }

    #[tokio::test]
    async fn a_failing_source_is_named_and_the_others_still_report() {
        let sources: Vec<Box<dyn Source>> =
            vec![Box::new(Broken), Box::new(Fixed("ok", vec![Entry::new(Pending::JobApplication { id: 1 })]))];
        let list = collect(&sources, &CredentialRules::default()).await;
        assert_eq!(list.unreadable, vec!["broken store".to_string()]);
        assert_eq!(list.lines.len(), 1);
        assert!(!list.is_empty());
    }

    #[tokio::test]
    async fn lines_are_ordered_by_kind_then_number() {
        let sources: Vec<Box<dyn Source>> = vec![Box::new(Fixed(
            "mix",
            vec![
                Entry::new(Pending::FailedFire { reminder: 1, failures: 1, paused: true, one_shot: true }),
                Entry::new(Pending::WorkPlan { item: 9, version: 1 }),
                Entry::new(Pending::WorkQuestion { item: 3 }),
                Entry::new(Pending::WorkStopped { item: 2, stop: WorkStop::Failed }),
                Entry::new(Pending::Approval { request: 30, delete: false }),
            ],
        ))];
        let list = collect(&sources, &CredentialRules::default()).await;
        let order: Vec<(Kind, i64)> = list.lines.iter().map(|l| (l.kind, l.number)).collect();
        assert_eq!(
            order,
            vec![
                (Kind::ApprovalRequest, 30),
                (Kind::WorkItem, 2),
                (Kind::WorkItem, 9),
                (Kind::SessionQuestion, 3),
                (Kind::FailedFire, 1)
            ]
        );
        assert_eq!(
            list.lines[4].text,
            "reminder #1 · paused after 1 failed fire → fix reminder #1, then resume or cancel it"
        );
    }
}
