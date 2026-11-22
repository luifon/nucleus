//! The run driver for a run in building (ADR-049 §3.2, package P5): local
//! dispatch of the run's items, driven by code under the run's lock.
//!
//! Each tick: follow the running builders (a finished one is collected by
//! the import, an ended one is retried while attempts are left, else the
//! item fails); a failed item blocks the run; a waiting item whose
//! dependencies are all joined becomes ready; ready items start, in plan
//! order, up to `[work] max_parallel_items` builders per run and within the
//! control plane's worker limit (`[tasks] max_concurrent`).
//!
//! An item's clone starts from the run's base commit when it has no
//! dependency, else from the run's integration commit, which contains its
//! joined dependencies (plan §3.2). A dependent item becomes ready only when
//! every dependency is joined, which the join package (P7) does; before P7
//! it stays waiting.
//!
//! Every state change goes through the P2 state tables: `store::start_item`
//! and `store::advance_item` for items, `store::advance_run` for the run.
//! Nothing here builds, joins or publishes.

use crate::work::{gates, join, merge, review};
use super::run_states;
use super::*;
use crate::work::run_state::{ItemEvent, ItemState, RunEvent as RE, RunState as RS, Who};

/// Builder tasks one item may take: the first, and one more after a task
/// that ended without a result (the item table's `task_ended_attempts_left`).
pub(super) const MAX_ITEM_ATTEMPTS: i64 = 2;

/// The item's clone: next to the mirror, named by run and plan position (no
/// lead text in a path).
pub(super) fn item_clone(ctx: &Ctx, run: &Run, item: &store::Item) -> Result<PathBuf> {
    Ok(git::repo_dir(&clones_dir(ctx)?, &run.repo).join(format!("run-{}-item-{}", run.id, item.seq)))
}

/// The mirror ref of the item's imported commit. Not `refs/nucleus/run-<r>/…`:
/// that name would collide with the run's integration ref
/// `refs/nucleus/run-<r>` (a ref cannot also be a folder of refs).
pub(super) fn item_commit_ref(run: &Run, item: &store::Item) -> String {
    format!("refs/nucleus/run-{}-items/{}", run.id, item.key)
}

/// The mirror ref that pins the commit the item's clone starts from.
fn item_base_ref(run: &Run, item: &store::Item) -> String {
    format!("refs/nucleus/run-{}-bases/{}", run.id, item.key)
}

/// One step of a run in building.
pub(super) async fn step_building(ctx: &Ctx, run: &Run) -> Result<()> {
    for it in store::items(&ctx.db, run.id).await?.iter().filter(|i| i.state == ItemState::Building.as_str()) {
        follow_builder(ctx, run, it).await?;
    }
    // The build check of every collected item (P6).
    for it in store::items(&ctx.db, run.id).await?.iter().filter(|i| i.state == ItemState::Collected.as_str()) {
        check_item(ctx, run, it).await?;
    }
    let items = store::items(&ctx.db, run.id).await?;
    if let Some(f) = items.iter().find(|i| i.state == ItemState::Failed.as_str()) {
        // ADR-049 C10 (rule D10.3): revert the learned changes this failure
        // is linked to, before the run stops. A failure here never stops
        // the block.
        let failed = crate::skill_learner::apply::FailedItem { repo: &run.repo, run_id: run.id, item_seq: f.seq };
        if let Err(e) = crate::skill_learner::apply::revert_on_failure(&ctx.ws, &ctx.tasks_db, failed).await {
            tracing::warn!("work: reverting learned changes after run {} item {} failed: {e:#}", run.id, f.seq);
        }
        let why = format!("item {} failed: {}", f.seq, f.error.as_deref().unwrap_or("no reason recorded"));
        return run_states::block(ctx, run, RS::Building, RE::ItemFailed, &why).await;
    }
    // The join of built items, in plan order (P7).
    if let Some(why) = join_items(ctx, run).await? {
        return run_states::block(ctx, run, RS::Building, RE::ItemFailed, &why).await;
    }
    // Clones on nodes that are no longer needed: joined items, and items
    // that moved elsewhere (P8). A node that does not answer keeps its
    // record for the next pass and the run-level clean-up.
    super::remote::drop_finished(ctx, run).await?;
    let items = store::items(&ctx.db, run.id).await?;
    if !items.is_empty() && items.iter().all(|i| i.state == ItemState::Joined.as_str()) {
        let integ = store::integration(&ctx.db, run.id).await?.integration_sha.unwrap_or_default();
        let why = format!("every item is joined; the joined work is {}", &integ[..12.min(integ.len())]);
        store::advance_run(&ctx.db, run.id, RS::Building, RE::AllItemsJoined, Who::Code, &why, vec![], None).await?;
        return Ok(());
    }
    // Waiting → ready when every dependency is joined.
    let deps = store::item_deps(&ctx.db, run.id).await?;
    let joined: std::collections::HashSet<i64> =
        items.iter().filter(|i| i.state == ItemState::Joined.as_str()).map(|i| i.id).collect();
    for it in items.iter().filter(|i| i.state == ItemState::Waiting.as_str()) {
        if deps.iter().filter(|(i, _)| *i == it.id).all(|(_, d)| joined.contains(d)) {
            store::advance_item(&ctx.db, it.id, ItemState::Waiting, ItemEvent::DependenciesJoined, Who::Code, "every dependency is joined", vec![])
                .await?;
        }
    }
    // Start ready items, in plan order, within both limits.
    let items = store::items(&ctx.db, run.id).await?;
    for it in items.iter().filter(|i| i.state == ItemState::Ready.as_str()) {
        if let Some(claim) = it.current_task_id.as_deref() {
            clear_stale_claim(ctx, it, claim).await?;
        }
    }
    let items = store::items(&ctx.db, run.id).await?;
    let busy = items
        .iter()
        .filter(|i| i.state == ItemState::Building.as_str() || (i.state == ItemState::Ready.as_str() && i.current_task_id.is_some()))
        .count();
    let mut free = ctx.cfg.max_parallel_items.saturating_sub(busy);
    let active: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM tasks WHERE status IN ('queued', 'running')").fetch_one(&ctx.tasks_db).await?;
    let mut node_free = (ctx.tasks_cfg.max_concurrent.max(1) as i64 - active).max(0) as usize;
    // ADR-049 C5 fix round (review C5-4): no item waits to start, so no
    // builder of this run waits for the usage guard.
    if !items.iter().any(|i| i.state == ItemState::Ready.as_str() && i.current_task_id.is_none()) {
        store::clear_usage_wait(&ctx.db, run.id).await?;
    }
    for it in items.iter().filter(|i| i.state == ItemState::Ready.as_str() && i.current_task_id.is_none()) {
        if free == 0 || node_free == 0 {
            break;
        }
        let its_deps: Vec<&store::Item> =
            deps.iter().filter(|(i, _)| *i == it.id).filter_map(|(_, d)| items.iter().find(|x| x.id == *d)).collect();
        match start_builder(ctx, run, it, &its_deps).await {
            Ok(true) => {
                free -= 1;
                node_free -= 1;
            }
            Ok(false) => {
                // Held or stopped by its source: no further builder starts.
                if store::run(&ctx.db, run.id).await?.run_state() != Some(RS::Building) {
                    return Ok(());
                }
            }
            Err(e) if e.downcast_ref::<super::remote::WaitedTooLong>().is_some() => {
                return run_states::block(ctx, run, RS::Building, RE::ItemFailed, &format!("{e:#}")).await;
            }
            Err(e) => match join::is_refusal(&e) {
                Some(why) => return run_states::block(ctx, run, RS::Building, RE::ItemFailed, &format!("item {} cannot start: {why}", it.seq)).await,
                None => return Err(e),
            },
        }
    }
    Ok(())
}

/// A claim on an item's slot left by a crash between the claim and the
/// recording of its task: after `CLAIM_STALE_SECS`, the task created under
/// it (found by its `claim` link) is cancelled before it ever runs, and the
/// slot is given back, so the item starts again.
async fn clear_stale_claim(ctx: &Ctx, item: &store::Item, claim: &str) -> Result<()> {
    let Some(age) = store::claim_age_secs(claim) else { return Ok(()) };
    if age <= store::CLAIM_STALE_SECS {
        return Ok(());
    }
    let orphans: Vec<String> = sqlx::query_scalar("SELECT task_id FROM task_links WHERE rel = 'claim' AND target = ?1")
        .bind(claim)
        .fetch_all(&ctx.tasks_db)
        .await?;
    for t in orphans {
        let _ = tasks::request_cancel(&ctx.ws, &ctx.tasks_db, &ctx.tasks_cfg, &t, &Scope::Operator).await;
    }
    store::release_item_claim(&ctx.db, item.id, claim).await?;
    tracing::warn!(item = item.id, "work: a stale builder claim was cleared");
    Ok(())
}

/// Reconcile assets that lived on the previous primary. Only an enabled
/// primary enters here. Git fetch first tests whether the original commit
/// can be restored as recorded, before constructing a replacement.
pub(super) async fn recover_after_takeover(ctx: &Ctx, run: &Run, state: RS) -> Result<bool> {
    use crate::swarm::switch::{self, Kind, NodeRole};
    let NodeRole::Primary { term, .. } = switch::role_now(&ctx.ws) else { return Ok(false); };
    let promotion = switch::journal(&ctx.ws)?.filter(|journal| journal.term == term && journal.kind == Kind::Promote);
    let items = store::items(&ctx.db, run.id).await?;
    let integration = store::integration(&ctx.db, run.id).await?;
    if items.is_empty() && integration.integration_sha.is_none() {
        return Ok(false);
    }
    let wd = clones_dir(ctx)?;
    let remote = remote_for(ctx, &run.repo)?;
    let mut mirror = git::open_mirror(&wd, &run.repo, &remote).await?;
    let mut fetched = false;
    if let Some(recorded) = integration.integration_sha.as_deref() {
        let reference = join::integration_ref(run.id);
        if join::read_ref(&mirror, recorded).await?.is_none() {
            mirror = git::sync_mirror(&wd, &run.repo, &remote).await?;
            fetched = true;
        }
        if join::read_ref(&mirror, recorded).await?.is_none() {
            if published(ctx, run).await?.push_intent.is_some() {
                run_states::block(ctx, run, state, RE::TakeoverJoinLost,
                    "the integration commit is missing and a publish intent needs the operator's review").await?;
                return Ok(true);
            }
            let Some((rebuilt, joins)) = rebuild_join(ctx, run, &items, &mirror).await? else {
                run_states::block(ctx, run, state, RE::TakeoverJoinLost,
                    "the integration commit is absent from the mirror and remote and the recorded items cannot reconstruct it").await?;
                return Ok(true);
            };
            // The commit is already in the mirror. Record it before creating
            // the ref so a crash can restore it using the durable SHA.
            if store::record_takeover_join(&ctx.db, run.id, state, recorded, &rebuilt, &joins).await?
            {
                if join::read_ref(&mirror, &reference).await?.is_none() {
                    join::create_ref(&mirror, &reference, &rebuilt).await?;
                }
            }
            return Ok(true);
        }
        if join::read_ref(&mirror, &reference).await?.is_none() {
            join::create_ref(&mirror, &reference, recorded).await?;
        }
    }
    for item in &items {
        if promotion.as_ref().and_then(|journal| journal.active_work.get(&item.id)) != Some(&item.updated_at) {
            continue;
        }
        let from = match ItemState::parse(&item.state) {
            Some(ItemState::Building) => {
                if item.host.is_some() || item.clone_path.as_deref().is_none_or(|path| Path::new(path).is_dir()) {
                    continue;
                }
                if let Some(id) = item.current_task_id.as_deref() {
                    if store::claim_age_secs(id).is_some() {
                        continue;
                    }
                    if let Ok(task) = tasks::get(&ctx.tasks_db, id, &Scope::Operator).await {
                        if !task.status().is_terminal() {
                            continue;
                        }
                    }
                }
                ItemState::Building
            }
            Some(from @ (ItemState::Collected | ItemState::Built)) => {
                let Some(head) = item.head_sha.as_deref() else { continue };
                let mut has_head = join::read_ref(&mirror, head).await?.is_some();
                if !has_head && !fetched {
                    mirror = git::sync_mirror(&wd, &run.repo, &remote).await?;
                    fetched = true;
                    has_head = join::read_ref(&mirror, head).await?.is_some();
                }
                if has_head {
                    let reference = item_commit_ref(run, item);
                    if join::read_ref(&mirror, &reference).await?.is_none() {
                        join::create_ref(&mirror, &reference, head).await?;
                    }
                    continue;
                }
                from
            }
            _ => continue,
        };
        let set = vec![
            ("clone_path", Val::Text(None)),
            ("base_sha", Val::Text(None)),
            ("head_sha", Val::Text(None)),
            ("commit_ref", Val::Text(None)),
            ("last_task_id", Val::Text(item.current_task_id.clone().or_else(|| item.last_task_id.clone()))),
            ("current_task_id", Val::Text(None)),
        ];
        store::advance_item(&ctx.db, item.id, from, ItemEvent::TakeoverArtifactsLost, Who::Code,
            "the new primary lacks the builder's local clone or recorded commit; the item starts again without counting an attempt", set).await?;
    }
    Ok(false)
}

async fn rebuild_join(ctx: &Ctx, run: &Run, items: &[store::Item], mirror: &Path) -> Result<Option<(String, Vec<(i64, String)>)>> {
    let Some(base) = run.base_sha.as_deref() else { return Ok(None) };
    if join::read_ref(mirror, base).await?.is_none() {
        return Ok(None);
    }
    let mut integration = base.to_string();
    let mut joins = Vec::new();
    for item in items.iter().filter(|i| i.state == ItemState::Joined.as_str()) {
        let (Some(head), Some(item_base)) = (item.head_sha.as_deref(), item.base_sha.as_deref()) else { return Ok(None) };
        if join::read_ref(mirror, head).await?.is_none() || join::read_ref(mirror, item_base).await?.is_none() {
            return Ok(None);
        }
        let join::Merge::Clean(tree) = join::merge(mirror, item_base, &integration, head).await? else { return Ok(None) };
        join::check_links(mirror, &tree, base).await?;
        integration = join::commit(mirror, &tree, &integration, &join::join_message(run.id, item.seq), &join_identity(ctx)).await?;
        joins.push((item.id, integration.clone()));
    }
    Ok(Some((integration, joins)))
}

/// Start the builder of a ready item: claim its slot (compare-and-set), make
/// its clone at its base, create the task (engineer profile, profile `code`,
/// the level and the runner and model chosen for it as the links `level:`,
/// `runner:`, `model:` and `provider:` (ADR-049 C2), the claim as the link
/// `claim:<claim>`), record it (`ready → building`) and launch it. False
/// when another process claimed the item first.
async fn start_builder(ctx: &Ctx, run: &Run, item: &store::Item, deps: &[&store::Item]) -> Result<bool> {
    // Rule 14: the issue read live and the hidden-content check before the
    // builder's brief is built; a second read right before its task starts.
    let what = format!("item {}'s builder", item.seq);
    let Some((goal, first)) = agent_source(ctx, run, &what).await? else { return Ok(false) };
    // The runner and model of the item's level (ADR-049 C2), chosen here
    // and recorded in the task's links; none free: the item waits.
    let Some(choice) = choose_session(ctx, run.id, Some(item.id), store::ChoiceRole::Builder, &item.level).await? else { return Ok(false) };
    let Some(claim) = store::claim_item_slot(&ctx.db, item.id).await? else { return Ok(false) };
    // Where the item builds (P8): here, on a node, or later. A node starts
    // only the default choice (review C2-04).
    let node = match super::remote::place_item(ctx, run, item, &choice).await {
        Ok(super::remote::Place::Local) => {
            super::remote::clear_wait(ctx, item.id).await?;
            None
        }
        Ok(super::remote::Place::Node(n)) => {
            super::remote::clear_wait(ctx, item.id).await?;
            Some(n)
        }
        Ok(super::remote::Place::Wait(why)) => {
            tracing::info!(run = run.id, item = item.seq, why = %why, "work: no machine fits the item now; it waits");
            store::release_item_claim(&ctx.db, item.id, &claim).await?;
            // After `[work] placement_wait_minutes` the run is blocked with
            // the reason (M3).
            super::remote::note_wait(ctx, item, &why).await?;
            return Ok(false);
        }
        Err(e) => {
            store::release_item_claim(&ctx.db, item.id, &claim).await?;
            return Err(e);
        }
    };
    let started = async {
        let base = if deps.is_empty() && item.kind == "plan" {
            run.base_sha.clone().context("the run has no base commit")?
        } else {
            store::integration(&ctx.db, run.id).await?.integration_sha.context("the run has no integration commit for a dependent item")?
        };
        let wd = clones_dir(ctx)?;
        let mirror = git::mirror_path(&wd, &run.repo);
        let wt = item_clone(ctx, run, item)?;
        // A further turn of the same item (after a failed build check or an
        // ended task) continues in its clone, with the builder's work; a
        // first turn, or a changed base, gets a fresh clone.
        let reuse = node.is_none()
            && item.host.is_none()
            && item.base_sha.as_deref() == Some(base.as_str())
            && item.clone_path.as_deref() == Some(wt.to_string_lossy().as_ref())
            && wt.is_dir();
        // A resolve item's clone gets the conflicted tree in its files, once,
        // before its lead starts (§3.3).
        let resolving = if item.kind == "resolve" { Some(resolved_by(ctx, run, item).await?) } else { None };
        if let Some((conflicted, c)) = &resolving {
            if c.integration_sha != base {
                bail!("the conflict of item {} was computed on another integration commit", conflicted.seq);
            }
        }
        if node.is_none() && !reuse {
            git::prepare_clone_at(&mirror, &wt, &base, &item_base_ref(run, item)).await?;
            if let Some((_, c)) = &resolving {
                git::write_tree_into_clone(&mirror, &wt, &c.conflict_ref).await?;
            }
        }
        let ev = store::event(&ctx.db, run.event_id).await?;
        let repo = repo_cfg(ctx, run)?;
        let brief = match &resolving {
            Some((conflicted, c)) => {
                let all = store::items(&ctx.db, run.id).await?;
                let joined: Vec<&store::Item> = all.iter().filter(|i| i.state == ItemState::Joined.as_str()).collect();
                let evidence = resolve_evidence(&mirror, conflicted, c).await?;
                briefs::resolve_brief(run, &goal, item, conflicted, &joined, &c.files, &evidence, repo.test_command.as_deref())?
            }
            None => briefs::builder_brief(run, &goal, item, deps, repo.test_command.as_deref(), reuse || node.is_some())?,
        };
        if !source_unchanged(ctx, run, &what, &first).await? {
            return anyhow::Ok(false);
        }
        let agent = engineer_agent(ctx, run).await?;
        let task = tasks::create_dispatched(
            &ctx.tasks_db,
            NewTask {
                kind: "work-build".into(),
                // Code-owned: the plan position, never the lead's key or title.
                title: format!("Run #{} item {} — build", run.id, item.seq),
                brief,
                origin: "pipeline".into(),
                origin_ref: Some(format!("work:{}", run.id)),
                parent_id: run.last_task_id.clone(),
                requested_by: "pipeline".into(),
                links: vec![
                    ("work".to_string(), run.tag()),
                    ("event".to_string(), event_ref(&ev)),
                    ("item".to_string(), item.seq.to_string()),
                    ("claim".to_string(), claim.clone()),
                ],
                // On a node: no folder yet; the node reserves it and the
                // task gets it before it starts (P8).
                workdir: if node.is_some() { None } else { Some(wt.clone()) },
                profile: WorkerProfile::Code,
                agent,
                host_pin: node.clone(),
                requirements: Default::default(),
            },
            &choice.links(&item.level),
        )
        .await?;
        let folder = match &node {
            None => wt.to_string_lossy().into_owned(),
            Some(n) => match super::remote::prepare(ctx, run, item, &task.id, n, &base).await {
                Ok(p) => p,
                Err(e) => {
                    let _ = tasks::request_cancel(&ctx.ws, &ctx.tasks_db, &ctx.tasks_cfg, &task.id, &Scope::Operator).await;
                    // This node failed the item: the next turn goes elsewhere.
                    super::remote::avoid(ctx, item.id, n).await?;
                    return Err(e.context(format!("making the clone of item {} on node {n}", item.seq)));
                }
            },
        };
        if !store::start_item(&ctx.db, item.id, &claim, &task.id, &folder, &base, node.as_deref()).await? {
            // The item moved meanwhile (a cancel): the task and the clone
            // made here go (review P7-03); a clone on a node goes with the
            // run-level clean-up, which deletes every recorded node clone.
            let _ = tasks::request_cancel(&ctx.ws, &ctx.tasks_db, &ctx.tasks_cfg, &task.id, &Scope::Operator).await;
            if node.is_none() && !reuse && std::fs::symlink_metadata(&wt).is_ok() {
                git::remove_clone(&wt)?;
            }
            bail!("item {} of run #{} changed while its builder was created", item.seq, run.id);
        }
        store::record_choice(&ctx.db, run.id, Some(item.id), &task.id, store::ChoiceRole::Builder, &item.level, &choice).await?;
        ctx.launcher.launch(&ctx.ws, &ctx.tasks_db, &task.id).await?;
        tracing::info!(run = run.id, item = item.seq, task = task.short_id(), level = %item.level, node = ?node, "work: builder started");
        anyhow::Ok(true)
    }
    .await;
    match started {
        Ok(true) => Ok(true),
        // The source changed before the start, or nothing was recorded: the
        // claim goes back, the item stays ready.
        Ok(false) => {
            store::release_item_claim(&ctx.db, item.id, &claim).await?;
            Ok(false)
        }
        Err(e) => {
            store::release_item_claim(&ctx.db, item.id, &claim).await?;
            Err(e)
        }
    }
}

/// Run the build check of a collected item once (ADR-049 P6): claim it
/// (compare-and-set, so two ticks never run it twice), run the repository's
/// build command, and move the item by the item table: passed → `built`
/// (`build_passed`); failed or timed out → `ready` for one more builder
/// turn with the output while attempts remain (`build_failed_attempts_left`),
/// else `failed` (`gave_up`). The item's `attempts` counts every builder
/// turn that did not end in a built item, whatever ended it (a task that
/// ended, a failed check), against the one limit `MAX_ITEM_ATTEMPTS`.
async fn check_item(ctx: &Ctx, run: &Run, item: &store::Item) -> Result<()> {
    let timeout = check_timeout(ctx);
    if let Some(claim) = item.current_task_id.as_deref() {
        // Another tick runs the check; a claim older than the check can take
        // is left by a crash and is given back.
        if store::claim_age_secs(claim).is_some_and(|age| age > timeout.as_secs() as i64 + 60) {
            store::release_item_claim(&ctx.db, item.id, claim).await?;
        }
        return Ok(());
    }
    let Some(claim) = store::claim_item_check(&ctx.db, item.id).await? else { return Ok(()) };
    let res = match build_check(ctx, run, item, timeout).await {
        Ok(r) => r,
        // A node with no free run slot: tried again at a later tick,
        // without using an attempt (P8 fix round, L5).
        Err(e) if e.downcast_ref::<super::remote::NodeBusy>().is_some() => {
            store::release_item_claim(&ctx.db, item.id, &claim).await?;
            return Ok(());
        }
        Err(e) => {
            // A credential in a value passed through env_pass (review
            // P7-07), or no sandbox where none may be missing: the item fails
            // with the named reason.
            let named = e.downcast_ref::<git::EnvRefused>().map(|r| r.to_string()).or_else(|| e.downcast_ref::<crate::sandbox::command::SandboxRefused>().map(|r| r.to_string()));
            if let Some(why) = named {
                let set = vec![("error", Val::from(why.clone())), ("current_task_id", Val::Text(None))];
                if !store::advance_item(&ctx.db, item.id, ItemState::Collected, ItemEvent::GaveUp, Who::Code, &why, set).await? {
                    store::release_item_claim(&ctx.db, item.id, &claim).await?;
                }
                return Ok(());
            }
            store::release_item_claim(&ctx.db, item.id, &claim).await?;
            return Err(e);
        }
    };
    // The output goes back to a session (the next builder turn): the
    // credential filter of the outbound texts runs on it first.
    let output = crate::secret_filter::CredentialRules::from_workspace(&ctx.ws).redact(&res.output).text;
    let mut set = vec![
        ("build_status", Val::from(res.status.to_string())),
        ("build_output", Val::from(output)),
        ("build_sandboxed", Val::from(res.sandboxed as i64)),
        ("build_sandbox_rule", Val::from(crate::work::gates::SANDBOX_PROOF_VERSION)),
        ("current_task_id", Val::Text(None)),
    ];
    // A failure of the sandbox's setup is not the builder's to fix (review
    // P11-05): the item keeps its state and attempts, the run is blocked
    // with what to set.
    if let Some(what) = sandbox_setup_failure(&res, build_or_test(ctx, run)) {
        store::release_item_claim(&ctx.db, item.id, &claim).await?;
        return run_states::block(ctx, run, RS::Building, RE::SandboxSetup, &sandbox_setup_reason(&run.repo, "build check", &what)).await;
    }
    let (ev, reason) = match res.status {
        "passed" => (ItemEvent::BuildPassed, "the build check passed".to_string()),
        // No build and no test command: allowed only for a one-item plan
        // (ruling Q4); there is nothing to check.
        "not_run" => (ItemEvent::BuildPassed, "no build or test command is configured; nothing to check".to_string()),
        status => {
            let attempts = item.attempts + 1;
            set.push(("attempts", Val::from(attempts)));
            set.push(("error", Val::from(format!("the build check {status}"))));
            if attempts < MAX_ITEM_ATTEMPTS {
                (ItemEvent::BuildFailedAttemptsLeft, format!("the build check {status}; attempt {attempts} of {MAX_ITEM_ATTEMPTS}"))
            } else {
                (ItemEvent::GaveUp, format!("the build check {status}; no attempt left"))
            }
        }
    };
    if !store::advance_item(&ctx.db, item.id, ItemState::Collected, ev, Who::Code, &reason, set).await? {
        store::release_item_claim(&ctx.db, item.id, &claim).await?;
    }
    Ok(())
}

/// The build check's time limit: today's test-run limit (`[work]
/// test_timeout_minutes`). Tests set a shorter one.
fn check_timeout(ctx: &Ctx) -> Duration {
    #[cfg(test)]
    if let Some(ms) = CHECK_TIMEOUT_MS.with(|c| c.get()) {
        return Duration::from_millis(ms);
    }
    Duration::from_secs(ctx.cfg.test_timeout_minutes.max(1) as u64 * 60)
}

#[cfg(test)]
thread_local! {
    pub(super) static CHECK_TIMEOUT_MS: std::cell::Cell<Option<u64>> = const { std::cell::Cell::new(None) };
}

/// The build check of one item: the repository's `build_command`, else its
/// `test_command` (ruling Q4), run in the item's clone. This is the one
/// place where the check of an item on a node is added (P8, through P4's
/// `run` endpoint); until then an item always has its clone on the control
/// plane.
async fn build_check(ctx: &Ctx, run: &Run, item: &store::Item, timeout: Duration) -> Result<git::CommandRun> {
    let repo = repo_cfg(ctx, run)?;
    let Some(command) = repo.build_check_command() else {
        return Ok(git::CommandRun { status: "not_run", output: String::new(), sandboxed: false, inside_sandbox: false });
    };
    if let Some(node) = item.host.as_deref() {
        // On the node, in the item's clone, with the node's own command
        // (P4's run route). A node that fails the call fails this check;
        // the next turn goes elsewhere (P8).
        return match super::remote::build_check(ctx, run, item, timeout).await {
            Ok(r) => Ok(r),
            Err(e) if e.downcast_ref::<super::remote::NodeBusy>().is_some() => Err(e),
            Err(e) => {
                super::remote::avoid(ctx, item.id, node).await?;
                Ok(git::CommandRun { status: "failed", output: format!("the build check on node {node} failed: {e:#}"), sandboxed: false, inside_sandbox: false })
            }
        };
    }
    // The check runs on exactly the imported commit, in a checkout Nucleus
    // makes from the mirror and removes afterwards (P9): what the command
    // writes never enters the builder's clone, so a later import cannot
    // collect it (the P6 open item).
    let head = item.head_sha.as_deref().context("a collected item has no commit")?;
    let wd = clones_dir(ctx)?;
    let mirror = git::open_mirror(&wd, &run.repo, &remote_for(ctx, &run.repo)?).await?;
    // A new name for every check (review S-06): a process left behind by an
    // earlier command never finds its folder made again.
    let dir = git::RemoveOnDrop(git::repo_dir(&wd, &run.repo).join(format!("run-{}-check-{}-{}", run.id, item.seq, uuid::Uuid::new_v4().simple())));
    git::prepare_clone_at(&mirror, &dir.0, head, &check_pin_ref(run, item)).await?;
    git::run_command(&dir.0, Some(command), timeout, &repo.env_pass, &repo.command_policy()).await
}

/// Follow a building item's task: done → the import collects its commit
/// (`collected`), or the item fails when the builder changed nothing or the
/// import is refused; ended → `ready` again while attempts are left, else
/// failed.
async fn follow_builder(ctx: &Ctx, run: &Run, item: &store::Item) -> Result<()> {
    let Some(id) = item.current_task_id.clone() else { return Ok(()) };
    // Another tick collects it; a collection claim left by a crash goes back.
    if let Some(age) = store::claim_age_secs(&id) {
        if age > store::CLAIM_STALE_SECS {
            store::return_collect_claim(&ctx.db, item.id, &id).await?;
        }
        return Ok(());
    }
    let status = match tasks::get(&ctx.tasks_db, &id, &Scope::Operator).await {
        Ok(t) => Ok(t),
        Err(_) if item.host.is_some() && crate::swarm::role::Local::load(&ctx.ws).is_ok_and(|local| local.cfg.enabled) => {
            tracing::warn!(run = run.id, item = item.seq, task = id,
                "work: waiting for the node to reconcile a builder missing from the cloned task ledger");
            return Ok(());
        }
        Err(_) => Err(format!("the task {id} is missing from the ledger")),
    };
    let refusal = match &status {
        Ok(t) => super::settle_task_choice(ctx, t).await?,
        Err(_) => None,
    };
    let (done, why) = match &status {
        Ok(t) => match t.status() {
            TaskStatus::Queued | TaskStatus::Running => return Ok(()),
            TaskStatus::Done => (true, String::new()),
            // An install stopped the builder's worker: the item is ready
            // again and the attempt is not counted.
            _ if tasks::ended_to_restart(t) => {
                let set = vec![("current_task_id", Val::Text(None)), ("last_task_id", Val::from(id.clone()))];
                let why = if tasks::ended_by_install(t) { "was stopped by an install" } else { "did not start: no permit of the send gate" };
                let reason = format!("the builder task {} {why}; it starts again", t.short_id());
                store::advance_item(&ctx.db, item.id, ItemState::Building, ItemEvent::TaskEndedAttemptsLeft, Who::Code, &reason, set).await?;
                return Ok(());
            }
            s => (false, format!("the builder task {} ended as {}: {}", t.short_id(), s.as_str(), t.error.as_deref().unwrap_or("no reason"))),
        },
        Err(e) => (false, e.clone()),
    };
    // The recorded choice could not start as recorded (review C2-01,
    // C2-04): not an attempt. The item is ready again; its next dispatch
    // skips that model, or runs on the control plane.
    if let (false, Some(r)) = (done, refusal) {
        let set = vec![
            ("error", Val::from(clip(&why, 2_000))),
            ("current_task_id", Val::Text(None)),
            ("last_task_id", Val::from(id.clone())),
        ];
        let reason = format!("{why}; not an attempt ({}): a new choice follows", r.as_str());
        store::advance_item(&ctx.db, item.id, ItemState::Building, ItemEvent::TaskEndedAttemptsLeft, Who::Code, &clip(&reason, 2_000), set).await?;
        return Ok(());
    }
    if !done {
        // A builder on a node that ended without a result: its next turn
        // goes to another place (P8, the P5 retry rule).
        if let Some(n) = item.host.as_deref() {
            super::remote::avoid(ctx, item.id, n).await?;
        }
        let attempts = item.attempts + 1;
        let set = vec![
            ("attempts", Val::from(attempts)),
            ("error", Val::from(clip(&why, 2_000))),
            ("current_task_id", Val::Text(None)),
            ("last_task_id", Val::from(id.clone())),
        ];
        let (ev, reason) = if attempts < MAX_ITEM_ATTEMPTS {
            (ItemEvent::TaskEndedAttemptsLeft, format!("{why}; attempt {attempts} of {MAX_ITEM_ATTEMPTS}"))
        } else {
            (ItemEvent::GaveUp, format!("{why}; no attempt left"))
        };
        store::advance_item(&ctx.db, item.id, ItemState::Building, ev, Who::Code, &reason, set).await?;
        return Ok(());
    }
    // One tick collects: the task id becomes a claim first.
    let Some(claim) = store::claim_item_collect(&ctx.db, item.id, &id).await? else { return Ok(()) };
    match collect(ctx, run, item, &id).await {
        Ok(true) => Ok(()),
        Ok(false) => store::return_collect_claim(&ctx.db, item.id, &claim).await,
        Err(e) if item.host.is_some() => {
            // The node failed the collection (it did not answer, or answered
            // an error): this turn ends, and the next goes elsewhere (P8).
            let node = item.host.clone().unwrap_or_default();
            super::remote::avoid(ctx, item.id, &node).await?;
            let why = format!("collecting from node {node} failed: {e:#}");
            let attempts = item.attempts + 1;
            let set = vec![
                ("attempts", Val::from(attempts)),
                ("error", Val::from(clip(&why, 2_000))),
                ("current_task_id", Val::Text(None)),
                ("last_task_id", Val::from(id.clone())),
            ];
            let (ev, reason) = if attempts < MAX_ITEM_ATTEMPTS {
                (ItemEvent::TaskEndedAttemptsLeft, format!("{why}; attempt {attempts} of {MAX_ITEM_ATTEMPTS}"))
            } else {
                (ItemEvent::GaveUp, format!("{why}; no attempt left"))
            };
            if !store::advance_item(&ctx.db, item.id, ItemState::Building, ev, Who::Code, &clip(&reason, 2_000), set).await? {
                store::return_collect_claim(&ctx.db, item.id, &claim).await?;
            }
            Ok(())
        }
        Err(e) => {
            store::return_collect_claim(&ctx.db, item.id, &claim).await?;
            Err(e)
        }
    }
}

/// Import a done builder's clone and move the item (`collected`, or failed
/// when nothing changed or the import was refused). False when the item
/// moved meanwhile.
async fn collect(ctx: &Ctx, run: &Run, item: &store::Item, id: &str) -> Result<bool> {
    let id = id.to_string();
    let wd = clones_dir(ctx)?;
    let mirror = git::mirror_path(&wd, &run.repo);
    let remote = remote_for(ctx, &run.repo)?;
    let wt = PathBuf::from(item.clone_path.as_deref().context("a building item has no clone")?);
    let _ = &wt;
    let base = item.base_sha.clone().context("a building item has no base commit")?;
    let limits = git::ImportLimits {
        max_files: ctx.cfg.import_max_files,
        max_file_bytes: ctx.cfg.import_max_file_bytes,
        max_total_bytes: ctx.cfg.import_max_total_bytes,
        max_ignore_bytes: ctx.cfg.import_max_ignore_bytes,
        max_entries: ctx.cfg.import_max_entries,
    };
    let spec = git::CommitSpec {
        author_name: publish::plain_line(&ctx.cfg.commit_author_name, 100),
        author_email: configured_author_email(ctx),
        message: format!("Run {} item {}\n\nNucleus-Run: {}\nNucleus-Item: {}", run.id, item.seq, run.id, item.seq),
    };
    let target = item_commit_ref(run, item);
    let tag = format!("run{}-item{}", run.id, item.seq);
    let give_up = |why: String| {
        let set = vec![("error", Val::from(clip(&why, 2_000))), ("current_task_id", Val::Text(None)), ("last_task_id", Val::from(id.clone()))];
        (why, set)
    };
    // A resolve item's tracked paths come from the recorded conflicted tree
    // (review P7-01); its parent stays the integration commit.
    let tracked = if item.kind == "resolve" { Some(resolved_by(ctx, run, item).await?.1.tree) } else { None };
    let imported = match item.host.as_deref() {
        // On a node: imported there, verified here (P8).
        Some(_) => super::remote::collect(ctx, run, item, &id, &spec, &limits, &target).await,
        None => git::import_tracked(&mirror, &remote, &wt, &base, tracked.as_deref(), &target, &tag, &spec, &limits).await,
    };
    let moved = match imported {
        Ok(Some(sha)) => {
            store::advance_item(
                &ctx.db,
                item.id,
                ItemState::Building,
                ItemEvent::TaskDone,
                Who::Code,
                &format!("collected as {}", &sha[..12.min(sha.len())]),
                vec![
                    ("head_sha", sha.into()),
                    ("commit_ref", target.into()),
                    ("current_task_id", Val::Text(None)),
                    ("last_task_id", id.clone().into()),
                    ("builder_runner", Val::Text(task_runner(ctx, &id).await?)),
                    ("builder_model", Val::Text(task_model(ctx, &id).await?)),
                ],
            )
            .await?
        }
        Ok(None) => {
            let (why, set) = give_up("the builder changed no file".into());
            store::advance_item(&ctx.db, item.id, ItemState::Building, ItemEvent::GaveUp, Who::Code, &why, set).await?
        }
        Err(e) => match e.downcast_ref::<git::ImportRefused>() {
            Some(r) => {
                let (why, set) = give_up(format!("the builder's work was not imported: {r}"));
                store::advance_item(&ctx.db, item.id, ItemState::Building, ItemEvent::GaveUp, Who::Code, &why, set).await?
            }
            None => return Err(e),
        },
    };
    Ok(moved)
}

/// What a join conflict recorded (`items.conflict_json`).
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub(super) struct ConflictRecord {
    /// The conflicted paths, for display (lossy UTF-8).
    pub files: Vec<String>,
    /// The same paths as bytes, hex-encoded (review P7-06): every check
    /// reads these.
    #[serde(default)]
    pub paths_hex: Vec<String>,
    /// The integration commit the merge was computed on.
    pub integration_sha: String,
    /// The tree with conflict markers.
    pub tree: String,
    /// The mirror commit that carries that tree, and its ref.
    pub commit: String,
    pub conflict_ref: String,
}

impl ConflictRecord {
    /// The conflicted paths as bytes.
    pub(super) fn paths(&self) -> Vec<Vec<u8>> {
        if self.paths_hex.is_empty() {
            return self.files.iter().map(|f| f.as_bytes().to_vec()).collect();
        }
        self.paths_hex
            .iter()
            .map(|h| (0..h.len() / 2).filter_map(|i| u8::from_str_radix(&h[2 * i..2 * i + 2], 16).ok()).collect())
            .collect()
    }
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// The conflicted item a resolve item resolves (by its code-owned key
/// `resolve_<seq>`) and its conflict record.
async fn resolved_by(ctx: &Ctx, run: &Run, resolve: &store::Item) -> Result<(store::Item, ConflictRecord)> {
    let seq: i64 = resolve.key.strip_prefix("resolve_").and_then(|s| s.parse().ok()).context("a resolve item's key names no item")?;
    let conflicted = store::items(&ctx.db, run.id)
        .await?
        .into_iter()
        .find(|i| i.seq == seq && i.state == ItemState::Conflict.as_str())
        .with_context(|| format!("item {seq} is not in conflict"))?;
    let rec: ConflictRecord = serde_json::from_str(conflicted.conflict_json.as_deref().context("the conflicted item has no conflict record")?)?;
    Ok((conflicted, rec))
}

/// The longest diff the resolve brief carries, in bytes (review P7-09).
const RESOLVE_DIFF_MAX: usize = 40_000;

/// The diffs and conflicted objects for a resolve brief, from the checked
/// commits in the mirror. A diff over [`RESOLVE_DIFF_MAX`] refuses the brief
/// (the run is blocked) rather than cutting required evidence.
async fn resolve_evidence(mirror: &Path, conflicted: &store::Item, c: &ConflictRecord) -> Result<briefs::ResolveEvidence> {
    let base = conflicted.base_sha.as_deref().context("the conflicted item has no base")?;
    let head = conflicted.head_sha.as_deref().context("the conflicted item has no commit")?;
    let diff = |from: String, to: String| async move {
        git::diff_text(mirror, &from, &to, RESOLVE_DIFF_MAX).await?.ok_or_else(|| {
            anyhow::Error::new(join::JoinRefused(format!("a diff for the resolve brief is larger than {RESOLVE_DIFF_MAX} bytes; it is not cut")))
        })
    };
    let item_diff = diff(base.to_string(), head.to_string()).await?;
    let joined_diff = diff(base.to_string(), c.integration_sha.clone()).await?;
    let (b, h, i) = (join::ls_tree(mirror, base).await?, join::ls_tree(mirror, head).await?, join::ls_tree(mirror, &c.integration_sha).await?);
    let obj = |t: &[join::TreeEntry], p: &[u8]| t.iter().find(|e| e.path == p).map(|e| format!("{} {}", e.mode, e.oid)).unwrap_or_else(|| "absent".into());
    let sides = c
        .paths()
        .iter()
        .map(|p| format!("{}: base {}; item {}; joined {}", join::show_path(p), obj(&b, p), obj(&h, p), obj(&i, p)))
        .collect::<Vec<_>>()
        .join("\n");
    Ok(briefs::ResolveEvidence { item_diff, joined_diff, sides })
}

fn join_identity(ctx: &Ctx) -> join::Identity {
    join::Identity { name: publish::plain_line(&ctx.cfg.commit_author_name, 100), email: configured_author_email(ctx) }
}

/// The join of the run's built items, one at a time in plan order, in the
/// mirror (ADR-049 §3.2, P7). The first call records the integration ref at
/// the run's base. While an item is in conflict only resolve items are
/// joined (the integration commit stays the one the conflict was computed
/// on). `Some(reason)` when a check refused: the run is blocked.
async fn join_items(ctx: &Ctx, run: &Run) -> Result<Option<String>> {
    let items = store::items(&ctx.db, run.id).await?;
    if !items.iter().any(|i| i.state == ItemState::Built.as_str()) {
        return Ok(None);
    }
    let wd = clones_dir(ctx)?;
    let remote = remote_for(ctx, &run.repo)?;
    let mirror = git::open_mirror(&wd, &run.repo, &remote).await?;
    if let Err(e) = join::check_git_version(&mirror).await {
        return match e.downcast_ref::<join::GitTooOld>() {
            Some(old) => Ok(Some(old.to_string())),
            None => Err(e),
        };
    }
    let run_base = run.base_sha.clone().context("the run has no base commit")?;
    let iref = join::integration_ref(run.id);
    if store::integration(&ctx.db, run.id).await?.integration_sha.is_none() {
        join::create_ref(&mirror, &iref, &run_base).await?;
        store::set_integration(&ctx.db, run.id, &iref, &run_base).await?;
    }
    if let Some(why) = settle_ref(ctx, run, &mirror, &iref, &run_base).await? {
        return Ok(Some(why));
    }
    // Read again: `settle_ref` may have recorded a join.
    let items = store::items(&ctx.db, run.id).await?;
    let conflict_open = items.iter().any(|i| i.state == ItemState::Conflict.as_str());
    for it in items.iter().filter(|i| i.state == ItemState::Built.as_str()) {
        if conflict_open && it.kind != "resolve" {
            continue;
        }
        let integ = store::integration(&ctx.db, run.id).await?.integration_sha.context("the run has no integration commit")?;
        match join_one(ctx, run, &mirror, it, &integ, &run_base).await {
            Ok(Joined::Clean) => {}
            Ok(Joined::Conflict | Joined::Lost) => break,
            Err(e) => match join::is_refusal(&e) {
                Some(why) => return Ok(Some(format!("item {} cannot be joined: {why}", it.seq))),
                None => return Err(e),
            },
        }
    }
    Ok(None)
}

enum Joined {
    Clean,
    Conflict,
    /// Another tick moved the ref or the item first; the next tick reads
    /// the new state.
    Lost,
}

/// Join one built item onto `integ`.
async fn join_one(ctx: &Ctx, run: &Run, mirror: &Path, it: &store::Item, integ: &str, run_base: &str) -> Result<Joined> {
    let head = it.head_sha.as_deref().context("a built item has no commit")?;
    let base = it.base_sha.as_deref().context("a built item has no base commit")?;
    join::check_item_commit(mirror, &item_commit_ref(run, it), head, base, integ).await?;
    let resolves = match it.kind.as_str() {
        "resolve" => {
            let (conflicted, rec) = resolved_by(ctx, run, it).await?;
            // The lead resolved the conflicted paths and edited nothing else,
            // and no conflict marker is left (reviews P7-01, P7-06).
            let paths = rec.paths();
            join::check_unconflicted_kept(mirror, &rec.tree, head, &paths).await?;
            // The conflicted paths and every path the resolution added: an
            // unresolved block moved into a new file is found (review
            // P9-10).
            let mut scan = paths.clone();
            scan.extend(join::added_paths(mirror, &rec.tree, head).await?);
            join::check_no_markers(mirror, integ, head, &scan).await?;
            Some(conflicted.id)
        }
        _ => None,
    };
    match join::merge(mirror, base, integ, head).await? {
        join::Merge::Clean(tree) => {
            join::check_links(mirror, &tree, run_base).await?;
            let c = join::commit(mirror, &tree, integ, &join::join_message(run.id, it.seq), &join_identity(ctx)).await?;
            // The intent first (review P7-02): `settle_ref` records only this
            // exact commit after a crash.
            store::put_join_intent(&ctx.db, run.id, it.id, integ, &c, &tree).await?;
            if !join::move_ref(mirror, &join::integration_ref(run.id), &c, integ).await? {
                store::abandon_join_intent(&ctx.db, run.id, &c).await?;
                return Ok(Joined::Lost);
            }
            // A crash here leaves the ref ahead of work.db: `settle_ref`
            // records it on the next tick.
            if !store::record_join(&ctx.db, run.id, it.id, integ, &c, resolves).await? {
                // The item or the run moved meanwhile: the ref goes back,
                // only while it still points to this commit.
                join::move_ref(mirror, &join::integration_ref(run.id), integ, &c).await?;
                store::abandon_join_intent(&ctx.db, run.id, &c).await?;
                return Ok(Joined::Lost);
            }
            tracing::info!(run = run.id, item = it.seq, commit = %c, "work: item joined");
            Ok(Joined::Clean)
        }
        join::Merge::Conflict { tree, files } => {
            if it.kind == "resolve" {
                return Err(anyhow::Error::new(join::JoinRefused("the resolution itself conflicts with the joined work".into())));
            }
            let commit = join::commit(mirror, &tree, integ, &join::conflict_message(run.id, it.seq), &join_identity(ctx)).await?;
            let cref = join::conflict_ref(run.id, &it.key);
            git::set_ref(mirror, &cref, &commit).await?;
            let rec = ConflictRecord {
                files: files.iter().map(|f| join::show_path(f)).collect(),
                paths_hex: files.iter().map(|f| hex(f)).collect(),
                integration_sha: integ.to_string(),
                tree,
                commit,
                conflict_ref: cref,
            };
            if store::record_conflict(&ctx.db, run.id, it.id, &serde_json::to_string(&rec)?).await?.is_none() {
                return Ok(Joined::Lost);
            }
            tracing::info!(run = run.id, item = it.seq, files = rec.files.len(), "work: join conflict; a resolve item was created");
            Ok(Joined::Conflict)
        }
    }
}

/// The integration ref must point to the recorded integration commit. A
/// crash between moving the ref and recording the join leaves the ref at
/// the commit of the run's join intent (review P7-02): only that exact
/// commit, written to work.db before the ref moved, from the recorded
/// integration commit, for a built item of this run, is recorded now.
/// Matching contents are not proof of origin: any other commit under the
/// ref blocks the run (`Some(reason)`). A stale intent whose ref never
/// moved is abandoned.
async fn settle_ref(ctx: &Ctx, run: &Run, mirror: &Path, iref: &str, _run_base: &str) -> Result<Option<String>> {
    let integ = store::integration(&ctx.db, run.id).await?.integration_sha.context("the run has no integration commit")?;
    let at = join::read_ref(mirror, iref).await?;
    let intent = store::join_intent(&ctx.db, run.id).await?;
    if at.as_deref() == Some(integ.as_str()) {
        if let Some(i) = intent {
            store::abandon_join_intent(&ctx.db, run.id, &i.new_sha).await?;
        }
        return Ok(None);
    }
    let foreign = || {
        Ok(Some(format!(
            "join-ref-unrecorded: the integration ref {iref} points to a commit this run did not record as a join intent"
        )))
    };
    let (Some(at), Some(i)) = (at, intent) else { return foreign() };
    if i.new_sha != at || i.old_sha != integ {
        return foreign();
    }
    let Some(it) = store::items(&ctx.db, run.id).await?.into_iter().find(|x| x.id == i.item_id && x.state == ItemState::Built.as_str()) else {
        return foreign();
    };
    let resolves = if it.kind == "resolve" { Some(resolved_by(ctx, run, &it).await?.0.id) } else { None };
    if store::record_join(&ctx.db, run.id, it.id, &integ, &at, resolves).await? {
        tracing::warn!(run = run.id, item = it.seq, "work: a join whose record was lost (a crash) was recorded from its intent");
        return Ok(None);
    }
    foreign()
}

/// Passes that found something before a finished run's clean-up is shown
/// as incomplete (review P7-03).
pub(super) const CLEANUP_MAX_PASSES: i64 = 30;

/// Reconcile a finished run (reviews P5-04, P7-03, P7-08). The cancel runs
/// it, and every tick runs it again for a run in a terminal state until it
/// is done. One pass:
/// - every task of the run still queued or running (by its `work` link) is
///   cancelled; a fresh preparation claim of an item counts as alive (its
///   clone and task may still appear); a stale one is released and the task
///   created under it cancelled;
/// - in a cancelled run, an item that is not finished moves to cancelled
///   (a preparation claim is kept, so the pass still sees it);
/// - every clone of the run is removed (recorded and code-derived item
///   paths, the build-check, test and review checkouts);
/// - every ref of the run except the integration ref is deleted only while
///   it points to the commit this run recorded for it; a ref with no
///   recorded commit, or pointing elsewhere, is kept and reported once.
///
/// The run is marked `done` only after a pass that found nothing alive and
/// nothing left, and only once it has been terminal for longer than
/// `CLAIM_STALE_SECS` (a preparation that started before the transition
/// has bound, been released or become stale by then). After
/// [`CLEANUP_MAX_PASSES`] passes that found something it is marked
/// `incomplete` with a note, instead of stopping silently.
pub(super) async fn reconcile_finished(ctx: &Ctx, run: &Run) -> Result<()> {
    match store::cleanup_state(&ctx.db, run.id).await?.0.as_deref() {
        None => {}
        // A clean-up that ended incomplete still deletes the clones left on
        // nodes, while the signer signs a delete (7 days after the builder
        // finished; P8 fix round, L4).
        Some("incomplete") => {
            if super::remote::clones_of(ctx, run.id).await?.is_empty() {
                return Ok(());
            }
            let left = super::remote::drop_all(ctx, run).await?;
            if left.is_empty() {
                let text = "ℹ️ The clones left on nodes by the incomplete clean-up are deleted now.".to_string();
                note_once(ctx, run.id, &text, "cleanup-nodes-done", None).await?;
            }
            return Ok(());
        }
        Some(_) => return Ok(()),
    }
    let cancelled = run.run_state() == Some(RS::Cancelled);
    let mut found: Vec<String> = Vec::new();
    // Tasks of the run that are alive.
    let live: Vec<String> = sqlx::query_scalar(
        "SELECT t.id FROM tasks t JOIN task_links w ON w.task_id = t.id AND w.rel = 'work' AND w.target = ?1
          WHERE t.status IN ('queued', 'running')",
    )
    .bind(run.tag())
    .fetch_all(&ctx.tasks_db)
    .await?;
    for t in &live {
        let _ = tasks::request_cancel(&ctx.ws, &ctx.tasks_db, &ctx.tasks_cfg, t, &Scope::Operator).await;
        found.push(format!("task {t}"));
    }
    let items = store::items(&ctx.db, run.id).await?;
    for it in &items {
        if let Some(claim) = it.current_task_id.as_deref().filter(|c| store::claim_age_secs(c).is_some()) {
            if store::claim_age_secs(claim).unwrap_or(0) > store::CLAIM_STALE_SECS {
                clear_stale_claim(ctx, it, claim).await?;
            }
            found.push(format!("a preparation of item {}", it.seq));
        }
        let finished = |s: ItemState| matches!(s, ItemState::Cancelled | ItemState::Failed);
        if cancelled {
            if let Some(from) = ItemState::parse(&it.state).filter(|s| !finished(*s)) {
                let mut set = vec![("clone_path", Val::Text(None))];
                if it.current_task_id.as_deref().is_some_and(|c| store::claim_age_secs(c).is_none()) {
                    set.push(("current_task_id", Val::Text(None)));
                }
                store::advance_item(&ctx.db, it.id, from, ItemEvent::RunCancelled, Who::Operator, "the run was cancelled", set).await?;
            }
        }
    }
    // Leftover processes of the run's repository commands (review P11-01):
    // only the groups and marked processes the commands' records name.
    if let Ok(wd) = clones_dir(ctx) {
        let killed = crate::sandbox::command::end_leftovers(&git::repo_dir(&wd, &run.repo), run.id);
        if killed > 0 {
            found.push(format!("{killed} leftover command process(es)"));
        }
    }
    // Clones and checkouts.
    if let Ok(wd) = clones_dir(ctx) {
        let mut dirs = vec![review_dir(&wd, run)];
        // Check and test checkouts left by a crash (their names carry a
        // random part).
        let prefix = format!("run-{}-", run.id);
        if let Ok(rd) = std::fs::read_dir(git::repo_dir(&wd, &run.repo)) {
            for e in rd.flatten() {
                let n = e.file_name().to_string_lossy().into_owned();
                if n.starts_with(&prefix) && (n.contains("-check-") || n.contains("-tests-")) {
                    dirs.push(e.path());
                }
            }
        }
        for it in &items {
            // A clone on a node is deleted on that node (below), never here.
            if it.host.is_none() {
                dirs.extend(it.clone_path.iter().map(PathBuf::from));
            }
            dirs.extend(item_clone(ctx, run, it).ok());
        }
        dirs.sort();
        dirs.dedup();
        for d in dirs {
            if std::fs::symlink_metadata(&d).is_ok() {
                git::remove_clone(&d)?;
                found.push(d.display().to_string());
            }
        }
    }
    // Clones on nodes (P8): what a node did not confirm is left over.
    found.extend(super::remote::drop_all(ctx, run).await?);
    // Refs, each with the commit this run recorded for it.
    let wd = clones_dir(ctx).ok();
    let mirror = match (wd.as_ref(), remote_for(ctx, &run.repo)) {
        (Some(wd), Ok(remote)) if git::mirror_path(wd, &run.repo).is_dir() => Some(git::open_mirror(wd, &run.repo, &remote).await?),
        _ => None,
    };
    if let Some(m) = &mirror {
        let facts = store::gate_facts(&ctx.db, run.id).await?;
        let mut owned: Vec<(String, Option<String>)> = vec![(tests_pin_ref(run), facts.tested_sha.clone()), (review_pin_ref(run), facts.review_sha.clone())];
        for it in &items {
            owned.push((item_commit_ref(run, it), it.head_sha.clone()));
            owned.push((item_base_ref(run, it), it.base_sha.clone()));
            owned.push((check_pin_ref(run, it), it.head_sha.clone()));
            if let Some(rec) = it.conflict_json.as_deref().and_then(|j| serde_json::from_str::<ConflictRecord>(j).ok()) {
                owned.push((rec.conflict_ref.clone(), Some(rec.commit.clone())));
            }
        }
        // `for-each-ref` matches a pattern only up to a slash: list the
        // Nucleus refs and keep this run's by their prefix.
        let mut present = git::refs_under(m, "refs/nucleus/").await?;
        present.retain(|r| r.starts_with(&format!("refs/nucleus/run-{}-", run.id)));
        for r in &present {
            let expected = owned.iter().find(|(n, _)| n == r).and_then(|(_, e)| e.clone());
            match git::delete_ref(m, r, expected.as_deref()).await? {
                git::RefOutcome::Deleted => found.push(r.clone()),
                git::RefOutcome::Kept => {
                    found.push(r.clone());
                    let text = format!("ℹ️ The clean-up kept the ref {r}: this run recorded no commit for it, or it points elsewhere.");
                    note_once(ctx, run.id, &text, &format!("cleanup-kept:{r}"), None).await?;
                }
                git::RefOutcome::Absent => {}
            }
        }
    }
    let (_, passes) = store::cleanup_state(&ctx.db, run.id).await?;
    if found.is_empty() {
        let quiet = store::terminal_since(&ctx.db, run.id)
            .await?
            .and_then(|t| chrono::DateTime::parse_from_rfc3339(&t).ok())
            .is_some_and(|t| (chrono::Utc::now() - t.with_timezone(&chrono::Utc)).num_seconds() > store::CLAIM_STALE_SECS);
        if quiet {
            store::cleanup_progress(&ctx.db, run.id, false, Some("done")).await?;
        }
        return Ok(());
    }
    if passes + 1 >= CLEANUP_MAX_PASSES {
        store::cleanup_progress(&ctx.db, run.id, true, Some("incomplete")).await?;
        let text = format!("⚠️ Clean-up incomplete for #{} after {CLEANUP_MAX_PASSES} passes; left: {}", run.id, clip(&found.join(", "), 1_000));
        note_once(ctx, run.id, &text, "cleanup-incomplete", None).await?;
        tracing::warn!(run = run.id, "work: the clean-up of a finished run is incomplete");
    } else {
        store::cleanup_progress(&ctx.db, run.id, true, None).await?;
    }
    Ok(())
}


/// Retry of a run blocked in building: its failed items start again with
/// their attempts reset (the item table's `run_retried`, operator).
pub(super) async fn retry_failed_items(ctx: &Ctx, run: &Run) -> Result<()> {
    for it in store::items(&ctx.db, run.id).await?.into_iter().filter(|i| i.state == ItemState::Failed.as_str()) {
        store::advance_item(
            &ctx.db,
            it.id,
            ItemState::Failed,
            ItemEvent::RunRetried,
            Who::Operator,
            "the run was retried",
            vec![("attempts", 0i64.into()), ("error", Val::Text(None)), ("current_task_id", Val::Text(None))],
        )
        .await?;
    }
    Ok(())
}

// ── P9: tests, review and the gates ────────────────────────────────────

/// A folder for one test run's checkout (next to the item clones, outside
/// every agent clone), with a random part: never used twice (review S-06).
fn tests_dir(wd: &Path, run: &Run) -> PathBuf {
    git::repo_dir(wd, &run.repo).join(format!("run-{}-tests-{}", run.id, uuid::Uuid::new_v4().simple()))
}

/// The mirror refs that pin the commit of a Nucleus-made checkout (P9): the
/// checkouts are made with `git::prepare_clone_at`, the clone function P4
/// uses on a node, so P8 moves them to a node without a second path.
fn check_pin_ref(run: &Run, item: &store::Item) -> String {
    format!("refs/nucleus/run-{}-checks/{}", run.id, item.key)
}

fn tests_pin_ref(run: &Run) -> String {
    format!("refs/nucleus/run-{}-tests", run.id)
}

fn review_pin_ref(run: &Run) -> String {
    format!("refs/nucleus/run-{}-review", run.id)
}

/// The folder of the reviewer's read-only clone.
fn review_dir(wd: &Path, run: &Run) -> PathBuf {
    git::repo_dir(wd, &run.repo).join(format!("run-{}-review", run.id))
}

fn gates_of(f: &store::GateFacts) -> gates::Gates {
    gates::evaluate(f)
}

/// One step of a run in testing: the tests run once per integration commit
/// in a checkout Nucleus makes (ruling Q3); the result is stored bound to
/// that commit, and the run moves by the tests gate.
pub(super) async fn step_testing(ctx: &Ctx, run: &Run) -> Result<()> {
    let facts = store::gate_facts(&ctx.db, run.id).await?;
    if !config_check(ctx, run, &facts, RS::Testing).await? {
        return Ok(());
    }
    if gates_of(&facts).tests == gates::Gate::Pending && !run_tests(ctx, run, &facts).await? {
        return Ok(());
    }
    let facts = store::gate_facts(&ctx.db, run.id).await?;
    let integ = facts.integration_sha.clone().unwrap_or_default();
    match gates_of(&facts).tests {
        gates::Gate::Passed | gates::Gate::NotRun => {
            let why = format!("tests {} on {}", facts.tests_status.as_deref().unwrap_or("?"), short(&integ));
            store::advance_run(&ctx.db, run.id, RS::Testing, RE::TestsPassed, Who::Code, &why, vec![], None).await?;
            Ok(())
        }
        gates::Gate::Failed => {
            let status = facts.tests_status.clone().unwrap_or_default();
            let output = store::run(&ctx.db, run.id).await?.tests_output.unwrap_or_default();
            let fix = FixCause {
                title: format!("Fix the failed tests (round {})", facts.fix_rounds + 1),
                goal: briefs::fix_goal_from_tests(&status, &output),
                reason: format!("tests {status} on {}", short(&integ)),
            };
            fix_round(ctx, run, &facts, RS::Testing, fix).await
        }
        gates::Gate::Pending => Ok(()),
    }
}

/// The start of the stored reason of a [`RE::RepoConfigChanged`] block;
/// the full integration commit follows it.
const REPO_CONFIG_REASON: &str = "repo-config-changed: the joined work";

/// A path of a repository that Claude Code or Nucleus reads as
/// configuration when a session starts in, or adds, the folder that holds
/// it: any `.claude` or `.nucleus` folder and any `.mcp.json`, in any letter
/// case (a case-insensitive file system reads `.Claude` as `.claude`).
pub(crate) fn config_path(path: &str) -> bool {
    let mut parts = path.split('/').filter(|c| !c.is_empty()).peekable();
    while let Some(c) = parts.next() {
        if c.eq_ignore_ascii_case(".claude") || c.eq_ignore_ascii_case(".nucleus") {
            return true;
        }
        if parts.peek().is_none() && c.eq_ignore_ascii_case(".mcp.json") {
            return true;
        }
    }
    false
}

/// Review of the first real run, H2: a run whose joined work adds or
/// changes a configuration path ([`config_path`]) is blocked for the
/// operator before the tests and before the reviewer, with a code-owned
/// reason that names the paths. Sessions in a clone load none of these
/// (`--setting-sources user --strict-mcp-config`), so this is the second
/// layer: the operator reads the change. A retry of that block accepts
/// exactly that integration commit; a new commit is checked again. True
/// when the step may go on.
async fn config_check(ctx: &Ctx, run: &Run, facts: &store::GateFacts, state: RS) -> Result<bool> {
    let (Some(integ), Some(base)) = (facts.integration_sha.as_deref(), run.base_sha.as_deref()) else { return Ok(true) };
    let wd = clones_dir(ctx)?;
    let mirror = git::open_mirror(&wd, &run.repo, &remote_for(ctx, &run.repo)?).await?;
    let found: Vec<String> = git::changed_files(&mirror, base, integ).await?.into_iter().filter(|p| config_path(p)).collect();
    if found.is_empty() || config_accepted(ctx, run.id, integ).await? {
        return Ok(true);
    }
    let mut listed: Vec<String> = found.iter().take(5).map(|p| clip(p, 120)).collect();
    if found.len() > 5 {
        listed.push(format!("and {} more", found.len() - 5));
    }
    let why = format!(
        "{REPO_CONFIG_REASON} {integ} adds or changes Claude Code or Nucleus configuration ({}). No session in a clone \
         loads it, but nothing runs on this commit until the operator has read the change: retry to accept this commit, \
         or cancel",
        listed.join(", ")
    );
    tracing::warn!(run = run.id, paths = found.len(), "work: the joined work changes configuration paths; blocked");
    run_states::block(ctx, run, state, RE::RepoConfigChanged, &why).await?;
    Ok(false)
}

/// True when the operator retried a [`RE::RepoConfigChanged`] block of
/// exactly `integ`: the block's transition is followed directly by the
/// move out of `blocked` (only an operator retry leaves `blocked` for a
/// working state).
async fn config_accepted(ctx: &Ctx, run_id: i64, integ: &str) -> Result<bool> {
    let rows: Vec<(Option<String>, String, Option<String>)> =
        sqlx::query_as("SELECT from_stage, to_stage, reason FROM run_transitions WHERE run_id = ?1 ORDER BY id").bind(run_id).fetch_all(&ctx.db).await?;
    let blocked_for = |r: &Option<String>| r.as_deref().is_some_and(|r| r.strip_prefix(REPO_CONFIG_REASON).is_some_and(|t| t.trim_start().starts_with(&format!("{integ} "))));
    Ok(rows.windows(2).any(|w| {
        w[0].1 == RS::Blocked.as_str()
            && blocked_for(&w[0].2)
            && w[1].0.as_deref() == Some(RS::Blocked.as_str())
            && matches!(RS::parse(&w[1].1), Some(RS::Testing | RS::Reviewing))
    }))
}

fn short(sha: &str) -> &str {
    &sha[..12.min(sha.len())]
}

/// The command a build check runs: the repository's build command, else
/// its test command.
fn build_or_test<'a>(ctx: &'a Ctx, run: &Run) -> Option<&'a str> {
    let r = ctx.cfg.repo(&run.repo)?;
    r.build_command.as_deref().or(r.test_command.as_deref())
}

/// Why a failed command run inside the sandbox failed because of the
/// sandbox's setup, when code can tell (review P11-05); `None` otherwise
/// (the failure is the code's, for a builder). Recognized, only in a
/// failed or timed-out run that ran inside the sandbox:
/// - a line the sandbox tool itself wrote (`sandbox-exec:`, `bwrap:`);
/// - the command's first program not found (`<program>: command not
///   found`, `<program>: not found`, or `<program>: No such file or
///   directory` naming exactly that program);
/// - `Operation not permitted` or `Permission denied` on an absolute path
///   outside the checkout (the sandbox's refusal as programs report it).
///   A test that prints such a line about a path outside its checkout on
///   purpose is read the same way.
pub(super) fn sandbox_setup_failure(res: &git::CommandRun, command: Option<&str>) -> Option<String> {
    if res.status == "passed" || res.status == "not_run" || !res.inside_sandbox {
        return None;
    }
    let program = command.and_then(first_program);
    for line in res.output.lines() {
        let l = line.trim();
        if l.starts_with("sandbox-exec:") || l.starts_with("bwrap:") {
            return Some(format!("the sandbox tool reported \"{}\"", clip(l, 200)));
        }
        if let Some(p) = &program {
            let named = |tail: &str| l.ends_with(&format!("{p}: {tail}")) || l.ends_with(&format!("{p}: {tail}.")) ;
            if named("command not found") || named("not found") || named("No such file or directory") {
                return Some(format!("the program {p} is not available inside the sandbox"));
            }
        }
        if l.contains("Operation not permitted") || l.contains("Permission denied") {
            if let Some(path) = outside_path(l) {
                return Some(format!("the sandbox refused access to {path}"));
            }
        }
    }
    None
}

/// The first program a command line starts: its first word after leading
/// `NAME=value` assignments and an `env` word.
fn first_program(command: &str) -> Option<String> {
    command
        .split_whitespace()
        .find(|w| !(w.contains('=') && !w.starts_with('/') && !w.starts_with('.')) && Path::new(w).file_name().is_none_or(|n| n != "env"))
        .map(|w| w.trim_matches(|c| c == '\'' || c == '"').to_string())
}

/// The first absolute path in `line` that is not under a command checkout
/// or its private folder (both are under the clones folder's
/// `run-<r>-check-` / `run-<r>-tests-` names, and inside the sandbox they
/// are the only writable places).
fn outside_path(line: &str) -> Option<String> {
    line.split(|c: char| c.is_whitespace() || matches!(c, '\'' | '"' | '`' | '(' | ')' | ','))
        .map(|w| w.trim_end_matches(':'))
        .find(|w| w.starts_with('/') && w.len() > 1 && !w.contains("/run-") && !w.starts_with("/dev/"))
        .map(|w| clip(w, 200))
}

/// The reason a run is blocked for a sandbox setup failure: what failed and
/// what to set.
fn sandbox_setup_reason(repo: &str, what: &str, why: &str) -> String {
    format!(
        "sandbox-setup: the {what} failed because {why}; no builder was given this. Add the folders the command needs to \
         sandbox_read_paths of {repo} in nucleus.toml (or sandbox_network = true when it downloads), see `nucleus sandbox \
         doctor`, then retry"
    )
}

/// Run the tests on the integration commit once: claim the run's slot
/// (compare-and-set, so two ticks never run them twice), run, and record
/// the result only while the slot and the integration commit are
/// unchanged. True when a result was recorded. A claim left by a crash is
/// released after the test time limit plus a minute and the tests run
/// again.
async fn run_tests(ctx: &Ctx, run: &Run, facts: &store::GateFacts) -> Result<bool> {
    let timeout = Duration::from_secs(ctx.cfg.test_timeout_minutes.max(1) as u64 * 60);
    if let Some(claim) = run.current_task_id.as_deref() {
        if store::claim_age_secs(claim).is_some_and(|age| age > timeout.as_secs() as i64 + 60) {
            store::release_claim(&ctx.db, run.id, claim).await?;
        }
        return Ok(false);
    }
    let integ = facts.integration_sha.clone().context("a run in testing has no integration commit")?;
    let Some(claim) = store::claim_task_slot(&ctx.db, run.id, RS::Testing.as_str()).await? else { return Ok(false) };
    let res = match tests_on(ctx, run, &integ, timeout).await {
        Ok(r) => r,
        Err(e) => {
            store::release_claim(&ctx.db, run.id, &claim).await?;
            let named = e.downcast_ref::<git::EnvRefused>().map(|r| r.to_string()).or_else(|| e.downcast_ref::<crate::sandbox::command::SandboxRefused>().map(|r| r.to_string()));
            if let Some(why) = named {
                run_states::block(ctx, run, RS::Testing, RE::TestsFailedNoRound, &why).await?;
                return Ok(false);
            }
            return Err(e);
        }
    };
    if let Some(what) = sandbox_setup_failure(&res, ctx.cfg.repo(&run.repo).and_then(|r| r.test_command.as_deref())) {
        store::release_claim(&ctx.db, run.id, &claim).await?;
        run_states::block(ctx, run, RS::Testing, RE::SandboxSetup, &sandbox_setup_reason(&run.repo, "test run", &what)).await?;
        return Ok(false);
    }
    let output = crate::secret_filter::CredentialRules::from_workspace(&ctx.ws).redact(&res.output).text;
    // A crash before this write leaves the claim: the tests run again
    // after it is released.
    store::record_tests(&ctx.db, run.id, &claim, &integ, res.status, &output, res.sandboxed).await
}

/// The tests of commit `integ` in a checkout Nucleus makes from the mirror
/// (the integration ref, checked to point to `integ`), with the P6
/// environment rules, removed afterwards. This is the one place where the
/// tests on a node are added (P8); until then they run on the control
/// plane.
async fn tests_on(ctx: &Ctx, run: &Run, integ: &str, timeout: Duration) -> Result<git::CommandRun> {
    let repo = repo_cfg(ctx, run)?;
    let wd = clones_dir(ctx)?;
    let mirror = git::open_mirror(&wd, &run.repo, &remote_for(ctx, &run.repo)?).await?;
    let dir = git::RemoveOnDrop(tests_dir(&wd, run));
    git::prepare_clone_at(&mirror, &dir.0, integ, &tests_pin_ref(run)).await?;
    git::run_command(&dir.0, repo.test_command.as_deref(), timeout, &repo.env_pass, &repo.command_policy()).await
}

/// Why a fix item is added.
struct FixCause {
    title: String,
    goal: String,
    reason: String,
}

/// Add a fix item (ruling Q8: code adds it, level hard, `max_fix_rounds`
/// rounds) and return the run to building, or block the run when no round
/// is left.
async fn fix_round(ctx: &Ctx, run: &Run, facts: &store::GateFacts, from: RS, fix: FixCause) -> Result<()> {
    let max = ctx.cfg.max_fix_rounds as i64;
    let (left, none) = match from {
        RS::Testing => (RE::TestsFailedRoundLeft, RE::TestsFailedNoRound),
        _ => (RE::ReviewHighRoundLeft, RE::ReviewHighNoRound),
    };
    if facts.fix_rounds >= max {
        let why = format!("{}; no fix round is left ({} of {max} used)", fix.reason, facts.fix_rounds);
        return run_states::block(ctx, run, from, none, &why).await;
    }
    let reason = format!("{}; fix round {} of {max}", fix.reason, facts.fix_rounds + 1);
    store::start_fix_round(&ctx.db, run.id, from, &left, facts.fix_rounds, &reason, &fix.title, &fix.goal).await?;
    Ok(())
}

/// One step of a run in reviewing: one reviewer task per integration commit
/// (read-only, level hard, a fresh clone with the diff Nucleus wrote); its
/// output is validated and stored bound to the commit it reviewed; the run
/// moves by the review gate, which reads only the stored row.
pub(super) async fn step_reviewing(ctx: &Ctx, run: &Run) -> Result<()> {
    let facts = store::gate_facts(&ctx.db, run.id).await?;
    if gates_of(&facts).review == gates::Gate::Pending {
        match task_state(ctx, run).await? {
            TaskState::Running => return Ok(()),
            TaskState::None => return start_reviewer(ctx, run, &facts, None).await,
            // The recorded model could not start (review C2-01): a new
            // reviewer with the level's next entry, not a refused review.
            TaskState::Refused { id, why } => {
                store::update_run_in(&ctx.db, run.id, RS::Reviewing, vec![("current_task_id", Val::Text(None)), ("last_task_id", id.into())]).await?;
                tracing::warn!(run = run.id, why = %clip(&why, 300), "work: the reviewer's model could not start; a new choice follows");
                return Ok(());
            }
            // An install stopped the reviewer's worker: the review runs
            // again at the next step; no refusal is counted.
            TaskState::StoppedByInstall { id } => {
                store::update_run_in(&ctx.db, run.id, RS::Reviewing, vec![("current_task_id", Val::Text(None)), ("last_task_id", id.into())]).await?;
                return Ok(());
            }
            TaskState::Ended { id, why } => {
                let r = review::ReviewRefusal { rule: "the review task did not end normally".into(), detail: Some(why) };
                return review_refused(ctx, run, &facts, &id, r).await;
            }
            TaskState::Done { id, result } => {
                if let Err(r) = finish_review(ctx, run, &facts, &id, &result).await? {
                    return review_refused(ctx, run, &facts, &id, r).await;
                }
            }
        }
    }
    let facts = store::gate_facts(&ctx.db, run.id).await?;
    let integ = facts.integration_sha.clone().unwrap_or_default();
    match gates_of(&facts).review {
        gates::Gate::Passed => {
            let why = format!("the review of {} has no high finding", short(&integ));
            store::advance_run(&ctx.db, run.id, RS::Reviewing, RE::ReviewClean, Who::Code, &why, vec![], None).await?;
            Ok(())
        }
        gates::Gate::Failed => {
            let json: String = sqlx::query_scalar("SELECT findings_json FROM run_reviews WHERE run_id = ?1 AND task_id != 'one-shot' ORDER BY id DESC LIMIT 1")
                .bind(run.id)
                .fetch_one(&ctx.db)
                .await?;
            let findings: Vec<review::Finding> = serde_json::from_str(&json)?;
            let fix = FixCause {
                title: format!("Fix the review's high findings (round {})", facts.fix_rounds + 1),
                goal: briefs::fix_goal_from_review(&findings),
                reason: format!("the review of {} has {} high finding(s)", short(&integ), facts.review_high.unwrap_or(0)),
            };
            fix_round(ctx, run, &facts, RS::Reviewing, fix).await
        }
        gates::Gate::Pending | gates::Gate::NotRun => Ok(()),
    }
}

/// Validate a done reviewer task's output and store it. `Ok(Err(refusal))`
/// when it is no review.
async fn finish_review(ctx: &Ctx, run: &Run, facts: &store::GateFacts, task: &str, result: &str) -> Result<std::result::Result<(), review::ReviewRefusal>> {
    let integ = facts.integration_sha.clone().context("a run in reviewing has no integration commit")?;
    // The commit the task reviewed, from its code-written link.
    let reviewed: Option<String> = sqlx::query_scalar("SELECT target FROM task_links WHERE task_id = ?1 AND rel = 'sha'")
        .bind(task)
        .fetch_optional(&ctx.tasks_db)
        .await?;
    if reviewed.as_deref() != Some(integ.as_str()) {
        return Ok(Err(review::ReviewRefusal { rule: "the review task reviewed another commit".into(), detail: None }));
    }
    let findings = match review::parse_review(result) {
        Ok(f) => f,
        Err(r) => return Ok(Err(r)),
    };
    let rules = crate::secret_filter::CredentialRules::from_workspace(&ctx.ws);
    let findings: Vec<review::Finding> = findings
        .into_iter()
        .map(|f| review::Finding { file: rules.redact(&f.file).text, summary: rules.redact(&f.summary).text, ..f })
        .collect();
    let high = review::high_count(&findings);
    // The runner the reviewer's session actually started with (review
    // P9-06); `unknown` when the worker did not record one.
    let runner = task_runner(ctx, task).await?.unwrap_or_else(|| "unknown".into());
    let model = task_model(ctx, task).await?;
    if store::record_review(&ctx.db, run.id, task, &integ, &runner, model.as_deref(), &serde_json::to_string(&findings)?, high).await? {
        if let Ok(wd) = clones_dir(ctx) {
            drop(git::RemoveOnDrop(review_dir(&wd, run)));
        }
        tracing::info!(run = run.id, high, findings = findings.len(), "work: review recorded");
    }
    Ok(Ok(()))
}

/// The runner a task's session started with, as the worker recorded it.
async fn task_runner(ctx: &Ctx, task: &str) -> Result<Option<String>> {
    Ok(sqlx::query_scalar::<_, Option<String>>("SELECT runner FROM tasks WHERE id = ?1").bind(task).fetch_optional(&ctx.tasks_db).await?.flatten())
}

/// The model a task's session started with (ADR-049 C2; `default`: the
/// program's), as the worker recorded it.
async fn task_model(ctx: &Ctx, task: &str) -> Result<Option<String>> {
    Ok(sqlx::query_scalar::<_, Option<String>>("SELECT model FROM tasks WHERE id = ?1").bind(task).fetch_optional(&ctx.tasks_db).await?.flatten())
}

/// A reviewer output that is no review: counted; the next reviewer starts
/// with the refusal's rule while returns are left (`MAX_REVIEW_RETURNS` in a
/// row), then the run is blocked.
async fn review_refused(ctx: &Ctx, run: &Run, facts: &store::GateFacts, task: &str, r: review::ReviewRefusal) -> Result<()> {
    let Some(count) = store::review_refused(&ctx.db, run.id, task).await? else { return Ok(()) };
    tracing::warn!(run = run.id, count, rule = %r.rule, "work: a review output was refused");
    if count >= review::MAX_REVIEW_RETURNS {
        let why = format!("the review output was refused {count} times in a row; the last: {}", r.rule);
        return run_states::block(ctx, run, RS::Reviewing, RE::ReviewInvalidNoRetry, &why).await;
    }
    let now = store::run(&ctx.db, run.id).await?;
    start_reviewer(ctx, &now, facts, Some(&r)).await
}

/// Start the run's reviewer: claim the slot, make a fresh clone at the
/// integration commit, write the diff `base..integration` into it, create
/// the read-only task (level hard, its reviewed commit as the link `sha`)
/// and launch it.
async fn start_reviewer(ctx: &Ctx, run: &Run, facts: &store::GateFacts, refused: Option<&review::ReviewRefusal>) -> Result<()> {
    let integ = facts.integration_sha.clone().context("a run in reviewing has no integration commit")?;
    let base = run.base_sha.clone().context("the run has no base commit")?;
    // The issue read live before the reviewer's brief, and again right
    // before its task starts (Rule 14).
    let Some((goal, first)) = review_source(ctx, run, "the review").await? else { return Ok(()) };
    if !config_check(ctx, run, facts, RS::Reviewing).await? {
        return Ok(());
    }
    // The reviewer's session is of level hard (ADR-049 C2).
    let Some(choice) = choose_session(ctx, run.id, None, store::ChoiceRole::Reviewer, "hard").await? else { return Ok(()) };
    let Some(claim) = store::claim_task_slot(&ctx.db, run.id, RS::Reviewing.as_str()).await? else { return Ok(()) };
    let started = async {
        let wd = clones_dir(ctx)?;
        let mirror = git::open_mirror(&wd, &run.repo, &remote_for(ctx, &run.repo)?).await?;
        let Some(diff) = git::diff_text(&mirror, &base, &integ, ctx.cfg.scan_max_bytes).await? else {
            return Ok(Some(Some(format!("the run's diff is larger than [work] scan_max_bytes ({} bytes); it cannot be reviewed", ctx.cfg.scan_max_bytes))));
        };
        // The joined work must not have an entry at the diff file's name, in
        // any letter case (review P9-02): Nucleus never writes into a tree an
        // agent's commit shaped through a name that commit chose.
        let root_names = join::ls_tree(&mirror, &integ).await?;
        if root_names.iter().any(|e| join::show_path(&e.path).split('/').next().is_some_and(|n| n.eq_ignore_ascii_case(briefs::REVIEW_DIFF_FILE))) {
            return Ok(Some(Some(format!("review-file-in-tree: the joined work has an entry named {} (any letter case); the review diff is not written", briefs::REVIEW_DIFF_FILE))));
        }
        let dir = review_dir(&wd, run);
        git::prepare_clone_at(&mirror, &dir, &integ, &review_pin_ref(run)).await?;
        crate::work::snapshot::write_new_file_in(&dir, briefs::REVIEW_DIFF_FILE, diff.as_bytes())?;
        let ev = store::event(&ctx.db, run.event_id).await?;
        let all = store::items(&ctx.db, run.id).await?;
        let items: Vec<&store::Item> = all.iter().collect();
        let brief = briefs::review_brief(run, &goal, &items, &integ, refused)?;
        if !source_unchanged(ctx, run, "the review", &first).await? {
            return anyhow::Ok(Some(None));
        }
        let agent = engineer_agent(ctx, run).await?;
        let task = tasks::create_dispatched(
            &ctx.tasks_db,
            NewTask {
                kind: "work-review".into(),
                title: format!("Run #{} — review", run.id),
                brief,
                origin: "pipeline".into(),
                origin_ref: Some(format!("work:{}", run.id)),
                parent_id: run.last_task_id.clone(),
                requested_by: "pipeline".into(),
                links: vec![
                    ("work".to_string(), run.tag()),
                    ("event".to_string(), event_ref(&ev)),
                    ("sha".to_string(), integ.clone()),
                    ("claim".to_string(), claim.clone()),
                ],
                workdir: Some(dir.clone()),
                profile: WorkerProfile::ReadOnly,
                agent,
                host_pin: None,
                requirements: Default::default(),
            },
            &choice.links("hard"),
        )
        .await?;
        if !store::bind_claimed_task(&ctx.db, run.id, &claim, &task.id).await? {
            let _ = tasks::request_cancel(&ctx.ws, &ctx.tasks_db, &ctx.tasks_cfg, &task.id, &Scope::Operator).await;
            bail!("run #{} left reviewing while its reviewer was created", run.id);
        }
        store::record_choice(&ctx.db, run.id, None, &task.id, store::ChoiceRole::Reviewer, "hard", &choice).await?;
        ctx.launcher.launch(&ctx.ws, &ctx.tasks_db, &task.id).await?;
        tracing::info!(run = run.id, task = task.short_id(), "work: reviewer started");
        anyhow::Ok(None)
    }
    .await;
    match started {
        Ok(None) => Ok(()),
        // The issue changed before the start: nothing was created.
        Ok(Some(None)) => store::release_claim(&ctx.db, run.id, &claim).await,
        Ok(Some(Some(why))) => {
            store::release_claim(&ctx.db, run.id, &claim).await?;
            run_states::block(ctx, run, RS::Reviewing, RE::ReviewInvalidNoRetry, &why).await
        }
        Err(e) => {
            store::release_claim(&ctx.db, run.id, &claim).await?;
            Err(e)
        }
    }
}

/// One step of a run in publishing (P9's part): the secrets gate runs once
/// per integration commit over the added lines of `base..integration` and
/// every join commit's header; a finding blocks the run. When all three
/// gates passed on the integration commit, the run waits here for P10's
/// publishing. Nothing here pushes, opens a pull request, comments or
/// merges.
pub(super) async fn step_publishing(ctx: &Ctx, run: &Run) -> Result<()> {
    let facts = store::gate_facts(&ctx.db, run.id).await?;
    let g = gates_of(&facts);
    if !matches!(g.tests, gates::Gate::Passed | gates::Gate::NotRun) || g.review != gates::Gate::Passed {
        // Reachable through an operator retry into publishing (review P9-09:
        // its own event, not `secrets_found`).
        let why = "the tests or the review did not pass on the integration commit".to_string();
        return run_states::block(ctx, run, RS::Publishing, RE::PublishRefused, &why).await;
    }
    if g.secrets == gates::Gate::Pending {
        let integ = facts.integration_sha.clone().context("no integration commit")?;
        let status = secrets_scan(ctx, run, &integ).await?;
        store::record_secrets(&ctx.db, run.id, &integ, &status).await?;
    }
    let facts = store::gate_facts(&ctx.db, run.id).await?;
    if gates_of(&facts).secrets == gates::Gate::Failed {
        let why = format!("the secrets check of the joined work found: {}", facts.secrets_status.as_deref().unwrap_or("?").trim_start_matches("hit: "));
        return run_states::block(ctx, run, RS::Publishing, RE::SecretsFound, &why).await;
    }
    if !gates_of(&facts).publishable(false) {
        return Ok(());
    }
    publish(ctx, run, &facts).await
}

// ── P10: result modes ──────────────────────────────────────────────────

/// What publishing recorded on the run.
#[derive(Debug, sqlx::FromRow)]
struct Published {
    push_intent: Option<String>,
    push_target: Option<String>,
    pushed_sha: Option<String>,
    rejoins: i64,
    result_mode: Option<String>,
    result_applied: Option<String>,
    forced_reason: Option<String>,
}

async fn published(ctx: &Ctx, run: &Run) -> Result<Published> {
    Ok(sqlx::query_as("SELECT push_intent, push_target, pushed_sha, rejoins, result_mode, result_applied, forced_reason FROM runs WHERE id = ?1")
        .bind(run.id)
        .fetch_one(&ctx.db)
        .await?)
}

/// Block a run in publishing with a named reason.
pub(super) async fn refuse_publish(ctx: &Ctx, run: &Run, why: &str) -> Result<()> {
    run_states::block(ctx, run, RS::Publishing, RE::PublishRefused, why).await
}

/// The live-folder rule (ADR-049 P10): the clones folder, the mirror and
/// every recorded clone must be outside the workspace root, the generation
/// folder and every `live_paths` entry (links resolved). `Some(reason)`
/// when one is inside.
async fn live_folder_problem(ctx: &Ctx, run: &Run) -> Result<Option<String>> {
    let wd = ctx.cfg.clones_dir_path();
    let mut places = vec![wd.clone(), git::mirror_path(&wd, &run.repo)];
    places.extend(store::items(&ctx.db, run.id).await?.into_iter().filter_map(|i| i.clone_path.map(PathBuf::from)));
    for p in places {
        if let Some(live) = git::in_live_folder(&p) {
            return Ok(Some(format!("live-folder: {} is inside the live folder {}; nothing is published", p.display(), live.display())));
        }
    }
    Ok(None)
}

/// The mode a run is published in, decided by code (ADR-049 P10, ruling
/// Q7), with the reason when it differs from the requested one: `merge`
/// only when the repository allows it, nothing forces `branch` (an
/// install path or an added migration in `base..integration`), and the
/// tests passed by a command that ran (`not_run` is never merged).
async fn decide_mode(ctx: &Ctx, run: &Run, mirror: &Path, facts: &store::GateFacts, integ: &str) -> Result<(String, Option<String>)> {
    let repo = repo_cfg(ctx, run)?;
    let p = published(ctx, run).await?;
    let requested = p.result_mode.clone().unwrap_or_else(|| "draft_pr".into());
    if requested != "merge" {
        return Ok((requested, None));
    }
    // The reasons from the one shared function (review P12-01): the run
    // page shows the same list from the same inputs.
    let inputs = merge_inputs(ctx, repo, run, mirror, integ).await?;
    let blocks = gates::merge_blocks(&inputs, facts);
    if let Some(b) = blocks.iter().find(|b| **b != gates::MergeBlock::IndependentPending) {
        return Ok(("branch".into(), Some(b.text())));
    }
    // The independent review (review P9-04): when none of the exact
    // integration commit exists, it runs now; when it cannot be completed,
    // for any reason, the run is published as branch, never blocked.
    if !blocks.is_empty() {
        if let Some(why) = independent_review(ctx, run, mirror, integ).await? {
            return Ok(("branch".into(), Some(format!("the independent review could not be completed: {why}"))));
        }
    }
    let facts = store::gate_facts(&ctx.db, run.id).await?;
    match gates::merge_blocks(&inputs, &facts).first() {
        None => Ok(("merge".into(), None)),
        Some(gates::MergeBlock::IndependentPending) => Ok(("branch".into(), Some("no independent review of the joined work exists".into()))),
        Some(b) => Ok(("branch".into(), Some(b.text()))),
    }
}

/// The inputs of [`gates::merge_blocks`] besides the stored facts: the
/// repository's `allow_merge`, the instance-wide unsandboxed rule (review
/// S-09) and the forced-branch check on `base..integ`.
async fn merge_inputs(ctx: &Ctx, repo: &WorkRepo, run: &Run, mirror: &Path, integ: &str) -> Result<gates::MergeInputs> {
    let base = run.base_sha.clone().context("the run has no base commit")?;
    Ok(gates::MergeInputs {
        allow_merge: repo.allow_merge,
        unsandboxed: ctx.cfg.merge_blocked_by_unsandboxed(),
        forced: merge::forced_branch(mirror, &base, integ, &repo.install_paths, repo.migration_paths.as_deref().unwrap_or(&[])).await?,
    })
}

/// One review by the reviewer of another vendor (review P9-04), with the
/// diff inside the data fence of its prompt; stored with that reviewer's
/// runner when its output passes validation. `Some(reason)` when it could
/// not be completed.
async fn independent_review(ctx: &Ctx, run: &Run, mirror: &Path, integ: &str) -> Result<Option<String>> {
    // Every failure, a git or database error included, makes the run a
    // branch (review S-12): a merge never rests on an incomplete review, and
    // the run is not failed for it.
    match independent_review_inner(ctx, run, mirror, integ).await {
        Ok(r) => Ok(r),
        Err(e) => Ok(Some(format!("an error stopped it: {}", clip(&format!("{e:#}"), 300)))),
    }
}

async fn independent_review_inner(ctx: &Ctx, run: &Run, mirror: &Path, integ: &str) -> Result<Option<String>> {
    let Some(reviewer) = ctx.merge_reviewer.clone() else {
        return Ok(Some("no reviewer of another vendor is recorded (nucleus agents trust reviewer)".into()));
    };
    let base = run.base_sha.clone().context("the run has no base commit")?;
    let Some(diff) = git::diff_text(mirror, &base, integ, ctx.cfg.scan_max_bytes).await? else {
        return Ok(Some(format!("the diff is larger than [work] scan_max_bytes ({} bytes)", ctx.cfg.scan_max_bytes)));
    };
    let Some((goal, first)) = review_source(ctx, run, "the independent review").await? else {
        return Ok(Some("the issue changed or stopped the run before the independent review".into()));
    };
    let all = store::items(&ctx.db, run.id).await?;
    let items: Vec<&store::Item> = all.iter().collect();
    let (system, prompt) = briefs::merge_review_text(run, &goal, &items, &diff, integ);
    // The second read, right before the reviewer is called (review P11-08).
    if !source_unchanged(ctx, run, "the independent review", &first).await? {
        return Ok(Some("the issue changed or stopped the run before the independent review".into()));
    }
    use crate::skill_learner::auto_edit::ReviewerResult;
    let reply = match reviewer.review(&system, &prompt).await {
        ReviewerResult::Reply(t) => t,
        ReviewerResult::Unreachable(w) | ReviewerResult::Failed(w) => return Ok(Some(clip(&w, 300))),
        // Package S3: the step waits (no review refusal is recorded).
        ReviewerResult::Waits(w) => return Err(anyhow::Error::new(w)),
    };
    let findings = match review::parse_review(&reply) {
        Ok(f) => f,
        Err(r) => return Ok(Some(r.rule)),
    };
    let rules = crate::secret_filter::CredentialRules::from_workspace(&ctx.ws);
    let findings: Vec<review::Finding> =
        findings.into_iter().map(|f| review::Finding { file: rules.redact(&f.file).text, summary: rules.redact(&f.summary).text, ..f }).collect();
    let high = review::high_count(&findings);
    store::add_independent_review(&ctx.db, run.id, integ, reviewer.name(), &serde_json::to_string(&findings)?, high).await?;
    Ok(None)
}

/// The gate again, immediately before a push, on the commit about to be
/// pushed: every gate passed on `integ`, `integ` is still the run's
/// integration commit, and the integration ref points to it.
async fn gate_holds(ctx: &Ctx, run: &Run, mirror: &Path, integ: &str, merge: bool) -> Result<Option<String>> {
    let facts = store::gate_facts(&ctx.db, run.id).await?;
    if !gates_of(&facts).publishable(merge) || facts.integration_sha.as_deref() != Some(integ) {
        return Ok(Some("the gates do not hold for the commit about to be pushed; nothing was pushed".into()));
    }
    if join::read_ref(mirror, &join::integration_ref(run.id)).await?.as_deref() != Some(integ) {
        return Ok(Some(format!("the integration ref does not point to {}, the commit the gates passed on; nothing was pushed", short(integ))));
    }
    if let Some(why) = live_folder_problem(ctx, run).await? {
        return Ok(Some(why));
    }
    if let Err(why) = ctx.tools.verify() {
        return Ok(Some(format!("{why} (checked before the push); nothing was pushed")));
    }
    Ok(None)
}

/// Publish a run whose gates passed (ADR-049 P10). The commit comes from
/// the gate's facts, never from a ref read later.
async fn publish(ctx: &Ctx, run: &Run, facts: &store::GateFacts) -> Result<()> {
    let integ = facts.integration_sha.clone().context("a run in publishing has no integration commit")?;
    if let Some(why) = live_folder_problem(ctx, run).await? {
        return refuse_publish(ctx, run, &why).await;
    }
    // The first of the publication's live reads of the issue (Rule 14);
    // every write below reads it again and must see the same.
    let first = first_read!(ctx, run, "the push");
    let wd = clones_dir(ctx)?;
    let remote = remote_for(ctx, &run.repo)?;
    let mirror = git::open_mirror(&wd, &run.repo, &remote).await?;
    match settle_rejoin(ctx, run, &mirror, &integ).await? {
        Settled::Clean => {}
        Settled::Recorded => return Ok(()),
        Settled::Foreign(why) => return refuse_publish(ctx, run, &why).await,
    }
    // An outstanding push intent is settled before any other decision
    // (review P10-07): by its stored target and commit, never by contents.
    match settle_push_intent(ctx, run, &mirror, &remote).await? {
        Intent::None => {}
        Intent::Merged => return Ok(()),
        Intent::Uncertain(why) => return refuse_publish(ctx, run, &why).await,
    }
    let (mode, reason) = decide_mode(ctx, run, &mirror, facts, &integ).await?;
    let p = published(ctx, run).await?;
    if p.result_applied.as_deref() != Some(mode.as_str()) || p.forced_reason != reason {
        store::update_run_in(&ctx.db, run.id, RS::Publishing, vec![("result_applied", mode.clone().into()), ("forced_reason", Val::Text(reason.clone()))]).await?;
        if let Some(r) = &reason {
            note_once(ctx, run.id, &format!("ℹ️ Published as {mode}: {r}."), &format!("mode:{integ}:{mode}"), None).await?;
        }
    }
    match mode.as_str() {
        "merge" => publish_merge(ctx, run, &mirror, &remote, &integ, &first).await,
        _ => publish_branch(ctx, run, &mirror, &remote, &integ, mode == "draft_pr", &first).await,
    }
}

/// Modes `branch` and `draft_pr`: push the integration commit to
/// `nucleus/run-<r>` (the first push only creates; a later one is leased on
/// the commit this run recorded), then, for `draft_pr`, the draft pull
/// request (the issue path's `github::find_pr` / `create_draft_pr`).
async fn publish_branch(ctx: &Ctx, run: &Run, mirror: &Path, remote: &git::Remote, integ: &str, draft_pr: bool, first: &Revision) -> Result<()> {
    let branch = git::run_branch(run.id);
    let remote_default = git::remote_head(mirror, remote).await?;
    git::check_run_push_target(&branch, run.id, &remote_default)?;
    let p = published(ctx, run).await?;
    let at = git::remote_branch(mirror, remote, &branch).await?;
    // The remote branch, by the commit ids this run recorded.
    let push_from: Option<String> = match (&at, &p.pushed_sha, &p.push_intent) {
        (Some(r), Some(done), _) if r == done && r == integ => None,
        (Some(r), _, Some(intent)) if r == intent && r == integ => {
            // A push made before a crash, recognized by its recorded id.
            store::update_run_in(&ctx.db, run.id, RS::Publishing, vec![("pushed_sha", r.clone().into()), ("pushed_at", crate::timestamp::now().into()), ("push_intent", Val::Text(None)), ("push_target", Val::Text(None)), ("branch", branch.clone().into())]).await?;
            None
        }
        (Some(r), Some(done), _) if r == done => Some(r.clone()),
        (Some(r), _, _) => {
            return refuse_publish(ctx, run, &format!("the remote branch {branch} is at {}, which this run did not record; nothing was pushed", short(r))).await;
        }
        (None, _, _) => Some(String::new()),
    };
    if let Some(lease) = push_from {
        if let Some(why) = gate_holds(ctx, run, mirror, integ, false).await? {
            return refuse_publish(ctx, run, &why).await;
        }
        // The intent, by compare-and-set on the publishing state, the
        // integration commit and the gate facts (review P10-01): when it
        // fails, nothing is pushed.
        let target = format!("{} refs/heads/{branch}", remote.url);
        if !store::claim_push_intent(&ctx.db, run.id, integ, &target).await? {
            return Ok(());
        }
        store::update_run_in(&ctx.db, run.id, RS::Publishing, vec![("branch", branch.clone().into())]).await?;
        // The last read before the push: the authorization point.
        if !source_unchanged(ctx, run, "the push", first).await? {
            store::update_run_in(&ctx.db, run.id, RS::Publishing, vec![("push_intent", Val::Text(None)), ("push_target", Val::Text(None))]).await?;
            return Ok(());
        }
        // A crash after the push and before the next write: the next tick
        // settles the intent ([`settle_push_intent`]).
        if let Err(e) = git::push_checked(mirror, remote, integ, &branch, &lease).await {
            // Package S3: the push waited at the send gate and was not
            // attempted: its intent is withdrawn and the step waits.
            if crate::swarm::gate::waits(&e).is_some() {
                store::update_run_in(&ctx.db, run.id, RS::Publishing, vec![("push_intent", Val::Text(None)), ("push_target", Val::Text(None))]).await?;
                return Err(e);
            }
            return refuse_publish(ctx, run, &format!("pushing {branch}: {}", clip(&format!("{e:#}"), 400))).await;
        }
        store::update_run_in(&ctx.db, run.id, RS::Publishing, vec![("pushed_sha", integ.to_string().into()), ("pushed_at", crate::timestamp::now().into()), ("push_intent", Val::Text(None)), ("push_target", Val::Text(None))]).await?;
        tracing::info!(run = run.id, branch, "work: run branch pushed");
    }
    if !draft_pr {
        let why = format!("branch {branch} pushed at {}", short(integ));
        if store::advance_run(&ctx.db, run.id, RS::Publishing, RE::BranchPushed, Who::Code, &why, vec![], None).await? {
            let it = store::run(&ctx.db, run.id).await?;
            let notice = finished_notice(ctx, &it, crate::work::notice::ResultKind::BranchPushed).await;
            note_once(ctx, run.id, &format!("✅ Finished: {why}."), &format!("finished:{}", run.id), Some(notice)).await?;
        }
        return Ok(());
    }
    let repo = repo_cfg(ctx, run)?;
    let viewer = ctx.viewer().await?.to_string();
    let url = match github::find_pr(&*ctx.gh, &run.repo, &branch, &viewer).await? {
        Some(u) => u,
        None => {
            let ev = store::event(&ctx.db, run.event_id).await?;
            let base = run.base_sha.clone().context("the run has no base commit")?;
            let files = git::changed_files(mirror, &base, integ).await?;
            let title = publish::pr_title(run);
            let body = publish::pr_body(&publish::PrFacts { run, link: pr_link(run, &ev, repo), branch: &branch, files: &files, test_command: repo.test_command.as_deref() });
            // The issue's raw title as well: the pull request title is
            // normalized (`@` becomes `＠`), and the guard reads what the
            // text was before.
            let raw_title = run.rev_title.as_deref().unwrap_or(&run.title);
            if let publish::Verdict::Hit(cats) = ctx.guard.scan(&format!("{title}\n{body}\n{raw_title}")).await {
                return refuse_publish(ctx, run, &format!("the secret guard found {} in the pull request text", cats.join(", "))).await;
            }
            if !source_unchanged(ctx, run, "the pull request", first).await? {
                return Ok(());
            }
            if let Err(why) = ctx.tools.verify() {
                return refuse_publish(ctx, run, &format!("{why} (checked before the pull request)")).await;
            }
            let base_ref = run.base_ref.clone().context("the run has no base branch")?;
            let url = github::create_draft_pr(&*ctx.gh, &run.repo, &branch, &base_ref, &title, &body).await?;
            store::update_run_in(&ctx.db, run.id, RS::Publishing, vec![("pr_url", url.clone().into()), ("pr_opened_at", crate::timestamp::now().into())]).await?;
            url
        }
    };
    if run.pr_url.as_deref() != Some(url.as_str()) {
        store::update_run_in(&ctx.db, run.id, RS::Publishing, vec![("pr_url", url.clone().into())]).await?;
    }
    // The issue comment with the link, then in review.
    let ev = store::event(&ctx.db, run.event_id).await?;
    let now = store::run(&ctx.db, run.id).await?;
    let Some(c) = post_issue_comment(ctx, &now, &ev, &url, first).await? else { return Ok(()) };
    let mut set = c.set;
    set.push(("pr_url", url.clone().into()));
    let why = format!("draft pull request {url} open on {branch}");
    if store::advance_run(&ctx.db, run.id, RS::Publishing, RE::DraftPrOpened, Who::Code, &why, set, None).await? {
        let it = store::run(&ctx.db, run.id).await?;
        let tests = it.tests_status.clone().unwrap_or_else(|| "not_run".into());
        let notice = finished_notice(ctx, &it, crate::work::notice::ResultKind::DraftPrOpened).await;
        note_once(
            ctx,
            run.id,
            &fill_run(&ctx.cfg.texts.pr_opened, &run_vars(ctx, &it), &[("tests", &tests), ("pr_number", pr_number(&url))]),
            &format!("pr:{url}"),
            Some(notice),
        )
        .await?;
        note(ctx, run.id, &c.note, None).await?;
    }
    Ok(())
}

/// Mode `merge` (rulings Q6, Q11): read the remote default branch live; it
/// must be the run's base the gates passed on, else the run rejoins onto
/// the new tip; then a fast-forward push of exactly the integration commit,
/// leased on that base. Never `gh pr merge`.
async fn publish_merge(ctx: &Ctx, run: &Run, mirror: &Path, remote: &git::Remote, integ: &str, first: &Revision) -> Result<()> {
    let default = run.base_ref.clone().context("the run has no base branch")?;
    let base = run.base_sha.clone().context("the run has no base commit")?;
    if git::remote_head(mirror, remote).await? != default {
        return refuse_publish(ctx, run, &format!("the remote's default branch is no longer {default}; nothing was pushed")).await;
    }
    let at = git::remote_branch(mirror, remote, &default).await?;
    if at.as_deref() != Some(base.as_str()) {
        return rejoin_or_block(ctx, run, mirror, remote, integ, &base, at).await;
    }
    if let Some(why) = gate_holds(ctx, run, mirror, integ, true).await? {
        return refuse_publish(ctx, run, &why).await;
    }
    let target = format!("{} refs/heads/{default}", remote.url);
    if !store::claim_push_intent(&ctx.db, run.id, integ, &target).await? {
        return Ok(());
    }
    // The last read before the push: the authorization point.
    if !source_unchanged(ctx, run, "the merge", first).await? {
        store::update_run_in(&ctx.db, run.id, RS::Publishing, vec![("push_intent", Val::Text(None)), ("push_target", Val::Text(None))]).await?;
        return Ok(());
    }
    if let Err(e) = git::push_checked(mirror, remote, integ, &default, &base).await {
        // Package S3: not attempted; the intent is withdrawn, the step waits.
        if crate::swarm::gate::waits(&e).is_some() {
            store::update_run_in(&ctx.db, run.id, RS::Publishing, vec![("push_intent", Val::Text(None)), ("push_target", Val::Text(None))]).await?;
            return Err(e);
        }
        if let Some(u) = e.downcast_ref::<git::PushUnverified>() {
            return refuse_publish(ctx, run, &u.to_string()).await;
        }
        // The lease refused: the default moved between the read and the
        // push. Nothing changed at the remote; ruling Q11.
        let now = git::remote_branch(mirror, remote, &default).await?;
        if now.as_deref() != Some(base.as_str()) && now.as_deref() != Some(integ) {
            store::update_run_in(&ctx.db, run.id, RS::Publishing, vec![("push_intent", Val::Text(None)), ("push_target", Val::Text(None))]).await?;
            return rejoin_or_block(ctx, run, mirror, remote, integ, &base, now).await;
        }
        return Err(e);
    }
    record_merged(ctx, run, integ, &default).await
}

async fn record_merged(ctx: &Ctx, run: &Run, integ: &str, default: &str) -> Result<()> {
    let why = format!("{default} fast-forwarded to {}, the tested commit", short(integ));
    let moved = store::advance_run(
        &ctx.db,
        run.id,
        RS::Publishing,
        RE::MergePushed,
        Who::Code,
        &why,
        vec![("merged_sha", integ.to_string().into()), ("merged_at", crate::timestamp::now().into()), ("push_intent", Val::Text(None)), ("push_target", Val::Text(None))],
        None,
    )
    .await?;
    tracing::info!(run = run.id, "work: run merged by a fast-forward push");
    if moved {
        let it = store::run(&ctx.db, run.id).await?;
        let notice = finished_notice(ctx, &it, crate::work::notice::ResultKind::Merged).await;
        note_once(ctx, run.id, &format!("✅ Merged: {why}."), &format!("finished:{}", run.id), Some(notice)).await?;
    }
    Ok(())
}

/// The default branch moved since the base the gates passed on (ruling
/// Q11): while rejoins are left (`max_fix_rounds`), replay the joined work
/// onto the new tip ([`merge::rejoin`]) and return to building, so tests and
/// review run again; else block.
async fn rejoin_or_block(ctx: &Ctx, run: &Run, mirror: &Path, remote: &git::Remote, integ: &str, base: &str, now: Option<String>) -> Result<()> {
    let p = published(ctx, run).await?;
    let Some(tip) = now else {
        return refuse_publish(ctx, run, "the default branch no longer exists at the remote; nothing was pushed").await;
    };
    if p.rejoins >= ctx.cfg.max_fix_rounds as i64 {
        return refuse_publish(ctx, run, &format!("the default branch moved again and no rejoin is left ({} of {} used); nothing was pushed", p.rejoins, ctx.cfg.max_fix_rounds)).await;
    }
    git::sync_mirror(&clones_dir(ctx)?, &run.repo, remote).await?;
    let (new_integ, map) = match merge::rejoin(mirror, base, &tip, integ, &join_identity(ctx)).await {
        Ok(r) => r,
        Err(e) => match join::is_refusal(&e) {
            Some(why) => return refuse_publish(ctx, run, &why).await,
            None => return Err(e),
        },
    };
    let items = store::items(&ctx.db, run.id).await?;
    let joins: Vec<(i64, String)> = items
        .iter()
        .filter_map(|i| i.join_sha.as_ref().and_then(|j| map.iter().find(|(old, _)| old == j)).map(|(_, new)| (i.id, new.clone())))
        .collect();
    let intent = store::RejoinIntent {
        run_id: run.id,
        old_integration: integ.to_string(),
        new_integration: new_integ.clone(),
        new_base: tip.clone(),
        joins_json: serde_json::to_string(&joins)?,
    };
    store::put_rejoin_intent(&ctx.db, &intent).await?;
    if !join::move_ref(mirror, &join::integration_ref(run.id), &new_integ, integ).await? {
        return refuse_publish(ctx, run, "the integration ref moved during the rejoin; nothing was pushed").await;
    }
    let why = format!("the default branch moved to {}; the joined work was rejoined onto it (rejoin {} of {})", short(&tip), p.rejoins + 1, ctx.cfg.max_fix_rounds);
    store::record_rejoin(&ctx.db, &intent, &why).await?;
    Ok(())
}

/// What settling an outstanding push intent found.
enum Intent {
    /// No intent (none, or the push did not happen and it was cleared; or a
    /// branch push was recorded and publishing continues).
    None,
    /// The merge push happened: recorded, the run is merged.
    Merged,
    /// The outcome cannot be established: the run is blocked, nothing is
    /// replayed.
    Uncertain(String),
}

/// Settle the push intent a stopped step left (review P10-07), by its
/// stored target (remote URL and full ref) and exact commit id:
/// - the run branch: holding the intent's commit → the push is recorded;
///   absent or at the commit this run pushed before → it did not happen;
/// - the default branch: after a fetch, the intent's commit is its tip or
///   an ancestor of its tip → the merge is recorded with that commit (a
///   later commit on the default is left alone); the default still at the
///   run's base → it did not happen;
/// - anything else, or a target that no longer matches the configuration:
///   "publication uncertain".
async fn settle_push_intent(ctx: &Ctx, run: &Run, mirror: &Path, remote: &git::Remote) -> Result<Intent> {
    let p = published(ctx, run).await?;
    let (Some(sha), Some(target)) = (p.push_intent.clone(), p.push_target.clone()) else { return Ok(Intent::None) };
    let uncertain = |why: &str| Ok(Intent::Uncertain(format!("publication-uncertain: the push of {} to {target} {why}; nothing is pushed again", short(&sha))));
    let Some((url, full)) = target.split_once(' ') else { return uncertain("has no readable target") };
    let Some(branch) = full.strip_prefix("refs/heads/") else { return uncertain("has no branch target") };
    if url != remote.url {
        return uncertain("names another remote than the configured one");
    }
    let clear = || store::update_run_in(&ctx.db, run.id, RS::Publishing, vec![("push_intent", Val::Text(None)), ("push_target", Val::Text(None))]);
    if branch == git::run_branch(run.id) {
        let at = git::remote_branch(mirror, remote, branch).await?;
        if at.as_deref() == Some(sha.as_str()) {
            store::update_run_in(&ctx.db, run.id, RS::Publishing, vec![("pushed_sha", sha.clone().into()), ("pushed_at", crate::timestamp::now().into()), ("push_intent", Val::Text(None)), ("push_target", Val::Text(None)), ("branch", branch.to_string().into())]).await?;
            return Ok(Intent::None);
        }
        if at.is_none() || at == p.pushed_sha {
            clear().await?;
            return Ok(Intent::None);
        }
        return uncertain("cannot be established: the branch holds another commit");
    }
    if Some(branch) == run.base_ref.as_deref() {
        git::sync_mirror(&clones_dir(ctx)?, &run.repo, remote).await?;
        let tip = join::read_ref(mirror, &format!("refs/heads/{branch}")).await?;
        let Some(tip) = tip else { return uncertain("cannot be established: the default branch is gone") };
        if tip == sha || git::is_ancestor(mirror, &sha, &tip).await? {
            record_merged(ctx, run, &sha, branch).await?;
            return Ok(Intent::Merged);
        }
        if run.base_sha.as_deref() == Some(tip.as_str()) {
            clear().await?;
            return Ok(Intent::None);
        }
        return uncertain("cannot be established: the default branch moved and does not contain it");
    }
    uncertain("names a ref this run does not publish to")
}

/// A crash between moving the integration ref for a rejoin and recording
/// it: the ref is at the rejoin intent's new commit while work.db still has
/// the old one; record it from the intent. `Some(reason)` when the ref
/// points elsewhere.
enum Settled {
    Clean,
    Recorded,
    Foreign(String),
}

async fn settle_rejoin(ctx: &Ctx, run: &Run, mirror: &Path, integ: &str) -> Result<Settled> {
    let at = join::read_ref(mirror, &join::integration_ref(run.id)).await?;
    if at.as_deref() == Some(integ) {
        return Ok(Settled::Clean);
    }
    match store::rejoin_intent(&ctx.db, run.id).await? {
        Some(i) if i.old_integration == integ && Some(i.new_integration.as_str()) == at.as_deref() => {
            store::record_rejoin(&ctx.db, &i, "a rejoin whose record was lost (a crash) was recorded from its intent").await?;
            Ok(Settled::Recorded)
        }
        _ => Ok(Settled::Foreign(
            "the integration ref does not point to the commit the gates passed on, and no rejoin of this run explains it; nothing was pushed".into(),
        )),
    }
}

/// The secrets guard over what publishing would push: the added lines of
/// `base..integ` (with the paths of the change, for the structural rules)
/// and every join commit's header. `clean`, or `hit: <categories>`.
async fn secrets_scan(ctx: &Ctx, run: &Run, integ: &str) -> Result<String> {
    let base = run.base_sha.clone().context("the run has no base commit")?;
    let wd = clones_dir(ctx)?;
    let mirror = git::open_mirror(&wd, &run.repo, &remote_for(ctx, &run.repo)?).await?;
    let Some(added) = git::added_text(&mirror, &base, integ, ctx.cfg.scan_max_bytes).await? else {
        return Ok(format!("hit: the diff is larger than [work] scan_max_bytes ({} bytes)", ctx.cfg.scan_max_bytes));
    };
    // Binary files (review P9-08): refused unless the repository allows
    // them; allowed UTF-16 content is decoded and scanned.
    let binaries = git::binary_changes(&mirror, &base, integ).await?;
    let repo = repo_cfg(ctx, run)?;
    if !repo.allow_binary_files {
        if let Some((p, _)) = binaries.iter().find(|(_, b)| b.is_some()) {
            return Ok(format!("hit: the change adds or changes the binary file {p} (allow_binary_files = false)"));
        }
    }
    let commits = git::rev_list(&mirror, &base, integ).await?;
    let email = configured_author_email(ctx);
    let mut text = added;
    for (_, b) in &binaries {
        if let Some(t) = b.as_deref().and_then(git::decode_utf16) {
            text.push('\n');
            text.push_str(&t);
        }
    }
    for c in &commits {
        text.push('\n');
        text.push_str(&header_for_guard(&git::commit_header(&mirror, c).await?, &email));
    }
    let paths = git::changed_files(&mirror, &base, integ).await?;
    Ok(match ctx.guard.scan_change(&text, &paths).await {
        publish::Verdict::Clean => gates::SECRETS_CLEAN.to_string(),
        publish::Verdict::Hit(cats) => format!("hit: {}", cats.join(", ")),
    })
}
