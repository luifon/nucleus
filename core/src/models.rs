//! The one table of models (ADR-049 §4.1, §4.2; package C2): which runner
//! and model each level (`lead`, `hard`, `simple`) uses, with its
//! fallbacks, the providers and their allowed models, and the Claude Code
//! runner's fallback model. Nothing else in Nucleus names a model: the
//! test `no_source_outside_the_table_names_a_model` keeps it so.
//!
//! The table is `[models]` in `nucleus.toml` (ruling D2.3). Without
//! `[[models.level]]` entries every level starts in Claude Code with the
//! program's default model, as before the table existed (ruling D2.1).
//! Sessions without a level (the bots, reminder fires, the learners'
//! reviews, interpreters) keep the program's default model; only the
//! fallback model comes from here (ruling D2.2).
//!
//! The choice is made at dispatch ([`choose`]) by the run driver, which
//! writes it into the task's links ([`RUNNER_LINK`], [`MODEL_LINK`],
//! [`PROVIDER_LINK`] and the level); the task worker starts exactly the
//! recorded runner and model ([`recorded`]) and refuses one it cannot run.

pub mod check;

use crate::runner::RunnerId;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::Path;

/// The task link with the runner the task's session starts in.
pub const RUNNER_LINK: &str = "runner";
/// The task link with the model; [`DEFAULT_MODEL`] for the program's
/// default.
pub const MODEL_LINK: &str = "model";
/// The task link with the provider the choice came from (no link: the
/// built-in default table).
pub const PROVIDER_LINK: &str = "provider";
/// The model link's value for the program's default model.
pub const DEFAULT_MODEL: &str = "default";

/// A run task's recorded model could not start (review C2-01): the task
/// ends with this reason, the item does not lose an attempt, and the
/// dispatcher chooses the level's next entry.
pub const MODEL_UNAVAILABLE: &str = "task-model-unavailable";
/// The model that answered is not the recorded one (review C2-01),
/// detected at the start: handled as [`MODEL_UNAVAILABLE`].
pub const MODEL_DIFFERS: &str = "task-model-differs";

/// A windowless runner that this machine cannot start (ADR-049 C3 fix
/// rounds): no command sandbox, macOS without the operator's setting, a
/// program folder that may not be readable. Like a model that cannot start,
/// the choice is skipped for the session slot's next dispatch; the item
/// counts no attempt and no learned change is reverted (the join of C10).
pub const RUNNER_REFUSALS: &[&str] = &["task-runner-sandbox:", "task-runner-platform:", "task-runner-program-folder:", "task-runner-pin:", "task-runner-version:", "task-runner-provider:", "task-runner-endpoint:", "task-runner-allowlist:"];
/// A node cannot start the recorded choice (review C2-04): not an attempt.
pub const CHOICE_ON_NODE: &str = "task-choice-on-node";

/// The error text of [`MODEL_UNAVAILABLE`].
pub fn unavailable_text(model: Option<&str>) -> String {
    format!(
        "{MODEL_UNAVAILABLE}: the recorded model {} is unavailable; the task is not started on another model (the dispatcher \
         chooses the level's next entry)",
        model.unwrap_or(DEFAULT_MODEL)
    )
}

/// The error text of [`MODEL_DIFFERS`].
pub fn differs_text(requested: &str, answered: &str) -> String {
    format!("{MODEL_DIFFERS}: the task records the model {requested}, and the model {answered} answered; the task is ended")
}

/// Why a run task ended without being an attempt of its item: its recorded
/// choice could not start as recorded.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChoiceRefusal {
    /// The model could not start, or another model answered: the choice
    /// is skipped for this session's next dispatch.
    Unavailable,
    /// A node cannot start it: the next dispatch runs on the control plane.
    OnNode,
}

/// A recorded model could not start or serve its first turn (review C2-01,
/// C2F-01): the error a session or a worker raises, read by type, never by
/// searching text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecordedModelUnavailable(pub String);

impl std::fmt::Display for RecordedModelUnavailable {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for RecordedModelUnavailable {}

impl RecordedModelUnavailable {
    pub fn for_model(model: Option<&str>) -> Self {
        Self(unavailable_text(model))
    }
}

impl ChoiceRefusal {
    /// The refusal a task's error names: only when the error starts with
    /// one of the code-owned prefixes (review C2F-02: a session's own text
    /// further in the error never counts). The worker writes these errors
    /// with the prefix first.
    pub fn of(error: &str) -> Option<ChoiceRefusal> {
        let e = error.trim_start();
        if e.starts_with(MODEL_UNAVAILABLE) || e.starts_with(MODEL_DIFFERS) || RUNNER_REFUSALS.iter().any(|p| e.starts_with(p)) {
            Some(ChoiceRefusal::Unavailable)
        } else if e.starts_with(CHOICE_ON_NODE) {
            Some(ChoiceRefusal::OnNode)
        } else {
            None
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            ChoiceRefusal::Unavailable => "unavailable",
            ChoiceRefusal::OnNode => "on_node",
        }
    }
}

/// Whether the model that answered is the recorded one. A recorded
/// `default` matches any model (the account's default is not known in
/// advance); a context suffix such as `[1m]` on the recorded id is not
/// part of the id the transcript names.
pub fn answered_matches(recorded: &str, answered: &str) -> bool {
    if recorded == DEFAULT_MODEL {
        return true;
    }
    let base = recorded.split('[').next().unwrap_or(recorded).trim();
    base == answered.trim()
}

/// `[models]` in `nucleus.toml`.
#[derive(Debug, Clone, Default, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ModelsConfig {
    /// The Claude Code runner's fallback model: a session whose model
    /// cannot serve is started again once with it. Must be an allowed model
    /// of a `claude-code` provider. Unset: no fallback retry.
    #[serde(default)]
    pub claude_code_fallback: Option<String>,
    #[serde(default, rename = "provider")]
    pub providers: Vec<Provider>,
    #[serde(default, rename = "level")]
    pub levels: Vec<LevelEntry>,
}

/// `[[models.provider]]`: one provider per runner program account.
#[derive(Debug, Clone, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Provider {
    pub name: String,
    /// `claude-code` or `codex` (a runner id).
    pub runner: String,
    /// Third runner only: explicit endpoint and the name of its .env credential.
    #[serde(default)]
    pub endpoint: Option<String>,
    #[serde(default)]
    pub key_env: Option<String>,
    /// One of the two main vendors: may serve `lead` and `hard` (§4.1).
    #[serde(default)]
    pub main_vendor: bool,
    /// When its terms were read and found to exclude training on the
    /// operator's content, and where (§4.2). Required.
    #[serde(default)]
    pub no_training: Option<NoTraining>,
    /// The models of this provider the table may name.
    #[serde(default)]
    pub allowed: Vec<String>,
    /// An entry of this provider may leave out `model` and start the
    /// account's default model (review C2-05): the operator's statement
    /// that whatever model that account defaults to is allowed. The model
    /// that answered is recorded; one outside `allowed` gives a needs-you
    /// line once per model id.
    #[serde(default)]
    pub allow_default: bool,
    /// Sessions of this provider at a time; 0 = no limit beyond `[tasks]`.
    #[serde(default)]
    pub max_sessions: u32,
    /// The usage guard protects this provider's weekly limit (ADR-049 §4.3,
    /// C5): run tasks start on it only below the allowed share of
    /// `[usage.guard]`. Unset: on for a `claude-code` provider (the
    /// subscription the operator's own sessions use and the only one with a
    /// reading), off otherwise. `true` on another runner is refused: no
    /// reading of its limit exists.
    #[serde(default)]
    pub usage_guard: Option<bool>,
    /// Where the daily check reads this provider's model list (ADR-049
    /// §4.2, C6): `"none"` or absent (the read is "not available"), or a
    /// source `{ url, format, prefix }` (`check::ListSource`).
    #[serde(default)]
    pub model_list: Option<check::ModelList>,
}

impl Provider {
    /// Whether the usage guard protects this provider.
    pub fn guarded(&self) -> bool {
        self.usage_guard.unwrap_or_else(|| RunnerId::parse(&self.runner) == Some(RunnerId::ClaudeCode))
    }
}

#[derive(Debug, Clone, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct NoTraining {
    /// Canonical endpoint host whose terms were checked; required by the third runner.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub endpoint_host: Option<String>,
    /// `YYYY-MM-DD`.
    pub checked_on: String,
    pub source: String,
}

/// `[[models.level]]`: the entries of one level, first choice first.
#[derive(Debug, Clone, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct LevelEntry {
    pub level: String,
    #[serde(rename = "use")]
    pub entries: Vec<Use>,
}

/// One entry of a level. An entry that names a model is a pin: it has a
/// `reason` and a `review_on` date (ruling D2.4).
#[derive(Debug, Clone, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Use {
    pub provider: String,
    /// `None`: the program's default model.
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default)]
    pub reason: Option<String>,
    /// `YYYY-MM-DD`.
    #[serde(default)]
    pub review_on: Option<String>,
}

/// Why a table is refused. Code-owned texts; each starts with its rule's
/// name.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TableError {
    ThirdRunner(String),
    LevelMissing(String),
    LevelUnknown(String),
    LevelTwice(String),
    LevelEmpty(String),
    ProviderUnnamed,
    ProviderTwice(String),
    ProviderUnknown { level: String, provider: String },
    RunnerUnknown { provider: String, runner: String },
    RunnerNoTasks { provider: String, runner: String },
    NoTraining(String),
    BadDate { what: String, value: String },
    ModelNotAllowed { level: String, provider: String, model: String },
    PinWithoutReason { level: String, model: String },
    NotMainVendor { level: String, provider: String },
    FallbackNotAllowed(String),
    DefaultNotAllowed { level: String, provider: String },
    GuardWithoutReading(String),
    ModelListBad { provider: String, why: String },
}

impl std::fmt::Display for TableError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        use TableError::*;
        match self {
            ThirdRunner(why) => write!(f, "models-opencode: {why}"),
            LevelMissing(l) => write!(f, "models-level-missing: [[models.level]] has no entry for level {l}; every level (lead, hard, simple) needs one"),
            LevelUnknown(l) => write!(f, "models-level-unknown: [[models.level]] names the level {l:?}; the levels are lead, hard and simple"),
            LevelTwice(l) => write!(f, "models-level-twice: level {l} has two [[models.level]] entries"),
            LevelEmpty(l) => write!(f, "models-level-empty: level {l} has no `use` entry"),
            ProviderUnnamed => write!(f, "models-provider-unnamed: a [[models.provider]] has an empty name"),
            ProviderTwice(p) => write!(f, "models-provider-twice: two [[models.provider]] entries are named {p}"),
            ProviderUnknown { level, provider } => write!(f, "models-provider-unknown: level {level} names the provider {provider}, which no [[models.provider]] defines"),
            RunnerUnknown { provider, runner } => write!(f, "models-runner-unknown: provider {provider} names the runner {runner:?}; the runners are claude-code, codex and opencode"),
            RunnerNoTasks { provider, runner } => write!(f, "models-runner-no-tasks: provider {provider} uses the runner {runner}, which cannot run task sessions in this build"),
            NoTraining(p) => write!(f, "models-no-training: provider {p} has no no_training = {{ checked_on, source }}: a provider is used only after its terms were read and exclude training on the operator's content"),
            BadDate { what, value } => write!(f, "models-bad-date: {what} is {value:?}, not a date YYYY-MM-DD"),
            ModelNotAllowed { level, provider, model } => write!(f, "models-model-not-allowed: level {level} names the model {model} of provider {provider}, which is not in its `allowed` list"),
            PinWithoutReason { level, model } => write!(f, "models-pin-without-reason: level {level} names the model {model} without both `reason` and `review_on`"),
            NotMainVendor { level, provider } => write!(f, "models-not-main-vendor: level {level} names the provider {provider}, which has main_vendor = false; lead and hard run only on a main vendor"),
            FallbackNotAllowed(m) => write!(f, "models-fallback-not-allowed: claude_code_fallback is {m}, which is not an allowed model of a claude-code provider"),
            DefaultNotAllowed { level, provider } => write!(f, "models-default-not-allowed: level {level} has an entry of provider {provider} without `model` (the account's default model), and the provider does not state allow_default = true"),
            GuardWithoutReading(p) => write!(f, "models-guard-without-reading: provider {p} states usage_guard = true, but only a claude-code provider has a reading of its weekly limit"),
            ModelListBad { provider, why } => write!(f, "models-list-bad: provider {provider}'s model_list {why}"),
        }
    }
}

impl std::error::Error for TableError {}

/// The levels of the table, in order.
pub const LEVELS: [&str; 3] = crate::work::levels::LEVELS;

fn is_date(s: &str) -> bool {
    chrono::NaiveDate::parse_from_str(s, "%Y-%m-%d").is_ok()
}

/// The runner a provider names, when it can run task sessions.
fn task_runner(p: &Provider) -> Result<RunnerId, TableError> {
    let r = RunnerId::parse(&p.runner).ok_or_else(|| TableError::RunnerUnknown { provider: p.name.clone(), runner: p.runner.clone() })?;
    if !r.runs_task_sessions() {
        return Err(TableError::RunnerNoTasks { provider: p.name.clone(), runner: p.runner.clone() });
    }
    Ok(r)
}

impl ModelsConfig {
    /// Check the table; the first rule it breaks.
    pub fn validate(&self) -> Result<(), TableError> {
        let mut by_name: HashMap<&str, &Provider> = HashMap::new();
        for p in &self.providers {
            if p.name.trim().is_empty() {
                return Err(TableError::ProviderUnnamed);
            }
            if by_name.insert(p.name.as_str(), p).is_some() {
                return Err(TableError::ProviderTwice(p.name.clone()));
            }
            task_runner(p)?;
            if p.runner == "opencode" {
                crate::runner::opencode::validate_provider(p).map_err(|why| TableError::ThirdRunner(why))?;
            }
            if p.usage_guard == Some(true) && RunnerId::parse(&p.runner) != Some(RunnerId::ClaudeCode) {
                return Err(TableError::GuardWithoutReading(p.name.clone()));
            }
            if let Some(l) = &p.model_list {
                l.validate().map_err(|why| TableError::ModelListBad { provider: p.name.clone(), why })?;
            }
            match &p.no_training {
                None => return Err(TableError::NoTraining(p.name.clone())),
                Some(n) if n.source.trim().is_empty() => return Err(TableError::NoTraining(p.name.clone())),
                Some(n) if !is_date(&n.checked_on) => {
                    return Err(TableError::BadDate { what: format!("no_training.checked_on of provider {}", p.name), value: n.checked_on.clone() })
                }
                Some(_) => {}
            }
        }
        if !self.levels.is_empty() {
            for l in &self.levels {
                if !LEVELS.contains(&l.level.as_str()) {
                    return Err(TableError::LevelUnknown(l.level.clone()));
                }
            }
            for level in LEVELS {
                let found: Vec<&LevelEntry> = self.levels.iter().filter(|l| l.level == level).collect();
                match found.as_slice() {
                    [] => return Err(TableError::LevelMissing(level.into())),
                    [_] => {}
                    _ => return Err(TableError::LevelTwice(level.into())),
                }
                if found[0].entries.is_empty() {
                    return Err(TableError::LevelEmpty(level.into()));
                }
                for u in &found[0].entries {
                    let p = by_name
                        .get(u.provider.as_str())
                        .ok_or_else(|| TableError::ProviderUnknown { level: level.into(), provider: u.provider.clone() })?;
                    if matches!(level, "lead" | "hard") && !p.main_vendor {
                        return Err(TableError::NotMainVendor { level: level.into(), provider: p.name.clone() });
                    }
                    if u.model.is_none() && !p.allow_default {
                        return Err(TableError::DefaultNotAllowed { level: level.into(), provider: p.name.clone() });
                    }
                    if let Some(m) = &u.model {
                        if !p.allowed.contains(m) {
                            return Err(TableError::ModelNotAllowed { level: level.into(), provider: p.name.clone(), model: m.clone() });
                        }
                        let reason = u.reason.as_deref().is_some_and(|r| !r.trim().is_empty());
                        let Some(on) = u.review_on.as_deref().filter(|_| reason) else {
                            return Err(TableError::PinWithoutReason { level: level.into(), model: m.clone() });
                        };
                        if !is_date(on) {
                            return Err(TableError::BadDate { what: format!("review_on of {m} for level {level}"), value: on.into() });
                        }
                    }
                }
            }
        }
        if let Some(fb) = &self.claude_code_fallback {
            let ok = self.providers.iter().any(|p| RunnerId::parse(&p.runner) == Some(RunnerId::ClaudeCode) && p.allowed.contains(fb));
            if !ok {
                return Err(TableError::FallbackNotAllowed(fb.clone()));
            }
        }
        Ok(())
    }
}

/// What code knows at dispatch about the providers: the sessions of each
/// that run now (tasks queued or running with its provider link).
#[derive(Debug, Clone, Default)]
pub struct Facts {
    pub sessions: HashMap<String, u32>,
    pub outside_goal: bool,
    /// The usage guard for this session (ADR-049 §4.3, C5): `Some` with a
    /// verdict that holds skips every guarded provider (and the built-in
    /// default, the operator's Claude Code account) as one at its session
    /// limit is skipped. `None`: the session is not guarded (not a run
    /// task, or a dispatch the guard lets continue).
    pub guard: Option<crate::usage::guard::Verdict>,
}

/// The choice for one session of a level.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Choice {
    /// `None`: the built-in default (no `[[models.level]]` table).
    pub provider: Option<String>,
    pub runner: RunnerId,
    /// `None`: the program's default model.
    pub model: Option<String>,
    /// 0 = the level's first entry; n = its n-th fallback.
    pub position: usize,
    /// Code-owned: why this entry.
    pub why: String,
}

impl Choice {
    /// The task links that record this choice (with the level's link).
    pub fn links(&self, level: &str) -> Vec<(String, String)> {
        let mut l = vec![
            (crate::work::levels::LEVEL_LINK.to_string(), level.to_string()),
            (RUNNER_LINK.to_string(), self.runner.as_str().to_string()),
            (MODEL_LINK.to_string(), self.model.clone().unwrap_or_else(|| DEFAULT_MODEL.into())),
        ];
        if let Some(p) = &self.provider {
            l.push((PROVIDER_LINK.to_string(), p.clone()));
        }
        l
    }

    /// The model in words (`default` for the program's default).
    pub fn model_label(&self) -> &str {
        self.model.as_deref().unwrap_or(DEFAULT_MODEL)
    }
}

/// The result of [`choose`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Chosen {
    Use(Choice),
    /// Every entry not skipped has its provider at `max_sessions`: the
    /// session waits for a later tick.
    Wait,
    /// Every entry of the level was skipped (its model could not start for
    /// this session): the session waits and a needs-you line says so.
    UsedUp,
    /// No entry can start and at least one was passed over by the usage
    /// guard (C5): the session waits; the text is the guard's code-owned
    /// reason ("waiting for usage: …"), shown on the run page.
    Held(String),
}

/// The key of an entry in a skip list: the provider (empty for the
/// built-in default) and the model label.
pub fn skip_key(provider: Option<&str>, model: Option<&str>) -> (String, String) {
    (provider.unwrap_or_default().to_string(), model.unwrap_or(DEFAULT_MODEL).to_string())
}

pub const OUTSIDE_GOAL_RESTRICTION: &str = "windowless credentials are not used for work from outside text";

/// The choice for a session of `level`: the level's first entry that is not
/// in `skip` (entries whose model could not start for this session, review
/// C2-01) and whose provider has a free session (`max_sessions`), else the
/// next. A table without levels gives the built-in default: Claude Code,
/// the program's default model. `table` must have passed
/// [`ModelsConfig::validate`].
pub fn choose(table: &ModelsConfig, level: &str, facts: &Facts, skip: &[(String, String)]) -> Chosen {
    let held = facts.guard.as_ref().filter(|v| v.holds());
    let Some(entry) = table.levels.iter().find(|l| l.level == level) else {
        if skip.contains(&skip_key(None, None)) {
            return Chosen::UsedUp;
        }
        if let Some(v) = held {
            return Chosen::Held(v.text());
        }
        return Chosen::Use(Choice {
            provider: None,
            runner: RunnerId::ClaudeCode,
            model: None,
            position: 0,
            why: "no [[models.level]] table: Claude Code with the program's default model".into(),
        });
    };
    let mut passed: Vec<String> = Vec::new();
    let mut any_left = false;
    let mut guarded: Option<String> = None;
    for (i, u) in entry.entries.iter().enumerate() {
        let Some(p) = table.providers.iter().find(|p| p.name == u.provider) else { continue };
        if p.runner == "opencode" && (level != "simple" || p.main_vendor || crate::runner::opencode::validate_provider(p).is_err()) { continue; }
        if matches!(level, "lead" | "hard") && !p.main_vendor { continue; }
        if facts.outside_goal && RunnerId::parse(&p.runner).is_some_and(|runner| !runner.supports(crate::runner::Operation::Window)) {
            passed.push(format!("{}: {OUTSIDE_GOAL_RESTRICTION}", p.name));
            continue;
        }
        if skip.contains(&skip_key(Some(&p.name), u.model.as_deref())) {
            passed.push(format!("{} could not start", u.model.as_deref().unwrap_or(DEFAULT_MODEL)));
            continue;
        }
        any_left = true;
        let running = facts.sessions.get(&p.name).copied().unwrap_or(0);
        if p.max_sessions > 0 && running >= p.max_sessions {
            passed.push(format!("{} at its session limit", p.name));
            continue;
        }
        if let Some(v) = held.filter(|_| p.guarded()) {
            passed.push(format!("{} held by the usage guard", p.name));
            guarded = Some(v.text());
            continue;
        }
        let Some(runner) = RunnerId::parse(&p.runner) else { continue };
        let why = if i == 0 { format!("the first entry of level {level}") } else { format!("entry {i} of level {level}: {}", passed.join(", ")) };
        return Chosen::Use(Choice { provider: Some(p.name.clone()), runner, model: u.model.clone(), position: i, why });
    }
    match (any_left, guarded) {
        (true, Some(t)) => Chosen::Held(t),
        (true, None) => Chosen::Wait,
        (false, _) => Chosen::UsedUp,
    }
}

/// The reviewer's choice (ADR-049 §3.3, C3): "the reviewer is not the
/// vendor that built". Among the `hard` entries (all of main vendors), the
/// first whose runner differs from every runner in `builders` (the run's
/// builders' recorded runners) is used; while such an entry exists but its
/// provider is at its session limit, the review waits for it. With no such
/// entry left (none in the table, or every one skipped) the review is by the
/// same vendor, and the stored fact says it is not independent
/// (`store::gate_facts().independent_high` stays `None`), as before.
pub fn choose_reviewer(table: &ModelsConfig, facts: &Facts, skip: &[(String, String)], builders: &[String]) -> Chosen {
    let Some(entry) = table.levels.iter().find(|l| l.level == "hard") else {
        return choose(table, "hard", facts, skip);
    };
    let other = |u: &Use| {
        table
            .providers
            .iter()
            .find(|p| p.name == u.provider)
            .is_some_and(|p| !builders.iter().any(|b| *b == p.runner))
    };
    if entry.entries.iter().any(other) {
        let mut only = table.clone();
        for l in only.levels.iter_mut().filter(|l| l.level == "hard") {
            l.entries.retain(other);
        }
        match choose(&only, "hard", facts, skip) {
            Chosen::Use(mut c) => {
                // The position in the level's own list.
                c.position = entry
                    .entries
                    .iter()
                    .position(|u| Some(u.provider.as_str()) == c.provider.as_deref() && u.model == c.model)
                    .unwrap_or(c.position);
                c.why = format!("{}; the reviewer is not the vendor that built ({})", c.why, builders.join(", "));
                return Chosen::Use(c);
            }
            Chosen::Wait => return Chosen::Wait,
            Chosen::Held(t) => return Chosen::Held(t),
            Chosen::UsedUp => {}
        }
    }
    match choose(table, "hard", facts, skip) {
        Chosen::Use(mut c) => {
            c.why = format!("{}; no other vendor than the builders' is available: the review is not independent", c.why);
            Chosen::Use(c)
        }
        other => other,
    }
}

/// Whether `level` has an entry the usage guard holds (ADR-049 C5): a
/// guarded provider's entry, or the built-in default (no level table).
pub fn level_has_guarded(table: &ModelsConfig, level: &str) -> bool {
    let Some(entry) = table.levels.iter().find(|l| l.level == level) else { return true };
    entry.entries.iter().any(|u| table.providers.iter().any(|p| p.name == u.provider && p.guarded()))
}

/// Whether every entry `level` can choose is of a main-vendor provider
/// (review C2-07: a plan approved by code). The built-in default (no
/// level table) is the operator's own Claude Code account and counts as
/// one.
pub fn level_on_main_vendors(table: &ModelsConfig, level: &str) -> bool {
    let Some(entry) = table.levels.iter().find(|l| l.level == level) else { return true };
    entry.entries.iter().all(|u| table.providers.iter().any(|p| p.name == u.provider && p.main_vendor && p.runner != "opencode"))
}

/// The provider's allowed list, for the answered-model check (review
/// C2-05): `None` when the provider is not in the table.
pub fn allowed_of<'a>(table: &'a ModelsConfig, provider: &str) -> Option<&'a [String]> {
    table.providers.iter().find(|p| p.name == provider).map(|p| p.allowed.as_slice())
}

/// Why a recorded choice is not started (code-owned texts).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RecordedError {
    RunnerUnknown(String),
    RunnerNoTasks(String),
}

impl std::fmt::Display for RecordedError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            RecordedError::RunnerUnknown(r) => {
                write!(f, "task-runner-unknown: the task records the runner {r:?}, which this build does not know; it is not started on another runner")
            }
            RecordedError::RunnerNoTasks(r) => write!(
                f,
                "task-runner-no-tasks: the task records the runner {r}, which cannot run task sessions in this build; it is not started on another runner"
            ),
        }
    }
}

impl std::error::Error for RecordedError {}

/// The runner and model a task's links record. `Ok(None)`: no choice is
/// recorded (a task outside the run pipeline). A task with only a level
/// link (created before the table) starts as it did then: Claude Code, the
/// program's default model.
pub fn recorded(links: &[(String, String)]) -> Result<Option<(RunnerId, Option<String>)>, RecordedError> {
    let get = |rel: &str| links.iter().find(|(r, _)| r == rel).map(|(_, t)| t.as_str());
    let Some(runner) = get(RUNNER_LINK) else {
        return Ok(get(crate::work::levels::LEVEL_LINK).map(|_| (RunnerId::ClaudeCode, None)));
    };
    let id = RunnerId::parse(runner).ok_or_else(|| RecordedError::RunnerUnknown(runner.to_string()))?;
    if !id.runs_task_sessions() {
        return Err(RecordedError::RunnerNoTasks(runner.to_string()));
    }
    let model = get(MODEL_LINK).filter(|m| *m != DEFAULT_MODEL && !m.trim().is_empty()).map(str::to_string);
    Ok(Some((id, model)))
}

/// The `[models]` table of the workspace at `root` (its `nucleus.toml`),
/// checked. `Ok(default)` when the file or the table is absent.
pub fn table_at(root: &Path) -> anyhow::Result<ModelsConfig> {
    let path = root.join("nucleus.toml");
    let text = match std::fs::read_to_string(&path) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(ModelsConfig::default()),
        Err(e) => return Err(anyhow::anyhow!("reading {}: {e}", path.display())),
    };
    let v: toml::Value = toml::from_str(&text).map_err(|e| anyhow::anyhow!("reading {}: {e}", path.display()))?;
    let Some(m) = v.get("models") else { return Ok(ModelsConfig::default()) };
    let t: ModelsConfig = m.clone().try_into().map_err(|e| anyhow::anyhow!("reading [models] of {}: {e}", path.display()))?;
    t.validate()?;
    Ok(t)
}

/// What `nucleus models fallback` prints (review C2-02): the fallback
/// model of the workspace at `root` when its table passes every rule, else
/// the named refusal. The WhatsApp bot reads only this; it does not parse
/// `[models]` itself.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct FallbackReport {
    pub fallback: Option<String>,
    pub refused: Option<String>,
}

pub fn fallback_report(root: &Path) -> FallbackReport {
    match table_at(root) {
        Ok(t) => FallbackReport { fallback: t.claude_code_fallback, refused: None },
        Err(e) => FallbackReport { fallback: None, refused: Some(format!("{e:#}")) },
    }
}

/// The Claude Code runner's fallback model for sessions of the workspace at
/// `root` (`[models] claude_code_fallback`); `None` when it is unset or the
/// table is refused (a refused table is reported at load and by `nucleus
/// instance check`).
pub fn claude_code_fallback(root: &Path) -> Option<String> {
    match table_at(root) {
        Ok(t) => t.claude_code_fallback,
        Err(e) => {
            tracing::warn!("models: no fallback model: {e:#}");
            None
        }
    }
}

#[cfg(test)]
#[path = "models/tests.rs"]
mod tests;
