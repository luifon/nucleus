//! Items on nodes (ADR-049 §3.2, package P8): where an item's clone and
//! builder go, and the node side of its clone, collection, build check and
//! deletion, through P4's clone routes (`crate::work::bundle`).
//!
//! **Placement.** With `[nodes]` off, no peer, or no node client, every item
//! builds on the control plane, as before. A resolve item always builds
//! here (Nucleus writes the conflicted tree into its clone and imports it
//! against that tree, which the node routes do not do). Otherwise the
//! candidates are this machine (its report, with the tasks queued or
//! running here counted as used slots) and every node that answers its
//! capability read within [`CAPS_LIMIT`] and states this instance's kind (a
//! node of the other kind is never a candidate), with the tasks queued or
//! running on it counted as used slots when that is more than the sessions
//! it reports. Nodes the item was moved away from ([`avoid`]) are left out.
//! `node::placement::place` picks among them by the repository's
//! `[[work.repos]] requires`: the most free session slots, then RAM, load
//! and name. When none fits (each lacks a requirement or is full), the item
//! stays ready and waits for the next tick; nothing is forced onto a full
//! machine. A further turn of an item prefers the node that holds its clone
//! when that node still fits.
//!
//! **Failure of a node.** Every node call has a time limit. A builder task
//! whose node stops answering ends (the task worker gives up after two
//! minutes of silence), and a failed collection or build check on a node
//! counts as an ended turn: the item takes one more attempt by the P5 rule
//! (`MAX_ITEM_ATTEMPTS`), with that node avoided, so it goes to another
//! node or to the control plane, in a fresh clone; with no attempt left it
//! fails and blocks the run.
//!
//! **Clean-up.** Every clone made on a node is recorded in `meta`
//! (`nodeclone:<run>:<item>:<clone id>`, with its node, folder and builder
//! task) until the node confirms its deletion: after the item is joined,
//! when a turn moves the item elsewhere, and in every pass of the run-level
//! clean-up of a finished run. A node that does not answer then keeps the
//! record, the pass counts it as left over, and after the clean-up's last
//! pass the run shows "clean-up incomplete" with that clone named.

use super::*;
use crate::node::capabilities::Capabilities;
use crate::node::client::NodeClient;
use crate::node::placement::{self, Requirements};
use crate::work::bundle::{self, NodeClone};
use crate::work::join;
use crate::work::run_state::ItemState;

/// One capability read of a node.
pub(super) const CAPS_LIMIT: Duration = Duration::from_secs(20);
/// Making a clone on a node (reserve, bundle, prepare): below the item
/// claim's stale age (`store::CLAIM_STALE_SECS`), so a slow node never
/// outlives the claim of the step that waits for it.
pub(super) const PREPARE_LIMIT: Duration = Duration::from_secs(540);
/// Collecting a clone on a node (the import there and the bundle back).
pub(super) const COLLECT_LIMIT: Duration = Duration::from_secs(1_800);
/// Deleting a clone on a node.
pub(super) const DELETE_LIMIT: Duration = Duration::from_secs(120);
/// How often a queued builder task is marked alive while its clone is made
/// (the task sweep interrupts a queued task without a heartbeat after 180 s).
const HEARTBEAT_EVERY: Duration = Duration::from_secs(30);

/// Where an item goes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Place {
    Local,
    Node(String),
    /// Nothing fits now; the item stays ready.
    Wait(String),
}

/// The placement rule (pure). `local` is this machine's report; `nodes` the
/// reports of the nodes that answered and state this instance's kind;
/// `prefer` the node that holds the item's clone.
pub(super) fn choose(reqs: &Requirements, local: &Capabilities, nodes: &[Capabilities], avoid: &[String], prefer: Option<&str>, unreachable: &[String]) -> Place {
    let mut candidates = vec![local.clone()];
    candidates.extend(nodes.iter().filter(|n| n.node != local.node && !avoid.contains(&n.node)).cloned());
    if let Some(p) = prefer.filter(|p| *p != local.node && !avoid.iter().any(|a| a == p)) {
        if let Some(c) = candidates.iter().find(|c| c.node == p) {
            if reqs.missing(c).is_empty() && c.free_sessions() > 0 {
                return Place::Node(p.to_string());
            }
        }
    }
    match placement::place(reqs, &candidates, None, unreachable) {
        Ok(p) if p.node == local.node => Place::Local,
        Ok(p) => Place::Node(p.node),
        Err(e) => Place::Wait(format!("{e:#}")),
    }
}

/// The repository's `requires` as placement requirements.
fn requirements(ctx: &Ctx, run: &Run) -> Result<Requirements> {
    let repo = repo_cfg(ctx, run)?;
    Requirements::parse(&repo.requires.join(",")).with_context(|| format!("[[work.repos]] requires of {}", run.repo))
}

/// Where `item` builds now.
pub(super) async fn place_item(ctx: &Ctx, run: &Run, item: &store::Item, choice: &crate::models::Choice) -> Result<Place> {
    if ctx.nodes.clients.is_empty() || !ctx.nodes.cfg.enabled || item.kind == "resolve" {
        return Ok(if choice.runner == crate::runner::RunnerId::OpenCode && cfg!(target_os = "macos") {Place::Wait("waiting for a Linux node for the third runner".into())} else {Place::Local});
    }
    let mut reqs = requirements(ctx, run)?;
    if choice.runner == crate::runner::RunnerId::OpenCode {
        if reqs.os.as_deref().is_some_and(|os|os != "linux") {return Ok(Place::Wait("the third runner requires Linux".into()));}
        reqs.os = Some("linux".into());
    }
    let local = tasks::control_plane_report(&ctx.nodes.cfg, &ctx.tasks_db).await?;
    let avoid = avoided(ctx, item.id).await?;
    // The control plane's build command: a node is a candidate only when it
    // holds the same command for the repository (M4, L5).
    let want = repo_cfg(ctx, run)?.build_check_command().map(crate::node::command_digest);
    let mut nodes = Vec::new();
    let mut unreachable = Vec::new();
    let mut lacking = Vec::new();
    for c in ctx.nodes.clients.iter().filter(|c| c.node() != ctx.nodes.cfg.name && !avoid.iter().any(|a| a == c.node())) {
        let Some(read) = node_call(ctx, c.node(), CAPS_LIMIT, c.capabilities()).await? else {
            unreachable.push(c.node().to_string());
            continue;
        };
        match read {
            Ok(mut caps) if crate::node::client::check_same_instance(c.node(), ctx.nodes.cfg.test_instance, &caps).is_ok() => {
                // The recorded choice reaches the node (ADR-049 C3): only a node
                // whose report names the choice's runner may get it; a node of
                // an older build (no `runners`) gets only the default.
                if !node_starts(choice, &caps) {
                    lacking.push(format!("{} reports no runner {} for the item's recorded choice", c.node(), choice.runner.as_str()));
                    continue;
                }
                if let Some(w) = &want {
                    if caps.work_builds.get(&run.repo) != Some(w) {
                        lacking.push(format!("{} has no build command for {} equal to this machine's", c.node(), run.repo));
                        continue;
                    }
                }
                let queued = tasks::tasks_on_node(&ctx.tasks_db, c.node()).await?;
                caps.active_sessions = caps.active_sessions.max(queued);
                nodes.push(caps);
            }
            _ => unreachable.push(c.node().to_string()),
        }
    }
    Ok(match choose(&reqs, &local, &nodes, &avoid, item.host.as_deref(), &unreachable) {
        Place::Wait(why) if !lacking.is_empty() => Place::Wait(format!("{why}; {}", lacking.join("; "))),
        p => p,
    })
}

fn avoid_key(item_id: i64) -> String {
    format!("nodeavoid:{item_id}")
}

/// The nodes `item` was moved away from.
pub(super) async fn avoided(ctx: &Ctx, item_id: i64) -> Result<Vec<String>> {
    Ok(store::meta(&ctx.db, &avoid_key(item_id)).await?.map(|v| v.split(',').filter(|s| !s.is_empty()).map(str::to_string).collect()).unwrap_or_default())
}

/// Leave `node` out of `item`'s later placements.
pub(super) async fn avoid(ctx: &Ctx, item_id: i64, node: &str) -> Result<()> {
    let mut v = avoided(ctx, item_id).await?;
    if !v.iter().any(|n| n == node) {
        v.push(node.to_string());
    }
    store::set_meta(&ctx.db, &avoid_key(item_id), &v.join(",")).await
}

// ── a node that does not answer (M5) ─────────────────────────────────────

/// The first back-off after a node failed to answer; it doubles after each
/// further failure, up to [`BACKOFF_MAX`].
pub(super) const BACKOFF_FIRST: Duration = Duration::from_secs(60);
pub(super) const BACKOFF_MAX: Duration = Duration::from_secs(30 * 60);
/// The most time one tick spends waiting for node capability reads and
/// deletions; a call that would start after it is skipped for this tick.
pub(super) const TICK_NODE_BUDGET: Duration = Duration::from_secs(60);

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
struct Down {
    until_unix: i64,
    step_secs: u64,
}

fn down_key(node: &str) -> String {
    format!("nodedown:{node}")
}

/// `node` failed to answer recently and is still in its back-off.
pub(super) async fn backing_off(ctx: &Ctx, node: &str) -> Result<bool> {
    let now = chrono::Utc::now().timestamp();
    Ok(store::meta(&ctx.db, &down_key(node)).await?.and_then(|v| serde_json::from_str::<Down>(&v).ok()).is_some_and(|d| d.until_unix > now))
}

async fn node_failed(ctx: &Ctx, node: &str) -> Result<()> {
    let prev = store::meta(&ctx.db, &down_key(node)).await?.and_then(|v| serde_json::from_str::<Down>(&v).ok());
    let step = prev.map(|d| (d.step_secs * 2).min(BACKOFF_MAX.as_secs())).unwrap_or(BACKOFF_FIRST.as_secs());
    let d = Down { until_unix: chrono::Utc::now().timestamp() + step as i64, step_secs: step };
    store::set_meta(&ctx.db, &down_key(node), &serde_json::to_string(&d)?).await
}

async fn node_answered(ctx: &Ctx, node: &str) -> Result<()> {
    store::delete_meta(&ctx.db, &down_key(node)).await
}

/// One bounded call to `node`: skipped (`None`) while the node is in its
/// back-off or when this tick's node budget is spent; otherwise run within
/// `limit` (and the budget left). A timeout or a transport failure starts
/// or grows the node's back-off; any answer of the node ends it.
pub(super) async fn node_call<T, F>(ctx: &Ctx, node: &str, limit: Duration, fut: F) -> Result<Option<Result<T>>>
where
    F: std::future::Future<Output = Result<T>>,
{
    if backing_off(ctx, node).await? {
        return Ok(None);
    }
    let left = {
        let spent = *ctx.nodes.spent.lock().unwrap();
        TICK_NODE_BUDGET.saturating_sub(spent)
    };
    if left.is_zero() {
        return Ok(None);
    }
    let started = std::time::Instant::now();
    let r = tokio::time::timeout(limit.min(left), fut).await;
    *ctx.nodes.spent.lock().unwrap() += started.elapsed();
    match r {
        Err(_) => {
            node_failed(ctx, node).await?;
            Ok(Some(Err(anyhow::anyhow!("node {node} did not answer within {} s", limit.min(left).as_secs()))))
        }
        Ok(Err(e)) if crate::node::client::node_answer(&e).is_none() => {
            node_failed(ctx, node).await?;
            Ok(Some(Err(e)))
        }
        Ok(r) => {
            node_answered(ctx, node).await?;
            Ok(Some(r))
        }
    }
}

// ── an item that no machine takes (M3) ───────────────────────────────────

/// No machine fit the item for longer than `[work] placement_wait_minutes`:
/// the run is blocked with the reason.
#[derive(Debug)]
pub(super) struct WaitedTooLong(pub String);

impl std::fmt::Display for WaitedTooLong {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}
impl std::error::Error for WaitedTooLong {}

fn wait_key(item_id: i64) -> String {
    format!("nodewait:{item_id}")
}

/// Record that `item` waits for a machine (since the first such tick); a
/// [`WaitedTooLong`] error once it has waited longer than the setting.
pub(super) async fn note_wait(ctx: &Ctx, item: &store::Item, why: &str) -> Result<()> {
    let now = chrono::Utc::now().timestamp();
    let since = match store::meta(&ctx.db, &wait_key(item.id)).await?.and_then(|v| v.parse::<i64>().ok()) {
        Some(t) => t,
        None => {
            store::set_meta(&ctx.db, &wait_key(item.id), &now.to_string()).await?;
            now
        }
    };
    let limit = ctx.cfg.placement_wait_minutes as i64 * 60;
    if now - since >= limit {
        clear_wait(ctx, item.id).await?;
        return Err(anyhow::Error::new(WaitedTooLong(format!(
            "item {} waited {} minutes and no machine can take it: {why}",
            item.seq,
            (now - since) / 60
        ))));
    }
    Ok(())
}

pub(super) async fn clear_wait(ctx: &Ctx, item_id: i64) -> Result<()> {
    store::delete_meta(&ctx.db, &wait_key(item_id)).await
}

/// One clone on a node (a `meta` record until the node confirms deletion).
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, PartialEq, Eq)]
pub(super) struct CloneRecord {
    pub node: String,
    pub clone_id: String,
    pub path: String,
    pub base_sha: String,
    /// The builder task the clone was made for (the signer binds node
    /// requests to it).
    pub task: String,
    pub item_id: i64,
}

fn clone_key(run_id: i64, item_id: i64, clone_id: &str) -> String {
    format!("nodeclone:{run_id}:{item_id}:{clone_id}")
}

pub(super) async fn clones_of(ctx: &Ctx, run_id: i64) -> Result<Vec<(String, CloneRecord)>> {
    let rows = store::meta_with_prefix(&ctx.db, &format!("nodeclone:{run_id}:")).await?;
    Ok(rows.into_iter().filter_map(|(k, v)| serde_json::from_str(&v).ok().map(|r| (k, r))).collect())
}

/// The record of the clone at `path` of `item`, if it is on a node.
pub(super) async fn clone_at(ctx: &Ctx, run: &Run, item: &store::Item) -> Result<Option<CloneRecord>> {
    let (Some(host), Some(path)) = (item.host.as_deref(), item.clone_path.as_deref()) else { return Ok(None) };
    Ok(clones_of(ctx, run.id).await?.into_iter().map(|(_, r)| r).find(|r| r.item_id == item.id && r.node == host && r.path == path))
}

fn node_clone(r: &CloneRecord) -> NodeClone {
    NodeClone { node: r.node.clone(), clone_id: r.clone_id.clone(), path: r.path.clone(), base_sha: r.base_sha.clone() }
}

fn client<'a>(ctx: &'a Ctx, node: &str) -> Result<&'a NodeClient> {
    ctx.nodes.client(node).with_context(|| format!("this machine has no client for node {node}"))
}

/// Make the clone of `item` at `base` on `node` for the queued builder task
/// `task` (the task is recorded on that node first, so the signer can bind
/// the requests to it), record it, and set it as the task's working folder.
/// Each builder task has its own clone, named from the task id
/// (`node::clone_id_for_task`); the record is written before the reserve
/// (L3), so a clone that a cut-off preparation leaves is still deleted.
/// Returns the folder on the node.
pub(super) async fn prepare(ctx: &Ctx, run: &Run, item: &store::Item, task: &str, node: &str, base: &str) -> Result<String> {
    if !tasks::set_queued_remote(&ctx.tasks_db, task, node, None).await? {
        bail!("the builder task {task} is no longer queued for node {node}");
    }
    let clone_id = crate::node::clone_id_for_task(task).context("the builder task id is not a task id")?;
    let mut rec = CloneRecord {
        node: node.to_string(),
        clone_id: clone_id.clone(),
        path: String::new(),
        base_sha: base.to_string(),
        task: task.to_string(),
        item_id: item.id,
    };
    let key = clone_key(run.id, item.id, &clone_id);
    store::set_meta(&ctx.db, &key, &serde_json::to_string(&rec)?).await?;
    let c = client(ctx, node)?.for_task(task);
    let mirror = git::open_mirror(&clones_dir(ctx)?, &run.repo, &remote_for(ctx, &run.repo)?).await?;
    let put = bundle::put_clone(&c, task, &mirror, &run.repo, base, None);
    let made = match with_heartbeat(ctx, task, tokio::time::timeout(PREPARE_LIMIT, put)).await {
        Ok(r) => r?,
        Err(_) => bail!("making the clone on node {node} took longer than {} s", PREPARE_LIMIT.as_secs()),
    };
    rec.path = made.path.clone();
    store::set_meta(&ctx.db, &key, &serde_json::to_string(&rec)?).await?;
    if !tasks::set_queued_remote(&ctx.tasks_db, task, node, Some(Path::new(&made.path))).await? {
        bail!("the builder task {task} is no longer queued for node {node}");
    }
    Ok(made.path)
}

/// Run `fut` while the queued task `task` is marked alive.
async fn with_heartbeat<F: std::future::Future>(ctx: &Ctx, task: &str, fut: F) -> F::Output {
    tokio::pin!(fut);
    let mut tick = tokio::time::interval(HEARTBEAT_EVERY);
    loop {
        tokio::select! {
            out = &mut fut => return out,
            _ = tick.tick() => {
                let _ = tasks::touch_queued(&ctx.tasks_db, task).await;
            }
        }
    }
}

/// Collect the clone of a building item from its node: the node imports it
/// with the limits and spec given, and the commit is verified by
/// `bundle::verify_and_install` (the shared tree rules) before it enters the
/// mirror under `target`. `None`: the builder changed nothing.
#[allow(clippy::too_many_arguments)]
pub(super) async fn collect(ctx: &Ctx, run: &Run, item: &store::Item, task: &str, spec: &git::CommitSpec, limits: &git::ImportLimits, target: &str) -> Result<Option<String>> {
    let rec = clone_at(ctx, run, item).await?.context("the item's clone on its node is not recorded")?;
    let c = client(ctx, &rec.node)?.for_task(task);
    let wd = clones_dir(ctx)?;
    let remote = remote_for(ctx, &run.repo)?;
    let mirror = git::open_mirror(&wd, &run.repo, &remote).await?;
    let old = join::read_ref(&mirror, target).await?;
    match tokio::time::timeout(COLLECT_LIMIT, bundle::collect_clone(&c, &mirror, &remote, &node_clone(&rec), spec, limits, target, old.as_deref())).await {
        Ok(r) => r,
        Err(_) => bail!("collecting from node {} took longer than {} s", rec.node, COLLECT_LIMIT.as_secs()),
    }
}

/// The node had no free run slot (503): the check is tried again at a later
/// tick, without using an attempt (L5).
#[derive(Debug)]
pub(super) struct NodeBusy(pub String);

impl std::fmt::Display for NodeBusy {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "node {} has no free run slot", self.0)
    }
}
impl std::error::Error for NodeBusy {}

/// The build check of an item on its node: the node runs the build command
/// of its own settings (the same command as this machine's, checked at
/// placement) in a fresh checkout of the commit it collected (P4 run route,
/// P8 fix round H1); the answer must name exactly the item's commit.
pub(super) async fn build_check(ctx: &Ctx, run: &Run, item: &store::Item, timeout: Duration) -> Result<git::CommandRun> {
    let rec = clone_at(ctx, run, item).await?.context("the item's clone on its node is not recorded")?;
    let task = item.last_task_id.as_deref().context("a collected item has no builder task")?;
    let head = item.head_sha.as_deref().context("a collected item has no commit")?;
    let c = client(ctx, &rec.node)?.for_task(task);
    let ran = tokio::time::timeout(
        timeout + Duration::from_secs(120),
        bundle::run_in_clone(&c, &node_clone(&rec), &run.repo, crate::node::CommandKind::Build, timeout),
    )
    .await
    .map_err(|_| anyhow::anyhow!("the build check on node {} did not end within its time limit", rec.node))?;
    let ran = match ran {
        Ok(r) => r,
        Err(e) if crate::node::client::node_answer(&e).is_some_and(|a| a.status == 503) => {
            return Err(anyhow::Error::new(NodeBusy(rec.node.clone())));
        }
        Err(e) => return Err(e),
    };
    if ran.commit.as_deref() != Some(head) {
        bail!("node {} ran the build check on another commit than the collected {}", rec.node, &head[..12.min(head.len())]);
    }
    let status = match ran.status.as_str() {
        "passed" => "passed",
        "timeout" => "timeout",
        _ => "failed",
    };
    // `sandboxed` is the node's statement that its own wrapper started the
    // command sandbox and saw it apply (package "sandboxed commands"); the
    // primary records it as that statement: it cannot observe the node's
    // sandbox itself.
    let counts = statement_counts(&ran);
    Ok(git::CommandRun { status, output: ran.output, sandboxed: counts, inside_sandbox: ran.sandboxed })
}

/// Whether a node's "ran sandboxed" statement counts for a merge (review
/// P11-03): only one made under the current sandbox proof
/// ([`crate::work::gates::SANDBOX_PROOF_VERSION`]); an older node's build
/// states no version.
pub(super) fn statement_counts(ran: &crate::node::CloneRan) -> bool {
    ran.sandboxed && ran.sandbox_rule == Some(crate::work::gates::SANDBOX_PROOF_VERSION)
}

/// Delete one recorded clone on its node; the record goes only when the
/// node answered that it deleted the clone or holds no such clone (a typed
/// answer, M2). Returns a description of what is left, if anything.
async fn drop_one(ctx: &Ctx, key: &str, r: &CloneRecord) -> Result<Option<String>> {
    let left = format!("the clone {} on node {} ({})", r.clone_id, r.node, if r.path.is_empty() { "folder not yet known" } else { r.path.as_str() });
    let Some(c) = ctx.nodes.client(&r.node) else { return Ok(Some(format!("{left}; no client for that node here"))) };
    let c = c.for_task(&r.task);
    match node_call(ctx, &r.node, DELETE_LIMIT, bundle::delete_clone(&c, &node_clone(r))).await? {
        Some(Ok(crate::node::client::Deleted::Deleted | crate::node::client::Deleted::Absent)) => {
            store::delete_meta(&ctx.db, key).await?;
            Ok(None)
        }
        Some(Err(e)) => {
            tracing::warn!(node = %r.node, clone = %r.clone_id, err = %format!("{e:#}"), "work: deleting a clone on a node failed");
            Ok(Some(left))
        }
        None => Ok(Some(format!("{left}; the node is not answering"))),
    }
}

/// Delete the node clones of joined items, and the earlier clones of items
/// that moved to another place.
pub(super) async fn drop_finished(ctx: &Ctx, run: &Run) -> Result<()> {
    let items = store::items(&ctx.db, run.id).await?;
    for (key, r) in clones_of(ctx, run.id).await? {
        let Some(it) = items.iter().find(|i| i.id == r.item_id) else { continue };
        // Steps of one run run under its lock, one after the other, so a
        // clone that is not the item's current one is no longer used.
        let joined = it.state == ItemState::Joined.as_str();
        let moved = it.host.as_deref() != Some(r.node.as_str()) || it.clone_path.as_deref() != Some(r.path.as_str());
        if joined || moved {
            drop_one(ctx, &key, &r).await?;
        }
    }
    Ok(())
}

/// The ids of runs with a recorded node clone whose deletion the signer
/// still signs (its builder task is not finished, or finished at most
/// `node::signer::CLONE_DELETE_WINDOW` ago); the tick visits them so the
/// clean-up retries, also after it ended incomplete (L4).
pub(super) async fn runs_with_node_clones(ctx: &Ctx) -> Result<Vec<i64>> {
    let rows = store::meta_with_prefix(&ctx.db, "nodeclone:").await?;
    let mut ids = Vec::new();
    for (k, v) in rows {
        let Some(run_id) = k.split(':').nth(1).and_then(|r| r.parse::<i64>().ok()) else { continue };
        let Ok(r) = serde_json::from_str::<CloneRecord>(&v) else { continue };
        if signer_still_deletes(ctx, &r.task).await? {
            ids.push(run_id);
        }
    }
    ids.sort_unstable();
    ids.dedup();
    Ok(ids)
}

/// The signer still signs a delete for a clone of `task`.
async fn signer_still_deletes(ctx: &Ctx, task: &str) -> Result<bool> {
    let Ok(t) = tasks::get(&ctx.tasks_db, task, &Scope::Operator).await else { return Ok(false) };
    Ok(match t.finished_at.as_deref().and_then(|f| chrono::DateTime::parse_from_rfc3339(f).ok()) {
        None => !matches!(t.status(), TaskStatus::Done | TaskStatus::Failed | TaskStatus::Cancelled | TaskStatus::Interrupted),
        Some(f) => (chrono::Utc::now() - f.with_timezone(&chrono::Utc)).to_std().is_ok_and(|d| d <= crate::node::signer::CLONE_DELETE_WINDOW),
    })
}

/// The run-level clean-up's part on nodes: delete every recorded clone of
/// the run; what a node did not confirm is returned as left over.
pub(super) async fn drop_all(ctx: &Ctx, run: &Run) -> Result<Vec<String>> {
    let mut left = Vec::new();
    for (key, r) in clones_of(ctx, run.id).await? {
        if let Some(l) = drop_one(ctx, &key, &r).await? {
            left.push(l);
        }
    }
    Ok(left)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn caps(node: &str, max: u32, active: u32, toolchains: &[&str]) -> Capabilities {
        let mut c: Capabilities = serde_json::from_value(serde_json::json!({
            "node": node, "os": "linux", "arch": "x86_64", "cpus": 4, "ram_total_mb": 8000, "ram_available_mb": 4000,
            "load_1m": 0.5, "toolchains": toolchains, "repos": [], "logins": [], "mac_apps": [], "max_sessions": max,
            "active_sessions": active, "version": "0"
        }))
        .unwrap();
        c.control_plane = node == "control";
        c
    }

    #[test]
    fn third_runner_nodes_must_report_linux_and_the_runner() {
        let choice=crate::models::Choice{provider:Some("fictional".into()),runner:crate::runner::RunnerId::OpenCode,model:Some("model-x".into()),position:0,why:String::new()};
        let mut c=caps("node",1,0,&[]);c.os="macos".into();c.runners=vec!["opencode".into()];
        assert!(!node_starts(&choice,&c));c.os="linux".into();assert!(node_starts(&choice,&c));
        c.runners.clear();assert!(!node_starts(&choice,&c));
    }

    #[test]
    fn placement_cases() {
        let none = Requirements::default();
        let cargo = Requirements::parse("toolchain:cargo").unwrap();
        let local = caps("control", 1, 0, &["cargo"]);
        let full_local = caps("control", 1, 1, &["cargo"]);
        let a = caps("a", 1, 0, &["cargo"]);
        let b = caps("b", 2, 0, &[]);
        // The most free slots wins; the control plane is a candidate.
        assert_eq!(choose(&none, &local, &[a.clone(), b.clone()], &[], None, &[]), Place::Node("b".into()));
        // A requirement leaves out the node that lacks it.
        assert_eq!(choose(&cargo, &full_local, &[a.clone(), b.clone()], &[], None, &[]), Place::Node("a".into()));
        // Everything full or lacking: the item waits.
        let full_a = caps("a", 1, 1, &["cargo"]);
        assert!(matches!(choose(&cargo, &full_local, &[full_a.clone(), b.clone()], &[], None, &[]), Place::Wait(_)));
        // Only the control plane fits: it builds here.
        assert_eq!(choose(&cargo, &local, &[full_a, b.clone()], &[], None, &[]), Place::Local);
        // An avoided node is never chosen, even when preferred.
        assert_eq!(choose(&none, &full_local, &[a.clone(), b.clone()], &["b".into()], Some("b"), &[]), Place::Node("a".into()));
        // The node that holds the clone is kept while it fits.
        assert_eq!(choose(&none, &local, &[a.clone(), b.clone()], &[], Some("a"), &[]), Place::Node("a".into()));
        // A preferred node that is full is not kept.
        let full_b = caps("b", 1, 1, &[]);
        assert_eq!(choose(&none, &full_local, &[a, full_b], &[], Some("b"), &[]), Place::Node("a".into()));
        // No node answered and the control plane is full: wait.
        assert!(matches!(choose(&none, &full_local, &[], &[], None, &["a".into()]), Place::Wait(_)));
    }
}

/// Whether a node can start `choice`, from what the node reports (review
/// C2-04, ADR-049 C3): the default (Claude Code, the program's default
/// model) on every node; any other choice only on a node whose report lists
/// the choice's runner (a node of an older build reports none).
pub(super) fn node_starts(choice: &crate::models::Choice, caps: &crate::node::capabilities::Capabilities) -> bool {
    if choice.runner == crate::runner::RunnerId::OpenCode && caps.os != "linux" {return false;}
    (choice.runner == crate::runner::RunnerId::ClaudeCode && choice.model.is_none())
        || caps.runners.iter().any(|r| r == choice.runner.as_str())
}
