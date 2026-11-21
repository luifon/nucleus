//! The steps and operator actions of every run (ADR-049 §3, packages P3 and
//! P11): runs from an issue and runs `nucleus work start` creates. A run
//! moves queued → planning (the lead's read-only clone is made), the lead
//! proposes a plan as data ([`crate::work::planning`]), and the operator
//! approves it once (or code does, under the auto-start rule), which moves
//! the run to building with its items in `waiting`; `run.rs` builds, joins,
//! tests, reviews and publishes. For an issue run the hidden-content check
//! runs before the clone and before every lead turn, after a live read of
//! the issue ([`agent_source`]), and the lead's brief carries the issue
//! only inside the data fence.
//!
//! Every state change goes through `store::advance_run` (the run table) or
//! the store's planning transactions. Operator decisions reach these
//! functions from the CLI, the dashboard and the WhatsApp interpreter
//! through the same `pipeline` entry points as the issue pipeline.

use super::*;
use crate::work::planning::{self, Plan, PlanRules, ResultMode};
use crate::work::run_state::{RunEvent as RE, RunState as RS, Who};

/// The lead's clone (`<clones_dir>/<repo>/item-<n>`).
pub(super) fn lead_clone(ctx: &Ctx, run: &Run) -> Result<PathBuf> {
    Ok(git::worktree_path(&clones_dir(ctx)?, &run.repo, run.id))
}

fn state_of(run: &Run) -> Result<RS> {
    run.run_state().with_context(|| format!("run #{} has an unknown state {:?}", run.id, run.stage))
}

/// One step of a run on the run states, with the issue pipeline's error
/// policy: an error is retried at the next tick, the third in a row fails
/// the run (`step_failed`).
pub(super) async fn step_run(ctx: &Ctx, run: &Run, r: &mut TickReport) {
    let before = run.stage.clone();
    let res = async {
        let state = state_of(run)?;
        // The source changed under the run (the stored event the last poll
        // saw): closed, the label removed, the bound text edited. A run in
        // review or finished is moved only by its pull request.
        if !state.is_terminal() && state != RS::InReview && stored_source_moved(ctx, run).await? {
            return Ok(());
        }
        // Migration 26 (review P11-02): an earlier build may have opened a
        // pull request on the run's old branch; it is looked up before the
        // run takes any step.
        if matches!(state, RS::Queued | RS::Planning | RS::Building | RS::Testing | RS::Reviewing | RS::Publishing) {
            if let Some(old) = store::publication_lookup(&ctx.db, run.id).await? {
                look_up_publication(ctx, run, state, old).await?;
                return Ok(());
            }
        }
        if matches!(state, RS::Building | RS::Testing | RS::Reviewing | RS::Publishing)
            && super::run::recover_after_takeover(ctx, run, state).await?
        {
            return Ok(());
        }
        match state {
            RS::Queued => step_queued(ctx, run).await,
            RS::Planning => {
                step_planning(ctx, run).await?;
                // A turn just ended: take the next step at once (a refused
                // plan's retry turn starts now).
                let now = store::run(&ctx.db, run.id).await?;
                if run.current_task_id.is_some() && now.current_task_id.is_none() && now.run_state() == Some(RS::Planning) {
                    step_planning(ctx, &now).await?;
                }
                Ok(())
            }
            // The run driver dispatches the items of a building run (P5).
            RS::Building => super::run::step_building(ctx, run).await,
            // Tests, review and the gates on the joined work (P9).
            RS::Testing => super::run::step_testing(ctx, run).await,
            RS::Reviewing => super::run::step_reviewing(ctx, run).await,
            RS::Publishing => super::run::step_publishing(ctx, run).await,
            // The pull request of a draft-pull-request run (and one closed
            // without a merge, for 30 days) is read at the poll interval.
            RS::InReview => step_in_review(ctx, run).await,
            RS::NotMerged if not_merged_watched(run) => step_in_review(ctx, run).await,
            _ => Ok(()),
        }
    }
    .await;
    match res {
        // Package S3: an outward act of the step waited at the send gate.
        // Not an error: no step error is counted, the run's failure path is
        // not taken, and `work show` names the wait.
        Err(e) if crate::swarm::gate::waits(&e).is_some() => {
            let w = crate::swarm::gate::waits(&e).map(|w| w.to_string()).unwrap_or_default();
            tracing::info!(run = run.id, wait = %w, "work: a step waits at the send gate");
            let _ = store::set_gate_wait(&ctx.db, run.id, &w).await;
        }
        Ok(()) => {
            let _ = store::clear_gate_wait(&ctx.db, run.id).await;
            if let Ok(now) = store::run(&ctx.db, run.id).await {
                if run.step_errors > 0 && now.stage == before {
                    let _ = store::update_run_in(&ctx.db, run.id, state_of(&now).unwrap_or(RS::Queued), vec![("step_errors", 0i64.into())]).await;
                }
                if now.stage != before {
                    r.steps.push(format!("#{} {} → {}", run.id, before, now.stage));
                }
            }
        }
        Err(e) if e.downcast_ref::<SlotTaken>().is_some() => {
            tracing::info!(run = run.id, "work: another process started this run's lead task");
        }
        Err(e) => {
            let msg = format!("{e:#}");
            r.errors.push(format!("#{} {}: {msg}", run.id, run.stage));
            let Ok(from) = state_of(run) else { return };
            let errors = run.step_errors + 1;
            let fatal = e.downcast_ref::<Fatal>().is_some() || e.downcast_ref::<super::super::tools::ToolChanged>().is_some();
            if fatal || errors >= MAX_STEP_ERRORS {
                let _ = fail(ctx, run, from, &msg).await;
            } else {
                let _ = store::update_run_in(
                    &ctx.db,
                    run.id,
                    from,
                    vec![("step_errors", errors.into()), ("error", format!("attempt {errors}: {msg}").into())],
                )
                .await;
            }
        }
    }
}

pub(super) async fn fail(ctx: &Ctx, run: &Run, from: RS, error: &str) -> Result<()> {
    stop_task(ctx, run).await;
    let mut set = vec![("error", Val::from(clip(error, 2_000))), ("current_task_id", Val::Text(None))];
    if let Some(t) = &run.current_task_id {
        set.push(("last_task_id", t.clone().into()));
    }
    if store::advance_run(&ctx.db, run.id, from, RE::StepFailed, Who::Code, error, set, None).await? {
        let it = store::run(&ctx.db, run.id).await?;
        let notice = stop_notice(ctx, &it, crate::work::notice::StopReason::StepFailed).await;
        note(ctx, run.id, &fill_vars(&ctx.cfg.texts.item_failed, &run_vars(ctx, &it)), Some(notice)).await?;
    }
    Ok(())
}

/// Queued: for an issue run, read the issue live and run the
/// hidden-content check first (a hold stops the run before the clone and
/// before any agent); then fetch the mirror and make the lead's read-only
/// clone, then planning. A goal the operator typed has no issue text.
pub(super) async fn step_queued(ctx: &Ctx, run: &Run) -> Result<()> {
    if agent_source(ctx, run, "the clone").await?.is_none() {
        return Ok(());
    }
    let repo = repo_cfg(ctx, run)?;
    let wd = clones_dir(ctx)?;
    let remote = remote_for(ctx, &run.repo)?;
    // A changed git or gh is not started; the run fails at once (the run
    // table has no blocked state before planning).
    ctx.tools.verify().map_err(|why| anyhow::Error::new(super::super::tools::ToolChanged(format!("{why} (checked before the fetch); nothing was run"))))?;
    let mirror = git::sync_mirror(&wd, &run.repo, &remote).await?;
    let base_ref = git::default_branch(&mirror, &remote, repo.default_branch.as_deref()).await?;
    let wt = lead_clone(ctx, run)?;
    let (base_sha, _) = git::prepare_clone(&mirror, &wt, &base_ref, run.id, None).await?;
    store::advance_run(
        &ctx.db,
        run.id,
        RS::Queued,
        RE::Prepared,
        Who::Code,
        "mirror fetched, read-only clone made; the lead plans",
        vec![("base_ref", base_ref.into()), ("base_sha", base_sha.into()), ("current_task_id", Val::Text(None))],
        None,
    )
    .await?;
    Ok(())
}

/// What a plan may contain for the run's repository.
pub(super) fn plan_rules(ctx: &Ctx, run: &Run) -> Result<PlanRules> {
    let repo = repo_cfg(ctx, run)?;
    Ok(PlanRules {
        max_items: ctx.cfg.max_items_per_run,
        allow_merge: repo.allow_merge,
        multi_item: repo.allows_multi_item_plans(),
        max_chars: briefs::PLAN_LIMIT,
    })
}

/// Planning: start a lead turn when a message waits for it, record a
/// finished one.
async fn step_planning(ctx: &Ctx, run: &Run) -> Result<()> {
    match task_state(ctx, run).await? {
        TaskState::Running => Ok(()),
        TaskState::Done { id, result } => finish_lead_turn(ctx, run, &id, &result).await,
        // A lead turn that ended without an answer fails the run at once,
        // as a failed eval or refinement worker did; a retry starts the next
        // turn, which reads the same messages.
        // The recorded model could not start (review C2-01): the turn is
        // not an answer and the run does not fail; the next tick starts the
        // turn again on the level's next entry.
        TaskState::Refused { id, why } => {
            store::unread(&ctx.db, run.id, &id).await?;
            store::update_run_in(&ctx.db, run.id, RS::Planning, vec![("current_task_id", Val::Text(None)), ("last_task_id", id.into())]).await?;
            tracing::warn!(run = run.id, why = %clip(&why, 300), "work: the lead's model could not start; a new choice follows");
            Ok(())
        }
        // An install stopped the lead's worker: the turn starts again at
        // the next step and reads the same messages; the run does not fail.
        TaskState::StoppedByInstall { id } => {
            store::unread(&ctx.db, run.id, &id).await?;
            store::update_run_in(&ctx.db, run.id, RS::Planning, vec![("current_task_id", Val::Text(None)), ("last_task_id", id.into())]).await?;
            Ok(())
        }
        TaskState::Ended { id, why } => {
            store::unread(&ctx.db, run.id, &id).await?;
            store::update_run_in(&ctx.db, run.id, RS::Planning, vec![("current_task_id", Val::Text(None)), ("last_task_id", id.into())]).await?;
            let now = store::run(&ctx.db, run.id).await?;
            fail(ctx, &now, RS::Planning, &format!("the lead's turn did not answer ({why})")).await
        }
        TaskState::None => {
            let thread = store::messages(&ctx.db, run.id).await?;
            let pending = store::pending_agent_message(&thread);
            if store::lead_waits_for_operator(&thread) {
                return Ok(());
            }
            // The issue read live, the hidden-content check, then the brief
            // (the issue inside the fence), then a second read right
            // before the task starts.
            let Some((goal, first)) = agent_source(ctx, run, "the lead's turn").await? else { return Ok(()) };
            let rules = plan_rules(ctx, run)?;
            let lead = briefs::LeadRules {
                max_items: rules.max_items,
                modes: ResultMode::ALL
                    .into_iter()
                    .filter(|m| *m != ResultMode::Merge || rules.allow_merge)
                    .map(ResultMode::as_str)
                    .collect(),
                multi_item: rules.multi_item,
            };
            let up_to = pending.unwrap_or(0);
            let brief = match briefs::lead_brief(run, &goal, &thread, up_to, &lead) {
                Ok(b) => b,
                Err(e) => return block(ctx, run, RS::Planning, RE::PlanRefusedNoRetryLeft, &e.to_string()).await,
            };
            if !source_unchanged(ctx, run, "the lead's turn", &first).await? {
                return Ok(());
            }
            let task = start_lead_task(ctx, run, brief, &lead_clone(ctx, run)?).await?;
            if up_to > 0 {
                store::mark_read(&ctx.db, run.id, up_to, &task).await?;
            }
            Ok(())
        }
    }
}

/// Migration 26's lookup (review P11-02) of run `run`, in `state`, whose
/// old pull-request branch is `old` (`runs.publication_lookup`): migration 25 moved
/// it on without a recorded pull request, and the old code may have opened
/// one before it stopped. With the existing lookup (the configured
/// repository, the authenticated account, the old branch):
/// - found: the run records it and goes to in review on it; nothing is
///   pushed; the issue comment is posted unless it exists (by its marker);
/// - not found, and the old branch does not exist at the remote: the
///   lookup is cleared and the run continues as migration 25 intended;
/// - anything else (the branch exists without a pull request, the lookup
///   fails): the run is blocked with the reason, nothing is published, and
///   a retry looks again.
pub(super) async fn look_up_publication(ctx: &Ctx, run: &Run, state: RS, old: String) -> Result<()> {
    let first = match live_gate(ctx, run, "the publication lookup", None).await? {
        Gate::Pass { rev, .. } => rev,
        Gate::Stopped | Gate::Changed => return Ok(()),
    };
    let unclear = |why: String| async move {
        block(ctx, run, state, RE::PublicationUnclear, &format!("publication-unclear: {why}; nothing was published. Look at the branch on GitHub, delete it or open its pull request, then retry")).await
    };
    let viewer = match ctx.viewer().await {
        Ok(v) => v.to_string(),
        Err(e) => return unclear(format!("the account could not be read for the lookup of {old} ({e:#})")).await,
    };
    let found = match github::find_pr(&*ctx.gh, &run.repo, &old, &viewer).await {
        Ok(f) => f,
        Err(e) => return unclear(format!("the pull request lookup on {old} failed ({})", clip(&format!("{e:#}"), 300))).await,
    };
    if let Some(url) = found {
        let ev = store::event(&ctx.db, run.event_id).await?;
        let Some(c) = post_issue_comment(ctx, run, &ev, &url, &first).await? else {
            // The comment was refused or the source changed: the step ends
            // here; a refusal of the comment is retried at the next tick.
            return Ok(());
        };
        let mut set = c.set;
        set.push(("pr_url", url.clone().into()));
        set.push(("branch", old.clone().into()));
        set.push(("publication_lookup", Val::Text(None)));
        set.push(("current_task_id", Val::Text(None)));
        let why = format!("the draft pull request {url} that an earlier build opened on {old} was found; nothing is pushed again");
        if store::advance_run(&ctx.db, run.id, state, RE::EarlierPrFound, Who::Code, &why, set, None).await? {
            // Nothing more is built for a run whose work is in review.
            stop_task(ctx, run).await;
            for it in store::items(&ctx.db, run.id).await? {
                if let Some(t) = it.current_task_id.as_deref().filter(|t| store::claim_age_secs(t).is_none()) {
                    if let Err(e) = tasks::request_cancel(&ctx.ws, &ctx.tasks_db, &ctx.tasks_cfg, t, &tasks::Scope::Operator).await {
                        tracing::warn!(run = run.id, err = %format!("{e:#}"), "work: cancelling a builder of a run found in review failed");
                    }
                }
            }
            let it = store::run(&ctx.db, run.id).await?;
            note(ctx, run.id, &c.note, None).await?;
            let notice = finished_notice(ctx, &it, crate::work::notice::ResultKind::EarlierPrFound).await;
            note_once(ctx, run.id, &format!("✅ {why}."), &format!("finished:{}", run.id), Some(notice)).await?;
        }
        return Ok(());
    }
    let wd = clones_dir(ctx)?;
    let remote = remote_for(ctx, &run.repo)?;
    let at = match git::open_mirror(&wd, &run.repo, &remote).await {
        Ok(mirror) => git::remote_branch(&mirror, &remote, &old).await,
        Err(e) => Err(e),
    };
    match at {
        Ok(None) => {
            store::update_run_in(&ctx.db, run.id, state, vec![("publication_lookup", Val::Text(None))]).await?;
            note_once(
                ctx,
                run.id,
                &format!("ℹ️ No pull request and no branch {old} exist from an earlier build; the run continues."),
                &format!("lookup:{}", run.id),
                None,
            )
            .await?;
            Ok(())
        }
        Ok(Some(sha)) => unclear(format!("the branch {old} that an earlier build pushed exists at {} without a pull request", &sha[..12.min(sha.len())])).await,
        Err(e) => unclear(format!("the remote branch {old} could not be read ({})", clip(&format!("{e:#}"), 300))).await,
    }
}

/// Block a run in `from` by `ev` (a code event that leads to blocked) and
/// tell the operator through the existing blocked notice.
pub(super) async fn block(ctx: &Ctx, run: &Run, from: RS, ev: RE, why: &str) -> Result<()> {
    if store::advance_run(&ctx.db, run.id, from, ev, Who::Code, why, vec![("error", why.into())], None).await? {
        let it = store::run(&ctx.db, run.id).await?;
        // The reason kind of the stop event (a closed list); `why` stays in
        // the stored reason and on the run page.
        let kind = crate::work::notice::StopReason::of(ev.kind()).unwrap_or(crate::work::notice::StopReason::StepFailed);
        let notice = stop_notice(ctx, &it, kind).await;
        note(ctx, run.id, &fill_vars(&ctx.cfg.texts.item_blocked, &run_vars(ctx, &it)), Some(notice)).await?;
    }
    Ok(())
}

/// The lead's task: a read-only session with the repository engineer's
/// profile (ADR-042), in the lead's clone, as a child of the run's last
/// task. Its title is code-owned.
async fn start_lead_task(ctx: &Ctx, run: &Run, brief: String, workdir: &Path) -> Result<String> {
    let ev = store::event(&ctx.db, run.event_id).await?;
    // The lead's session is of level lead (ADR-049 §4.1, C2): the choice
    // is made here and recorded in the task's links.
    let Some(choice) = choose_session(ctx, run.id, None, store::ChoiceRole::Lead, "lead").await? else {
        return Err(anyhow::Error::new(SlotTaken));
    };
    let links = vec![("work".to_string(), run.tag()), ("event".to_string(), event_ref(&ev))];
    let agent = engineer_agent(ctx, run).await?;
    let Some(claim) = store::claim_task_slot(&ctx.db, run.id, RS::Planning.as_str()).await? else {
        return Err(anyhow::Error::new(SlotTaken));
    };
    let created = tasks::create_dispatched(
        &ctx.tasks_db,
        NewTask {
            kind: "work-lead".into(),
            title: format!("Run #{} — plan", run.id),
            brief,
            origin: "pipeline".into(),
            origin_ref: Some(format!("work:{}", run.id)),
            parent_id: run.last_task_id.clone(),
            requested_by: "pipeline".into(),
            links,
            workdir: Some(workdir.to_path_buf()),
            profile: WorkerProfile::ReadOnly,
            agent,
            host_pin: None,
            requirements: Default::default(),
        },
        &choice.links("lead"),
    )
    .await;
    let task = match created {
        Ok(t) => t,
        Err(e) => {
            store::release_claim(&ctx.db, run.id, &claim).await?;
            return Err(e);
        }
    };
    if !store::bind_claimed_task(&ctx.db, run.id, &claim, &task.id).await? {
        let _ = tasks::request_cancel(&ctx.ws, &ctx.tasks_db, &ctx.tasks_cfg, &task.id, &Scope::Operator).await;
        bail!("run #{} left planning while its lead task was created", run.id);
    }
    store::add_lead_task(&ctx.db, run.id, &task.id).await?;
    store::record_choice(&ctx.db, run.id, None, &task.id, store::ChoiceRole::Lead, "lead", &choice).await?;
    ctx.launcher.launch(&ctx.ws, &ctx.tasks_db, &task.id).await?;
    tracing::info!(run = run.id, task = task.short_id(), "work: lead task started");
    Ok(task.id)
}

/// Record a finished lead turn. A plan block is parsed and checked
/// ([`planning::parse_plan`]): a valid plan becomes the next version (its
/// code-rendered text and its JSON), with the plan-ready notice, and is
/// approved at once when the auto-start rule holds; an invalid plan never
/// becomes a version: the reason goes to the thread for the lead's next
/// turn (at most `MAX_PLAN_RETRIES` in a row), then the run is blocked. A
/// reply without a plan (a question) waits for the operator.
async fn finish_lead_turn(ctx: &Ctx, run: &Run, task: &str, result: &str) -> Result<()> {
    let t = &ctx.cfg.texts;
    let next = run.plan_version + 1;
    let label = planning::plan_label(next);
    let (shown, block) = planning::split_plan(result, &label);
    let reply_ref = format!("task:{task}");
    let note_ref = format!("plan-refused:{task}");
    let mut set = vec![("current_task_id", Val::Text(None)), ("last_task_id", task.to_string().into())];
    let rules = plan_rules(ctx, run)?;
    let parsed = block.as_deref().map(|b| planning::parse_plan(b, &rules));
    // Approval by code (review P11-04) applies only to the run's first plan
    // and only while the operator has written nothing in the run: a later
    // plan version, or one after his words, waits for him. Its inputs are
    // the lead's assessment of the issue text, as the old evaluation's were.
    let operator_wrote = store::messages(&ctx.db, run.id).await?.iter().any(|m| m.author == "operator");
    // A run whose arrival the intake model read always waits for the
    // operator's approval of its plan (review C11-06); approval by code
    // stays for runs a rule assigned.
    let code_may_approve = next == 1 && !operator_wrote && !from_model_reading(ctx, run).await?;
    // Lead text never becomes interactive (review P3-03): option blocks are
    // removed and any other canvas markup made inert before storage.
    let body = inert_lead_text(planning::replace_shown_plan(&shown, &label, "").trim());
    let mut accepted: Option<(Plan, String, String)> = None;
    let mut refusal = None;
    let (notice, note_text, retry) = match parsed {
        Some(Ok(plan)) => {
            set.push(("plan_draft", planning::render(&plan).into()));
            set.push(("plan_version", next.into()));
            set.push(("plan_refused_chars", Val::Int(None)));
            set.push(("plan_refusals", 0i64.into()));
            let auto = code_may_approve && planning::approved_by_code(&plan, ctx.cfg.min_confidence, &crate::models::table_at(&ctx.ws)?);
            let n = (!auto).then_some(());
            let notice = match n {
                Some(()) => Some(plan_ready_notice(ctx, run, task, crate::work::notice::WaitKind::Plan).await),
                None => None,
            };
            let text = planning::render(&plan);
            let json = serde_json::to_string(&plan)?;
            accepted = Some((plan, text, json));
            (notice, None, false)
        }
        Some(Err(refused)) => {
            let refusals = run.plan_refusals + 1;
            let retry = refusals <= MAX_PLAN_RETRIES;
            set.push(("plan_refusals", refusals.into()));
            // The code-owned rule is the note's line; the parser's detail
            // (which can quote the lead) is its details, which the lead's next
            // brief shows inside the data fence with the whole note.
            let why = refused.rule.clone();
            let vars = [("reason", why.clone()), ("count", refusals.to_string()), ("max", MAX_PLAN_RETRIES.to_string())];
            let vars: Vec<(&str, &str)> = vars.iter().map(|(k, v)| (*k, v.as_str())).collect();
            let mut text = one_line(&fill(if retry { &t.run_plan_refused } else { &t.run_plan_refused_stopped }, &vars));
            if let Some(d) = &refused.detail {
                text.push_str(&format!("\nParser detail: {}", one_line(d)));
            }
            tracing::warn!(run = run.id, refusals, reason = %why, "work: the lead's plan was refused");
            refusal = Some(if retry { (RE::PlanRefused, why) } else { (RE::PlanRefusedNoRetryLeft, why) });
            (None, Some(text), retry)
        }
        None => {
            set.push(("plan_refusals", 0i64.into()));
            (Some(plan_ready_notice(ctx, run, task, crate::work::notice::WaitKind::Question).await), None, false)
        }
    };
    let carried = accepted.as_ref().map(|_| next);
    let mut messages = vec![(
        NewMessage { author: "agent", via: "pipeline", body: &body, external_ref: Some(&reply_ref), pending_agent: false, notice: notice.clone() },
        carried,
    )];
    let blocked_notice = match &refusal {
        Some((RE::PlanRefusedNoRetryLeft, _)) => {
            // The run is blocked by this turn (logged before the messages):
            // the notice names that state.
            let stopped = Run { stage: RS::Blocked.as_str().into(), failed_stage: Some(RS::Planning.as_str().into()), ..run.clone() };
            Some(stop_notice(ctx, &stopped, crate::work::notice::StopReason::PlanRefused).await)
        }
        _ => None,
    };
    if let Some(text) = &note_text {
        messages.push((
            NewMessage { author: "nucleus", via: "pipeline", body: text, external_ref: Some(&note_ref), pending_agent: retry, notice: blocked_notice },
            None,
        ));
    }
    let refusal_reason = refusal.as_ref().map(|(_, why)| format!("plan refused: {why}"));
    let turn = store::LeadTurn {
        messages,
        plan: accepted.as_ref().map(|(_, text, json)| (next, text.as_str(), json.as_str())),
        set,
        refusal: refusal.as_ref().map(|(ev, _)| (*ev, refusal_reason.as_deref().unwrap_or_default())),
    };
    if !store::record_lead_turn(&ctx.db, run.id, task, turn).await? {
        tracing::info!(run = run.id, task, "work: a lead reply arrived after the run moved on; not recorded");
        return Ok(());
    }
    if let Some((plan, text, _)) = accepted {
        if code_may_approve && planning::approved_by_code(&plan, ctx.cfg.min_confidence, &crate::models::table_at(&ctx.ws)?) {
            let run = store::run(&ctx.db, run.id).await?;
            if approve_version(ctx, &run, next, &plan, &text, Who::Code, "the auto-start rule", None).await? {
                note(ctx, run.id, &fill(&t.run_plan_approved_by_code, &[("version", &next.to_string())]), None).await?;
            }
        }
    }
    Ok(())
}

/// `text` on one line (newlines and other control characters as spaces).
fn one_line(text: &str) -> String {
    text.chars().map(|c| if c.is_control() { ' ' } else { c }).collect::<String>().split_whitespace().collect::<Vec<_>>().join(" ")
}

/// A lead's reply as stored: complete canvas blocks replaced by a code-owned
/// line, and every remaining `<canvas` (a block left open, a response tag)
/// changed so that no renderer reads it as markup. The only options in a
/// run are the code-built decision board.
pub(super) fn inert_lead_text(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    loop {
        let lower = rest.to_ascii_lowercase();
        let Some(start) = lower.find("<canvas") else { break };
        let close = lower[start..].find("</canvas>");
        out.push_str(&rest[..start]);
        match close {
            Some(len) if !lower[start..start + len].starts_with("<canvas-response") => {
                out.push_str("[an option block was removed: decisions come from the decision board]");
                rest = &rest[start + len + "</canvas>".len()..];
            }
            _ => {
                out.push('\u{2039}');
                rest = &rest[start + 1..];
            }
        }
    }
    out.push_str(rest);
    out
}

/// The plan of version `version` of `run`, read back from its stored JSON
/// and checked again against the repository's current rules.
async fn stored_plan(ctx: &Ctx, run: &Run, version: i64) -> Result<std::result::Result<(Plan, String), String>> {
    let Some(json) = store::plan_json(&ctx.db, run.id, version).await? else {
        return Ok(text_plan(ctx, run, version).await?.ok_or_else(|| format!("plan v{version} of #{} has no stored plan", run.id)));
    };
    let plan: Plan = serde_json::from_str(&json).context("a stored plan is not the plan format")?;
    if let Err(why) = planning::check(&plan, &plan_rules(ctx, run)?).map_err(|r| r.rule) {
        return Ok(Err(format!("plan v{version} no longer fits this repository's settings: {why}")));
    }
    let text = planning::render(&plan);
    Ok(Ok((plan, text)))
}

/// A plan version written as text by the issue pipeline's refinement agent
/// before migration 25 (no plan data): approved, it makes a run of one
/// item, result mode draft pull request, whose goal is the plan's text
/// whole (plan §2.4), at level hard, and never by the auto-start rule.
/// Checked as `planning::check` checks a plan's fields (review P11-11): the
/// title keeps no control or direction-changing character; a goal over
/// `briefs::PLAN_LIMIT` characters, or with such a character, is not
/// approvable (`None`).
async fn text_plan(ctx: &Ctx, run: &Run, version: i64) -> Result<Option<(Plan, String)>> {
    let text = store::plan_versions(&ctx.db, run.id).await?.into_iter().find(|p| p.version == version).map(|p| p.text);
    let Some(text) = text.filter(|t| !t.trim().is_empty()) else { return Ok(None) };
    if text.chars().count() > briefs::PLAN_LIMIT || text.chars().any(|c| planning::unsafe_char(c, true)) {
        tracing::warn!(run = run.id, version, "work: a text plan is over the plan limit or has an unsafe character; not approvable");
        return Ok(None);
    }
    let title: String = run.title.chars().filter(|c| !planning::unsafe_char(*c, false)).take(planning::TITLE_MAX_CHARS).collect();
    let title = if title.trim().is_empty() { format!("Run #{}", run.id) } else { title };
    let plan = Plan {
        result_mode: ResultMode::DraftPr,
        criteria: planning::PlanCriteria { change_size: "medium".into(), schema_impact: false, security_impact: false, public_api_impact: false, confidence: 0.0 },
        items: vec![planning::PlanItem { key: "item-1".into(), title, goal: text, level: "hard".into(), depends_on: vec![] }],
    };
    let rendered = planning::render(&plan);
    Ok(Some((plan, rendered)))
}

/// Approve `version` in the store; false when the run changed.
#[allow(clippy::too_many_arguments)]
async fn approve_version(
    ctx: &Ctx,
    run: &Run,
    version: i64,
    plan: &Plan,
    text: &str,
    who: Who,
    via: &str,
    cause: Option<&str>,
) -> Result<bool> {
    // The plan names no paths: forcing `branch` for a run that touches
    // installation is decided by the package that knows the changed files.
    let mode = plan.result_mode.as_str();
    store::approve_run_plan(
        &ctx.db,
        run.id,
        store::PlanApproval {
            version,
            who,
            via,
            cause,
            result_mode: mode,
            result_applied: mode,
            text,
            items: planning::new_items(plan),
            max_items: ctx.cfg.max_items_per_run,
        },
    )
    .await
}

/// The operator approves plan `version` (the latest when `None`) of a run
/// in planning: bound to that version and to no running lead turn, in the
/// statement that changes the state.
pub(super) async fn approve(ctx: &Ctx, run: &Run, version: Option<u32>, via: &str, cause: Option<&str>) -> Result<Run> {
    let n = run.id;
    let vars = run_vars(ctx, run);
    if run.run_state() != Some(RS::Planning) {
        return refuse(fill_vars(&ctx.cfg.texts.not_in_planning, &vars));
    }
    if run.current_task_id.is_some() {
        return refuse(fill_vars(&ctx.cfg.texts.lead_busy, &vars));
    }
    if run.plan_version == 0 || run.plan_draft.is_none() {
        return refuse(fill_vars(&ctx.cfg.texts.no_plan, &vars));
    }
    if let Some(v) = version {
        if v as i64 != run.plan_version {
            return refuse(format!("Plan v{v} is not the latest plan of #{n}; the latest is v{}.", run.plan_version));
        }
    }
    let (plan, text) = match stored_plan(ctx, run, run.plan_version).await? {
        Ok(p) => p,
        Err(why) => return refuse(why),
    };
    if !approve_version(ctx, run, run.plan_version, &plan, &text, Who::Operator, via, cause).await? {
        return refuse(format!("#{n} changed while approving (a new plan, or the lead started a reply); look at it again."));
    }
    let it = store::run(&ctx.db, n).await?;
    let v = run.plan_version.to_string();
    let count = plan.items.len().to_string();
    note(
        ctx,
        n,
        &fill(&ctx.cfg.texts.run_plan_approved, &[("version", &v), ("via", via), ("mode", plan.result_mode.as_str()), ("count", &count)]),
        None,
    )
    .await?;
    Ok(it)
}

pub(super) async fn cancel(ctx: &Ctx, run: &Run, via: &str, cause: Option<&str>) -> Result<Run> {
    let n = run.id;
    let from = state_of(run)?;
    if from.is_terminal() {
        return refuse(format!("#{n} is already {}.", run.stage));
    }
    stop_task(ctx, run).await;
    let moved = store::advance_run(
        &ctx.db,
        n,
        from,
        RE::Cancel,
        Who::Operator,
        &format!("cancelled via {via}"),
        vec![("current_task_id", Val::Text(None))],
        cause,
    )
    .await?;
    if !moved {
        return refuse(format!("#{n} changed while cancelling; look at it again."));
    }
    let it = store::run(&ctx.db, n).await?;
    // Its builders stop, their clones and refs are removed; what a crash or
    // a concurrent bind leaves here the next tick reconciles (P5-04).
    if let Err(e) = super::run::reconcile_finished(ctx, &it).await {
        tracing::warn!(run = n, "work: reconciling the cancelled run's items failed; the next tick repeats it: {e:#}");
    }
    note(ctx, n, &fill_vars(&ctx.cfg.texts.item_cancelled, &run_vars(ctx, &it)), None).await?;
    if let Err(e) = cleanup(ctx, &it).await {
        tracing::warn!(run = n, "work: removing the lead's clone failed: {e:#}");
    }
    Ok(it)
}

/// Retry a failed or blocked run: back to the state it stopped in, never a
/// later one (the run table refuses any other).
pub(super) async fn retry(ctx: &Ctx, run: &Run, via: &str) -> Result<Run> {
    let n = run.id;
    let from = state_of(run)?;
    if !matches!(from, RS::Failed | RS::Blocked) {
        return refuse(format!("#{n} has not failed and is not blocked (it is {}).", run.stage));
    }
    let Some(stopped_in) = run.failed_stage.as_deref().and_then(RS::parse) else {
        return refuse(format!("#{n} has no record of the state it stopped in."));
    };
    store::advance_run(
        &ctx.db,
        n,
        from,
        RE::Retry { stopped_in },
        Who::Operator,
        &format!("retry via {via}"),
        vec![("step_errors", 0i64.into()), ("plan_refusals", 0i64.into()), ("review_refusals", 0i64.into()), ("current_task_id", Val::Text(None))],
        None,
    )
    .await?;
    if stopped_in == RS::Building {
        super::run::retry_failed_items(ctx, run).await?;
    }
    if stopped_in == RS::Planning {
        store::add_message(
            &ctx.db,
            n,
            NewMessage { author: "nucleus", via: "pipeline", body: &ctx.cfg.texts.run_retried_planning, external_ref: None, pending_agent: true, notice: None },
        )
        .await?;
    }
    store::run(&ctx.db, n).await
}

/// An operator message on a run on the run states: in planning the lead
/// reads it at its next turn; in building it is a change request (ruling
/// Q10): the approved plan is withdrawn and the run plans again; in any
/// other state it is saved and no agent reads it.
pub(super) async fn message(ctx: &Ctx, run: &Run, text: &str, via: &str, external_ref: Option<&str>, cause: Option<&str>) -> Result<ReplyOutcome> {
    // Every route that writes to a run checks the switch, the inbound
    // discussion path included (review P3-06).
    pipeline_on(ctx)?;
    let n = run.id;
    let held_in_planning = run.run_state() == Some(RS::Held) && run.hold_stage.as_deref() == Some(RS::Planning.as_str());
    match run.run_state() {
        // In planning, or held in planning: the lead reads it at its next turn.
        Some(s) if s == RS::Planning || held_in_planning => {
            store::add_message(
                &ctx.db,
                n,
                NewMessage { author: "operator", via, body: text, external_ref, pending_agent: true, notice: None },
            )
            .await?;
            Ok(ReplyOutcome { run: store::run(&ctx.db, n).await?, reaches_agent: true, note: None })
        }
        Some(RS::Building) => {
            let m = NewMessage { author: "operator", via, body: text, external_ref, pending_agent: true, notice: None };
            match store::request_change(&ctx.db, n, via, &m, cause).await? {
                Ok(()) => {
                    let v = run.approved_version.unwrap_or(0).to_string();
                    note(ctx, n, &fill(&ctx.cfg.texts.run_change_requested, &[("version", &v)]), None).await?;
                    Ok(ReplyOutcome { run: store::run(&ctx.db, n).await?, reaches_agent: true, note: None })
                }
                Err(store::ChangeRefused::ItemStarted) => refuse(fill(&ctx.cfg.texts.run_change_refused, &[("n", &n.to_string())])),
                Err(store::ChangeRefused::NotBuilding) => refuse(format!("#{n} changed; look at it again.")),
            }
        }
        _ => {
            store::add_message(
                &ctx.db,
                n,
                NewMessage { author: "operator", via, body: text, external_ref, pending_agent: false, notice: None },
            )
            .await?;
            let note = fill_vars(&ctx.cfg.texts.reply_saved_not_in_planning, &run_vars(ctx, run));
            Ok(ReplyOutcome { run: run.clone(), reaches_agent: false, note: Some(note) })
        }
    }
}

/// What a run on the run states waits for, and the decisions it allows,
/// built by code from its state and its validated plan (never from lead
/// text): planning with a plan waiting → approve plan vN (bound to vN),
/// cancel, and discussion to the lead; a merge plan is always confirmed
/// first. Building → cancel, and a message is a change request.
pub(super) async fn pending(ctx: &Ctx, run: &Run) -> Option<decide::Pending> {
    let t = &ctx.cfg.texts;
    let state = run.run_state()?;
    let base = decide::Pending {
        run: run.id,
        waits_for: String::new(),
        allowed: vec![Decision::Cancel],
        plan_version: None,
        hold_hash: None,
        findings: 0,
        waiting: false,
        discussion: false,
        confirm_always: false,
    };
    let v = run.plan_version.to_string();
    Some(match state {
        s if s.is_terminal() => return None,
        RS::Planning if run.current_task_id.is_some() => decide::Pending {
            waits_for: if run.plan_version > 0 { fill(&t.wait_busy_plan, &[("version", &v)]) } else { t.wait_busy.clone() },
            discussion: true,
            ..base
        },
        RS::Planning if run.plan_version > 0 && run.plan_draft.is_some() => {
            let json = store::plan_json(&ctx.db, run.id, run.plan_version).await.ok().flatten();
            let plan = json.and_then(|j| serde_json::from_str::<Plan>(&j).ok());
            match plan {
                Some(p) => decide::Pending {
                    waits_for: fill(
                        &t.wait_run_plan,
                        &[("version", &v), ("count", &p.items.len().to_string()), ("mode", p.result_mode.as_str())],
                    ),
                    allowed: vec![Decision::ApprovePlan, Decision::Cancel],
                    plan_version: Some(run.plan_version),
                    waiting: true,
                    discussion: true,
                    confirm_always: p.result_mode == ResultMode::Merge,
                    ..base
                },
                // A text plan kept by migration 25 (review P11-07): approvable
                // as one draft-pull-request item, as on the dashboard and the
                // terminal.
                None => decide::Pending {
                    waits_for: fill(&t.wait_run_plan, &[("version", &v), ("count", "1"), ("mode", ResultMode::DraftPr.as_str())]),
                    allowed: vec![Decision::ApprovePlan, Decision::Cancel],
                    plan_version: Some(run.plan_version),
                    waiting: true,
                    discussion: true,
                    ..base
                },
            }
        }
        RS::Planning => decide::Pending { waits_for: t.wait_reply.clone(), waiting: true, discussion: true, ..base },
        RS::Held => {
            let findings = run
                .hold_json
                .as_deref()
                .and_then(|j| serde_json::from_str::<hidden::Hold>(j).ok())
                .map(|h| h.findings.len())
                .unwrap_or(0);
            decide::Pending {
                waits_for: fill(&t.wait_hold, &[("count", &findings.to_string())]),
                allowed: vec![Decision::Release, Decision::Cancel],
                hold_hash: run.hold_hash.clone(),
                findings,
                waiting: true,
                discussion: run.hold_stage.as_deref() == Some(RS::Planning.as_str()),
                ..base
            }
        }
        RS::Building => decide::Pending {
            waits_for: fill(&t.wait_run_building, &[("version", &run.approved_version.unwrap_or(0).to_string())]),
            discussion: true,
            ..base
        },
        s => decide::Pending { waits_for: fill(&t.wait_stage, &[("stage", s.as_str())]), ..base },
    })
}

/// Remove the lead's clone of a finished run.
pub(super) async fn cleanup(ctx: &Ctx, run: &Run) -> Result<()> {
    let wt = lead_clone(ctx, run)?;
    if std::fs::symlink_metadata(&wt).is_ok() {
        git::remove_clone(&wt)?;
    }
    Ok(())
}
