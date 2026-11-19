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

use crate::work::{gates, join, review};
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
        let why = format!("item {} failed: {}", f.seq, f.error.as_deref().unwrap_or("no reason recorded"));
        return run_states::block(ctx, run, RS::Building, RE::ItemFailed, &why).await;
    }
    // The join of built items, in plan order (P7).
    if let Some(why) = join_items(ctx, run).await? {
        return run_states::block(ctx, run, RS::Building, RE::ItemFailed, &why).await;
    }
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
        let reuse = item.base_sha.as_deref() == Some(base.as_str())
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
        if !reuse {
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
                briefs::resolve_brief(run, &ev.body, item, conflicted, &joined, &c.files, repo.test_command.as_deref())?
            }
            None => briefs::builder_brief(run, &ev.body, item, deps, repo.test_command.as_deref())?,
        };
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
        Err(e) => {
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
        ("current_task_id", Val::Text(None)),
    ];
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
    if let Some(node) = item.host.as_deref() {
        bail!("item {} has its clone on node {node}; the build check on a node comes with package P8", item.seq);
    }
    let repo = repo_cfg(ctx, run)?;
    let Some(command) = repo.build_check_command() else {
        return Ok(git::CommandRun { status: "not_run", output: String::new() });
    };
    // The check runs on exactly the imported commit, in a checkout Nucleus
    // makes from the mirror and removes afterwards (P9): what the command
    // writes never enters the builder's clone, so a later import cannot
    // collect it (the P6 open item).
    let head = item.head_sha.as_deref().context("a collected item has no commit")?;
    let wd = clones_dir(ctx)?;
    let mirror = git::open_mirror(&wd, &run.repo, &remote_for(ctx, &run.repo)?).await?;
    let dir = git::RemoveOnDrop(git::repo_dir(&wd, &run.repo).join(format!("run-{}-check-{}", run.id, item.seq)));
    git::prepare_clone_at(&mirror, &dir.0, head, &check_pin_ref(run, item)).await?;
    git::run_command(&dir.0, Some(command), timeout, &repo.env_pass).await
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
    // One tick collects: the task id becomes a claim first.
    let Some(claim) = store::claim_item_collect(&ctx.db, item.id, &id).await? else { return Ok(()) };
    match collect(ctx, run, item, &id).await {
        Ok(true) => Ok(()),
        Ok(false) => store::return_collect_claim(&ctx.db, item.id, &claim).await,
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
    let moved = match git::import_to(&mirror, &remote, &wt, &base, &target, &tag, &spec, &limits).await {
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
    /// The conflicted paths, as `merge-tree` listed them.
    pub files: Vec<String>,
    /// The integration commit the merge was computed on.
    pub integration_sha: String,
    /// The tree with conflict markers.
    pub tree: String,
    /// The mirror commit that carries that tree, and its ref.
    pub commit: String,
    pub conflict_ref: String,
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
            join::check_no_markers(mirror, head, &rec.files).await?;
            Some(conflicted.id)
        }
        _ => None,
    };
    match join::merge(mirror, base, integ, head).await? {
        join::Merge::Clean(tree) => {
            join::check_links(mirror, &tree, run_base).await?;
            let c = join::commit(mirror, &tree, integ, &join::join_message(run.id, it.seq), &join_identity(ctx)).await?;
            if !join::move_ref(mirror, &join::integration_ref(run.id), &c, integ).await? {
                return Ok(Joined::Lost);
            }
            // A crash here leaves the ref ahead of work.db: `settle_ref`
            // records it on the next tick.
            if !store::record_join(&ctx.db, run.id, it.id, integ, &c, resolves).await? {
                // The item or the run moved meanwhile: the ref goes back,
                // only while it still points to this commit.
                join::move_ref(mirror, &join::integration_ref(run.id), integ, &c).await?;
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
            let rec = ConflictRecord { files, integration_sha: integ.to_string(), tree, commit, conflict_ref: cref };
            if store::record_conflict(&ctx.db, run.id, it.id, &serde_json::to_string(&rec)?).await?.is_none() {
                return Ok(Joined::Lost);
            }
            tracing::info!(run = run.id, item = it.seq, files = rec.files.len(), "work: join conflict; a resolve item was created");
            Ok(Joined::Conflict)
        }
    }
}

/// The integration ref must point to the recorded integration commit. A
/// crash between moving the ref and recording the join leaves the ref one
/// join commit ahead: when that commit has the recorded commit as its only
/// parent, the code-owned message of a built item of this run, and the tree
/// the join computes again for that item, it is recorded now. Anything else
/// blocks the run (`Some(reason)`).
async fn settle_ref(ctx: &Ctx, run: &Run, mirror: &Path, iref: &str, run_base: &str) -> Result<Option<String>> {
    let integ = store::integration(&ctx.db, run.id).await?.integration_sha.context("the run has no integration commit")?;
    let at = join::read_ref(mirror, iref).await?;
    if at.as_deref() == Some(integ.as_str()) {
        return Ok(None);
    }
    let moved = || Ok(Some(format!("the integration ref {iref} does not point to the recorded integration commit")));
    let Some(at) = at else { return moved() };
    let (parents, message, tree) = join::commit_facts(mirror, &at).await?;
    if parents != [integ.clone()] {
        return moved();
    }
    for it in store::items(&ctx.db, run.id).await?.iter().filter(|i| i.state == ItemState::Built.as_str()) {
        if message.trim_end() != join::join_message(run.id, it.seq).trim_end() {
            continue;
        }
        let (Some(head), Some(base)) = (it.head_sha.as_deref(), it.base_sha.as_deref()) else { continue };
        join::check_item_commit(mirror, &item_commit_ref(run, it), head, base, &integ).await?;
        if join::merge(mirror, base, &integ, head).await? != join::Merge::Clean(tree.clone()) {
            continue;
        }
        join::check_links(mirror, &tree, run_base).await?;
        let resolves = if it.kind == "resolve" { Some(resolved_by(ctx, run, it).await?.0.id) } else { None };
        store::record_join(&ctx.db, run.id, it.id, &integ, &at, resolves).await?;
        tracing::warn!(run = run.id, item = it.seq, "work: a join whose record was lost (a crash) was recorded");
        return Ok(None);
    }
    moved()
}

/// Reconcile a finished run's items (review P5-04). Idempotent; the cancel
/// runs it, and every tick runs it again for a run in a terminal state until
/// each item is marked reconciled, so a crash after the run's transition or
/// a builder bound concurrently with the cancel is still handled:
/// - every builder task of the item still queued or running (found by its
///   `work` and `item` links, whatever the item row records) is cancelled;
/// - the item's clone is removed: the recorded path and the code-derived
///   path (a clone made before its task was bound is not recorded);
/// - the item's two mirror refs, by their exact code-derived names, each
///   only while it points to the recorded commit;
/// - in a cancelled run, an item that is not finished moves to cancelled.
///
/// An item is marked reconciled only when none of its tasks is still queued
/// or running.
pub(super) async fn reconcile_finished(ctx: &Ctx, run: &Run) -> Result<()> {
    let cancelled = run.run_state() == Some(RS::Cancelled);
    let mirror = match (clones_dir(ctx), remote_for(ctx, &run.repo)) {
        (Ok(wd), Ok(remote)) if git::mirror_path(&wd, &run.repo).is_dir() => Some(git::open_mirror(&wd, &run.repo, &remote).await?),
        _ => None,
    };
    // The run's own checkouts (tests, review; P9).
    if let Ok(wd) = clones_dir(ctx) {
        for dir in [tests_dir(&wd, run), review_dir(&wd, run)] {
            if std::fs::symlink_metadata(&dir).is_ok() {
                git::remove_clone(&dir)?;
            }
        }
    }
    for it in store::items_to_reconcile(&ctx.db, run.id).await? {
        for t in &live_item_tasks(ctx, run, &it).await? {
            let _ = tasks::request_cancel(&ctx.ws, &ctx.tasks_db, &ctx.tasks_cfg, t, &Scope::Operator).await;
        }
        let derived = item_clone(ctx, run, &it).ok();
        for p in it.clone_path.iter().map(PathBuf::from).chain(derived) {
            if std::fs::symlink_metadata(&p).is_ok() {
                git::remove_clone(&p)?;
            }
        }
        if let Some(m) = &mirror {
            git::delete_ref(m, &item_commit_ref(run, &it), it.head_sha.as_deref()).await?;
            git::delete_ref(m, &item_base_ref(run, &it), it.base_sha.as_deref()).await?;
            // A join conflict's commit, by the ref and commit it recorded (P7).
            if let Some(rec) = it.conflict_json.as_deref().and_then(|j| serde_json::from_str::<ConflictRecord>(j).ok()) {
                git::delete_ref(m, &rec.conflict_ref, Some(&rec.commit)).await?;
            }
        }
        let finished = |s: ItemState| matches!(s, ItemState::Cancelled | ItemState::Failed);
        if cancelled {
            if let Some(from) = ItemState::parse(&it.state).filter(|s| !finished(*s)) {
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
        }
        let moved_on = !cancelled || ItemState::parse(&store::item(&ctx.db, it.id).await?.state).is_some_and(finished);
        if moved_on && live_item_tasks(ctx, run, &it).await?.is_empty() {
            store::mark_item_cleaned(&ctx.db, it.id).await?;
        }
    }
    Ok(())
}

/// The item's builder tasks still queued or running, by their `work` and
/// `item` links.
async fn live_item_tasks(ctx: &Ctx, run: &Run, item: &store::Item) -> Result<Vec<String>> {
    Ok(sqlx::query_scalar(
        "SELECT t.id FROM tasks t
           JOIN task_links w ON w.task_id = t.id AND w.rel = 'work' AND w.target = ?1
           JOIN task_links i ON i.task_id = t.id AND i.rel = 'item' AND i.target = ?2
          WHERE t.status IN ('queued', 'running')",
    )
    .bind(run.tag())
    .bind(item.seq.to_string())
    .fetch_all(&ctx.tasks_db)
    .await?)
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

/// The folder of the run's test checkout (next to the item clones, outside
/// every agent clone).
fn tests_dir(wd: &Path, run: &Run) -> PathBuf {
    git::repo_dir(wd, &run.repo).join(format!("run-{}-tests", run.id))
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
    if gates_of(&facts).tests == gates::Gate::Pending && !run_tests(ctx, run, &facts).await? {
        return Ok(());
    }
    let facts = store::gate_facts(&ctx.db, run.id).await?;
    let integ = facts.integration_sha.clone().unwrap_or_default();
    match gates_of(&facts).tests {
        gates::Gate::Passed => {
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

fn short(sha: &str) -> &str {
    &sha[..12.min(sha.len())]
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
            return Err(e);
        }
    };
    let output = crate::secret_filter::CredentialRules::from_workspace(&ctx.ws).redact(&res.output).text;
    // A crash before this write leaves the claim: the tests run again
    // after it is released.
    store::record_tests(&ctx.db, run.id, &claim, &integ, res.status, &output).await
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
    git::run_command(&dir.0, repo.test_command.as_deref(), timeout, &repo.env_pass).await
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
            let json: String = sqlx::query_scalar("SELECT findings_json FROM run_reviews WHERE run_id = ?1 ORDER BY id DESC LIMIT 1")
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
        gates::Gate::Pending => Ok(()),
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
    let runner = crate::work::levels::session_for_level("hard").0.as_str();
    if store::record_review(&ctx.db, run.id, task, &integ, runner, &serde_json::to_string(&findings)?, high).await? {
        if let Ok(wd) = clones_dir(ctx) {
            drop(git::RemoveOnDrop(review_dir(&wd, run)));
        }
        tracing::info!(run = run.id, high, findings = findings.len(), "work: review recorded");
    }
    Ok(Ok(()))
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
    let Some(claim) = store::claim_task_slot(&ctx.db, run.id, RS::Reviewing.as_str()).await? else { return Ok(()) };
    let started = async {
        let wd = clones_dir(ctx)?;
        let mirror = git::open_mirror(&wd, &run.repo, &remote_for(ctx, &run.repo)?).await?;
        let Some(diff) = git::diff_text(&mirror, &base, &integ, ctx.cfg.scan_max_bytes).await? else {
            return Ok(Some(format!("the run's diff is larger than [work] scan_max_bytes ({} bytes); it cannot be reviewed", ctx.cfg.scan_max_bytes)));
        };
        let dir = review_dir(&wd, run);
        git::prepare_clone_at(&mirror, &dir, &integ, &review_pin_ref(run)).await?;
        std::fs::write(dir.join(briefs::REVIEW_DIFF_FILE), diff)?;
        let ev = store::event(&ctx.db, run.event_id).await?;
        let all = store::items(&ctx.db, run.id).await?;
        let items: Vec<&store::Item> = all.iter().collect();
        let brief = briefs::review_brief(run, &ev.body, &items, &integ, refused)?;
        let agent = engineer_agent(ctx, run).await?;
        let task = tasks::create(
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
                    (crate::work::levels::LEVEL_LINK.to_string(), "hard".to_string()),
                    ("sha".to_string(), integ.clone()),
                    ("claim".to_string(), claim.clone()),
                ],
                workdir: Some(dir.clone()),
                profile: WorkerProfile::ReadOnly,
                agent,
                host_pin: None,
                requirements: Default::default(),
            },
            &Scope::Operator,
        )
        .await?;
        if !store::bind_claimed_task(&ctx.db, run.id, &claim, &task.id).await? {
            let _ = tasks::request_cancel(&ctx.ws, &ctx.tasks_db, &ctx.tasks_cfg, &task.id, &Scope::Operator).await;
            bail!("run #{} left reviewing while its reviewer was created", run.id);
        }
        ctx.launcher.launch(&ctx.ws, &ctx.tasks_db, &task.id).await?;
        tracing::info!(run = run.id, task = task.short_id(), "work: reviewer started");
        anyhow::Ok(None)
    }
    .await;
    match started {
        Ok(None) => Ok(()),
        Ok(Some(why)) => {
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
    if g.tests != gates::Gate::Passed || g.review != gates::Gate::Passed {
        let why = "the tests or the review did not pass on the integration commit".to_string();
        return run_states::block(ctx, run, RS::Publishing, RE::SecretsFound, &why).await;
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
    Ok(())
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
    let commits = git::rev_list(&mirror, &base, integ).await?;
    let email = configured_author_email(ctx);
    let mut text = added;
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
