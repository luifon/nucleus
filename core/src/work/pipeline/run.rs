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
    let items = store::items(&ctx.db, run.id).await?;
    if let Some(f) = items.iter().find(|i| i.state == ItemState::Failed.as_str()) {
        let why = format!("item {} failed: {}", f.seq, f.error.as_deref().unwrap_or("no reason recorded"));
        return run_states::block(ctx, run, RS::Building, RE::ItemFailed, &why).await;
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
    for it in items.iter().filter(|i| i.state == ItemState::Ready.as_str() && i.current_task_id.is_none()) {
        if free == 0 || node_free == 0 {
            break;
        }
        let its_deps: Vec<&store::Item> =
            deps.iter().filter(|(i, _)| *i == it.id).filter_map(|(_, d)| items.iter().find(|x| x.id == *d)).collect();
        if start_builder(ctx, run, it, &its_deps).await? {
            free -= 1;
            node_free -= 1;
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

/// Start the builder of a ready item: claim its slot (compare-and-set), make
/// its clone at its base, create the task (engineer profile, profile `code`,
/// the level as the link `level:<level>`, the claim as the link
/// `claim:<claim>`), record it (`ready → building`) and launch it. False
/// when another process claimed the item first.
async fn start_builder(ctx: &Ctx, run: &Run, item: &store::Item, deps: &[&store::Item]) -> Result<bool> {
    let Some(claim) = store::claim_item_slot(&ctx.db, item.id).await? else { return Ok(false) };
    let started = async {
        let base = if deps.is_empty() {
            run.base_sha.clone().context("the run has no base commit")?
        } else {
            store::integration(&ctx.db, run.id).await?.integration_sha.context("the run has no integration commit for a dependent item")?
        };
        let wd = clones_dir(ctx)?;
        let mirror = git::mirror_path(&wd, &run.repo);
        let wt = item_clone(ctx, run, item)?;
        git::prepare_clone_at(&mirror, &wt, &base, &item_base_ref(run, item)).await?;
        let ev = store::event(&ctx.db, run.event_id).await?;
        let repo = repo_cfg(ctx, run)?;
        let brief = briefs::builder_brief(run, &ev.body, item, deps, repo.test_command.as_deref())?;
        let agent = engineer_agent(ctx, run).await?;
        let task = tasks::create(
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
                    (crate::work::levels::LEVEL_LINK.to_string(), item.level.clone()),
                    ("claim".to_string(), claim.clone()),
                ],
                workdir: Some(wt.clone()),
                profile: WorkerProfile::Code,
                agent,
                host_pin: None,
                requirements: Default::default(),
            },
            &Scope::Operator,
        )
        .await?;
        if !store::start_item(&ctx.db, item.id, &claim, &task.id, &wt.to_string_lossy(), &base).await? {
            let _ = tasks::request_cancel(&ctx.ws, &ctx.tasks_db, &ctx.tasks_cfg, &task.id, &Scope::Operator).await;
            bail!("item {} of run #{} changed while its builder was created", item.seq, run.id);
        }
        ctx.launcher.launch(&ctx.ws, &ctx.tasks_db, &task.id).await?;
        tracing::info!(run = run.id, item = item.seq, task = task.short_id(), level = %item.level, "work: builder started");
        anyhow::Ok(())
    }
    .await;
    if let Err(e) = started {
        // Nothing was recorded: the claim goes back, the item stays ready.
        store::release_item_claim(&ctx.db, item.id, &claim).await?;
        return Err(e);
    }
    Ok(true)
}

/// Follow a building item's task: done → the import collects its commit
/// (`collected`), or the item fails when the builder changed nothing or the
/// import is refused; ended → `ready` again while attempts are left, else
/// failed.
async fn follow_builder(ctx: &Ctx, run: &Run, item: &store::Item) -> Result<()> {
    let Some(id) = item.current_task_id.clone() else { return Ok(()) };
    let status = match tasks::get(&ctx.tasks_db, &id, &Scope::Operator).await {
        Ok(t) => Ok(t),
        Err(_) => Err(format!("the task {id} is missing from the ledger")),
    };
    let (done, why) = match &status {
        Ok(t) => match t.status() {
            TaskStatus::Queued | TaskStatus::Running => return Ok(()),
            TaskStatus::Done => (true, String::new()),
            s => (false, format!("the builder task {} ended as {}: {}", t.short_id(), s.as_str(), t.error.as_deref().unwrap_or("no reason"))),
        },
        Err(e) => (false, e.clone()),
    };
    if !done {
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
    let wd = clones_dir(ctx)?;
    let mirror = git::mirror_path(&wd, &run.repo);
    let remote = remote_for(ctx, &run.repo)?;
    let wt = PathBuf::from(item.clone_path.as_deref().context("a building item has no clone")?);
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
    match git::import_to(&mirror, &remote, &wt, &base, &target, &tag, &spec, &limits).await {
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
                ],
            )
            .await?;
        }
        Ok(None) => {
            let (why, set) = give_up("the builder changed no file".into());
            store::advance_item(&ctx.db, item.id, ItemState::Building, ItemEvent::GaveUp, Who::Code, &why, set).await?;
        }
        Err(e) => match e.downcast_ref::<git::ImportRefused>() {
            Some(r) => {
                let (why, set) = give_up(format!("the builder's work was not imported: {r}"));
                store::advance_item(&ctx.db, item.id, ItemState::Building, ItemEvent::GaveUp, Who::Code, &why, set).await?;
            }
            None => return Err(e),
        },
    }
    Ok(())
}

/// Cancel of the run: every running builder task is cancelled, every item
/// clone removed, and every item that is not cancelled moves to cancelled
/// (the item table's `run_cancelled`, operator).
pub(super) async fn stop_items(ctx: &Ctx, run: &Run) -> Result<()> {
    for it in store::items(&ctx.db, run.id).await? {
        let Some(from) = ItemState::parse(&it.state) else { continue };
        if from == ItemState::Cancelled {
            continue;
        }
        if let Some(t) = it.current_task_id.as_deref().filter(|t| store::claim_age_secs(t).is_none()) {
            let _ = tasks::request_cancel(&ctx.ws, &ctx.tasks_db, &ctx.tasks_cfg, t, &Scope::Operator).await;
        }
        if let Some(p) = &it.clone_path {
            git::remove_clone(Path::new(p))?;
        }
        store::advance_item(
            &ctx.db,
            it.id,
            from,
            ItemEvent::RunCancelled,
            Who::Operator,
            "the run was cancelled",
            vec![("current_task_id", Val::Text(None)), ("clone_path", Val::Text(None))],
        )
        .await?;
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
