//! Commands on a worker (ADR-049 package S4b, ruling D-S4.1).
//!
//! On a worker the shared databases are read-only replicas (package S4). A
//! command of a family that writes them runs one of three ways, decided by
//! [`TABLE`] for every subcommand of every family:
//!
//! - **local**: it only reads; it runs here on the replica and says on
//!   standard error, in one code-owned line, that the data is a replica and
//!   when its last clone completed;
//! - **forwarded**: it is sent to the primary's node daemon as a typed
//!   [`Request`] (a [`Command`] from a closed list, the argument words after
//!   the subcommand, standard input as data, the caller this worker
//!   detected) and runs there; its output and exit status come back;
//! - **refused**: it only makes sense on the machine that runs the control
//!   plane (a control job, a confirmation typed on that machine's terminal,
//!   a file of this machine); it stops with the reason.
//!
//! The caller. The worker decides it with the same code as every command
//! ([`crate::caller::detect`], from the process tree) and states it in the
//! request ([`ForwardedCaller`]). The primary runs the command in a process
//! whose caller is exactly that statement (a [`crate::proc_tree::SESSION_FORWARDED`]
//! ancestor, `forwarded_from` set), never its own daemon's process tree, so
//! every existing check of the command applies the primary's rules to the
//! stated kind and scope: the primary grants no more than the request states
//! and no more than its own rule allows for that kind. Which kinds exist on a
//! worker: the operator's terminal and his own coding sessions, task workers
//! a node daemon runs, other Nucleus sessions of that machine, and detached
//! processes (its jobs). No WhatsApp chat session runs on a worker (the
//! WhatsApp bot is a control job), so a chat role is never forwarded.
//!
//! Exactly once. Every request carries a random id; the primary stores it
//! with the outcome for `[swarm] forward_keep` and answers a repeated id with
//! the stored outcome, so a retry after a lost answer adds nothing.
//!
//! Nothing is queued. With no usable answer, or a primary that cannot be
//! reached, the command fails with a named error: a queued operator command
//! that ran minutes later, after he had done the same another way, would act
//! twice.

use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::caller::{ForwardedCaller, StatedRole};

/// The node daemon's route.
pub const ROUTE: &str = "/v1/swarm/forward";
/// The hidden `nucleus` command the daemon starts for one forwarded command.
pub const RUN_COMMAND: &str = "swarm-forwarded";
/// Bounds of a request (the daemon's body limit is larger).
pub const MAX_ARGS: usize = 64;
pub const MAX_ARG_BYTES: usize = 16 * 1024;
pub const MAX_STDIN_BYTES: usize = 160 * 1024;
/// Each of standard output and standard error returned, at most.
pub const MAX_OUTPUT_BYTES: usize = 64 * 1024;
/// The code-owned line appended to output cut at [`MAX_OUTPUT_BYTES`].
pub const CUT_NOTE: &str = "[nucleus: the output was cut at 64 KiB on the primary]";

const NOT_PRIMARY: &str = "not-primary";
const IN_PROGRESS: &str = "in-progress";

/// Every forwarded subcommand (a closed list).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Command {
    AttentionAdd,
    AttentionEdit,
    AttentionCategoryAdd,
    AttentionImport,
    AttentionSeriesAdd,
    AttentionSeriesEdit,
    AttentionHolidayAdd,
    AttentionHolidayRemove,
    RemindersAdd,
    RemindersSetCondition,
    RemindersSetFallback,
    RemindersSetTitle,
    RemindersCancel,
    RemindersPause,
    RemindersResume,
    TasksStart,
    TasksCancel,
    WorkStart,
    WorkReply,
    WorkApprovePlan,
    WorkCancel,
    WorkRetry,
    WorkRelease,
    IntakeWords,
    SkillsSuggest,
    SkillsRevert,
    SkillsAccept,
    SkillsReject,
    SkillsEdit,
    AgentsKnowledgeAccept,
    AgentsKnowledgeReject,
    AgentsKnowledgeEdit,
    AgentsKnowledgeSuggest,
    AgentsReviewDecide,
    EventsEmit,
    ModelsRecommendationDismiss,
    AgentsKnowledgeAcceptAuto,
    /// Fix round of S6 (N3 b): one reviewed window of a worker's learner
    /// sweep or session review (`core::skill_learner::filing`).
    LearnerFile,
}

impl Command {
    /// The family's command that lists what this command changes (named in
    /// the "outcome unknown" error, N1).
    pub fn list_command(&self) -> &'static str {
        use Command::*;
        match self {
            AttentionAdd | AttentionEdit | AttentionCategoryAdd | AttentionImport => "nucleus needs-me list",
            AttentionSeriesAdd | AttentionSeriesEdit => "nucleus needs-me series list",
            AttentionHolidayAdd | AttentionHolidayRemove => "nucleus needs-me holiday list --from DATE --to DATE",
            RemindersAdd | RemindersSetCondition | RemindersSetFallback | RemindersSetTitle | RemindersCancel | RemindersPause | RemindersResume => "nucleus reminders list",
            TasksStart | TasksCancel => "nucleus tasks list",
            WorkStart | WorkReply | WorkApprovePlan | WorkCancel | WorkRetry | WorkRelease => "nucleus work list",
            IntakeWords => "nucleus intake latest",
            SkillsSuggest | SkillsRevert | SkillsAccept | SkillsReject | SkillsEdit => "nucleus skills suggestions list",
            AgentsKnowledgeAccept | AgentsKnowledgeReject | AgentsKnowledgeEdit | AgentsKnowledgeSuggest | AgentsKnowledgeAcceptAuto => "nucleus agents knowledge list",
            AgentsReviewDecide => "nucleus agents review list",
            EventsEmit => "nucleus events list",
            ModelsRecommendationDismiss => "nucleus models recommendation show",
            LearnerFile => "nucleus skill-gap-learner backlog",
        }
    }
}

/// How one subcommand runs on a worker.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Class {
    /// It only reads: runs here on the replica.
    Local,
    Forward(Command),
    /// Stays refused on a worker, with the reason.
    Refused(&'static str),
}

/// One subcommand: its family, its path of subcommand names (empty for the
/// family itself, `intake --words`) and its class.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Entry {
    pub family: &'static str,
    pub path: &'static [&'static str],
    pub class: Class,
}

const fn local(family: &'static str, path: &'static [&'static str]) -> Entry {
    Entry { family, path, class: Class::Local }
}
const fn fwd(family: &'static str, path: &'static [&'static str], c: Command) -> Entry {
    Entry { family, path, class: Class::Forward(c) }
}
const fn refused(family: &'static str, path: &'static [&'static str], why: &'static str) -> Entry {
    Entry { family, path, class: Class::Refused(why) }
}

const CONTROL_JOB: &str = "a control job of the primary's machine (package S6 decides where control jobs run)";
const OWN_FILE: &str = "records the SHA-256 of a file on the machine that runs the agents; run it on the primary";
const CHECKOUT: &str = "works on a checkout of this machine and its knowledge files; run it on the primary";

/// Every subcommand of every family that writes a shared database. A test
/// walks each family's command tree and fails on a subcommand not listed.
pub const TABLE: &[Entry] = &[
    fwd("needs-me", &["add"], Command::AttentionAdd),
    fwd("needs-me", &["edit"], Command::AttentionEdit),
    fwd("needs-me", &["category-add"], Command::AttentionCategoryAdd),
    fwd("needs-me", &["import"], Command::AttentionImport),
    local("needs-me", &["list"]),
    local("needs-me", &["history"]),
    local("needs-me", &["series", "list"]),
    local("needs-me", &["holiday", "list"]),
    fwd("needs-me", &["series", "add"], Command::AttentionSeriesAdd),
    fwd("needs-me", &["series", "edit"], Command::AttentionSeriesEdit),
    fwd("needs-me", &["holiday", "add"], Command::AttentionHolidayAdd),
    fwd("needs-me", &["holiday", "remove"], Command::AttentionHolidayRemove),
    refused("needs-me", &["materialize"], CONTROL_JOB),
    fwd("reminders", &["add"], Command::RemindersAdd),
    refused(
        "reminders",
        &["authorize"],
        "records commands under this machine's approvals key after a confirmation typed on its terminal (ADR-041 M7); run it on the primary",
    ),
    fwd("reminders", &["set-condition"], Command::RemindersSetCondition),
    fwd("reminders", &["set-fallback-cmd"], Command::RemindersSetFallback),
    fwd("reminders", &["set-title"], Command::RemindersSetTitle),
    local("reminders", &["list"]),
    local("reminders", &["show"]),
    fwd("reminders", &["cancel"], Command::RemindersCancel),
    fwd("reminders", &["pause"], Command::RemindersPause),
    fwd("reminders", &["resume"], Command::RemindersResume),
    local("reminders", &["history"]),
    refused("reminders", &["due"], CONTROL_JOB),
    fwd("tasks", &["start"], Command::TasksStart),
    local("tasks", &["list"]),
    local("tasks", &["status"]),
    local("tasks", &["output"]),
    fwd("tasks", &["cancel"], Command::TasksCancel),
    refused("tasks", &["sweep"], "checks the task processes of the control plane's own machine; a control job (package S6)"),
    refused("tasks", &["run"], "internal: the worker `tasks start` launches runs it"),
    refused("work", &["tick"], CONTROL_JOB),
    fwd("work", &["start"], Command::WorkStart),
    local("work", &["list"]),
    local("work", &["show"]),
    fwd("work", &["reply"], Command::WorkReply),
    fwd("work", &["approve-plan"], Command::WorkApprovePlan),
    fwd("work", &["cancel"], Command::WorkCancel),
    refused(
        "work",
        &["interpret-latest"],
        "reads the current turn of the WhatsApp DM chat session, which runs only on the primary",
    ),
    fwd("work", &["retry"], Command::WorkRetry),
    fwd("work", &["release"], Command::WorkRelease),
    fwd("intake", &[], Command::IntakeWords),
    local("intake", &["show"]),
    local("intake", &["latest"]),
    local("skills", &["suggestions", "list"]),
    local("skills", &["suggestions", "show"]),
    fwd("skills", &["suggestions", "accept"], Command::SkillsAccept),
    fwd("skills", &["suggestions", "reject"], Command::SkillsReject),
    fwd("skills", &["suggestions", "edit"], Command::SkillsEdit),
    fwd("skills", &["suggest"], Command::SkillsSuggest),
    fwd("skills", &["revert"], Command::SkillsRevert),
    local("skills", &["uses"]),
    refused(
        "skills",
        &["record-use"],
        "the skill-use hook runs in every tool call of a session; a worker does not record its sessions' skill use until a later package decides it (a forward per tool call would make each call wait on the network)",
    ),
    local("agents", &["list"]),
    local("agents", &["knowledge", "list"]),
    local("agents", &["knowledge", "show"]),
    fwd("agents", &["knowledge", "accept"], Command::AgentsKnowledgeAccept),
    fwd("agents", &["knowledge", "reject"], Command::AgentsKnowledgeReject),
    fwd("agents", &["knowledge", "accept-auto"], Command::AgentsKnowledgeAcceptAuto),
    fwd("agents", &["knowledge", "edit"], Command::AgentsKnowledgeEdit),
    fwd("agents", &["knowledge", "suggest"], Command::AgentsKnowledgeSuggest),
    refused("agents", &["knowledge", "draft"], CHECKOUT),
    refused("agents", &["knowledge", "size-review"], CHECKOUT),
    refused("agents", &["reviews"], CONTROL_JOB),
    local("agents", &["auto", "list"]),
    refused("agents", &["auto", "run"], CONTROL_JOB),
    refused("agents", &["auto", "digest"], CONTROL_JOB),
    local("agents", &["track-record"]),
    refused("agents", &["review", "run"], CONTROL_JOB),
    local("agents", &["review", "list"]),
    fwd("agents", &["review", "decide"], Command::AgentsReviewDecide),
    refused("agents", &["trust", "knowledge"], OWN_FILE),
    refused("agents", &["trust", "registry"], OWN_FILE),
    refused("agents", &["trust", "reviewer"], OWN_FILE),
    local("agents", &["trust", "list"]),
    fwd("events", &["emit"], Command::EventsEmit),
    // Fix round of S6 (N3 b): the learner's sweep of this machine's own
    // transcripts runs on every node (`nucleus skill-learner-machine`); its
    // filings go to the primary (`file`). The nightly run of the primary stays a control job.
    fwd("skill-gap-learner", &["file"], Command::LearnerFile),
    local("skill-gap-learner", &["backlog"]),
    refused("skill-gap-learner", &["learn"], CONTROL_JOB),
    refused("skill-gap-learner", &["sweep"], CONTROL_JOB),
    refused("skill-gap-learner", &["backfill"], CONTROL_JOB),
    refused("skill-gap-learner", &["promote"], CONTROL_JOB),
    refused("skill-gap-learner", &["forget"], "changes the primary's review record; run it on the primary"),
    local("events", &["list"]),
    refused("services", &["check"], CONTROL_JOB),
    local("services", &["show"]),
    // The join with C6: the table of models (`memory/models.db`, shared).
    local("models", &["show"]),
    local("models", &["fallback"]),
    refused("models", &["check"], CONTROL_JOB),
    local("models", &["record"]),
    local("models", &["due"]),
    local("models", &["recommendation", "show"]),
    fwd("models", &["recommendation", "dismiss"], Command::ModelsRecommendationDismiss),
];

/// The families of [`TABLE`], each with the shared database its reading
/// subcommands show (named in the replica line).
pub const FAMILIES: &[(&str, &str)] = &[
    ("needs-me", "attention.db"),
    ("reminders", "reminders.db"),
    ("tasks", "tasks.db"),
    ("work", "work.db"),
    ("intake", "intake.db"),
    ("skills", "skill_learner.db"),
    ("agents", "skill_learner.db"),
    ("events", "work.db"),
    ("services", "services.db"),
    ("models", "models.db"),
];

pub fn is_family(name: &str) -> bool {
    FAMILIES.iter().any(|(f, _)| *f == name)
}

/// The entry of `family` at `path`.
pub fn entry(family: &str, path: &[String]) -> Option<&'static Entry> {
    TABLE.iter().find(|e| e.family == family && e.path.len() == path.len() && e.path.iter().zip(path).all(|(a, b)| a == b))
}

impl Command {
    /// Its entry in [`TABLE`].
    pub fn entry(self) -> &'static Entry {
        TABLE.iter().find(|e| e.class == Class::Forward(self)).expect("every command is in the table")
    }

    /// The arguments whose value `-` reads standard input.
    fn stdin_args(self) -> &'static [&'static str] {
        match self {
            Command::TasksStart => &["brief"],
            Command::WorkStart => &["goal"],
            Command::WorkReply => &["text"],
            Command::IntakeWords => &["words"],
            Command::SkillsSuggest => &["file", "edits"],
            Command::SkillsEdit | Command::AgentsKnowledgeEdit | Command::AgentsKnowledgeSuggest => &["file"],
            Command::EventsEmit => &["body"],
            Command::LearnerFile => &["filing"],
            _ => &[],
        }
    }

    /// Arguments that name a file of the calling machine unless they are `-`.
    fn file_args(self) -> &'static [&'static str] {
        match self {
            Command::SkillsSuggest => &["file", "edits"],
            Command::SkillsEdit | Command::AgentsKnowledgeEdit | Command::AgentsKnowledgeSuggest => &["file"],
            _ => &[],
        }
    }

    /// The command line words of this command on the primary: the family,
    /// the path, then the request's argument words.
    pub fn argv(self, args: &[String]) -> Vec<String> {
        let e = self.entry();
        std::iter::once(e.family.to_string()).chain(e.path.iter().map(|s| s.to_string())).chain(args.iter().cloned()).collect()
    }
}

// ── parsing with the command's own parser ───────────────────────────────

/// Every subcommand path of a family's parser: a command without
/// subcommands, or one whose subcommand is optional (`intake --words`).
pub fn leaves(tree: &clap::Command) -> Vec<Vec<String>> {
    fn walk(c: &clap::Command, path: &mut Vec<String>, out: &mut Vec<Vec<String>>) {
        let subs: Vec<&clap::Command> = c.get_subcommands().filter(|s| s.get_name() != "help").collect();
        if subs.is_empty() || !c.is_subcommand_required_set() {
            out.push(path.clone());
        }
        for s in subs {
            path.push(s.get_name().to_string());
            walk(s, path, out);
            path.pop();
        }
    }
    let mut out = Vec::new();
    let mut tree = tree.clone();
    tree.build();
    walk(&tree, &mut Vec::new(), &mut out);
    out
}

/// A command line parsed by its family's own parser.
pub struct Parsed {
    pub path: Vec<String>,
    /// The argument words after the path; `None` when an option comes
    /// before a subcommand name.
    pub rest: Option<Vec<String>>,
    levels: Vec<clap::ArgMatches>,
}

/// Parse `family args…` with `tree` (the family's clap command).
pub fn parse(tree: clap::Command, family: &str, args: &[String]) -> std::result::Result<Parsed, clap::Error> {
    let m = tree.try_get_matches_from(std::iter::once(family.to_string()).chain(args.iter().cloned()))?;
    let mut levels = vec![m.clone()];
    let mut path = Vec::new();
    let mut cur = m;
    while let Some((name, sub)) = cur.subcommand() {
        path.push(name.to_string());
        let sub = sub.clone();
        levels.push(sub.clone());
        cur = sub;
    }
    // The words after the subcommand names, which must come first (an
    // option before a subcommand is a global option of this machine).
    let n = path.len();
    let rest = (args.len() >= n && args[..n] == path[..]).then(|| args[n..].to_vec());
    Ok(Parsed { path, rest, levels })
}

impl Parsed {
    /// The raw values of argument `id` at any level.
    fn raw(&self, id: &str) -> Option<Vec<String>> {
        self.levels.iter().rev().find_map(|m| {
            m.try_get_raw(id).ok().flatten().map(|v| v.map(|o| o.to_string_lossy().into_owned()).collect())
        })
    }
}

/// The stated roles that never forward (fix round of S4b, F7): no WhatsApp
/// chat session runs on a worker, and a session Nucleus starts on a worker
/// is a task the primary placed there (or another Nucleus session), which by
/// Rule 13 may not start, cancel or send: it forwards nothing. The
/// operator's own sessions (not sandboxed by Nucleus, his terminal) and
/// detached processes (the node's jobs) forward.
pub fn not_forwarded_role(role: &StatedRole) -> Option<&'static str> {
    match role {
        StatedRole::Chat { .. } | StatedRole::UnscopedChat => Some("a WhatsApp chat session does not run on a worker; its commands are not forwarded"),
        StatedRole::Worker { .. } | StatedRole::Session { .. } => {
            Some("a session Nucleus started on a worker is a task placed by the primary; it may not start, cancel or send (Rule 13), so it forwards nothing")
        }
        StatedRole::Operator | StatedRole::Detached => None,
    }
}

/// The signer broker's check of a forward request (review L1): the stated
/// caller must be what the requesting process's tree shows (the operator's
/// terminal, his own session, or a detached process); a Nucleus session or
/// a tree that cannot be read signs nothing.
pub fn statement_matches_origin(origin: &crate::proc_tree::Origin, stated: &ForwardedCaller) -> std::result::Result<(), String> {
    use crate::proc_tree::Origin;
    let ok = match origin {
        Origin::Terminal => stated.role == StatedRole::Operator && !stated.in_session,
        Origin::OperatorSession { .. } => stated.role == StatedRole::Operator && stated.in_session,
        Origin::Detached => stated.role == StatedRole::Detached,
        Origin::Nucleus(_) | Origin::Unknown(_) => false,
    };
    if ok {
        Ok(())
    } else {
        Err(format!("the stated caller {:?} (in a session: {}) is not what the requesting process's tree shows", stated.role, stated.in_session))
    }
}

/// A verified caller may state stricter session or hop limits. It cannot
/// conceal a session, omit a hop the inspector observed, or change its role.
#[cfg(any(target_os = "macos", target_os = "linux", test))]
pub(crate) fn statement_matches_caller(observed: Option<&ForwardedCaller>, stated: &ForwardedCaller) -> std::result::Result<(), String> {
    if observed.is_some_and(|caller| {
        not_forwarded_role(&caller.role).is_none()
            && stated.role == caller.role
            && (stated.in_session || !caller.in_session)
            && stated.inbound_hop >= caller.inbound_hop
            && stated.agent == caller.agent
    }) {
        Ok(())
    } else {
        Err(format!("the stated caller {:?} (in a session: {}) is not supported by the requesting process's caller evidence", stated.role, stated.in_session))
    }
}

/// Check a forwarded command's arguments and caller, on the worker and
/// again on the primary. `Ok(true)` when standard input carries data.
pub fn check(cmd: Command, p: &Parsed, caller: &ForwardedCaller) -> std::result::Result<bool, String> {
    let e = cmd.entry();
    if p.path.iter().map(String::as_str).ne(e.path.iter().copied()) {
        return Err(format!("the request is not `{}`", cmd.argv(&[]).join(" ")));
    }
    if p.rest.is_none() {
        return Err("an option before the subcommand is not forwarded; give the options after it".into());
    }
    if let Some(why) = not_forwarded_role(&caller.role) {
        return Err(why.into());
    }
    if p.raw("workspace_root").is_some() || (e.family == "needs-me" && p.raw("workspace").is_some()) {
        return Err("--workspace-root names a folder of this machine; a forwarded command runs in the primary's workspace".into());
    }
    if p.raw("brief_file").is_some() {
        return Err("--brief-file names a file of this machine; give the brief on standard input with `--brief -`".into());
    }
    for id in cmd.file_args() {
        if let Some(v) = p.raw(id) {
            if v.iter().any(|x| x != "-") {
                return Err(format!("--{id} names a file of this machine; give it on standard input with `--{id} -`"));
            }
        }
    }
    // A command a session sets waits for an ADR-040 approval, which belongs
    // to the session's own machine: only the operator's terminal sets one
    // from a worker (it records at once, as on the primary).
    let sets_command = match cmd {
        Command::RemindersSetCondition | Command::RemindersSetFallback => true,
        Command::RemindersAdd => p.raw("condition").is_some() || p.raw("fallback_cmd").is_some(),
        _ => false,
    };
    // Fix round of S6 (N3 b): a learner filing comes only from the learner
    // job of a worker (a detached process), never from a session or a
    // person's command.
    if cmd == Command::LearnerFile && caller.role != StatedRole::Detached {
        return Err("a learner filing comes only from the learner job".into());
    }
    let human_terminal = caller.role == StatedRole::Operator && !caller.in_session && caller.inbound_hop == 0;
    if sets_command && !human_terminal {
        return Err(
            "a condition or fallback command set by a session waits for an approval on the session's own machine; from a worker only the operator's terminal sets one"
                .into(),
        );
    }
    let dashes = cmd.stdin_args().iter().filter(|id| p.raw(id).is_some_and(|v| v.iter().any(|x| x == "-"))).count();
    if dashes > 1 {
        return Err("only one argument may read standard input".into());
    }
    Ok(dashes == 1 || matches!(cmd, Command::AttentionAdd | Command::AttentionEdit | Command::AttentionImport |
        Command::AttentionSeriesAdd | Command::AttentionSeriesEdit))
}

// ── the wire ─────────────────────────────────────────────────────────────

/// The signed body of a forwarded command.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Request {
    /// 32 lowercase hex characters, random per command.
    pub id: String,
    pub command: Command,
    /// The argument words after the subcommand (never a command line).
    pub args: Vec<String>,
    /// Standard input, when an argument is `-`.
    pub stdin: Option<String>,
    pub caller: ForwardedCaller,
    /// The highest term the worker has seen.
    pub term: u64,
}

/// What the command did on the primary.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Outcome {
    pub code: i32,
    pub stdout: String,
    pub stderr: String,
    /// The output was cut at [`MAX_OUTPUT_BYTES`].
    pub cut: bool,
}

/// The primary's answer.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Answer {
    pub outcome: Outcome,
    /// The id was seen before: this is the stored outcome.
    pub repeated: bool,
    /// The node that ran it.
    pub primary: String,
}

/// The caller statement a forwarded command's process starts with
/// ([`crate::proc_tree::ENV_FORWARDED`]): the request id and a one-time
/// token whose hash the primary stored with the running request, and the
/// stated caller with its node set to the authenticated sender.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RunStatement {
    pub id: String,
    pub token: String,
    pub caller: ForwardedCaller,
}

/// The job given on standard input to [`RUN_COMMAND`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Job {
    pub command: Command,
    pub args: Vec<String>,
    pub stdin: Option<String>,
    pub limit_ms: u64,
}

pub fn valid_id(id: &str) -> bool {
    id.len() == 32 && id.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

fn sha256_hex(b: &[u8]) -> String {
    Sha256::digest(b).iter().map(|x| format!("{x:02x}")).collect()
}

/// Bounds of a request: id, argument count and sizes, no NUL, stdin size.
pub fn bounded(r: &Request) -> std::result::Result<(), String> {
    if !valid_id(&r.id) {
        return Err("the request id is not 32 lowercase hex characters".into());
    }
    if r.args.len() > MAX_ARGS || r.args.iter().any(|a| a.len() > MAX_ARG_BYTES || a.contains('\0')) {
        return Err(format!("at most {MAX_ARGS} arguments of at most {MAX_ARG_BYTES} bytes, without NUL"));
    }
    if r.stdin.as_ref().is_some_and(|s| s.len() > MAX_STDIN_BYTES || s.contains('\0')) {
        return Err(format!("standard input is at most {MAX_STDIN_BYTES} bytes, without NUL"));
    }
    Ok(())
}

/// The refusal text of a node that is not the primary: `not-primary
/// primary=<name>|- : <why>`; the worker reads the name to retry once.
pub fn not_primary_text(primary: Option<&str>, why: &str) -> String {
    format!("{NOT_PRIMARY} primary={} : {why}", primary.unwrap_or("-"))
}

/// The primary named in a [`not_primary_text`]: `Some(None)` names nobody.
pub fn parse_not_primary(msg: &str) -> Option<Option<String>> {
    let rest = msg.strip_prefix(NOT_PRIMARY)?.strip_prefix(" primary=")?;
    let name = rest.split(' ').next()?;
    Some((name != "-" && super::clone::valid_peer(name)).then(|| name.to_string()))
}

// ── the record of a forwarded request, with its effect ──────────────────
//
// Fix round of S4b (F1, F6). The request id is written in the same shared
// database and the same transaction as the command's effect: a forwarded
// command's process carries `NUCLEUS_FORWARD_ID`, and every writable
// connection it opens to a shared database (`crate::db`) gets temporary
// triggers on every table of that database that insert the id into
// [`REQUEST_TABLE`] in the transaction of each write. So the id exists
// exactly where the effect exists: on the primary that ran it, and on
// every node after the clone; a request that never wrote leaves no record.
// After the command ends, the daemon stores its outcome on those rows.

/// The table of forwarded request ids in each shared database (created by
/// the first forwarded write to that database; package S10's rule: two rows
/// with the same id are one request, keep one).
pub const REQUEST_TABLE: &str = "swarm_forwarded_requests";
/// A forwarded command's request id, in its process's environment.
pub const ENV_FORWARD_ID: &str = "NUCLEUS_FORWARD_ID";
/// The forwarded command's name ([`Command`]'s serialized form).
pub const ENV_FORWARD_COMMAND: &str = "NUCLEUS_FORWARD_COMMAND";

fn read_forward_env() -> Option<(String, String)> {
    let id = std::env::var(ENV_FORWARD_ID).ok().filter(|i| valid_id(i))?;
    let cmd = std::env::var(ENV_FORWARD_COMMAND).ok().filter(|c| !c.is_empty() && c.chars().all(|x| x.is_ascii_lowercase() || x == '-'))?;
    Some((id, cmd))
}

static FORWARDED: std::sync::OnceLock<Option<(String, String)>> = std::sync::OnceLock::new();

/// Fix round of S6 (L3): at the start of the binary, before any thread or
/// child process: keep this process's forwarded request id and remove both
/// variables from its environment, so no process it starts (the task
/// worker of a forwarded `tasks start`, a session) records the id with its
/// own writes.
pub fn take_forward_env() {
    let _ = FORWARDED.set(read_forward_env());
    std::env::remove_var(ENV_FORWARD_ID);
    std::env::remove_var(ENV_FORWARD_COMMAND);
}

#[cfg(test)]
static TEST_FORWARDED: std::sync::Mutex<Vec<(PathBuf, String, String)>> = std::sync::Mutex::new(Vec::new());

/// Tests: the forwarded request id of the databases under `root`.
#[cfg(test)]
pub fn set_forwarded_for_test(root: &Path, id: &str, command: &str) {
    TEST_FORWARDED.lock().unwrap().push((root.to_path_buf(), id.into(), command.into()));
}

/// The forwarded request id of this process, when it is a forwarded
/// command's process (`crate::db` asks it at each write connection of a
/// database under `root`).
pub fn forwarded_id(root: &Path) -> Option<(String, String)> {
    #[cfg(test)]
    if let Some((_, i, c)) = TEST_FORWARDED.lock().unwrap().iter().find(|(r, _, _)| r == root) {
        return Some((i.clone(), c.clone()));
    }
    let _ = root;
    FORWARDED.get_or_init(read_forward_env).clone()
}

/// On a writable connection of a forwarded command's process: create the
/// request table and a temporary trigger per table and operation that
/// records the id with the write.
pub async fn record_writes(conn: &mut sqlx::SqliteConnection, id: &str, command: &str) -> sqlx::Result<()> {
    // A trigger whose table was dropped since is removed first.
    let orphans: Vec<String> = sqlx::query_scalar(
        "SELECT name FROM temp.sqlite_master WHERE type = 'trigger' AND name LIKE 'swarm_fwd_%' AND tbl_name NOT IN (SELECT name FROM main.sqlite_master WHERE type = 'table')",
    )
    .fetch_all(&mut *conn)
    .await?;
    for t in orphans {
        sqlx::query(&format!("DROP TRIGGER IF EXISTS temp.\"{t}\"")).execute(&mut *conn).await?;
    }
    sqlx::query(&format!(
        "CREATE TABLE IF NOT EXISTS main.{REQUEST_TABLE} (id TEXT PRIMARY KEY, command TEXT NOT NULL, at_wall INTEGER NOT NULL, outcome TEXT)"
    ))
    .execute(&mut *conn)
    .await?;
    let tables: Vec<String> = sqlx::query_scalar(
        "SELECT name FROM main.sqlite_master WHERE type = 'table' AND name NOT LIKE 'sqlite_%' AND name <> ?1 AND name <> ?2 AND name <> ?3 AND name <> ?4 AND sql NOT LIKE 'CREATE VIRTUAL%'",
    )
    .bind(REQUEST_TABLE)
    .bind(super::rules::ORIGINS_TABLE)
    .bind(super::rules::ALIASES_TABLE)
    .bind(super::agent::DECISIONS_TABLE)
    .fetch_all(&mut *conn)
    .await?;
    let now = chrono::Utc::now().timestamp_millis();
    for t in tables {
        if !t.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') {
            continue;
        }
        for op in ["INSERT", "UPDATE", "DELETE"] {
            sqlx::query(&format!(
                "CREATE TEMP TRIGGER IF NOT EXISTS swarm_fwd_{t}_{op} AFTER {op} ON main.\"{t}\" BEGIN \
                 INSERT OR IGNORE INTO {REQUEST_TABLE} (id, command, at_wall) VALUES ('{id}', '{command}', {now}); END",
                op = op.to_lowercase()
            ))
            .execute(&mut *conn)
            .await?;
        }
    }
    Ok(())
}

static MIGRATING: std::sync::Mutex<Vec<PathBuf>> = std::sync::Mutex::new(Vec::new());

/// While the value lives, the database at `path` migrates in this process
/// (`crate::migrate::migrate_steps`).
pub struct Migrating(PathBuf);

impl Drop for Migrating {
    fn drop(&mut self) {
        let mut m = MIGRATING.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(i) = m.iter().position(|p| *p == self.0) {
            m.remove(i);
        }
    }
}

/// Mark the database at `path` as migrating in this process.
pub fn migrating(path: &Path) -> Migrating {
    MIGRATING.lock().unwrap_or_else(|e| e.into_inner()).push(path.to_path_buf());
    Migrating(path.to_path_buf())
}

/// Whether the database at `path` migrates in this process now.
pub fn is_migrating(path: &Path) -> bool {
    MIGRATING.lock().unwrap_or_else(|e| e.into_inner()).iter().any(|p| p == path)
}

/// Drop every request-id trigger on this connection (during a migration;
/// `crate::migrate`, `crate::db`).
pub async fn drop_record_triggers(conn: &mut sqlx::SqliteConnection) -> sqlx::Result<()> {
    let names: Vec<String> = sqlx::query_scalar("SELECT name FROM temp.sqlite_master WHERE type = 'trigger' AND name LIKE 'swarm_fwd_%'").fetch_all(&mut *conn).await?;
    for t in names {
        sqlx::query(&format!("DROP TRIGGER IF EXISTS temp.\"{t}\"")).execute(&mut *conn).await?;
    }
    Ok(())
}

/// Where request `id` is recorded on this node: the command and the outcome
/// (None while none was stored) from the first shared database that has it.
pub async fn recorded(ws: &Path, id: &str) -> Option<(String, Option<Outcome>)> {
    for db in super::shared::shared_names() {
        let path = ws.join("memory").join(db);
        if !path.exists() {
            continue;
        }
        let Ok(pool) = crate::db::open_read_only(&path).await else { continue };
        let row: Option<(String, Option<String>)> = sqlx::query_as(&format!("SELECT command, outcome FROM {REQUEST_TABLE} WHERE id = ?1"))
            .bind(id)
            .fetch_optional(&pool)
            .await
            .ok()
            .flatten();
        pool.close().await;
        if let Some((command, outcome)) = row {
            return Some((command, outcome.and_then(|o| serde_json::from_str(&o).ok())));
        }
    }
    None
}

/// Package S10: apply a returning node's row of [`REQUEST_TABLE`] (rule
/// "two rows with the same request id are one request: keep one").
pub async fn apply_request_row(ws: &Path, rec: &super::changes::ChangeRecord, rule: super::rules::Rule) -> std::result::Result<super::changes::Applied, String> {
    let path = ws.join("memory").join(&rec.db);
    let pool = crate::db::open(&path).await.map_err(|e| format!("{e:#}"))?;
    {
        let mut c = pool.acquire().await.map_err(|e| format!("{e}"))?;
        sqlx::query(&format!("CREATE TABLE IF NOT EXISTS {REQUEST_TABLE} (id TEXT PRIMARY KEY, command TEXT NOT NULL, at_wall INTEGER NOT NULL, outcome TEXT)"))
            .execute(&mut *c)
            .await
            .map_err(|e| format!("{e}"))?;
    }
    let r = super::changes::apply_with(&pool, rec, rule, &|row| match row.get("id").and_then(|v| v.as_str()) {
        Some(id) if valid_id(id) => Ok(()),
        _ => Err("a request row names no request id".into()),
    })
    .await;
    pool.close().await;
    r
}

/// Store the outcome on every row of request `id` (each shared database its
/// command wrote), and remove rows older than `keep`.
async fn store_outcome(ws: &Path, id: &str, o: &Outcome, keep: Duration) {
    let text = serde_json::to_string(o).unwrap_or_default();
    let before = chrono::Utc::now().timestamp_millis() - keep.as_millis() as i64;
    for db in super::shared::shared_names() {
        let path = ws.join("memory").join(db);
        if !path.exists() {
            continue;
        }
        let Ok(pool) = crate::db::open(&path).await else { continue };
        let has: bool = sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM sqlite_master WHERE type = 'table' AND name = ?1")
            .bind(REQUEST_TABLE)
            .fetch_one(&pool)
            .await
            .map(|n| n > 0)
            .unwrap_or(false);
        if has {
            let _ = sqlx::query(&format!("UPDATE {REQUEST_TABLE} SET outcome = ?2 WHERE id = ?1")).bind(id).bind(&text).execute(&pool).await;
            let _ = sqlx::query(&format!("DELETE FROM {REQUEST_TABLE} WHERE at_wall < ?1")).bind(before).execute(&pool).await;
        }
        pool.close().await;
    }
}

/// The outcome answered for a request whose effect is recorded but whose
/// output was not kept (the daemon stopped between the effect and the
/// outcome).
pub fn effect_only_outcome() -> Outcome {
    Outcome {
        code: 0,
        stdout: String::new(),
        stderr: "nucleus: the primary ran this request earlier (its effect is recorded); its output was not kept\n".into(),
        cut: false,
    }
}

// ── the running request's token (memory/swarm.db, per machine) ──────────

/// Record the token of a request that starts running, bound to its stated
/// caller (review L2): the caller check of the forwarded process accepts
/// the statement only while this row exists, with this token and caller,
/// and for at most the act's limit plus a minute.
async fn begin_token(ws: &Path, r: &Request, from: &str, token: &str) -> Result<()> {
    let pool = super::store::open(ws).await?;
    let now = chrono::Utc::now().timestamp_millis();
    sqlx::query("DELETE FROM forwarded WHERE at_wall < ?1").bind(now - 3_600_000).execute(&pool).await?;
    sqlx::query(
        "INSERT INTO forwarded (id, node, request_sha256, token_sha256, state, outcome, at_wall)
         VALUES (?1, ?2, ?3, ?4, 'running', NULL, ?5)
         ON CONFLICT(id) DO UPDATE SET node = excluded.node, request_sha256 = excluded.request_sha256,
            token_sha256 = excluded.token_sha256, state = 'running', at_wall = excluded.at_wall",
    )
    .bind(&r.id)
    .bind(from)
    .bind(caller_hash(&r.caller))
    .bind(sha256_hex(token.as_bytes()))
    .bind(now)
    .execute(&pool)
    .await?;
    pool.close().await;
    Ok(())
}

async fn end_token(ws: &Path, id: &str) {
    if let Ok(pool) = super::store::open(ws).await {
        let _ = sqlx::query("DELETE FROM forwarded WHERE id = ?1").bind(id).execute(&pool).await;
        pool.close().await;
    }
}

fn caller_hash(c: &ForwardedCaller) -> String {
    sha256_hex(&serde_json::to_vec(c).unwrap_or_default())
}

/// Whether `token` is the token of request `id` while it runs, for exactly
/// this stated caller (the caller check of a forwarded command's process,
/// [`crate::caller`]).
pub async fn token_ok(ws: &Path, id: &str, token: &str, caller: &ForwardedCaller) -> bool {
    let path = ws.join(super::store::DB_PATH);
    if !valid_id(id) || !path.exists() {
        return false;
    }
    let Ok(pool) = crate::db::open_read_only(&path).await else { return false };
    let since = chrono::Utc::now().timestamp_millis() - 3_600_000;
    let hit: Option<i64> =
        sqlx::query_scalar("SELECT 1 FROM forwarded WHERE id = ?1 AND token_sha256 = ?2 AND request_sha256 = ?3 AND state = 'running' AND at_wall >= ?4")
            .bind(id)
            .bind(sha256_hex(token.as_bytes()))
            .bind(caller_hash(caller))
            .bind(since)
            .fetch_optional(&pool)
            .await
            .ok()
            .flatten();
    pool.close().await;
    hit.is_some()
}

/// Request ids running in this daemon process (a resend while the first
/// run lasts answers "in-progress"; nothing about it is stored).
fn running() -> &'static std::sync::Mutex<std::collections::HashSet<(PathBuf, String)>> {
    static R: std::sync::OnceLock<std::sync::Mutex<std::collections::HashSet<(PathBuf, String)>>> = std::sync::OnceLock::new();
    R.get_or_init(|| std::sync::Mutex::new(std::collections::HashSet::new()))
}

// ── the primary ──────────────────────────────────────────────────────────

/// Runs one forwarded command on the primary.
#[async_trait::async_trait]
pub trait Runner: Send + Sync {
    async fn run(&self, ws: &Path, job: &Job, statement: &RunStatement) -> Result<Outcome>;
}

/// The daemon's runner: `<exe> swarm-forwarded` in the workspace, with the
/// statement in its start environment and the job on standard input.
pub struct ProcessRunner {
    pub exe: PathBuf,
}

#[async_trait::async_trait]
impl Runner for ProcessRunner {
    async fn run(&self, ws: &Path, job: &Job, statement: &RunStatement) -> Result<Outcome> {
        use tokio::io::AsyncWriteExt;
        let mut cmd = tokio::process::Command::new(&self.exe);
        cmd.arg(RUN_COMMAND).current_dir(ws);
        for v in crate::proc_tree::SESSION_VARS {
            cmd.env_remove(v);
        }
        // Its own process group: at the limit the group (the runner and the
        // command it started) is killed (review F6).
        cmd.env(crate::proc_tree::ENV_SESSION, crate::proc_tree::SESSION_FORWARDED)
            .env(crate::proc_tree::ENV_FORWARDED, serde_json::to_string(statement)?)
            .env("NUCLEUS_WORKSPACE_ROOT", ws)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .process_group(0)
            .kill_on_drop(true);
        let mut child = cmd.spawn().with_context(|| format!("starting {}", self.exe.display()))?;
        let group = child.id().map(|p| p as i32);
        let mut stdin = child.stdin.take().context("the job's standard input")?;
        stdin.write_all(&serde_json::to_vec(job)?).await?;
        drop(stdin);
        // The job ends its command at its own limit; this one covers a job
        // that does not.
        let limit = Duration::from_millis(job.limit_ms) + Duration::from_secs(10);
        let out = match tokio::time::timeout(limit, child.wait_with_output()).await {
            Ok(o) => o?,
            Err(_) => {
                if let Some(g) = group {
                    // SAFETY: killpg with the group id of the child we started.
                    unsafe {
                        libc::killpg(g, libc::SIGKILL);
                    }
                }
                bail!("the forwarded command did not end within {} s and was stopped; it may have had its effect", limit.as_secs());
            }
        };
        if !out.status.success() {
            bail!("the forwarded command's runner failed: {}", String::from_utf8_lossy(&out.stderr).chars().take(2000).collect::<String>());
        }
        serde_json::from_slice(&out.stdout).context("the forwarded command's runner answered no outcome")
    }
}

/// What the route answers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Served {
    Ok(Answer),
    /// 409: this node is not the primary now ([`not_primary_text`]).
    NotPrimary { primary: Option<String>, why: String },
    /// 409: the id is recorded as running.
    InProgress,
    /// 403: refused with the reason.
    Refused(String),
}

impl Served {
    pub fn status_text(&self) -> (u16, String) {
        match self {
            Served::Ok(_) => (200, String::new()),
            Served::NotPrimary { primary, why } => (409, not_primary_text(primary.as_deref(), why)),
            Served::InProgress => (409, format!("{IN_PROGRESS}: this request runs on the primary now; it is not run twice")),
            Served::Refused(why) => (403, why.clone()),
        }
    }
}

/// The primary's half of the route: `from` is the authenticated sender.
/// Refuses unless this node may write the shared databases (S4's rule) and
/// has a permit for the command's time limit; then runs the request once.
pub async fn serve(ws: &Path, from: &str, r: Request, runner: std::sync::Arc<dyn Runner>) -> Served {
    let local = match super::role::Local::load(ws) {
        Ok(l) => l,
        Err(e) => return Served::Refused(format!("the [swarm] settings cannot be read: {e:#}")),
    };
    if !local.cfg.enabled {
        return Served::Refused("swarm-off: [swarm] enabled = false on this node; nothing is forwarded".into());
    }
    if let Err(why) = bounded(&r) {
        return Served::Refused(why);
    }
    if r.caller.node != from {
        return Served::Refused(format!("the request states node {} but comes from {from}", r.caller.node));
    }
    if let Some(why) = not_forwarded_role(&r.caller.role) {
        return Served::Refused(why.into());
    }
    let Ok(timing) = local.cfg.timing() else { return Served::Refused("the [swarm] timing cannot be read".into()) };
    if let Err(n) = super::role::shared_writes_with(ws, &local) {
        return Served::NotPrimary { primary: n.primary, why: n.why };
    }
    let highest = super::role::load(ws).ok().flatten().map(|a| a.highest_term).unwrap_or(0);
    if r.term > highest {
        return Served::NotPrimary { primary: None, why: format!("the worker has seen term {}, newer than this node's {highest}", r.term) };
    }
    let action = super::gate::Action { kind: super::gate::ActionKind::ForwardedCommand, max: timing.act_max };
    if let Err(refusal) = {
        #[cfg(test)]
        let permit = super::gate::permit_with(ws, &local, &swarm_proto::clock::SystemClock, &action);
        #[cfg(not(test))]
        let permit = super::gate::permit_for(&action);
        permit
    } {
        return Served::NotPrimary { primary: None, why: format!("this node has no permit: {}", refusal.text()) };
    }
    let key = (ws.to_path_buf(), r.id.clone());
    // A resend while the first run lasts (review L7).
    if running().lock().unwrap_or_else(|e| e.into_inner()).contains(&key) {
        return Served::InProgress;
    }
    // The record beside the effect (review F1): a request whose effect is
    // recorded on this node is answered from it, whoever ran it.
    if let Some((command, outcome)) = recorded(ws, &r.id).await {
        let want = serde_json::to_value(r.command).ok().and_then(|v| v.as_str().map(String::from)).unwrap_or_default();
        if command != want {
            return Served::Refused("the request id is recorded for another request".into());
        }
        return Served::Ok(Answer { outcome: outcome.unwrap_or_else(effect_only_outcome), repeated: true, primary: local.node });
    }
    if !running().lock().unwrap_or_else(|e| e.into_inner()).insert(key.clone()) {
        return Served::InProgress;
    }
    let token = match crate::approvals::random_hex(16) {
        Ok(t) => t,
        Err(e) => {
            running().lock().unwrap_or_else(|e| e.into_inner()).remove(&key);
            return Served::Refused(format!("{e:#}"));
        }
    };
    if let Err(e) = begin_token(ws, &r, from, &token).await {
        running().lock().unwrap_or_else(|e| e.into_inner()).remove(&key);
        return Served::Refused(format!("the request's token cannot be recorded: {e:#}"));
    }
    let job = Job { command: r.command, args: r.args.clone(), stdin: r.stdin.clone(), limit_ms: timing.act_max.as_millis() as u64 };
    let statement = RunStatement { id: r.id.clone(), token, caller: r.caller.clone() };
    // The run does not depend on the connection (review F6): it runs in its
    // own task, which stores the outcome on the request's rows and ends the
    // token whether or not the caller still waits.
    let (ws2, id, keep) = (ws.to_path_buf(), r.id.clone(), timing.forward_keep);
    let task = tokio::spawn(async move {
        let outcome = match runner.run(&ws2, &job, &statement).await {
            Ok(o) => o,
            Err(e) => Outcome {
                code: 70,
                stdout: String::new(),
                stderr: format!("nucleus: {e:#}\nnucleus: the command may have had its effect; check with the family's list command before running it again\n"),
                cut: false,
            },
        };
        store_outcome(&ws2, &id, &outcome, keep).await;
        end_token(&ws2, &id).await;
        running().lock().unwrap_or_else(|e| e.into_inner()).remove(&key);
        outcome
    });
    match task.await {
        Ok(outcome) => Served::Ok(Answer { outcome, repeated: false, primary: local.node }),
        Err(e) => Served::Refused(format!("the forwarded run ended without an outcome: {e}")),
    }
}

/// Text of at most [`MAX_OUTPUT_BYTES`], cut at a character boundary.
fn bounded_text(b: &[u8]) -> (String, bool) {
    let s = String::from_utf8_lossy(b);
    if s.len() <= MAX_OUTPUT_BYTES {
        return (s.into_owned(), false);
    }
    let mut end = MAX_OUTPUT_BYTES;
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    (format!("{}\n{CUT_NOTE}\n", &s[..end]), true)
}

/// [`RUN_COMMAND`]: read the job, check it with the family's own parser and
/// the caller statement, run `<exe> <family> <path…> <args…>` (an argument
/// list, no shell) with the data on its standard input, and print the
/// [`Outcome`] as JSON. `tree` gives each family's parser.
pub async fn run_job(ws: &Path, exe: &Path, tree: fn(&str) -> Option<clap::Command>) -> Result<()> {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let mut raw = Vec::new();
    tokio::io::stdin().take((MAX_STDIN_BYTES + MAX_ARGS * MAX_ARG_BYTES + 4096) as u64 * 2).read_to_end(&mut raw).await?;
    let job: Job = serde_json::from_slice(&raw).context("the job")?;
    let statement: RunStatement =
        serde_json::from_str(&std::env::var(crate::proc_tree::ENV_FORWARDED).context("the caller statement")?).context("the caller statement")?;
    let refuse = |why: String| Outcome { code: 2, stdout: String::new(), stderr: format!("nucleus: refused on the primary: {why}\n"), cut: false };
    let e = job.command.entry();
    let outcome = match tree(e.family).map(|t| parse(t, e.family, &job.command.argv(&job.args)[1..])) {
        None => refuse(format!("{} has no parser here", e.family)),
        Some(Err(err)) => refuse(err.to_string()),
        Some(Ok(p)) => match check(job.command, &p, &statement.caller) {
            Err(why) => refuse(why),
            Ok(wants_stdin) if wants_stdin != job.stdin.is_some() => refuse("standard input does not match the arguments".into()),
            Ok(_) => {
                let mut cmd = tokio::process::Command::new(exe);
                let command_name = serde_json::to_value(job.command).ok().and_then(|v| v.as_str().map(String::from)).unwrap_or_default();
                // The request id goes with the command's writes (review F1).
                cmd.args(job.command.argv(&job.args))
                    .env(ENV_FORWARD_ID, &statement.id)
                    .env(ENV_FORWARD_COMMAND, command_name)
                    .current_dir(ws)
                    .stdin(std::process::Stdio::piped())
                    .stdout(std::process::Stdio::piped())
                    .stderr(std::process::Stdio::piped())
                    .kill_on_drop(true);
                let mut child = cmd.spawn().context("starting the command")?;
                let mut si = child.stdin.take().context("standard input")?;
                if let Some(data) = &job.stdin {
                    si.write_all(data.as_bytes()).await?;
                }
                drop(si);
                match tokio::time::timeout(Duration::from_millis(job.limit_ms), child.wait_with_output()).await {
                    Ok(out) => {
                        let out = out?;
                        let (stdout, c1) = bounded_text(&out.stdout);
                        let (stderr, c2) = bounded_text(&out.stderr);
                        Outcome { code: out.status.code().unwrap_or(1), stdout, stderr, cut: c1 || c2 }
                    }
                    Err(_) => Outcome {
                        code: 124,
                        stdout: String::new(),
                        stderr: format!(
                            "nucleus: the command did not end within {} s on the primary and was stopped; it may have had its effect: check with the family's list command (for example `reminders list`, `tasks list`) before running it again\n",
                            job.limit_ms / 1000
                        ),
                        cut: false,
                    },
                }
            }
        },
    };
    let mut o = tokio::io::stdout();
    o.write_all(&serde_json::to_vec(&outcome)?).await?;
    o.flush().await?;
    Ok(())
}

// ── the worker ───────────────────────────────────────────────────────────

/// Why a command did not run on a worker (named errors).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ForwardError {
    /// The subcommand stays refused on a worker.
    Refused { command: String, why: String },
    /// The arguments or the caller cannot be forwarded.
    NotForwardable { command: String, why: String },
    /// The caller could not be decided.
    UnknownCaller(String),
    /// No usable stored answer names a primary.
    NoPrimary(String),
    /// The primary is not in `[nodes] peers`.
    NotAPeer(String),
    /// The primary did not answer.
    Unreachable { primary: String, why: String },
    /// F-I: the request never left this machine (the signer broker
    /// unreachable or refusing, a refused permit): the primary received
    /// nothing.
    NotSent { primary: String, why: String },
    /// The node asked (and the one it named) is not the primary.
    NotPrimary { asked: String, why: String },
    /// The request is recorded as running on the primary.
    InProgress(String),
    /// The primary refused the request.
    PrimaryRefused { primary: String, why: String },
    /// A forwarded command's own process is never forwarded again.
    Chained,
    /// Fix round of S6, N1: the answer to a send was lost and the node that
    /// received it no longer answers as primary (or not at all): the command
    /// may have run there. The request is never moved to another node.
    OutcomeUnknown { asked: String, id: String, list: &'static str, why: String },
}

impl std::fmt::Display for ForwardError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Refused { command, why } => write!(f, "forward-refused: `{command}` does not run on a worker: {why}"),
            Self::NotForwardable { command, why } => write!(f, "forward-refused: `{command}` cannot be forwarded to the primary: {why}"),
            Self::UnknownCaller(why) => write!(f, "forward-refused: the caller cannot be decided ({why})"),
            Self::NoPrimary(why) => write!(f, "forward-no-primary: no usable answer names a primary ({why}); the command did not run and nothing was queued"),
            Self::NotAPeer(p) => write!(f, "forward-no-primary: the primary {p} is not in [nodes] peers; the command did not run and nothing was queued"),
            Self::Unreachable { primary, why } => {
                write!(f, "forward-unreachable: the primary {primary} cannot be reached ({why}); the command did not run and nothing was queued")
            }
            Self::NotSent { primary, why } => write!(
                f,
                "forward-not-sent: the request to the primary {primary} was not sent ({why}); the command did not run and nothing was queued; it may be repeated"
            ),
            Self::NotPrimary { asked, why } => write!(f, "forward-not-primary: {asked} is not the primary ({why}); the command did not run"),
            Self::InProgress(p) => write!(f, "forward-in-progress: {p} runs this request or ended it without an outcome; it is not run again"),
            Self::PrimaryRefused { primary, why } => write!(f, "forward-refused: the primary {primary} refused the command: {why}"),
            Self::Chained => write!(f, "forward-refused: this node is not the primary and a forwarded command is not forwarded again"),
            Self::OutcomeUnknown { asked, id, list, why } => write!(
                f,
                "forward-outcome-unknown: the outcome of request {id} is unknown because the primary changed during the request: {asked} received it, its answer was lost, and it now answers {why}; the command may have run there. Look with `{list}` on the new primary before you run it again"
            ),
        }
    }
}

impl std::error::Error for ForwardError {}

/// What a command does at start on this node.
#[derive(Debug)]
pub enum Start {
    /// Runs here as usual.
    Run,
    /// Runs here on the replica; the line is printed on standard error.
    Replica(String),
    /// The attention replica has not arrived. There is no local ledger to read.
    AttentionUnavailable(String),
    /// Forward it.
    Forward(Box<Request>),
}

/// Decide at start. `tree` is the family's parser (`None`: not a family).
/// Runs on every node; with `[swarm]` off, or on the node that may write
/// the shared databases, every command runs as usual.
pub async fn decide(ws: &Path, family: &str, args: &[String], tree: Option<clap::Command>) -> std::result::Result<Start, ForwardError> {
    let Some(tree) = tree.filter(|_| is_family(family)) else { return Ok(Start::Run) };
    let primary = match super::role::shared_writes(ws) {
        Ok(()) => return Ok(Start::Run),
        Err(n) => n,
    };
    // Help, a wrong argument: the family's own parser prints it.
    let Ok(p) = parse(tree, family, args) else { return Ok(Start::Run) };
    let Some(e) = entry(family, &p.path) else {
        return Err(ForwardError::Refused { command: format!("{family} {}", p.path.join(" ")), why: "it is not in the list of commands on a worker".into() });
    };
    let name = || std::iter::once(family.to_string()).chain(p.path.iter().cloned()).collect::<Vec<_>>().join(" ");
    match e.class {
        Class::Local if family == "needs-me" => {
            let line = replica_line(ws, family, primary.primary.as_deref()).await;
            match ws.join(crate::attention::DB).try_exists() {
                Ok(false) => Ok(Start::AttentionUnavailable(format!("{line}; the local ledger is unavailable"))),
                _ => Ok(Start::Replica(line)),
            }
        }
        Class::Local => Ok(Start::Replica(replica_line(ws, family, primary.primary.as_deref()).await)),
        Class::Refused(why) => Err(ForwardError::Refused { command: name(), why: why.into() }),
        Class::Forward(cmd) => {
            if std::env::var(crate::proc_tree::ENV_SESSION).ok().as_deref() == Some(crate::proc_tree::SESSION_FORWARDED) {
                return Err(ForwardError::Chained);
            }
            let local = super::role::Local::load(ws).map_err(|e| ForwardError::NoPrimary(format!("{e:#}")))?;
            let caller = crate::caller::detect(ws).await.map_err(|e| ForwardError::UnknownCaller(format!("{e:#}")))?;
            let stated = ForwardedCaller::of(&caller, &local.node).ok_or_else(|| match &caller.role {
                crate::caller::Role::Unknown(why) => ForwardError::UnknownCaller(why.clone()),
                _ => ForwardError::UnknownCaller("unknown".into()),
            })?;
            let wants_stdin = check(cmd, &p, &stated).map_err(|why| ForwardError::NotForwardable { command: name(), why })?;
            let stdin = if wants_stdin { Some(read_stdin().map_err(|why| ForwardError::NotForwardable { command: name(), why })?) } else { None };
            let term = super::role::load(ws).ok().flatten().map(|a| a.highest_term).unwrap_or(0);
            let id = crate::approvals::random_hex(16).map_err(|e| ForwardError::NotForwardable { command: name(), why: format!("{e:#}") })?;
            let r = Request { id, command: cmd, args: p.rest.clone().unwrap_or_default(), stdin, caller: stated, term };
            bounded(&r).map_err(|why| ForwardError::NotForwardable { command: name(), why })?;
            Ok(Start::Forward(Box::new(r)))
        }
    }
}

fn read_stdin() -> std::result::Result<String, String> {
    use std::io::Read;
    let mut buf = Vec::new();
    std::io::stdin().take(MAX_STDIN_BYTES as u64 + 1).read_to_end(&mut buf).map_err(|e| format!("reading standard input: {e}"))?;
    if buf.len() > MAX_STDIN_BYTES {
        return Err(format!("standard input is larger than {MAX_STDIN_BYTES} bytes"));
    }
    String::from_utf8(buf).map_err(|_| "standard input is not UTF-8 text".to_string())
}

/// The replica line of a reading command on a worker.
pub async fn replica_line(ws: &Path, family: &str, primary: Option<&str>) -> String {
    let db = FAMILIES.iter().find(|(f, _)| *f == family).map(|(_, d)| *d).unwrap_or("the shared databases");
    let last = super::store::list(ws)
        .await
        .ok()
        .and_then(|rows| rows.into_iter().filter(|c| c.direction == "received" && c.db == db).map(|c| c.at_wall).max());
    let when = match last.and_then(chrono::DateTime::from_timestamp_millis) {
        Some(t) => format!("its last clone completed at {}", t.with_timezone(&chrono::Local).format("%Y-%m-%d %H:%M:%S %:z")),
        None => "no clone of it has completed yet".into(),
    };
    let from = primary.map(|p| format!(" of the primary {p}")).unwrap_or_default();
    format!("nucleus: this node is a worker; {db} here is a replica{from}: {when}")
}

/// The primary named by this worker's stored answer.
pub fn named_primary(ws: &Path) -> std::result::Result<String, ForwardError> {
    match super::role::shared_writes(ws) {
        Ok(()) => Err(ForwardError::NoPrimary("this node may write the shared databases itself".into())),
        Err(n) => n.primary.ok_or(ForwardError::NoPrimary(n.why)),
    }
}

/// Send `r` to `primary`, with `clients` by node name. A refusal that
/// names another primary is retried there once; a request that got no
/// answer is sent again once with the same id (the primary runs it once).
pub async fn send(r: &Request, primary: &str, clients: &[crate::node::client::NodeClient], limit: Duration) -> std::result::Result<Answer, ForwardError> {
    use crate::node::client::NodeAnswered;
    let mut target = primary.to_string();
    let (mut moved, mut resent, mut lost) = (false, false, false);
    let unknown = |asked: &str, why: String| ForwardError::OutcomeUnknown { asked: asked.to_string(), id: r.id.clone(), list: r.command.list_command(), why };
    loop {
        let client = clients.iter().find(|c| c.node() == target).ok_or_else(|| ForwardError::NotAPeer(target.clone()))?;
        match client.forward(r, limit + Duration::from_secs(15)).await {
            Ok(a) => return Ok(a),
            Err(e) => match e.downcast_ref::<NodeAnswered>() {
                Some(n) if n.status == 409 && n.message.starts_with(IN_PROGRESS) => return Err(ForwardError::InProgress(target)),
                // N1: a send whose answer was lost is retried only at the
                // node that received it; that node no longer being primary
                // leaves the outcome unknown, and the request does not move.
                Some(n) if n.status == 409 && lost => return Err(unknown(&target, format!("\"{}\"", n.message))),
                Some(n) if n.status == 409 => match parse_not_primary(&n.message) {
                    Some(Some(other)) if !moved && other != target => {
                        moved = true;
                        target = other;
                    }
                    _ => return Err(ForwardError::NotPrimary { asked: target, why: n.message.clone() }),
                },
                Some(n) => return Err(ForwardError::PrimaryRefused { primary: target, why: n.message.clone() }),
                // F-I: nothing left this machine. After a send whose answer
                // was lost the first send may have run: still unknown.
                None if crate::node::client::not_sent(&e) && !lost && !never_connected(&e) => {
                    return Err(ForwardError::NotSent { primary: target, why: format!("{e:#}") });
                }
                None if !resent => {
                    resent = true;
                    // A connection that was never made delivered nothing;
                    // any other failure may have lost the answer of a run.
                    lost = !never_connected(&e);
                    tokio::time::sleep(Duration::from_secs(1)).await;
                }
                None if lost || !never_connected(&e) => return Err(unknown(&target, format!("nothing ({e:#})"))),
                None => return Err(ForwardError::Unreachable { primary: target, why: format!("{e:#}") }),
            },
        }
    }
}

/// Fix round of S6 (N3 b): send one code-built request of `cmd` from this
/// process (a job, not a command line) to the primary, under this
/// process's stated caller, with the id `id` (the caller keeps it for a
/// resend). The rules of [`send`]: nothing is queued.
pub async fn send_typed(ws: &Path, id: &str, cmd: Command, args: &[String], stdin: Option<String>) -> std::result::Result<Answer, ForwardError> {
    let name = || cmd.argv(args).join(" ");
    if std::env::var(crate::proc_tree::ENV_SESSION).ok().as_deref() == Some(crate::proc_tree::SESSION_FORWARDED) {
        return Err(ForwardError::Chained);
    }
    if !valid_id(id) {
        return Err(ForwardError::NotForwardable { command: name(), why: "the request id is not 32 lowercase hex characters".into() });
    }
    let local = super::role::Local::load(ws).map_err(|e| ForwardError::NoPrimary(format!("{e:#}")))?;
    let caller = crate::caller::detect(ws).await.map_err(|e| ForwardError::UnknownCaller(format!("{e:#}")))?;
    let stated = ForwardedCaller::of(&caller, &local.node).ok_or_else(|| ForwardError::UnknownCaller(format!("{:?}", caller.role)))?;
    if let Some(why) = not_forwarded_role(&stated.role) {
        return Err(ForwardError::NotForwardable { command: name(), why: why.into() });
    }
    if cmd == Command::LearnerFile && stated.role != StatedRole::Detached {
        return Err(ForwardError::NotForwardable { command: name(), why: "a learner filing comes only from the learner job".into() });
    }
    let term = super::role::load(ws).ok().flatten().map(|a| a.highest_term).unwrap_or(0);
    let r = Request { id: id.to_string(), command: cmd, args: args.to_vec(), stdin, caller: stated, term };
    bounded(&r).map_err(|why| ForwardError::NotForwardable { command: name(), why })?;
    let primary = named_primary(ws)?;
    let settings = crate::config::Settings::load().map_err(|e| ForwardError::NoPrimary(format!("settings: {e:#}")))?;
    let clients = crate::node::client::clients(&settings).map_err(|e| ForwardError::Unreachable { primary: primary.clone(), why: format!("{e:#}") })?;
    let limit = settings.swarm.timing().map(|t| t.act_max).unwrap_or(Duration::from_secs(40));
    send(&r, &primary, &clients, limit).await
}

/// Whether a failed call never reached the node (the connection itself
/// failed), so the request was not delivered.
fn never_connected(e: &anyhow::Error) -> bool {
    e.chain().any(|c| c.downcast_ref::<reqwest::Error>().is_some_and(|r| r.is_connect()))
}

/// At the start of `nucleus <family> <args…>`: run as usual, run on the
/// replica with the replica line, or forward and return the exit status to
/// use. The one call site is `nucleus/src/main.rs`.
pub async fn at_start(ws: &Path, family: &str, args: &[String], tree: Option<clap::Command>) -> std::result::Result<Option<i32>, ForwardError> {
    match decide(ws, family, args, tree).await? {
        Start::Run => Ok(None),
        Start::Replica(line) => {
            eprintln!("{line}");
            Ok(None)
        }
        Start::AttentionUnavailable(line) => {
            eprintln!("{line}");
            Ok(Some(75))
        }
        Start::Forward(r) => {
            let primary = named_primary(ws)?;
            let settings = crate::config::Settings::load().map_err(|e| ForwardError::NoPrimary(format!("settings: {e:#}")))?;
            let clients = crate::node::client::clients(&settings).map_err(|e| ForwardError::Unreachable { primary: primary.clone(), why: format!("{e:#}") })?;
            let limit = settings.swarm.timing().map(|t| t.act_max).unwrap_or(Duration::from_secs(40));
            let a = send(&r, &primary, &clients, limit).await?;
            print_outcome(&a.outcome);
            Ok(Some(a.outcome.code))
        }
    }
}

/// The command's own output, as text; nothing else of it is read.
pub fn print_outcome(o: &Outcome) {
    use std::io::Write;
    let _ = std::io::stdout().write_all(o.stdout.as_bytes());
    let _ = std::io::stdout().flush();
    let _ = std::io::stderr().write_all(o.stderr.as_bytes());
}
