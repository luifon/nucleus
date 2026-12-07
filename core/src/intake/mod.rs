//! Record arrivals and dispatch runs for configured repositories.

pub mod model;
pub mod rules;
pub mod store;
pub mod surfaces;

use anyhow::{Context, Result};
use sqlx::SqlitePool;
use std::sync::Arc;
use store::{Arrival, Assignment, NewArrival, Origin};

/// The kind of work an arrival becomes (a closed list).
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Kind {
    /// A historical assignment for a read-only reply.
    Reply,
    /// A historical assignment for an area agent task.
    Task,
    /// A run that starts in planning for a configured repository.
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
    /// The intake model; `None` in the work tick: the operator's words wait
    /// for a surface that gives one (`nucleus intake --words`; C12's
    /// surfaces).
    pub interpreter: Option<Arc<dyn model::Interpreter>>,
}

impl<'a> IntakeCtx<'a> {
    /// Open intake.db for work without a model interpreter.
    pub async fn open(work: &'a crate::work::pipeline::Ctx) -> Result<IntakeCtx<'a>> {
        let ws = &work.ws;
        Ok(IntakeCtx {
            work,
            db: store::open(ws).await?,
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
    match rules::rule_for(a, &ctx.work.cfg.repos) {
        rules::Ruled::Assign(s, rule) => {
            store::assign(&ctx.db, a.id, &s, &format!("rule:{rule}"), None).await?;
            Ok(None)
        }
        rules::Ruled::Unassigned(why) => {
            let text = match why {
                rules::Unassigned::NoRepository => &t.intake_no_engineer,
                rules::Unassigned::NoOwner => &t.intake_no_owner,
                rules::Unassigned::NoAgent => &t.intake_no_agent,
                rules::Unassigned::EmitterNotAllowed => &t.intake_alert_not_allowed,
            };
            store::settle(&ctx.db, a.id, "unassigned", text).await?;
            Ok(Some(Outcome::Unassigned { arrival: a.id, text: text.clone() }))
        }
        rules::Ruled::Model => {
            let Some(interpreter) = &ctx.interpreter else { return Ok(None) };
            let request = request_for(&ctx.work.cfg.repos, a);
            let raw = interpreter.interpret(&request).await.context("the intake interpreter")?;
            let Some(repo) = model::selected_repo(&raw, &request) else {
                store::settle(&ctx.db, a.id, "unclear", &t.intake_unclear).await?;
                return Ok(Some(Outcome::Unclear { arrival: a.id, text: t.intake_unclear.clone() }));
            };
            let assignment = Assignment {
                kind: Kind::Run,
                profile: repo.into(),
                level: "lead".into(),
                repo: Some(repo.into()),
            };
            let json = serde_json::json!({ "kind": "run", "repo": repo }).to_string();
            store::assign(&ctx.db, a.id, &assignment, "model", Some(&json)).await?;
            Ok(None)
        }
    }
}

pub fn request_for(repos: &[crate::config::WorkRepo], a: &Arrival) -> model::Request {
    model::Request {
        text: crate::work::clip(a.words.as_deref().unwrap_or_default(), model::MAX_WORDS_CHARS),
        origin: a.source.clone(),
        repositories: repos.iter().map(|repo| repo.repo.clone()).collect(),
    }
}

/// Start a run using the arrival's `intake:<id>` event reference. A retry
/// after an interrupted start finds the same run and records it.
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
            let text = "This arrival was assigned to an agent profile that has been retired.";
            store::settle(&ctx.db, a.id, "unassigned", text).await?;
            Ok(Outcome::Unassigned { arrival: a.id, text: text.into() })
        }
    }
}

/// Record a labelled issue's arrival after admission has created its run.
/// A second call for the same label event changes nothing.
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
        match rules::rule_for(&a, &work.cfg.repos) {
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

/// Record an open `alert` event of a script naming a service (the event's
/// project) for the intake history.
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

/// Record a terminal arrival and start its run for the configured repository.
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
