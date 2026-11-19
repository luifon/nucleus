//! Intake (ADR-049 §3.1, package C11): everything that arrives is
//! recorded, assigned at most once, and started at most once.
//!
//! - Rules ([`rules`]) assign everything that states its origin: an issue
//!   or `nucleus work start` to the repository's engineer (a run), an
//!   `alert` event to the profile that owns its service, a scheduled job to
//!   the agent it names.
//! - The model ([`model`]) reads only the operator's own free words, from
//!   a code-built request, and returns a closed-form reading; code accepts
//!   it only when the profile exists and the kind is in its allowed list
//!   (`allowed` in the private registry; default: `reply` for areas,
//!   `reply` and `run` for engineers, ruling D11.1). A run it starts begins
//!   in planning: the plan's approval stays the operator's.
//! - [`run_once`] is the single entry point the work tick calls, behind
//!   [`is_primary`] (ADR-049 §3.8: only the primary runs intake).
//! - `memory/intake.db` ([`store`]) has one writer, this module (D11.3).

pub mod model;
pub mod rules;
pub mod store;

use crate::agents::profiles::{Profile, ProfileKind};
use anyhow::{Context, Result};
use sqlx::SqlitePool;
use std::sync::Arc;
use store::{Arrival, Assignment, NewArrival, Origin};

/// The kind of work an arrival becomes (a closed list).
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Kind {
    /// An answer: a read-only session of the profile.
    Reply,
    /// One piece of background work: a session with the profile's
    /// permission (area agents).
    Task,
    /// A run of the repository's engineer (it starts in planning).
    Run,
}

impl Kind {
    pub const ALL: [Kind; 3] = [Kind::Reply, Kind::Task, Kind::Run];
    pub fn as_str(self) -> &'static str {
        match self {
            Kind::Reply => "reply",
            Kind::Task => "task",
            Kind::Run => "run",
        }
    }
    pub fn parse(s: &str) -> Option<Kind> {
        Kind::ALL.into_iter().find(|k| k.as_str() == s)
    }
}

/// The kinds a profile accepts from the model by default (ruling D11.1).
pub fn default_allowed(kind: ProfileKind) -> Vec<String> {
    match kind {
        ProfileKind::Engineer => vec!["reply".into(), "run".into()],
        ProfileKind::Area => vec!["reply".into()],
        ProfileKind::Venue => vec![],
    }
}

/// The kinds a profile of `kind` may list at all: engineers change a
/// repository only through a run; area agents have no repository.
pub fn possible(kind: ProfileKind) -> &'static [&'static str] {
    match kind {
        ProfileKind::Engineer => &["reply", "run"],
        ProfileKind::Area => &["reply", "task"],
        ProfileKind::Venue => &[],
    }
}

/// Whether this process runs intake. ADR-049 §3.8: only the primary runs
/// intake and dispatch; the takeover half puts the role check here. Today
/// every instance is its own primary.
pub fn is_primary() -> bool {
    true
}

/// What intake works with.
pub struct IntakeCtx<'a> {
    pub work: &'a crate::work::pipeline::Ctx,
    pub db: SqlitePool,
    /// `skill_learner.db`: the registry's recorded hash and the profiles'
    /// trusted knowledge.
    pub learner: SqlitePool,
    pub profiles: Vec<Profile>,
    /// The intake model; `None` in the work tick: the operator's words wait
    /// for a surface that gives one (`nucleus intake --words`; C12's
    /// surfaces).
    pub interpreter: Option<Arc<dyn model::Interpreter>>,
}

impl<'a> IntakeCtx<'a> {
    /// The context for `work`: intake.db, the learner's database, the
    /// trusted profiles, no interpreter.
    pub async fn open(work: &'a crate::work::pipeline::Ctx) -> Result<IntakeCtx<'a>> {
        let ws = &work.ws;
        let learner = crate::skill_learner::open(ws).await?;
        let profiles = crate::work::pipeline::trusted_agent_profiles(work, &learner).await?;
        Ok(IntakeCtx {
            work,
            db: store::open(ws).await?,
            learner,
            profiles,
            interpreter: None,
        })
    }

    /// With the session interpreter (a one-shot session with no tools).
    pub fn with_session_interpreter(mut self, settings: &crate::config::Settings) -> Self {
        self.interpreter = Some(Arc::new(model::SessionInterpreter { workspace_root: self.work.ws.clone(), claude: settings.claude.clone() }));
        self
    }
}

/// What happened to one arrival in [`run_once`] (code-owned texts).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    Started { arrival: i64, text: String },
    Unassigned { arrival: i64, text: String },
    Unclear { arrival: i64, text: String },
}

/// The single entry point (ADR-049 §3.8): assign every new arrival and
/// start every assigned one that has not started. Does nothing unless
/// [`is_primary`].
pub async fn run_once(ctx: &IntakeCtx<'_>) -> Result<Vec<Outcome>> {
    if !is_primary() {
        return Ok(Vec::new());
    }
    let mut out = Vec::new();
    for a in store::new_arrivals(&ctx.db).await? {
        if let Some(o) = assign(ctx, &a).await? {
            out.push(o);
        }
    }
    for (a, s) in store::assigned_unstarted(&ctx.db).await? {
        // An issue's run is made by `admit_one` with its gates, which
        // records it.
        if a.origin == Origin::Issue.as_str() {
            continue;
        }
        out.push(start(ctx, &a, &s).await?);
    }
    Ok(out)
}

/// The work tick's call: [`run_once`] when an arrival waits (a new one, or
/// an assigned one not started that is not an issue's), without an
/// interpreter (the operator's words wait for a surface that has one).
pub async fn tick(work: &crate::work::pipeline::Ctx) -> Result<Vec<Outcome>> {
    if !is_primary() || !work.ws.join(store::INTAKE_DB_PATH).exists() {
        return Ok(Vec::new());
    }
    let db = store::open(&work.ws).await?;
    let waiting = !store::new_arrivals(&db).await?.iter().all(|a| a.origin == Origin::Words.as_str())
        || store::assigned_unstarted(&db).await?.iter().any(|(a, _)| a.origin != Origin::Issue.as_str());
    db.close().await;
    if !waiting {
        return Ok(Vec::new());
    }
    let ctx = IntakeCtx::open(work).await?;
    run_once(&ctx).await
}

fn texts<'c>(ctx: &'c IntakeCtx<'_>) -> &'c crate::config::WorkTexts {
    &ctx.work.cfg.texts
}

/// Assign one new arrival by its rule or by the model's reading; settle it
/// when nothing takes it. `None` when it was assigned (the start follows).
async fn assign(ctx: &IntakeCtx<'_>, a: &Arrival) -> Result<Option<Outcome>> {
    let t = texts(ctx);
    match rules::rule_for(a, &ctx.profiles) {
        rules::Ruled::Assign(s, rule) => {
            store::assign(&ctx.db, a.id, &s, &format!("rule:{rule}"), None).await?;
            Ok(None)
        }
        rules::Ruled::Unassigned(why) => {
            let text = match why {
                rules::Unassigned::NoEngineer => &t.intake_no_engineer,
                rules::Unassigned::NoOwner => &t.intake_no_owner,
                rules::Unassigned::NoAgent => &t.intake_no_agent,
            };
            store::settle(&ctx.db, a.id, "unassigned", text).await?;
            Ok(Some(Outcome::Unassigned { arrival: a.id, text: text.clone() }))
        }
        rules::Ruled::Model => {
            let Some(interpreter) = &ctx.interpreter else { return Ok(None) };
            let request = request_for(&ctx.profiles, a);
            let raw = interpreter.interpret(&request).await.context("the intake interpreter")?;
            match model::parse_reading(&raw, &request) {
                model::Reading::Assign { kind, profile, level, repo } => {
                    let s = Assignment { kind, profile, level, repo };
                    // The reading is stored as the validated fields only.
                    let json = serde_json::json!({ "kind": kind.as_str(), "profile": s.profile, "level": s.level, "repo": s.repo }).to_string();
                    store::assign(&ctx.db, a.id, &s, "model", Some(&json)).await?;
                    Ok(None)
                }
                model::Reading::Unclear => {
                    store::settle(&ctx.db, a.id, "unclear", &t.intake_unclear).await?;
                    Ok(Some(Outcome::Unclear { arrival: a.id, text: t.intake_unclear.clone() }))
                }
            }
        }
    }
}

/// The request for the operator's words of `a`: his text, its origin, and
/// the profiles he may give work to with their allowed kinds and the
/// levels. Nothing else.
pub fn request_for(profiles: &[Profile], a: &Arrival) -> model::Request {
    model::Request {
        text: crate::work::clip(a.words.as_deref().unwrap_or_default(), model::MAX_WORDS_CHARS),
        origin: a.source.clone(),
        profiles: offers(profiles),
        levels: crate::work::levels::LEVELS.iter().map(|l| l.to_string()).collect(),
    }
}

/// The code-built list of profiles for a request: engineers and area
/// agents with their allowed kinds; descriptions cut.
pub fn offers(profiles: &[Profile]) -> Vec<model::Offer> {
    profiles
        .iter()
        .filter(|p| matches!(p.kind, ProfileKind::Engineer | ProfileKind::Area) && !p.allowed.is_empty())
        .map(|p| model::Offer {
            name: p.name.clone(),
            kind: p.kind.as_str().to_string(),
            description: p.description.as_deref().map(|d| crate::work::clip(&crate::work::one_line(d), model::DESCRIPTION_CHARS)),
            allowed: p.allowed.clone(),
            repo: p.engineer.as_ref().and_then(|e| e.github.clone()),
        })
        .collect()
}

/// The link a task started for arrival `id` carries; a second start finds
/// it and starts nothing.
fn task_link(id: i64) -> (String, String) {
    ("intake".to_string(), format!("arrival-{id}"))
}

/// Start the assigned work of `a` once. A run goes through
/// `pipeline::start_run_as` with the arrival's own event reference
/// (`intake:<id>`), which returns the existing run on a second call; a task
/// is looked up by its `intake:arrival-<id>` link before it is created. So
/// a crash between the start and the `started` record starts nothing twice:
/// the next tick finds the work and records it.
async fn start(ctx: &IntakeCtx<'_>, a: &Arrival, s: &store::AssignmentRow) -> Result<Outcome> {
    let t = texts(ctx);
    let kind = Kind::parse(&s.kind).context("an assignment with an unknown kind")?;
    match kind {
        Kind::Run => {
            let repo = s.repo.clone().context("a run without a repository")?;
            let run = match Origin::parse(&a.origin) {
                // An issue's run is made by `admit_one`, which records it.
                Some(Origin::Issue) => anyhow::bail!("an issue arrival is started by the issue pipeline"),
                _ => {
                    let goal = a.words.clone().unwrap_or_default();
                    crate::work::pipeline::start_run_as(ctx.work, &repo, &goal, &format!("intake:{}", a.id)).await?
                }
            };
            store::started(&ctx.db, a.id, &format!("run:{}", run.id)).await?;
            let text = crate::work::fill(&t.intake_started_run, &[("n", &run.id.to_string()), ("profile", &s.profile)]);
            Ok(Outcome::Started { arrival: a.id, text })
        }
        Kind::Reply | Kind::Task => {
            let (lr, lt) = task_link(a.id);
            let existing: Option<String> = sqlx::query_scalar("SELECT task_id FROM task_links WHERE rel = ?1 AND target = ?2")
                .bind(&lr)
                .bind(&lt)
                .fetch_optional(&ctx.work.tasks_db)
                .await?;
            let task_id = match existing {
                Some(id) => id,
                None => create_task(ctx, a, s, kind).await?,
            };
            store::started(&ctx.db, a.id, &format!("task:{task_id}")).await?;
            let short: String = task_id.chars().take(8).collect();
            let text = crate::work::fill(&t.intake_started_task, &[("task", &short), ("profile", &s.profile)]);
            Ok(Outcome::Started { arrival: a.id, text })
        }
    }
}

async fn create_task(ctx: &IntakeCtx<'_>, a: &Arrival, s: &store::AssignmentRow, kind: Kind) -> Result<String> {
    let ws = &ctx.work.ws;
    let p = ctx.profiles.iter().find(|p| p.name == s.profile).with_context(|| format!("the profile {} no longer exists", s.profile))?;
    // The request: the operator's words, or for a rule a code-built text
    // with the outside fields inside the data fence.
    let request = match Origin::parse(&a.origin) {
        Some(Origin::Words) => a.words.clone().unwrap_or_default(),
        _ => outside_request(ctx, a).await?,
    };
    let mut pt = match p.kind {
        ProfileKind::Engineer => crate::agents::profile_task::engineer_question(ws, &ctx.learner, &ctx.profiles, p, &request).await?,
        _ => crate::agents::profile_task::area_session(ws, &ctx.learner, p, &request).await?,
    };
    if kind == Kind::Reply {
        pt.worker = crate::tasks::WorkerProfile::ReadOnly;
    }
    let (origin, requested_by) = match Origin::parse(&a.origin) {
        Some(Origin::Words) => ("cli", "operator"),
        _ => ("cli", "pipeline"),
    };
    let task = crate::tasks::create(
        &ctx.work.tasks_db,
        crate::tasks::NewTask {
            kind: pt.kind.into(),
            title: pt.title,
            brief: pt.brief,
            origin: origin.into(),
            origin_ref: None,
            parent_id: None,
            requested_by: requested_by.into(),
            links: vec![task_link(a.id), (crate::work::levels::LEVEL_LINK.to_string(), s.level.clone())],
            workdir: Some(pt.workdir),
            profile: pt.worker,
            agent: Some(pt.agent),
            host_pin: None,
            requirements: crate::node::placement::Requirements { control_plane: true, ..Default::default() },
        },
        &crate::tasks::Scope::Operator,
    )
    .await?;
    ctx.work.launcher.launch(ws, &ctx.work.tasks_db, &task.id).await?;
    Ok(task.id)
}

/// The request of a rule's task: code-built, with the event's title and
/// body inside the data fence (outside text is data, never an
/// instruction).
async fn outside_request(ctx: &IntakeCtx<'_>, a: &Arrival) -> Result<String> {
    let f = crate::work::briefs::Fence::new();
    let (what, data) = match a.event_id {
        Some(id) => {
            let ev = crate::work::store::event(&ctx.work.db, id).await?;
            (ev.source.clone(), format!("{}\n\n{}", ev.title, ev.body))
        }
        None => (a.source.clone(), String::new()),
    };
    let head = match Origin::parse(&a.origin) {
        Some(Origin::Alert) => format!(
            "The service {} raised an alert (source {what}). Find out what is wrong and report it; change nothing your \
             permission does not allow.",
            a.service.as_deref().unwrap_or("?")
        ),
        _ => format!("A scheduled job of {what} asks for your work."),
    };
    Ok(format!("{head}\n\n{}\n\nThe report, as data:\n{}", crate::work::briefs::data_rules_text(&f), f.wrap("report", &crate::work::clip(&data, 6_000))))
}

/// Record a labelled issue's arrival (`admit_one`, rule issue → the
/// repository's engineer), one per label event, assigned at once. `None`
/// when it arrived before (the pipeline's own gates decide the run).
pub async fn record_issue(work: &crate::work::pipeline::Ctx, ev: &crate::work::Event, gate_event_id: &str, repo: &str) -> Result<Option<i64>> {
    let db = store::open(&work.ws).await?;
    let external = format!("{}@{gate_event_id}", ev.external_id);
    let (id, new) = store::arrive(
        &db,
        &NewArrival { source: &ev.source, external_id: &external, origin: Origin::Issue, words: None, event_id: Some(ev.id), repo: Some(repo), service: None, agent: None },
    )
    .await?;
    if new {
        assign_by_rule(work, &db, id).await?;
    }
    Ok(Some(id))
}

/// Record an open `alert` event of a script naming a service (the event's
/// project); the tick's [`run_once`] assigns and starts it.
pub async fn record_alert(work: &crate::work::pipeline::Ctx, ev: &crate::work::Event) -> Result<()> {
    let db = store::open(&work.ws).await?;
    store::arrive(
        &db,
        &NewArrival {
            source: &ev.source,
            external_id: &ev.external_id,
            origin: Origin::Alert,
            words: None,
            event_id: Some(ev.id),
            repo: None,
            service: ev.project.as_deref(),
            agent: None,
        },
    )
    .await?;
    Ok(())
}

/// Assign arrival `id` by its rule now (profiles loaded once).
async fn assign_by_rule(work: &crate::work::pipeline::Ctx, db: &SqlitePool, id: i64) -> Result<()> {
    let learner = crate::skill_learner::open(&work.ws).await?;
    let profiles = crate::work::pipeline::trusted_agent_profiles(work, &learner).await;
    learner.close().await;
    let a = store::arrival(db, id).await?;
    match rules::rule_for(&a, &profiles?) {
        rules::Ruled::Assign(s, rule) => {
            store::assign(db, id, &s, &format!("rule:{rule}"), None).await?;
        }
        rules::Ruled::Unassigned(_) | rules::Ruled::Model => {
            store::settle(db, id, "unassigned", &work.cfg.texts.intake_no_engineer).await?;
        }
    }
    Ok(())
}

/// Record that arrival `id` became run `run`.
pub async fn record_started(ws: &std::path::Path, id: i64, run: i64) -> Result<()> {
    let db = store::open(ws).await?;
    store::started(&db, id, &format!("run:{run}")).await?;
    Ok(())
}

/// `nucleus work start` through intake: the arrival (source `terminal`,
/// the operator's own goal as words), the rule work start → the
/// repository's engineer, and the run, started once.
pub async fn start_work(work: &crate::work::pipeline::Ctx, repo: &str, goal: &str) -> Result<crate::work::Run> {
    let ctx = IntakeCtx::open(work).await?;
    let external = format!("start:{}", uuid::Uuid::new_v4().simple());
    let (id, _) = store::arrive(
        &ctx.db,
        &NewArrival { source: "terminal", external_id: &external, origin: Origin::WorkStart, words: Some(goal), event_id: None, repo: Some(repo), service: None, agent: None },
    )
    .await?;
    let a = store::arrival(&ctx.db, id).await?;
    if let Some(Outcome::Unassigned { text, .. }) = assign(&ctx, &a).await? {
        anyhow::bail!("{text}");
    }
    let a = store::arrival(&ctx.db, id).await?;
    let s = store::assignment(&ctx.db, id).await?.context("the work start was not assigned")?;
    start(&ctx, &a, &s).await?;
    let s = store::assignment(&ctx.db, id).await?.context("the work start has no assignment")?;
    let n: i64 = s.started_ref.as_deref().and_then(|r| r.strip_prefix("run:")).and_then(|n| n.parse().ok()).context("the work start made no run")?;
    crate::work::store::run(&work.db, n).await
}

#[cfg(test)]
mod tests;
