//! ADR-049 S12. Recover a task from its existing worker after takeover.

use super::*;
use crate::node::SessionOverview;
use std::collections::HashSet;

const ADOPT_CLAIM_TTL: Duration = Duration::from_secs(30);
const ADOPTED: &str = "the new primary attached to the task's existing node session";
const CLOSED: &str = "the node session was already closed when the primary took over";

/// An inventory contains only tasks that actually ran on this machine, with
/// live claims checked against the owner process. Drivers on the previous
/// primary leave the remote node's session as the authority for its result.
pub(crate) fn owned_results(ws: &Path) -> Result<Vec<OwnedTask>> {
    let local = crate::swarm::role::Local::load(ws)?;
    let dir = ws.join(OWNED_TASK_DIR);
    let entries = match std::fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(e.into()),
    };
    let mut owned = Vec::new();
    for entry in entries {
        let entry = entry?;
        let name = entry.file_name();
        let Some(id) = name.to_str().filter(|id| crate::node::is_task_id(id)) else {
            continue;
        };
        let record = match read_owned(ws, id) {
            Ok(Some(record)) => record,
            Ok(None) => continue,
            Err(e) => {
                tracing::warn!(task = id, error = %format!("{e:#}"), "tasks: unreadable owned journal remains on disk");
                continue;
            }
        };
        let task = &record.task;
        if task.id == id
            && task.host.as_deref().is_none_or(|h| h == local.node)
            && (task.status().is_terminal() || worker_alive(task.runner_pid, id))
        {
            owned.push(record);
        }
    }
    owned.sort_by(|a, b| a.task.id.cmp(&b.task.id));
    Ok(owned)
}

fn read_owned(ws: &Path, id: &str) -> Result<Option<OwnedTask>> {
    let path = OwnedTask::path(ws, id)?;
    match std::fs::File::open(&path) {
        Ok(file) => {
            let mut record: OwnedTask = serde_json::from_reader(file)?;
            if record.task.host.is_none() {
                match std::fs::read_to_string(path.with_extension("owner")) {
                    Ok(owner) => record.task.host = Some(owner),
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                    Err(e) => return Err(e.into()),
                }
            }
            Ok(Some(record))
        },
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e.into()),
    }
}

/// The demotion journal commits local claims before the receiver restarts.
/// The separate stamp survives subsequent saves by the still-running worker.
pub(crate) fn stamp_demoted_workers(ws: &Path, node: &str) -> Result<()> {
    for record in owned_results(ws)? {
        if record.task.host.is_none() && record.task.runner_pid.is_some() && record.task.started_at.is_some() {
            crate::swarm::role::write_private(&OwnedTask::path(ws, &record.task.id)?.with_extension("owner"), node.as_bytes())?;
        }
    }
    Ok(())
}

pub(crate) fn owned_result(ws: &Path, id: &str) -> Result<Option<OwnedTask>> {
    let node = crate::swarm::role::Local::load(ws)?.node;
    Ok(read_owned(ws, id)?.filter(|entry| {
        entry.task.id == id
            && entry.task.status().is_terminal()
            && entry.task.host.as_deref().is_none_or(|host| host == node)
    }))
}

fn result_hash(entry: &OwnedTask) -> Result<String> {
    use sha2::{Digest, Sha256};
    Ok(data_encoding::HEXLOWER.encode(&Sha256::digest(serde_json::to_vec(entry)?)))
}

pub(crate) fn ack_owned_result(ws: &Path, id: &str, sha256: &str) -> Result<bool> {
    let Some(entry) = owned_result(ws, id)? else {
        return Ok(true);
    };
    if result_hash(&entry)? != sha256 {
        return Ok(false);
    }
    entry.remove(ws)?;
    Ok(true)
}

/// Swarm-enabled sweep entry point. Discovery precedes stale-heartbeat
/// decisions. A discovered session, even one started after the last
/// database clone, is handled by its own recorded session state.
pub async fn sweep_for_settings(
    ws: &Path,
    pool: &SqlitePool,
    settings: &Settings,
) -> Result<Vec<Task>> {
    if !settings.swarm.enabled {
        return sweep(ws, pool, &settings.tasks).await;
    }
    if !crate::swarm::switch::role_now(ws).acts() {
        return Ok(Vec::new());
    }
    let clients = match crate::node::client::clients(settings) {
        Ok(clients) => clients,
        Err(error) => {
            tracing::warn!(error = %format!("{error:#}"), "tasks: takeover discovery waits for configured node clients");
            Vec::new()
        }
    };
    let mut discovery = refresh(ws, pool, &settings.nodes.name, &clients).await?;
    for peer in settings
        .nodes
        .peers
        .iter()
        .filter(|peer| !clients.iter().any(|client| client.node() == peer.name))
    {
        discovery.protected.extend(remote_claims(pool, &peer.name).await?);
        discovery.delivery_unconfirmed.extend(remote_delivery_claims(pool, &peer.name).await?.into_iter().map(|(id, _)| id));
    }
    sweep_except(ws, pool, &settings.tasks, &discovery.protected, &discovery.delivery_unconfirmed).await
}

/// Snapshot validity is checked by the caller; this check binds the
/// receipt to a committed terminal result, its session and its host.
pub(crate) async fn session_delivery_recorded(
    conn: &mut sqlx::SqliteConnection,
    task: &str,
    node: &str,
    session: &str,
) -> Result<Option<String>> {
    Ok(sqlx::query_scalar(
        "SELECT status FROM tasks WHERE id=?1 AND host=?2 AND session_id=?3
          AND status IN ('done','failed','cancelled','interrupted')
          AND (delivered_at IS NOT NULL OR EXISTS(
            SELECT 1 FROM task_outbox WHERE task_id=tasks.id AND channel='discord-home' AND status='sent'
              AND key='task:' || tasks.id || ':' || tasks.status || ':discord'
          ))",
    )
    .bind(task).bind(node).bind(session).fetch_optional(conn).await?)
}

async fn apply_session_delivery(
    pool: &SqlitePool,
    node: &str,
    task: &str,
    session: &str,
    receipt: crate::node::SessionDelivery,
) -> Result<()> {
    anyhow::ensure!(receipt.task_id == task && receipt.session_id == session
        && TaskStatus::parse(&receipt.status).is_some_and(|status| status.is_terminal())
        && chrono::DateTime::parse_from_rfc3339(&receipt.recorded_at).is_ok(),
        "the session delivery receipt differs from its task, session or terminal status");
    let mut tx = pool.begin_with("BEGIN IMMEDIATE").await?;
    crate::migrate::fence_tx(&mut *tx, &SCHEMA).await?;
    if transfer_hides(&mut tx, pool.connect_options().get_filename(), task).await? {
        return Ok(());
    }
    let changed = sqlx::query(
        "UPDATE tasks SET status=?4, delivered_at=?5, finished_at=COALESCE(finished_at,?5), result=COALESCE(result,?6),
          runner_pid=NULL, run_token_sha256=NULL, delivery_claimed_at=NULL
          WHERE id=?1 AND host=?2 AND session_id=?3 AND delivered_at IS NULL",
    )
    .bind(task).bind(node).bind(session).bind(&receipt.status).bind(&receipt.recorded_at).bind(&receipt.result)
    .execute(&mut *tx).await?.rows_affected();
    if changed != 0 {
        add_event_on(&mut tx, task, "delivered", "the remote node retained the previous primary's delivery receipt").await?;
    }
    tx.commit().await?;
    Ok(())
}

pub(super) async fn notify_session_delivery(settings: &crate::config::Settings, pool: &SqlitePool, task: &Task) -> Result<()> {
    if !settings.swarm.enabled {
        return Ok(());
    }
    let (Some(node), Some(session)) = (&task.host, &task.session_id) else { return Ok(()) };
    let mut conn = pool.acquire().await?;
    let recorded = session_delivery_recorded(&mut conn, &task.id, node, session).await?;
    drop(conn);
    if let Some(status) = recorded {
        if let Some(client) = crate::node::client::clients(settings)?.into_iter().find(|client| client.node() == node) {
            client.for_task(&task.id).record_session_delivery(session, &task.id, &status, task.result.as_deref()).await?;
        }
    }
    Ok(())
}

#[derive(Default)]
pub(crate) struct Discovery {
    protected: HashSet<String>,
    delivery_unconfirmed: HashSet<String>,
}

async fn remote_delivery_claims(pool: &SqlitePool, node: &str) -> Result<Vec<(String, String)>> {
    Ok(sqlx::query_as(
        "SELECT id, session_id FROM tasks
         WHERE host=?1 AND session_id IS NOT NULL AND delivered_at IS NULL
           AND origin IN ('whatsapp-dm','discord-home')
           AND (status IN ('queued','running') OR finished_at >= ?2)",
    ).bind(node).bind(ago(Duration::from_secs(7 * 24 * 3600))).fetch_all(pool).await?)
}

pub(crate) async fn refresh(
    ws: &Path,
    pool: &SqlitePool,
    local: &str,
    clients: &[crate::node::client::NodeClient],
) -> Result<Discovery> {
    let mut discovery = Discovery::default();
    for record in owned_results(ws)? {
        let recorded = import_owned(pool, local, &record, true).await?;
        if !record.task.status().is_terminal() {
            discovery.protected.insert(record.task.id);
        } else if recorded {
            record.remove(ws)?;
        }
    }
    let prior = crate::swarm::role::Local::load(ws).ok().and_then(|local| {
        let answer = crate::swarm::role::load(ws).ok().flatten()?;
        let answer = crate::swarm::role::verified(&local, &answer).ok()?;
        answer.history.into_iter().filter(|entry| entry.term < answer.term && entry.primary.is_some())
            .max_by_key(|entry| entry.term)?.primary
    });
    for client in clients {
        let inventory = match client.session_inventory().await {
            Ok(list) => list,
            Err(e) => {
                tracing::warn!(node = client.node(), err = %format!("{e:#}"), "tasks: takeover inventory unavailable");
                discovery.protected.extend(remote_claims(pool, client.node()).await?);
                discovery.delivery_unconfirmed.extend(remote_delivery_claims(pool, client.node()).await?.into_iter().map(|(id, _)| id));
                continue;
            }
        };
        for summary in inventory.owned {
            if !summary.terminal {
                discovery.protected.insert(summary.id);
                continue;
            }
            let result = async {
                let record = client.owned_result(&summary.id).await?;
                anyhow::ensure!(
                    record.task.id == summary.id && record.task.status().is_terminal(),
                    "owned result differs from the inventory"
                );
                if import_owned_claim(pool, client.node(), &record, false, prior.as_deref() == Some(client.node())).await? {
                    client
                        .receipt_owned_result(&summary.id, result_hash(&record)?)
                        .await?;
                }
                anyhow::Ok(())
            }
            .await;
            if let Err(e) = result {
                tracing::warn!(node = client.node(), task = summary.id, error = %format!("{e:#}"), "tasks: owning worker result waits for reconciliation");
                discovery.protected.insert(summary.id);
            }
        }
        let listed: HashSet<String> = inventory.sessions.iter().map(|entry| entry.session_id.clone()).collect();
        for (id, sid) in remote_delivery_claims(pool, client.node()).await? {
            if listed.contains(&sid) || hidden(pool, &id).await? {
                continue;
            }
            match client.for_task(&id).session_delivery(&sid).await {
                Ok(Some(receipt)) => apply_session_delivery(pool, client.node(), &id, &sid, receipt).await?,
                Ok(None) => {}
                Err(e) => {
                    discovery.protected.insert(id.clone());
                    discovery.delivery_unconfirmed.insert(id.clone());
                    tracing::warn!(task = id, node = client.node(), error = %format!("{e:#}"), "tasks: could not check a closed session's delivery");
                }
            }
        }
        for session in inventory.sessions {
            let id = session.task_id.clone();
            let recorded = {
                let mut conn = pool.acquire().await?;
                if transfer_hides(&mut conn, pool.connect_options().get_filename(), &id).await? {
                    None
                } else {
                    session_delivery_recorded(&mut conn, &id, client.node(), &session.session_id).await?
                }
            };
            if let Some(status) = recorded {
                if let Err(e) = client.for_task(&id).record_session_delivery(&session.session_id, &id, &status, get(pool, &id, &Scope::Operator).await?.result.as_deref()).await {
                    tracing::warn!(task = id, node = client.node(), error = %format!("{e:#}"), "tasks: session delivery receipt awaits retry");
                }
                continue;
            }
            if let Err(e) = offer_session(pool, client.node(), session, |id, token| {
                spawn_worker_process(ws, id, token, true).map(|_| ())
            })
            .await
            {
                tracing::warn!(task = %id, node = client.node(), err = %format!("{e:#}"), "tasks: unable to adopt a listed session");
            }
            discovery.protected.insert(id);
        }
    }
    Ok(discovery)
}

// A remote placement records the host prefix in the window field even
// for a windowless runner. A task that ran locally on a failed primary
// keeps its ordinary stale-worker disposition.
async fn remote_claims(pool: &SqlitePool, node: &str) -> Result<Vec<String>> {
    let prefix = format!("{node}:");
    Ok(sqlx::query_scalar(
        "SELECT id FROM tasks WHERE status='running' AND host=?1 AND session_id IS NOT NULL
         AND substr(tmux_window,1,length(?2))=?2",
    )
    .bind(node)
    .bind(prefix)
    .fetch_all(pool)
    .await?)
}

async fn hidden(pool: &SqlitePool, task: &str) -> Result<bool> {
    let mut conn = pool.acquire().await?;
    transfer_hides(&mut conn, pool.connect_options().get_filename(), task).await
}

async fn import_owned(pool: &SqlitePool, node: &str, record: &OwnedTask, local: bool) -> Result<bool> {
    import_owned_claim(pool, node, record, local, false).await
}

async fn import_owned_claim(pool: &SqlitePool, node: &str, record: &OwnedTask, local: bool, prior: bool) -> Result<bool> {
    let source = &record.task;
    anyhow::ensure!(
        crate::node::is_task_id(&source.id),
        "owned task id is invalid"
    );
    if source.host.as_deref() != Some(node) && !(local && source.host.is_none()) {
        return Ok(false);
    }
    anyhow::ensure!(
        ORIGINS.contains(&source.origin.as_str()) && REQUESTERS.contains(&source.requested_by.as_str())
            && WorkerProfile::parse(&source.profile).is_some()
            && !source.title.is_empty() && source.title.chars().count() <= MAX_TITLE_CHARS
            && source.brief.chars().count() <= MAX_BRIEF_CHARS,
        "owned task metadata is invalid"
    );
    let mut tx = pool.begin_with("BEGIN IMMEDIATE").await?;
    crate::migrate::fence_tx(&mut *tx, &SCHEMA).await?;
    if transfer_hides(&mut tx, pool.connect_options().get_filename(), &source.id).await? {
        return Ok(false);
    }
    if (prior || local) && source.host.as_deref() == Some(node) && source.runner_pid.is_some() && source.started_at.is_some() {
        sqlx::query("UPDATE tasks SET host=?2 WHERE id=?1 AND host IS NULL AND created_at=?3
                     AND status='running' AND started_at=?4 AND runner_pid=?5")
            .bind(&source.id).bind(node).bind(&source.created_at).bind(&source.started_at).bind(source.runner_pid)
            .execute(&mut *tx).await?;
    }
    let added = sqlx::query(
        "INSERT INTO tasks (id, kind, title, brief, origin, origin_ref, requested_by, status, created_at, started_at, host, profile)
         VALUES (?1,?2,?3,?4,?5,?6,?7,'running',?8,?9,?10,?11)
         ON CONFLICT(id) DO NOTHING",
    )
    .bind(&source.id).bind(&source.kind).bind(&source.title).bind(&source.brief)
    .bind(&source.origin).bind(&source.origin_ref).bind(&source.requested_by)
    .bind(&source.created_at).bind(&source.started_at).bind(source.host.as_deref()).bind(&source.profile)
    .execute(&mut *tx).await?.rows_affected();
    if added != 0 {
        add_event_on(
            &mut tx,
            &source.id,
            "adopted",
            &format!("recovered the task owned by {node}"),
        )
        .await?;
    }
    // The same record is safe on a repeated pull. Only the same task birth
    // and the machine that owned that task match an existing claim.
    let status = source.status();
    let mut settled = false;
    if status.is_terminal() {
        let updated = sqlx::query(
            "UPDATE tasks SET status = ?2, result = ?3, error = ?4, finished_at = ?5, result_notes = ?6, host = ?8
             WHERE id = ?1 AND created_at = ?7 AND host IS ?8
             AND status IN ('queued','running')",
        )
        .bind(&source.id).bind(status.as_str()).bind(&source.result).bind(&source.error)
        .bind(&source.finished_at).bind(&record.result_notes).bind(&source.created_at).bind(source.host.as_deref())
        .execute(&mut *tx).await?.rows_affected();
        if updated != 0 {
            add_event_on(
                &mut tx,
                &source.id,
                status.as_str(),
                &format!("the owning worker on {node} reported its result"),
            )
            .await?;
            settled = true;
        } else {
            settled = sqlx::query_scalar::<_, bool>(
                "SELECT EXISTS(SELECT 1 FROM tasks WHERE id=?1 AND status=?2 AND result IS ?3 AND error IS ?4 AND finished_at IS ?5
                 AND result_notes IS ?6 AND created_at=?7 AND host IS ?8)"
            )
            .bind(&source.id).bind(status.as_str()).bind(&source.result).bind(&source.error)
            .bind(&source.finished_at).bind(&record.result_notes).bind(&source.created_at).bind(source.host.as_deref())
            .fetch_one(&mut *tx).await?;
            if !settled {
                tracing::warn!(task = %source.id, node, "tasks: a conflicting terminal result remains on its owning node");
            }
        }
    }
    if settled {
        let receipt = format!("{node}:{}", result_hash(record)?);
        let present: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM task_events WHERE task_id=?1 AND kind='takeover_receipt' AND message=?2)"
        ).bind(&source.id).bind(&receipt).fetch_one(&mut *tx).await?;
        if !present {
            add_event_on(&mut tx, &source.id, "takeover_receipt", &receipt).await?;
        }
    }
    tx.commit().await?;
    Ok(settled)
}

async fn offer_session(
    pool: &SqlitePool,
    node: &str,
    session: SessionOverview,
    launch: impl FnOnce(&str, &str) -> Result<()>,
) -> Result<()> {
    let id = &session.task_id;
    anyhow::ensure!(
        crate::node::is_task_id(id) && crate::node::is_session_id(&session.session_id),
        "invalid task or session id"
    );
    let mut tx = pool.begin_with("BEGIN IMMEDIATE").await?;
    crate::migrate::fence_tx(&mut *tx, &SCHEMA).await?;
    if transfer_hides(&mut tx, pool.connect_options().get_filename(), id).await? {
        return Ok(());
    }
    let now = crate::timestamp::now();
    let meta = session.task.as_ref().filter(|task| {
        ORIGINS.contains(&task.origin.as_str())
            && REQUESTERS.contains(&task.requested_by.as_str())
            && WorkerProfile::parse(&task.profile).is_some()
            && !task.title.is_empty()
            && task.title.chars().count() <= MAX_TITLE_CHARS
    });
    let title = meta
        .map(|m| m.title.clone())
        .unwrap_or_else(|| format!("Adopted task {id}"));
    let added = sqlx::query(
        "INSERT INTO tasks (id,kind,title,brief,origin,origin_ref,requested_by,status,created_at,started_at,host,profile)
         VALUES (?1,?2,?3,?4,?5,?6,?7,'running',?8,?8,?9,?10)
         ON CONFLICT(id) DO NOTHING",
    )
    .bind(id).bind(meta.map_or("adopted", |m| &m.kind)).bind(title).bind(ADOPTED)
    .bind(meta.map_or("cli", |m| &m.origin)).bind(meta.and_then(|m| m.origin_ref.as_deref()))
    .bind(meta.map_or("operator", |m| &m.requested_by)).bind(meta.map_or(now.as_str(), |m| &m.created_at))
    .bind(node).bind(meta.map_or("agentic", |m| &m.profile))
    .execute(&mut *tx).await?.rows_affected();
    let row = sqlx::query_as::<_, (String, Option<i64>, Option<String>, Option<String>, Option<String>, Option<String>)>(
        "SELECT status, runner_pid, host, session_id, run_token_sha256, heartbeat_at FROM tasks WHERE id = ?1"
    )
    .bind(id).fetch_one(&mut *tx).await?;
    let (status, pid, host, existing, token, heartbeat) = row;
    if !matches!(status.as_str(), "running" | "queued")
        || host.as_deref() != Some(node)
        || existing.as_ref().is_some_and(|s| s != &session.session_id)
        || worker_alive(pid, id)
        || token.is_some()
            && heartbeat
                .as_deref()
                .and_then(age)
                .is_some_and(|n| n < ADOPT_CLAIM_TTL)
    {
        tx.commit().await?;
        return Ok(());
    }
    let token = run_token();
    sqlx::query(
        "UPDATE tasks SET status='running', runner_pid=NULL, host=?2, session_id=?3, tmux_window=?4,
         started_at=COALESCE(started_at,?5), heartbeat_at=?5, run_token_sha256=?6 WHERE id=?1",
    )
    .bind(id).bind(node).bind(&session.session_id).bind(format!("{node}:{}", session.tmux_target))
    .bind(&now).bind(crate::caller::scope_token_hash(&token))
    .execute(&mut *tx).await?;
    if added != 0 || existing.is_none() {
        add_event_on(&mut tx, id, "adopted", ADOPTED).await?;
    }
    tx.commit().await?;
    if session.submitted_offset.is_none() && !session.alive {
        finish(pool, id, TaskStatus::Interrupted, None, Some(CLOSED)).await?;
    } else {
        launch(id, &token)?;
    }
    Ok(())
}

async fn claim_driver(pool: &SqlitePool, id: &str, token: &str, pid: u32) -> Result<Task> {
    anyhow::ensure!(!hidden(pool, id).await?, "this task is still in transfer");
    let armed = sqlx::query(
        "UPDATE tasks SET run_token_sha256=NULL, runner_pid=?3
         WHERE id=?1 AND status='running' AND run_token_sha256=?2 AND session_id IS NOT NULL AND host IS NOT NULL
         AND NOT EXISTS(SELECT 1 FROM swarm_object_transfers j WHERE j.head=tasks.id AND j.completed_at IS NULL)",
    )
    .bind(id).bind(crate::caller::scope_token_hash(token.trim())).bind(i64::from(pid))
    .execute(pool).await?.rows_affected();
    anyhow::ensure!(armed == 1, "this adopted driver has no live claim");
    get(pool, id, &Scope::Operator).await
}

async fn stop_with_unconfirmed_submit(
    pool: &SqlitePool,
    id: &str,
    alive: bool,
    close: impl AsyncFnOnce() -> Result<()>,
) -> Result<()> {
    if alive {
        close().await?;
    }
    finish(pool, id, TaskStatus::Interrupted, None, Some(CLOSED)).await?;
    Ok(())
}

pub(crate) async fn run_adopted(
    settings: &Settings,
    ws: &Path,
    id: &str,
    token: &str,
) -> Result<()> {
    anyhow::ensure!(
        settings.swarm.enabled && crate::swarm::switch::role_now(ws).acts(),
        "an adopted driver starts only on the primary"
    );
    let pool = open(ws).await?;
    let pid = std::process::id();
    let task = claim_driver(&pool, id, token, pid).await?;
    let node = task
        .host
        .as_deref()
        .context("an adopted task has no node")?;
    let sid = task
        .session_id
        .as_deref()
        .context("an adopted task has no session")?;
    let client = crate::node::client::clients(settings)?
        .into_iter()
        .find(|c| c.node() == node)
        .context("the adopted task's node is no longer configured")?;
    let found = client
        .session_inventory()
        .await?
        .sessions
        .into_iter()
        .find(|session| session.session_id == sid && session.task_id == id);
    let Some(entry) = found else {
        finish(&pool, id, TaskStatus::Interrupted, None, Some(CLOSED)).await?;
        return Ok(());
    };
    let Some(offset) = entry.submitted_offset else {
        return stop_with_unconfirmed_submit(&pool, id, entry.alive, async || client.for_task(id).close(sid).await).await;
    };
    let client = client.for_task(id);
    client.attach_session(sid).await?;
    let mut sup = Supervisor::new(&settings.tasks, id, pid);
    if let Some(elapsed) = task.started_at.as_deref().and_then(age) {
        sup.started = sup.started.checked_sub(elapsed).unwrap_or(sup.started);
    }
    if let Some(started) = task
        .started_at
        .as_deref()
        .and_then(|value| chrono::DateTime::parse_from_rfc3339(value).ok())
    {
        sup.claimed_at = started.with_timezone(&chrono::Utc);
    }
    let approvals = RemoteApprovals {
        cfg: settings.approvals.clone(),
        public_url: settings.public_urls.nucleus.clone(),
    };
    let copy = ws
        .join("memory/logs/tasks")
        .join(format!("{id}.transcript.jsonl"));
    let _ = tokio::fs::remove_file(&copy).await;
    tokio::fs::create_dir_all(copy.parent().context("the transcript has no directory")?).await?;
    let outcome = if entry.tmux_target.is_empty() {
        sup.cap_windowless();
        follow_remote_windowless(&pool, &mut sup, &client, sid).await
    } else {
        follow_remote(
            ws, &approvals, &pool, &task, &mut sup, &client, sid, offset, &copy,
        )
        .await
    };
    if crate::swarm::switch::role_now(ws).acts() {
        // Closing frees the builder's clone for collection. The daemon has
        // already archived the result before reporting a successful close.
        client.close(sid).await?;
        settle_worker_outcome(settings, ws, &pool, &task, &mut sup, outcome).await?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_pending_transferred_task_is_unavailable_even_before_its_row_arrives() {
        let ws = crate::swarm::test_support::ws(crate::swarm::test_support::PRIMARY);
        let pool = open(ws.path()).await.unwrap();
        let id = "b".repeat(32);
        let session = SessionOverview {
            session_id: uuid::Uuid::new_v4().to_string(),
            task_id: id.clone(),
            tmux_target: "@2".into(),
            alive: true,
            submitted_offset: Some(8),
            task: None,
        };
        sqlx::query("INSERT INTO swarm_object_transfers(head,node,term,record) VALUES (?1,'worker',1,'return-record')")
            .bind(&id).execute(&pool).await.unwrap();
        offer_session(&pool, "worker", session.clone(), |_, _| panic!("pending task launched"))
            .await.unwrap();
        assert!(!sqlx::query_scalar::<_, bool>("SELECT EXISTS(SELECT 1 FROM tasks WHERE id=?1)")
            .bind(&id).fetch_one(&pool).await.unwrap());
        sqlx::query("UPDATE swarm_object_transfers SET completed_at=2 WHERE head=?1")
            .bind(&id).execute(&pool).await.unwrap();
        let launched = std::cell::Cell::new(false);
        offer_session(&pool, "worker", session, |_, _| {
            launched.set(true);
            Ok(())
        }).await.unwrap();
        assert!(launched.get());
    }

    #[tokio::test]
    async fn a_listed_session_without_a_task_row_is_adopted_once() {
        let ws = crate::swarm::test_support::ws(crate::swarm::test_support::PRIMARY);
        let pool = open(ws.path()).await.unwrap();
        let id = "a".repeat(32);
        let session = SessionOverview {
            session_id: uuid::Uuid::new_v4().to_string(),
            task_id: id.clone(),
            tmux_target: "@2".into(),
            alive: true,
            submitted_offset: Some(8),
            task: None,
        };
        use crate::node::signer::{SqliteLedger, TaskLedger};
        let launched = std::cell::Cell::new(0);
        let claim = std::cell::RefCell::new(String::new());
        let launch = |id: &str, token: &str| {
            assert!(crate::node::is_task_id(id) && !token.is_empty());
            launched.set(launched.get() + 1);
            *claim.borrow_mut() = token.into();
            Ok(())
        };
        offer_session(&pool, "worker", session.clone(), launch)
            .await
            .unwrap();
        offer_session(&pool, "worker", session.clone(), launch)
            .await
            .unwrap();
        assert_eq!(launched.get(), 1);
        let token = claim.into_inner();
        let task = claim_driver(&pool, &id, &token, 713).await.unwrap();
        assert!(claim_driver(&pool, &id, &token, 714).await.is_err());
        let ledger = SqliteLedger {
            path: ws.path().join(TASKS_DB_PATH),
        };
        let facts = ledger.task(&id).await.unwrap().unwrap();
        assert_eq!(facts.runner_pid, Some(713));
        assert_eq!(
            facts.session_id.as_deref(),
            Some(session.session_id.as_str())
        );
        assert_eq!(
            (
                task.status(),
                task.host.as_deref(),
                task.session_id.as_deref()
            ),
            (
                TaskStatus::Running,
                Some("worker"),
                Some(session.session_id.as_str())
            )
        );
        assert_eq!(
            events(&pool, &id)
                .await
                .unwrap()
                .iter()
                .filter(|e| e.kind == "adopted")
                .count(),
            1
        );
    }

    #[tokio::test]
    async fn a_closed_session_without_a_confirmed_brief_does_not_start_a_driver() {
        let ws = crate::swarm::test_support::ws(crate::swarm::test_support::PRIMARY);
        let pool = open(ws.path()).await.unwrap();
        let session = SessionOverview {
            session_id: uuid::Uuid::new_v4().to_string(),
            task_id: "b".repeat(32),
            tmux_target: "@3".into(),
            alive: false,
            submitted_offset: None,
            task: None,
        };
        offer_session(&pool, "worker", session.clone(), |_, _| {
            panic!("a closed session must not be relaunched")
        })
        .await
        .unwrap();
        let task = get(&pool, &session.task_id, &Scope::Operator)
            .await
            .unwrap();
        assert_eq!(task.status(), TaskStatus::Interrupted);
        assert_eq!(task.error.as_deref(), Some(CLOSED));
    }

    #[tokio::test]
    async fn another_node_cannot_claim_a_local_task_from_either_inventory() {
        let ws = crate::swarm::test_support::ws(crate::swarm::test_support::PRIMARY);
        let pool = open(ws.path()).await.unwrap();
        let id = "a".repeat(32);
        sqlx::query("INSERT INTO tasks (id,kind,title,brief,origin,requested_by,status,created_at)
                     VALUES (?1,'general','local task','brief','cli','operator','queued',?2)")
            .bind(&id).bind(crate::timestamp::now()).execute(&pool).await.unwrap();
        let mut task = get(&pool, &id, &Scope::Operator).await.unwrap();
        task.status = "done".into();
        task.result = Some("reported by another node".into());
        task.host = Some("worker".into());
        let record = OwnedTask { task, result_notes: None };
        assert!(!import_owned(&pool, "worker", &record, false).await.unwrap());
        let mut local_record = OwnedTask { task: record.task.clone(), result_notes: None };
        local_record.task.host = None;
        assert!(!import_owned(&pool, "worker", &local_record, false).await.unwrap());
        let session = SessionOverview {
            session_id: uuid::Uuid::new_v4().to_string(), task_id: id.clone(), tmux_target: "@2".into(),
            alive: true, submitted_offset: Some(8), task: None,
        };
        offer_session(&pool, "worker", session, |_, _| panic!("claimed a local task")).await.unwrap();
        let row = get(&pool, &id, &Scope::Operator).await.unwrap();
        assert_eq!(row.status(), TaskStatus::Queued);
        assert!(row.host.is_none() && row.session_id.is_none());
        assert!(import_owned(&pool, "local", &local_record, true).await.unwrap());
    }

    #[tokio::test]
    async fn a_session_receipt_requires_confirmed_delivery_and_repairs_only_its_own_task() {
        let ws = crate::swarm::test_support::ws(crate::swarm::test_support::PRIMARY);
        let pool = open(ws.path()).await.unwrap();
        let id = "c".repeat(32);
        let sid = uuid::Uuid::new_v4().to_string();
        sqlx::query("INSERT INTO tasks (id,kind,title,brief,origin,requested_by,status,created_at,host,session_id)
                     VALUES (?1,'general','remote task','brief','whatsapp-dm','operator','running',?2,'worker',?3)")
            .bind(&id).bind(crate::timestamp::now()).bind(&sid).execute(&pool).await.unwrap();
        sqlx::query("UPDATE tasks SET status='done', delivery_queued_at=?2 WHERE id=?1")
            .bind(&id).bind(crate::timestamp::now()).execute(&pool).await.unwrap();
        let mut conn = pool.acquire().await.unwrap();
        assert!(session_delivery_recorded(&mut conn, &id, "worker", &sid).await.unwrap().is_none());
        drop(conn);
        sqlx::query("UPDATE tasks SET status='running' WHERE id=?1").bind(&id).execute(&pool).await.unwrap();
        let recorded_at = crate::timestamp::now();
        let receipt = crate::node::SessionDelivery {
            session_id: sid.clone(), task_id: id.clone(), status: "done".into(), recorded_at: recorded_at.clone(), result: Some("stored result".into()),
        };
        apply_session_delivery(&pool, "another", &id, &sid, receipt.clone()).await.unwrap();
        assert!(get(&pool, &id, &Scope::Operator).await.unwrap().delivered_at.is_none());
        apply_session_delivery(&pool, "worker", &id, &sid, receipt.clone()).await.unwrap();
        apply_session_delivery(&pool, "worker", &id, &sid, receipt).await.unwrap();
        let mut conn = pool.acquire().await.unwrap();
        assert_eq!(session_delivery_recorded(&mut conn, &id, "worker", &sid).await.unwrap().as_deref(), Some("done"));
        assert_eq!(get(&pool, &id, &Scope::Operator).await.unwrap().result.as_deref(), Some("stored result"));
        assert!(session_delivery_recorded(&mut conn, &id, "another", &sid).await.unwrap().is_none());
        assert_eq!(events(&pool, &id).await.unwrap().iter().filter(|e| e.kind == "delivered").count(), 1);
    }

    #[tokio::test]
    async fn live_session_without_submit_is_closed_before_the_task_is_interrupted() {
        let ws = crate::swarm::test_support::ws(crate::swarm::test_support::PRIMARY);
        let pool = open(ws.path()).await.unwrap();
        let id = "a".repeat(32);
        let session = SessionOverview {
            session_id: uuid::Uuid::new_v4().to_string(), task_id: id.clone(), tmux_target: "@2".into(),
            alive: true, submitted_offset: None, task: None,
        };
        let claimed = std::cell::RefCell::new(None);
        offer_session(&pool, "worker", session, |_, token| {
            claimed.replace(Some(token.to_string()));
            Ok(())
        }).await.unwrap();
        claim_driver(&pool, &id, &claimed.into_inner().unwrap(), 713).await.unwrap();
        let closed = std::cell::Cell::new(false);
        stop_with_unconfirmed_submit(&pool, &id, true, async || {
            assert_eq!(get(&pool, &id, &Scope::Operator).await.unwrap().status(), TaskStatus::Running);
            closed.set(true);
            Ok(())
        }).await.unwrap();
        assert!(closed.get());
        assert_eq!(get(&pool, &id, &Scope::Operator).await.unwrap().status(), TaskStatus::Interrupted);
    }

    #[tokio::test]
    async fn a_demoted_workers_result_is_kept_until_the_new_primary_records_it() {
        use crate::swarm::test_support::{self, Gate, PRIMARY};
        let old = test_support::ws(PRIMARY);
        let previous = open(old.path()).await.unwrap();
        let task = create(
            &previous,
            NewTask {
                title: "existing worker".into(),
                brief: "synthetic task".into(),
                kind: "general".into(),
                origin: "cli".into(),
                requested_by: "operator".into(),
                profile: WorkerProfile::Agentic,
                origin_ref: None,
                parent_id: None,
                links: Vec::new(),
                workdir: None,
                agent: None,
                host_pin: None,
                requirements: Default::default(),
            },
            &Scope::Operator,
        )
        .await
        .unwrap();
        let ws = old.path();
        crate::swarm::switch::run(ws, &crate::swarm::role::Local::load(ws).unwrap(), &crate::swarm::switch::Live).await.unwrap().unwrap();
        let mut record = OwnedTask {
            task,
            result_notes: None,
        };
        record.task.started_at = Some(crate::timestamp::now());
        record.task.runner_pid = Some(123);
        record.task.status = "done".into();
        record.task.result = Some("result from its old worker".into());
        record.task.finished_at = Some(crate::timestamp::now());
        test_support::set_gate(old.path(), Gate::NotPrimary, "");
        record.save(ws).unwrap();
        let demotion = crate::swarm::switch::run(ws, &crate::swarm::role::Local::load(ws).unwrap(), &crate::swarm::switch::Live).await.unwrap().unwrap();
        assert_eq!(demotion.kind, crate::swarm::switch::Kind::Demote);
        // A stale in-memory write by the worker must preserve the stamp.
        record.save(ws).unwrap();

        let new = test_support::ws(PRIMARY);
        let pool = open(new.path()).await.unwrap();
        let read = owned_result(old.path(), &record.task.id).unwrap().unwrap();
        assert!(import_owned(&pool, "node-a", &read, false).await.unwrap());
        assert!(import_owned(&pool, "node-a", &read, false).await.unwrap());
        assert!(!ack_owned_result(old.path(), &record.task.id, "wrong").unwrap());
        assert!(
            ack_owned_result(old.path(), &record.task.id, &result_hash(&read).unwrap()).unwrap()
        );
        assert!(owned_result(old.path(), &record.task.id).unwrap().is_none());
        let published = get(&pool, &record.task.id, &Scope::Operator).await.unwrap();
        assert_eq!(published.host.as_deref(), Some("node-a"));
        assert_eq!(
            (published.status(), published.result.as_deref()),
            (TaskStatus::Done, Some("result from its old worker"))
        );
        assert_eq!(
            events(&pool, &record.task.id)
                .await
                .unwrap()
                .iter()
                .filter(|e| e.kind == "done")
                .count(),
            1
        );
    }
}
