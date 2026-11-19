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
pub(super) async fn place_item(ctx: &Ctx, run: &Run, item: &store::Item) -> Result<Place> {
    if ctx.nodes.clients.is_empty() || !ctx.nodes.cfg.enabled || item.kind == "resolve" {
        return Ok(Place::Local);
    }
    let reqs = requirements(ctx, run)?;
    let local = tasks::control_plane_report(&ctx.nodes.cfg, &ctx.tasks_db).await?;
    let avoid = avoided(ctx, item.id).await?;
    let mut nodes = Vec::new();
    let mut unreachable = Vec::new();
    for c in ctx.nodes.clients.iter().filter(|c| c.node() != ctx.nodes.cfg.name && !avoid.iter().any(|a| a == c.node())) {
        match tokio::time::timeout(CAPS_LIMIT, c.capabilities()).await {
            Ok(Ok(mut caps)) if crate::node::client::check_same_instance(c.node(), ctx.nodes.cfg.test_instance, &caps).is_ok() => {
                let queued = tasks::tasks_on_node(&ctx.tasks_db, c.node()).await?;
                caps.active_sessions = caps.active_sessions.max(queued);
                nodes.push(caps);
            }
            _ => unreachable.push(c.node().to_string()),
        }
    }
    Ok(choose(&reqs, &local, &nodes, &avoid, item.host.as_deref(), &unreachable))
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
/// A clone the item already has on that node at the same base is kept (a
/// further turn continues in it). Returns the folder on the node.
pub(super) async fn prepare(ctx: &Ctx, run: &Run, item: &store::Item, task: &str, node: &str, base: &str) -> Result<String> {
    if !tasks::set_queued_remote(&ctx.tasks_db, task, node, None).await? {
        bail!("the builder task {task} is no longer queued for node {node}");
    }
    let path = match clone_at(ctx, run, item).await?.filter(|r| r.node == node && r.base_sha == base) {
        Some(r) => r.path,
        None => {
            let c = client(ctx, node)?.for_task(task);
            let mirror = git::open_mirror(&clones_dir(ctx)?, &run.repo, &remote_for(ctx, &run.repo)?).await?;
            let put = bundle::put_clone(&c, &mirror, &run.repo, base, None);
            let made = with_heartbeat(ctx, task, tokio::time::timeout(PREPARE_LIMIT, put)).await;
            let made = match made {
                Ok(r) => r?,
                Err(_) => bail!("making the clone on node {node} took longer than {} s", PREPARE_LIMIT.as_secs()),
            };
            let rec = CloneRecord {
                node: node.to_string(),
                clone_id: made.clone_id.clone(),
                path: made.path.clone(),
                base_sha: base.to_string(),
                task: task.to_string(),
                item_id: item.id,
            };
            store::set_meta(&ctx.db, &clone_key(run.id, item.id, &rec.clone_id), &serde_json::to_string(&rec)?).await?;
            made.path
        }
    };
    if !tasks::set_queued_remote(&ctx.tasks_db, task, node, Some(Path::new(&path))).await? {
        bail!("the builder task {task} is no longer queued for node {node}");
    }
    Ok(path)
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

/// The build check of an item on its node: the node runs the build command
/// of its own settings in the item's clone (P4's run route).
pub(super) async fn build_check(ctx: &Ctx, run: &Run, item: &store::Item, timeout: Duration) -> Result<git::CommandRun> {
    let rec = clone_at(ctx, run, item).await?.context("the item's clone on its node is not recorded")?;
    let task = item.last_task_id.as_deref().context("a collected item has no builder task")?;
    let c = client(ctx, &rec.node)?.for_task(task);
    let ran = tokio::time::timeout(
        timeout + Duration::from_secs(120),
        bundle::run_in_clone(&c, &node_clone(&rec), &run.repo, crate::node::CommandKind::Build, timeout),
    )
    .await
    .map_err(|_| anyhow::anyhow!("the build check on node {} did not end within its time limit", rec.node))??;
    let status = match ran.status.as_str() {
        "passed" => "passed",
        "timeout" => "timeout",
        _ => "failed",
    };
    // Never sandboxed in this version: the node's run starts no sandbox,
    // and nothing a node answers can make this true (P9-01's fact).
    Ok(git::CommandRun { status, output: ran.output, sandboxed: false })
}

/// Delete one recorded clone on its node; the record goes only when the
/// node confirmed. Returns a description of what is left, if anything.
async fn drop_one(ctx: &Ctx, key: &str, r: &CloneRecord) -> Result<Option<String>> {
    let left = format!("the clone {} on node {}", r.clone_id, r.node);
    let Some(c) = ctx.nodes.client(&r.node) else { return Ok(Some(format!("{left} (no client for that node here)"))) };
    match tokio::time::timeout(DELETE_LIMIT, bundle::delete_clone(&c.for_task(&r.task), &node_clone(r))).await {
        Ok(Ok(())) => {
            store::delete_meta(&ctx.db, key).await?;
            Ok(None)
        }
        Ok(Err(e)) if format!("{e:#}").contains("404") => {
            // The node no longer knows it (deleted earlier, or its record
            // went with the node's own clean-up of reserved clones).
            store::delete_meta(&ctx.db, key).await?;
            Ok(None)
        }
        Ok(Err(e)) => {
            tracing::warn!(node = %r.node, clone = %r.clone_id, err = %format!("{e:#}"), "work: deleting a clone on a node failed");
            Ok(Some(left))
        }
        Err(_) => Ok(Some(format!("{left} (the node did not answer)"))),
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
