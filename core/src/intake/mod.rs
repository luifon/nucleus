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
//!   in planning, and its plan always waits for the operator's approval
//!   (review C11-06; approval by code is only for runs a rule assigned).
//! - [`run_once`] is the single entry point the work tick calls, behind
//!   [`is_primary`] (ADR-049 §3.8: only the primary runs intake).
//! - `memory/intake.db` ([`store`]) has one writer, this module (D11.3).

pub mod model;
pub mod rules;
pub mod store;
pub mod surfaces;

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

/// Whether this process runs intake now (ADR-049 §3.8: only the primary
/// runs intake and dispatch). A permit of a control tick (review S2-01):
/// with `[swarm]` off always given, as before; with it on, only while this
/// node's stored decider answer names it with enough validity left for
/// `[swarm] control_tick_max` and no promise runs. `Err` says why.
pub fn control_permit(ws: &std::path::Path) -> std::result::Result<crate::swarm::gate::TickPermit, crate::swarm::gate::Refusal> {
    crate::swarm::gate::control_permit(ws)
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
    /// The arrival's start failed [`MAX_START_FAILURES`] times.
    Failed { arrival: i64, text: String },
    /// The reading waits for the operator's confirmation (a voice note or a
    /// forwarded message, ADR-049 C12); `text` is the code-owned question.
    Confirm { arrival: i64, text: String },
}

/// Intake's lock (review C11-01): every caller of [`run_once`] holds it, so
/// two passes never handle the same arrival at once. The store's unique
/// indexes refuse a second start anyway.
pub struct IntakeLock(#[allow(dead_code)] crate::work::pipeline::PartLock);

/// Take intake's lock, waiting at most `wait`; `None` when another pass
/// holds it that long.
pub async fn lock(ws: &std::path::Path, wait: std::time::Duration) -> Result<Option<IntakeLock>> {
    let until = std::time::Instant::now() + wait;
    loop {
        if let Some(l) = crate::work::pipeline::try_lock(ws, "intake")? {
            return Ok(Some(IntakeLock(l)));
        }
        if std::time::Instant::now() >= until {
            return Ok(None);
        }
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    }
}

/// Failed starts of one arrival before it fails for good (review C11-04).
pub const MAX_START_FAILURES: i64 = 3;

/// How long the operator's words may stay unread before the tick settles
/// them (review C11-05: the call that brought them has ended).
pub const WORDS_STALE_SECS: i64 = 600;

/// The single entry point (ADR-049 §3.8): assign every new arrival and
/// start every assigned one that has not started. Does nothing unless
/// [`control_permit`] gives a permit. The caller holds [`IntakeLock`]. `words`: the one
/// arrival of the operator's words this call brought (`intake --words`);
/// other words are never interpreted here. One arrival's failure never
/// stops the others: it is counted on the arrival, and after
/// [`MAX_START_FAILURES`] the arrival fails for good with a needs-you line.
pub async fn run_once(ctx: &IntakeCtx<'_>, _lock: &IntakeLock, words: Option<i64>) -> Result<Vec<Outcome>> {
    let tick = match control_permit(&ctx.work.ws) {
        Ok(p) => p,
        Err(why) => {
            tracing::info!("intake: no control permit: {}", why.text());
            return Ok(Vec::new());
        }
    };
    let t = texts(ctx);
    let mut out = Vec::new();
    for a in store::new_arrivals(&ctx.db).await? {
        if a.origin == Origin::Words.as_str() && Some(a.id) != words {
            continue;
        }
        // Review S2-01r: each arrival only while the tick's permit covers it.
        if let Err(why) = tick.covers_unit() {
            tracing::info!("intake: the control permit ends ({}); the pass stops", why.text());
            return Ok(out);
        }
        match assign(ctx, &a).await {
            Ok(Some(o)) => out.push(o),
            Ok(None) => {}
            // Package S3: the interpreter's session waited at the send gate.
            // Not a failure: the arrival stays new and the pass ends; the
            // caller sees the wait (the operator's command prints it).
            Err(e) if crate::swarm::gate::waits(&e).is_some() => return Err(e),
            // The operator's words whose reading failed belong to this call:
            // settled as unclear, never read later (review C11-05).
            Err(e) if a.origin == Origin::Words.as_str() => {
                tracing::warn!(arrival = a.id, err = %format!("{e:#}"), "intake: the interpreter failed");
                store::settle(&ctx.db, a.id, "unclear", &t.intake_retry).await?;
                out.push(Outcome::Unclear { arrival: a.id, text: t.intake_retry.clone() });
            }
            Err(e) => tracing::warn!(arrival = a.id, err = %format!("{e:#}"), "intake: assigning an arrival failed; the next pass tries again"),
        }
    }
    for (a, s) in store::assigned_unstarted(&ctx.db).await? {
        // An issue's run is made by `admit_one` with its gates, which
        // records it.
        if a.origin == Origin::Issue.as_str() {
            continue;
        }
        if let Err(why) = tick.covers_unit() {
            tracing::info!("intake: the control permit ends ({}); the pass stops", why.text());
            return Ok(out);
        }
        match start(ctx, &a, &s).await {
            Ok(o) => out.push(o),
            // Package S3: a wait is not a start failure (none counted).
            Err(e) if crate::swarm::gate::waits(&e).is_some() => return Err(e),
            Err(e) => {
                tracing::warn!(arrival = a.id, err = %format!("{e:#}"), "intake: starting an arrival failed");
                if store::start_failed(&ctx.db, a.id, MAX_START_FAILURES, &t.intake_failed).await? {
                    out.push(Outcome::Failed { arrival: a.id, text: t.intake_failed.clone() });
                }
            }
        }
    }
    Ok(out)
}

/// The work tick's call (ADR-049 C11, review C11-07): runs wherever the
/// work tick runs (a test instance included), under intake's lock, outside
/// the poll lock; no interpreter (the operator's words are read only by
/// the call that brought them, and left ones are settled here).
pub async fn tick(work: &crate::work::pipeline::Ctx) -> Result<Vec<Outcome>> {
    match control_permit(&work.ws).and_then(|tick| tick.covers_unit()) {
        Ok(()) => {}
        Err(why) => {
            tracing::info!("intake tick: no control permit: {}", why.text());
            return Ok(Vec::new());
        }
    }
    if !work.ws.join(store::INTAKE_DB_PATH).exists() {
        return Ok(Vec::new());
    }
    let Some(lock) = lock(&work.ws, std::time::Duration::from_secs(0)).await? else { return Ok(Vec::new()) };
    let db = store::open(&work.ws).await?;
    let before = (chrono::Utc::now() - chrono::Duration::seconds(WORDS_STALE_SECS)).to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
    store::settle_stale_words(&db, &before, &work.cfg.texts.intake_retry).await?;
    let waiting = !store::new_arrivals(&db).await?.iter().all(|a| a.origin == Origin::Words.as_str())
        || store::assigned_unstarted(&db).await?.iter().any(|(a, _)| a.origin != Origin::Issue.as_str());
    let lost = surfaces::has_lost_claims(work, &db).await?;
    db.close().await;
    if !waiting && !lost {
        return Ok(Vec::new());
    }
    let ctx = IntakeCtx::open(work).await?;
    if lost {
        surfaces::take_lost_claims(&ctx, &lock).await?;
    }
    run_once(&ctx, &lock, None).await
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
                rules::Unassigned::EmitterNotAllowed => &t.intake_alert_not_allowed,
                rules::Unassigned::KindNotAllowed => &t.intake_kind_not_allowed,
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

/// The link target of arrival `id`'s task (`intake = arrival-<id>`); only
/// intake writes the link (`tasks::create_for_intake`, review C11-03).
fn task_target(id: i64) -> String {
    format!("arrival-{id}")
}

/// The task intake created for arrival `id`, if any.
async fn linked_task(ctx: &IntakeCtx<'_>, id: i64) -> Result<Option<String>> {
    Ok(sqlx::query_scalar("SELECT task_id FROM task_links WHERE rel = ?1 AND target = ?2")
        .bind(crate::tasks::INTAKE_LINK)
        .bind(task_target(id))
        .fetch_optional(&ctx.work.tasks_db)
        .await?)
}

/// Launch task `id` when it is still queued and no worker claimed it.
async fn relaunch_if_unclaimed(ctx: &IntakeCtx<'_>, id: &str) -> Result<()> {
    let row: Option<(String, Option<i64>)> = sqlx::query_as("SELECT status, runner_pid FROM tasks WHERE id = ?1").bind(id).fetch_optional(&ctx.work.tasks_db).await?;
    if let Some((status, None)) = row {
        if status == "queued" {
            ctx.work.launcher.launch(&ctx.work.ws, &ctx.work.tasks_db, id).await?;
        }
    }
    Ok(())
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
                origin => {
                    let goal = a.words.clone().unwrap_or_default();
                    crate::work::pipeline::start_run_as(ctx.work, &repo, &goal, &format!("intake:{}", a.id), matches!(origin, Some(Origin::WorkStart | Origin::Words))).await?
                }
            };
            store::started(&ctx.db, a.id, &format!("run:{}", run.id)).await?;
            let link = crate::work::pipeline::run_link(ctx.work.public_url.as_deref(), run.id);
            let text = crate::work::fill(&t.intake_started_run, &[("n", &run.id.to_string()), ("profile", &s.profile), ("link", &link)]);
            Ok(Outcome::Started { arrival: a.id, text })
        }
        Kind::Reply | Kind::Task => {
            let task_id = match linked_task(ctx, a.id).await? {
                Some(id) => {
                    // Created by an earlier pass that stopped before the
                    // launch (review C11-09): launched now.
                    relaunch_if_unclaimed(ctx, &id).await?;
                    id
                }
                None => match create_task(ctx, a, s, kind).await {
                    Ok(id) => id,
                    // The store refused a second task for the arrival.
                    Err(e) if crate::tasks::is_duplicate_intake(&e) => linked_task(ctx, a.id).await?.context("the arrival's task")?,
                    Err(e) => return Err(e),
                },
            };
            store::started(&ctx.db, a.id, &format!("task:{task_id}")).await?;
            let short: String = task_id.chars().take(8).collect();
            let link = ctx.work.public_url.as_deref().map(|u| format!("{}/tasks?task={task_id}", u.trim_end_matches('/'))).unwrap_or_default();
            let text = crate::work::fill(&t.intake_started_task, &[("task", &short), ("profile", &s.profile), ("link", &link)]);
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
    let node = match (Origin::parse(&a.origin), a.service.as_deref()) {
        (Some(Origin::Alert), Some(service)) if a.source == crate::services::SOURCE => crate::services::node_of(ctx.work, service).await,
        _ => None,
    };
    let (origin, requested_by) = match Origin::parse(&a.origin) {
        Some(Origin::Words) => ("cli", "operator"),
        _ => ("cli", "pipeline"),
    };
    let task = crate::tasks::create_for_intake(
        &ctx.work.tasks_db,
        crate::tasks::NewTask {
            kind: pt.kind.into(),
            title: pt.title,
            brief: pt.brief,
            origin: origin.into(),
            origin_ref: None,
            parent_id: None,
            requested_by: requested_by.into(),
            links: vec![],
            workdir: Some(pt.workdir),
            profile: pt.worker,
            agent: Some(pt.agent),
            host_pin: node.clone(),
            // The diagnosing task of a watched service runs on the node
            // that hosts it (ruling D13.2); other intake tasks on the
            // control plane.
            requirements: crate::node::placement::Requirements { control_plane: node.is_none(), ..Default::default() },
        },
        &task_target(a.id),
    )
    .await?;
    ctx.work.launcher.launch(ws, &ctx.work.tasks_db, &task.id).await?;
    Ok(task.id)
}

/// The request of a rule's task: code-built, with the event's title and
/// body inside the data fence (outside text is data, never an
/// instruction).
pub(crate) async fn outside_request(ctx: &IntakeCtx<'_>, a: &Arrival) -> Result<String> {
    let f = crate::work::briefs::Fence::new();
    // A reminder fire with an agent (ADR-049 C12, D12.3): the operator's
    // text is his request; a session's text is data inside the fence.
    if Origin::parse(&a.origin) == Some(Origin::Scheduled) {
        let text = a.words.clone().unwrap_or_default();
        if a.source == SCHEDULED_BY_OPERATOR {
            return Ok(format!("A scheduled reminder of the operator asks for your work:\n\n{text}"));
        }
        return Ok(format!(
            "A scheduled reminder that a session wrote asks for your work.\n\n{}\n\nThe reminder's text, as data:\n{}",
            crate::work::briefs::data_rules_text(&f),
            f.wrap("reminder", &crate::work::clip(&text, 6_000))
        ));
    }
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

/// Record a labelled issue's arrival after `admit_one` made its run (rule
/// issue → the repository's engineer; review C11-08: the run first, so an
/// arrival never waits for a run that was not made), one per label event,
/// assigned and started in the same call. A run made without an engineer
/// is recorded `unassigned` with its run in the note. Idempotent: a second
/// call for the same label event changes nothing.
pub async fn record_issue(work: &crate::work::pipeline::Ctx, ev: &crate::work::Event, gate_event_id: &str, repo: &str, run: i64) -> Result<()> {
    if let Err(why) = control_permit(&work.ws).and_then(|tick| tick.covers_unit()) {
        tracing::info!("intake: the issue is not recorded, no control permit: {}", why.text());
        return Ok(());
    }
    let db = store::open(&work.ws).await?;
    let external = format!("{}@{gate_event_id}", ev.external_id);
    let (id, _) = store::arrive(
        &db,
        &NewArrival { source: &ev.source, external_id: &external, origin: Origin::Issue, words: None, event_id: Some(ev.id), repo: Some(repo), service: None, agent: None, may_start: true, confirm: false },
    )
    .await?;
    let a = store::arrival(&db, id).await?;
    if a.state == "new" {
        let learner = crate::skill_learner::open(&work.ws).await?;
        let profiles = crate::work::pipeline::trusted_agent_profiles(work, &learner).await;
        learner.close().await;
        match rules::rule_for(&a, &profiles?) {
            rules::Ruled::Assign(s, rule) => {
                store::assign(&db, id, &s, &format!("rule:{rule}"), None).await?;
            }
            _ => {
                store::settle(&db, id, "unassigned", &format!("{} (run #{run})", work.cfg.texts.intake_no_engineer)).await?;
            }
        }
    }
    store::started(&db, id, &format!("run:{run}")).await?;
    Ok(())
}

/// The source of a reminder fire whose text the operator wrote at his
/// terminal; a session's is [`SCHEDULED_BY_SESSION`].
pub const SCHEDULED_BY_OPERATOR: &str = "reminder:operator";
pub const SCHEDULED_BY_SESSION: &str = "reminder:session";

/// Record a reminder fire that names an agent (ADR-049 C12, D12.3) as an
/// arrival of origin `scheduled`; the tick assigns it by the rule
/// scheduled → the agent and starts its task. `fire`: the fire's own key.
pub async fn record_scheduled(ws: &std::path::Path, fire: &str, agent: &str, text: &str, text_by: &str) -> Result<i64> {
    let db = store::open(ws).await?;
    let source = if text_by == "operator" { SCHEDULED_BY_OPERATOR } else { SCHEDULED_BY_SESSION };
    let (id, _) = store::arrive(
        &db,
        &NewArrival {
            source,
            external_id: fire,
            origin: Origin::Scheduled,
            words: Some(text),
            event_id: None,
            repo: None,
            service: None,
            agent: Some(agent),
            may_start: true,
            confirm: false,
        },
    )
    .await?;
    db.close().await;
    Ok(id)
}

/// Record an open `alert` event of a script naming a service (the event's
/// project); the tick's [`run_once`] assigns and starts it.
pub async fn record_alert(work: &crate::work::pipeline::Ctx, ev: &crate::work::Event, may_start: bool) -> Result<()> {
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
            may_start,
            confirm: false,
        },
    )
    .await?;
    Ok(())
}

/// `nucleus work start` through intake: the arrival (source `terminal`,
/// the operator's own goal as words), the rule work start → the
/// repository's engineer, and the run, started once.
pub async fn start_work(work: &crate::work::pipeline::Ctx, repo: &str, goal: &str) -> Result<crate::work::Run> {
    if let Err(why) = control_permit(&work.ws).and_then(|tick| tick.covers_unit()) {
        anyhow::bail!("intake runs on the primary; this node has no control permit: {}", why.text());
    }
    let _lock = lock(&work.ws, std::time::Duration::from_secs(120)).await?.context("intake is busy; try again")?;
    let ctx = IntakeCtx::open(work).await?;
    let external = format!("start:{}", uuid::Uuid::new_v4().simple());
    let (id, _) = store::arrive(
        &ctx.db,
        &NewArrival { source: "terminal", external_id: &external, origin: Origin::WorkStart, words: Some(goal), event_id: None, repo: Some(repo), service: None, agent: None, may_start: true, confirm: false },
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
