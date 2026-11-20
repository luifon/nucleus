//! State changes of runs on the ADR-049 run states (packages P3, P11):
//! every run, from an issue or from the terminal. Every state change goes
//! through [`crate::work::run_state::run_transition`], names who caused it,
//! and is one `BEGIN IMMEDIATE` transaction whose `UPDATE` re-checks the
//! state it moves from.

use super::items::{insert_plan_items, NewItem};
use super::{bind_vals, insert_message, mark_applied, run, set_clause, NewMessage, Run, Val};
use crate::work::event::Event;
use crate::work::run_state::{run_transition, RunEvent, RunState, Who};
use anyhow::{bail, Context, Result};
use sqlx::SqlitePool;

type Tx<'t> = sqlx::Transaction<'t, sqlx::Sqlite>;

/// What a run started from the terminal is bound to.
#[derive(Debug, Clone)]
pub struct NewStartedRun<'a> {
    /// The operator event that carries the goal.
    pub event: &'a Event,
    pub repo: &'a str,
    /// A short title (the goal's first line).
    pub title: &'a str,
    /// The operator's goal, whole.
    pub goal: &'a str,
}

/// Create a run on the run states for an operator event, in `queued`. No
/// item exists until a plan is approved.
pub async fn create_started_run(pool: &SqlitePool, n: &NewStartedRun<'_>) -> Result<Run> {
    let now = crate::timestamp::now();
    let hash = crate::work::event::revision_hash(n.title, n.goal);
    let mut tx = pool.begin_with("BEGIN IMMEDIATE").await?;
    let id = sqlx::query(
        "INSERT INTO runs (event_id, repo, title, stage, created_at, updated_at, rev_title, rev_body, revision_hash,
                           gate_event_id, gate_actor, gate_at)
         VALUES (?1, ?2, ?3, 'queued', ?4, ?4, ?5, ?6, ?7, ?8, 'operator', ?4)",
    )
    .bind(n.event.id)
    .bind(n.repo)
    .bind(crate::work::clip(n.title, 200))
    .bind(&now)
    .bind(n.title)
    .bind(n.goal)
    .bind(&hash)
    .bind(format!("start:{now}"))
    .execute(&mut *tx)
    .await
    .context("the event already has an open run")?
    .last_insert_rowid();
    log(&mut tx, id, None, RunState::Queued, &format!("started from the terminal ({})", n.event.external_id), &now).await?;
    tx.commit().await?;
    run(pool, id).await
}

pub(super) async fn log(tx: &mut Tx<'_>, id: i64, from: Option<RunState>, to: RunState, reason: &str, now: &str) -> Result<()> {
    sqlx::query("INSERT INTO run_transitions (run_id, at, from_stage, to_stage, reason) VALUES (?1, ?2, ?3, ?4, ?5)")
        .bind(id)
        .bind(now)
        .bind(from.map(|s| s.as_str()))
        .bind(to.as_str())
        .bind(reason)
        .execute(&mut **tx)
        .await?;
    Ok(())
}

/// The columns a state change sets besides `set`: the state stopped in
/// for `blocked` and `failed` (what a retry returns to), cleared by a
/// retry; `closed_at` for a terminal state.
fn implied(from: RunState, to: RunState, ev: &RunEvent, reason: &str, set: &mut Vec<(&str, Val)>, now: &str) {
    if matches!(to, RunState::Blocked | RunState::Failed) {
        set.push(("failed_stage", from.as_str().into()));
        if !set.iter().any(|(c, _)| *c == "error") {
            set.push(("error", reason.into()));
        }
    }
    if matches!(ev, RunEvent::Retry { .. }) {
        set.push(("failed_stage", Val::Text(None)));
        set.push(("error", Val::Text(None)));
    }
    if to.is_terminal() {
        set.push(("closed_at", now.to_string().into()));
    }
}

/// Move run `id` from `from` by `ev`, caused by `who`, setting `set` in the
/// same statement and logging the change, in one transaction; `cause` (an
/// operator message) is marked applied in it. Returns false when the run
/// is no longer in `from`. An event the run table does not allow, or not
/// for `who`, is an error.
#[allow(clippy::too_many_arguments)]
pub async fn advance_run(
    pool: &SqlitePool,
    id: i64,
    from: RunState,
    ev: RunEvent,
    who: Who,
    reason: &str,
    set: Vec<(&str, Val)>,
    cause: Option<&str>,
) -> Result<bool> {
    advance_run_where(pool, id, from, ev, who, reason, set, cause, None).await
}

/// Release a held run (`ev` is [`RunEvent::Released`]) only while its
/// `hold_hash` is still `hold`, the hold the operator reviewed: the check
/// and the state change are one statement, so a release that races a new
/// hold changes nothing and returns false.
#[allow(clippy::too_many_arguments)]
pub async fn release_run(pool: &SqlitePool, id: i64, ev: RunEvent, reason: &str, set: Vec<(&str, Val)>, cause: Option<&str>, hold: &str) -> Result<bool> {
    advance_run_where(pool, id, RunState::Held, ev, Who::Operator, reason, set, cause, Some(hold)).await
}

#[allow(clippy::too_many_arguments)]
async fn advance_run_where(
    pool: &SqlitePool,
    id: i64,
    from: RunState,
    ev: RunEvent,
    who: Who,
    reason: &str,
    mut set: Vec<(&str, Val)>,
    cause: Option<&str>,
    hold: Option<&str>,
) -> Result<bool> {
    let to = run_transition(from, &ev, who)?;
    let now = crate::timestamp::now();
    implied(from, to, &ev, reason, &mut set, &now);
    let extra = set_clause(&set, 5)?;
    let guard = match hold {
        Some(_) => format!(" AND hold_hash = ?{}", 5 + set.len()),
        None => String::new(),
    };
    let sql = format!(
        "UPDATE runs SET stage = ?2, updated_at = ?3{}{extra} WHERE id = ?1 AND stage = ?4{guard}",
        if extra.is_empty() { "" } else { ", " }
    );
    let mut tx = pool.begin_with("BEGIN IMMEDIATE").await?;
    // The schema fence (ADR-049 C1): no state change by an earlier build in
    // a work.db that a newer build has migrated.
    crate::migrate::fence_tx(&mut *tx, &super::SCHEMA).await?;
    let q = sqlx::query(&sql).bind(id).bind(to.as_str()).bind(&now).bind(from.as_str());
    let mut q = bind_vals(q, &set);
    if let Some(h) = hold {
        q = q.bind(h.to_string());
    }
    let moved = q.execute(&mut *tx).await?.rows_affected() == 1;
    if moved {
        log(&mut tx, id, Some(from), to, &format!("{reason} ({})", who.as_str()), &now).await?;
        mark_applied(&mut tx, cause).await?;
        // ADR-049 C5 fix round (review C5-4): a state change ends the run's
        // usage wait; the next tick sets it again if a session is still held.
        sqlx::query("DELETE FROM meta WHERE key = ?1").bind(format!("usagewait:{id}")).execute(&mut *tx).await?;
    }
    tx.commit().await?;
    Ok(moved)
}

/// Set columns of run `id` while it is in `state`, without a state change.
/// Returns false when it left that state.
pub async fn update_run_in(pool: &SqlitePool, id: i64, state: RunState, set: Vec<(&str, Val)>) -> Result<bool> {
    let extra = set_clause(&set, 4)?;
    if extra.is_empty() {
        return Ok(true);
    }
    let sql = format!("UPDATE runs SET updated_at = ?2, {extra} WHERE id = ?1 AND stage = ?3");
    let q = sqlx::query(&sql).bind(id).bind(crate::timestamp::now()).bind(state.as_str());
    Ok(bind_vals(q, &set).execute(pool).await?.rows_affected() == 1)
}

/// The prefix of a claim on a run's task slot (`claim:<unix seconds>:<random>`).
pub const CLAIM_PREFIX: &str = "claim:";
/// A claim older than this is left over from a crash between the claim and
/// the task's creation; it is cleared and the step starts again.
pub const CLAIM_STALE_SECS: i64 = 600;

/// Claim run `id`'s task slot before a step creates its task: a
/// compare-and-set that succeeds only while the run is in `stage` and has no
/// current task. Two processes can never both start a
/// task for one run, whatever locks they hold: the one whose claim fails
/// creates nothing. Returns the claim, which [`bind_claimed_task`] replaces
/// with the task id.
pub async fn claim_task_slot(pool: &SqlitePool, id: i64, stage: &str) -> Result<Option<String>> {
    let claim = format!("{CLAIM_PREFIX}{}:{}", chrono::Utc::now().timestamp(), uuid::Uuid::new_v4().simple());
    let won = sqlx::query("UPDATE runs SET current_task_id = ?3 WHERE id = ?1 AND stage = ?2 AND current_task_id IS NULL")
        .bind(id)
        .bind(stage)
        .bind(&claim)
        .execute(pool)
        .await?
        .rows_affected()
        == 1;
    Ok(won.then_some(claim))
}

/// Replace `claim` with the created task's id. False when the claim is gone
/// (the run moved on or the claim was cleared as stale).
pub async fn bind_claimed_task(pool: &SqlitePool, id: i64, claim: &str, task_id: &str) -> Result<bool> {
    Ok(sqlx::query("UPDATE runs SET current_task_id = ?3, updated_at = ?4 WHERE id = ?1 AND current_task_id = ?2")
        .bind(id)
        .bind(claim)
        .bind(task_id)
        .bind(crate::timestamp::now())
        .execute(pool)
        .await?
        .rows_affected()
        == 1)
}

/// Give back `claim` (the task could not be created).
pub async fn release_claim(pool: &SqlitePool, id: i64, claim: &str) -> Result<()> {
    sqlx::query("UPDATE runs SET current_task_id = NULL WHERE id = ?1 AND current_task_id = ?2").bind(id).bind(claim).execute(pool).await?;
    Ok(())
}

/// The age in seconds of a claim written by [`claim_task_slot`]; `None`
/// when `current` is a task id.
pub fn claim_age_secs(current: &str) -> Option<i64> {
    let ts: i64 = current.strip_prefix(CLAIM_PREFIX)?.split(':').next()?.parse().ok()?;
    Some(chrono::Utc::now().timestamp() - ts)
}

/// Record the lead's planning task on the run (role `lead`, no item).
pub async fn add_lead_task(pool: &SqlitePool, run_id: i64, task_id: &str) -> Result<()> {
    sqlx::query(
        "INSERT OR IGNORE INTO run_tasks (run_id, task_id, stage, created_at, item_id, role) VALUES (?1, ?2, 'planning', ?3, NULL, 'lead')",
    )
    .bind(run_id)
    .bind(task_id)
    .bind(crate::timestamp::now())
    .execute(pool)
    .await?;
    Ok(())
}

/// A finished lead turn, recorded at once.
pub struct LeadTurn<'a> {
    /// Thread messages, each with the plan version it carries.
    pub messages: Vec<(NewMessage<'a>, Option<i64>)>,
    /// A valid plan accepted as a new version: `(version, text, json)`:
    /// the text code rendered from the plan, and the plan as validated JSON.
    pub plan: Option<(i64, &'a str, &'a str)>,
    /// Run columns to set.
    pub set: Vec<(&'a str, Val)>,
    /// A refused plan: `PlanRefused` (planning stays) or
    /// `PlanRefusedNoRetryLeft` (blocked), with its reason.
    pub refusal: Option<(RunEvent, &'a str)>,
}

/// Record finished lead turn `task_id` of run `id` in one transaction,
/// only while the run is still in planning with that task: its columns,
/// its thread messages, a new plan version, and a refusal's state change.
/// Returns false (nothing recorded) when the run moved on.
pub async fn record_lead_turn(pool: &SqlitePool, id: i64, task_id: &str, turn: LeadTurn<'_>) -> Result<bool> {
    let mut set = turn.set;
    let now = crate::timestamp::now();
    let to = match &turn.refusal {
        Some((ev, reason)) => {
            let to = run_transition(RunState::Planning, ev, Who::Code)?;
            implied(RunState::Planning, to, ev, reason, &mut set, &now);
            to
        }
        None => RunState::Planning,
    };
    let extra = set_clause(&set, 5)?;
    let sql = format!(
        "UPDATE runs SET stage = ?4, updated_at = ?2{}{extra}
          WHERE id = ?1 AND stage = 'planning' AND current_task_id = ?3",
        if extra.is_empty() { "" } else { ", " }
    );
    let mut tx = pool.begin_with("BEGIN IMMEDIATE").await?;
    let q = sqlx::query(&sql).bind(id).bind(&now).bind(task_id).bind(to.as_str());
    if bind_vals(q, &set).execute(&mut *tx).await?.rows_affected() != 1 {
        tx.rollback().await?;
        return Ok(false);
    }
    // The stop is logged before the messages: a blocked notice among them
    // is keyed by this transition (`NoticeKey::LatestStop`).
    if let Some((_, reason)) = &turn.refusal {
        log(&mut tx, id, Some(RunState::Planning), to, &format!("{reason} (code)"), &now).await?;
    }
    for (m, v) in &turn.messages {
        insert_message(&mut tx, id, m, *v).await?;
    }
    if let Some((version, text, json)) = turn.plan {
        sqlx::query("INSERT OR IGNORE INTO plan_versions (run_id, version, text, proposed_at, plan_json) VALUES (?1, ?2, ?3, ?4, ?5)")
            .bind(id)
            .bind(version)
            .bind(text)
            .bind(&now)
            .bind(json)
            .execute(&mut *tx)
            .await?;
    }
    tx.commit().await?;
    Ok(true)
}

/// The validated plan JSON of version `version` of run `id`.
pub async fn plan_json(pool: &SqlitePool, id: i64, version: i64) -> Result<Option<String>> {
    Ok(sqlx::query_scalar("SELECT plan_json FROM plan_versions WHERE run_id = ?1 AND version = ?2")
        .bind(id)
        .bind(version)
        .fetch_optional(pool)
        .await?
        .flatten())
}

/// The single approval of a plan version.
pub struct PlanApproval<'a> {
    pub version: i64,
    /// `operator`, or `code` under the auto-start rule.
    pub who: Who,
    pub via: &'a str,
    pub cause: Option<&'a str>,
    /// The plan's result mode, and the mode after code forcing (P3 forces
    /// nothing: the plan has no paths; see the ADR-049 notes).
    pub result_mode: &'a str,
    pub result_applied: &'a str,
    /// The text of the version (code-rendered).
    pub text: &'a str,
    pub items: Vec<NewItem<'a>>,
    pub max_items: usize,
}

/// Approve version `a.version` of run `id`: in one transaction, only while
/// the run is in planning, that version is still the latest, and no lead
/// turn runs, the run moves to building with the approval recorded, and the
/// plan's items and dependencies are inserted. Returns false when the run
/// changed (another plan, a running turn, another state).
pub async fn approve_run_plan(pool: &SqlitePool, id: i64, a: PlanApproval<'_>) -> Result<bool> {
    let to = run_transition(RunState::Planning, &RunEvent::PlanApproved, a.who)?;
    let now = crate::timestamp::now();
    let mut tx = pool.begin_with("BEGIN IMMEDIATE").await?;
    let moved = sqlx::query(
        "UPDATE runs SET stage = ?2, updated_at = ?3, approved_plan = ?4, approved_version = ?5, approved_at = ?3,
                         approved_via = ?6, result_mode = ?7, result_applied = ?8, current_task_id = NULL
          WHERE id = ?1 AND stage = 'planning' AND plan_version = ?5 AND current_task_id IS NULL
            AND plan_draft IS NOT NULL",
    )
    .bind(id)
    .bind(to.as_str())
    .bind(&now)
    .bind(a.text)
    .bind(a.version)
    .bind(a.via)
    .bind(a.result_mode)
    .bind(a.result_applied)
    .execute(&mut *tx)
    .await?
    .rows_affected()
        == 1;
    if !moved {
        tx.rollback().await?;
        return Ok(false);
    }
    let reason = format!("plan v{} approved via {} ({})", a.version, a.via, a.who.as_str());
    log(&mut tx, id, Some(RunState::Planning), to, &reason, &now).await?;
    insert_plan_items(&mut tx, id, a.version, a.max_items, &a.items).await?;
    mark_applied(&mut tx, a.cause).await?;
    tx.commit().await?;
    Ok(true)
}

/// Why a change request was not applied.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ChangeRefused {
    /// The run is not building.
    NotBuilding,
    /// An item has left `waiting`: its work started.
    ItemStarted,
}

/// A change request after the approval (ruling Q10), in one transaction:
/// only while the run is building and every item is still `waiting`, the
/// items of the approved plan are removed (with their dependencies and
/// state logs; the approved version stays in `plan_versions`), the approval
/// is cleared, the withdrawn version stops being approvable (`plan_draft`
/// cleared, review P3-05), the run returns to planning, and the operator's
/// message goes to the thread for the lead's next turn.
pub async fn request_change(
    pool: &SqlitePool,
    id: i64,
    via: &str,
    message: &NewMessage<'_>,
    cause: Option<&str>,
) -> Result<std::result::Result<(), ChangeRefused>> {
    let to = run_transition(RunState::Building, &RunEvent::ChangeRequested, Who::Operator)?;
    let now = crate::timestamp::now();
    let mut tx = pool.begin_with("BEGIN IMMEDIATE").await?;
    let state: Option<(String, Option<i64>)> =
        sqlx::query_as("SELECT stage, approved_version FROM runs WHERE id = ?1")
            .bind(id)
            .fetch_optional(&mut *tx)
            .await?;
    let Some((stage, approved)) = state else { bail!("no run #{id} on the run states") };
    if stage != RunState::Building.as_str() {
        tx.rollback().await?;
        return Ok(Err(ChangeRefused::NotBuilding));
    }
    let started: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM items WHERE run_id = ?1 AND state <> 'waiting'")
        .bind(id)
        .fetch_one(&mut *tx)
        .await?;
    if started > 0 {
        tx.rollback().await?;
        return Ok(Err(ChangeRefused::ItemStarted));
    }
    let removed: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM items WHERE run_id = ?1").bind(id).fetch_one(&mut *tx).await?;
    for sql in [
        "DELETE FROM item_deps WHERE item_id IN (SELECT id FROM items WHERE run_id = ?1)",
        "DELETE FROM item_transitions WHERE item_id IN (SELECT id FROM items WHERE run_id = ?1)",
        "DELETE FROM items WHERE run_id = ?1",
    ] {
        sqlx::query(sql).bind(id).execute(&mut *tx).await?;
    }
    sqlx::query(
        "UPDATE runs SET stage = ?2, updated_at = ?3, approved_plan = NULL, approved_version = NULL, approved_at = NULL,
                         approved_via = NULL, result_mode = NULL, result_applied = NULL, plan_draft = NULL
          WHERE id = ?1 AND stage = 'building'",
    )
    .bind(id)
    .bind(to.as_str())
    .bind(&now)
    .execute(&mut *tx)
    .await?;
    let reason = format!(
        "change requested via {via}: plan v{} withdrawn, its {removed} waiting item(s) removed; a new version needs a new approval (operator)",
        approved.unwrap_or(0)
    );
    log(&mut tx, id, Some(RunState::Building), to, &reason, &now).await?;
    insert_message(&mut tx, id, message, None).await?;
    mark_applied(&mut tx, cause).await?;
    tx.commit().await?;
    Ok(Ok(()))
}
