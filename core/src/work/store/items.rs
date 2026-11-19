//! Runs and their items in work.db (ADR-049 §3, package P2): migration 17,
//! the item, dependency, item-transition and review records, and the bridge
//! that keeps the one item of a run in step while the old issue-pipeline
//! stages drive that run.
//!
//! Between packages P2 and P11 progress has two representations: the run's
//! old stage (`runs.stage`, [`OldStage`]), which the issue pipeline moves,
//! and the item's state (`items.state`, [`ItemState`]), which
//! [`follow_old_stage_for_one_item_run`] derives from it in the same
//! transaction. The pipeline, the dashboard, the needs-you list and the
//! WhatsApp notices read the run's stage; `nucleus work show` prints both.

use super::{bind_vals, Val};
use crate::work::run_state::{item_transition, ItemEvent, ItemState, Who};
use crate::work::stage::RunState as OldStage;
use anyhow::{bail, Context, Result};
use serde::Serialize;
use sqlx::{Row, SqlitePool};
use std::collections::{HashMap, HashSet};

type Tx<'t> = sqlx::Transaction<'t, sqlx::Sqlite>;

// ── migration 17 ────────────────────────────────────────────────────────

/// The run data model (ADR-049 §3, plan §2.2 and §2.4). One transaction;
/// a second run after a crash before the version row finds the new columns
/// and does nothing.
///
/// - `runs`: `result_mode`, `result_applied`, `forced_reason`,
///   `integration_ref`, `integration_sha`, `tested_sha`, `fix_rounds`,
///   `merged_sha`, `merged_at`; `worktree` and `head_sha` move to the item
///   (`items.clone_path`, `items.head_sha`) and are dropped.
/// - new tables `items`, `item_deps`, `item_transitions`, `run_reviews`;
/// - `run_tasks.item_id`, `run_tasks.role`, `plan_versions.plan_json`,
///   `run_messages.notice_kind`, `run_messages.notice_key` (one notice per
///   run, kind and key).
///
/// Every existing run becomes a run with one item ([`insert_first_item`]),
/// its state from the run's stage by [`item_state_for_old_stage`], logged in
/// `item_transitions` with the reason `migrated: one-item run`. The run's
/// tasks name that item and their role (eval and refinement: lead;
/// implementation: builder).
pub(super) fn schema_v17(pool: &SqlitePool) -> futures::future::BoxFuture<'_, Result<()>> {
    Box::pin(async move {
        let mut tx = pool.begin_with("BEGIN IMMEDIATE").await?;
        let done: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM pragma_table_info('runs') WHERE name = 'result_mode'")
            .fetch_one(&mut *tx)
            .await?;
        if done > 0 {
            tx.commit().await?;
            return Ok(());
        }
        for stmt in SCHEMA_V17_DDL.split(';').map(str::trim).filter(|s| !s.is_empty()) {
            sqlx::query(stmt).execute(&mut *tx).await.with_context(|| format!("v17: {stmt}"))?;
        }
        let rows: Vec<(i64, Option<String>, Option<String>)> =
            sqlx::query_as("SELECT id, worktree, head_sha FROM runs ORDER BY id").fetch_all(&mut *tx).await?;
        for (id, worktree, head_sha) in rows {
            insert_first_item(&mut tx, id, worktree.as_deref(), head_sha.as_deref(), "migrated: one-item run").await?;
        }
        sqlx::query(
            "UPDATE run_tasks SET item_id = (SELECT i.id FROM items i WHERE i.run_id = run_tasks.run_id AND i.seq = 1),
                                  role = CASE stage WHEN 'implementation' THEN 'builder' ELSE 'lead' END",
        )
        .execute(&mut *tx)
        .await?;
        sqlx::query("ALTER TABLE runs DROP COLUMN worktree").execute(&mut *tx).await?;
        sqlx::query("ALTER TABLE runs DROP COLUMN head_sha").execute(&mut *tx).await?;
        tx.commit().await?;
        Ok(())
    })
}

const SCHEMA_V17_DDL: &str = "
ALTER TABLE runs ADD COLUMN result_mode TEXT;
ALTER TABLE runs ADD COLUMN result_applied TEXT;
ALTER TABLE runs ADD COLUMN forced_reason TEXT;
ALTER TABLE runs ADD COLUMN integration_ref TEXT;
ALTER TABLE runs ADD COLUMN integration_sha TEXT;
ALTER TABLE runs ADD COLUMN tested_sha TEXT;
ALTER TABLE runs ADD COLUMN fix_rounds INTEGER NOT NULL DEFAULT 0;
ALTER TABLE runs ADD COLUMN merged_sha TEXT;
ALTER TABLE runs ADD COLUMN merged_at TEXT;
CREATE TABLE items (
    id              INTEGER PRIMARY KEY AUTOINCREMENT,
    run_id          INTEGER NOT NULL REFERENCES runs(id),
    seq             INTEGER NOT NULL,
    key             TEXT NOT NULL,
    kind            TEXT NOT NULL CHECK (kind IN ('plan','fix','resolve')),
    title           TEXT NOT NULL,
    goal            TEXT NOT NULL,
    level           TEXT NOT NULL CHECK (level IN ('lead','hard','simple')),
    state           TEXT NOT NULL,
    plan_version    INTEGER,
    host            TEXT,
    clone_path      TEXT,
    base_sha        TEXT,
    commit_ref      TEXT,
    head_sha        TEXT,
    build_status    TEXT,
    build_output    TEXT,
    join_sha        TEXT,
    conflict_json   TEXT,
    current_task_id TEXT,
    last_task_id    TEXT,
    attempts        INTEGER NOT NULL DEFAULT 0,
    error           TEXT,
    created_at      TEXT NOT NULL,
    updated_at      TEXT NOT NULL,
    UNIQUE (run_id, seq),
    UNIQUE (run_id, key)
);
CREATE INDEX idx_items_run ON items(run_id, state);
CREATE TABLE item_deps (
    item_id    INTEGER NOT NULL REFERENCES items(id),
    depends_on INTEGER NOT NULL REFERENCES items(id),
    PRIMARY KEY (item_id, depends_on)
);
CREATE TABLE item_transitions (
    id         INTEGER PRIMARY KEY AUTOINCREMENT,
    item_id    INTEGER NOT NULL REFERENCES items(id),
    at         TEXT NOT NULL,
    from_state TEXT,
    to_state   TEXT NOT NULL,
    who        TEXT NOT NULL,
    reason     TEXT NOT NULL
);
CREATE INDEX idx_item_transitions_item ON item_transitions(item_id, id);
CREATE TABLE run_reviews (
    id            INTEGER PRIMARY KEY AUTOINCREMENT,
    run_id        INTEGER NOT NULL REFERENCES runs(id),
    sha           TEXT NOT NULL,
    task_id       TEXT NOT NULL,
    runner        TEXT,
    findings_json TEXT NOT NULL,
    high          INTEGER NOT NULL,
    created_at    TEXT NOT NULL
);
ALTER TABLE run_tasks ADD COLUMN item_id INTEGER REFERENCES items(id);
ALTER TABLE run_tasks ADD COLUMN role TEXT;
ALTER TABLE plan_versions ADD COLUMN plan_json TEXT;
ALTER TABLE run_messages ADD COLUMN notice_kind TEXT;
ALTER TABLE run_messages ADD COLUMN notice_key TEXT;
CREATE UNIQUE INDEX idx_run_notice ON run_messages(run_id, notice_kind, notice_key) WHERE notice_kind IS NOT NULL";

// ── records ─────────────────────────────────────────────────────────────

/// One part of a run (`items`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, sqlx::FromRow)]
pub struct Item {
    pub id: i64,
    pub run_id: i64,
    /// Order in the approved plan, 1..n.
    pub seq: i64,
    /// The lead's id for it in the plan.
    pub key: String,
    /// `plan`, `fix` or `resolve`.
    pub kind: String,
    /// Lead text: shown on the dashboard only.
    pub title: String,
    /// Lead text: the builder's brief.
    pub goal: String,
    /// `lead`, `hard` or `simple` (ADR-049 §4.1).
    pub level: String,
    pub state: String,
    pub plan_version: Option<i64>,
    /// The node that holds its clone; `None`: the control plane.
    pub host: Option<String>,
    pub clone_path: Option<String>,
    pub base_sha: Option<String>,
    /// The mirror ref of its imported commit.
    pub commit_ref: Option<String>,
    pub head_sha: Option<String>,
    pub build_status: Option<String>,
    pub build_output: Option<String>,
    /// The integration commit that contains it.
    pub join_sha: Option<String>,
    pub conflict_json: Option<String>,
    pub current_task_id: Option<String>,
    pub last_task_id: Option<String>,
    pub attempts: i64,
    pub error: Option<String>,
    pub created_at: String,
    pub updated_at: String,
}

impl Item {
    pub fn state(&self) -> Result<ItemState> {
        ItemState::parse(&self.state).with_context(|| format!("item {} has an unknown state {:?}", self.id, self.state))
    }
}

const ITEM_COLUMNS: &str = "id, run_id, seq, key, kind, title, goal, level, state, plan_version, host, clone_path, \
    base_sha, commit_ref, head_sha, build_status, build_output, join_sha, conflict_json, current_task_id, \
    last_task_id, attempts, error, created_at, updated_at";

/// One state change of an item.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, sqlx::FromRow)]
pub struct ItemTransition {
    pub id: i64,
    pub item_id: i64,
    pub at: String,
    pub from_state: Option<String>,
    pub to_state: String,
    /// `code`, `lead` or `operator`.
    pub who: String,
    pub reason: String,
}

/// One review of a run's integration commit.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, sqlx::FromRow)]
pub struct RunReview {
    pub id: i64,
    pub run_id: i64,
    pub sha: String,
    pub task_id: String,
    /// The runner the reviewer's session ran in (ruling Q16).
    pub runner: Option<String>,
    pub findings_json: String,
    pub high: i64,
    pub created_at: String,
}

/// The run-level columns of the run data model: the result mode and the
/// integration branch.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, sqlx::FromRow)]
pub struct RunIntegration {
    /// The approved result mode: `merge`, `branch` or `draft_pr`.
    pub result_mode: Option<String>,
    /// The mode after code forcing (ADR-049 §3.4).
    pub result_applied: Option<String>,
    pub forced_reason: Option<String>,
    pub integration_ref: Option<String>,
    pub integration_sha: Option<String>,
    /// The commit `tests_status` belongs to.
    pub tested_sha: Option<String>,
    pub fix_rounds: i64,
    pub merged_sha: Option<String>,
    pub merged_at: Option<String>,
}

pub async fn items(pool: &SqlitePool, run_id: i64) -> Result<Vec<Item>> {
    Ok(sqlx::query_as(&format!("SELECT {ITEM_COLUMNS} FROM items WHERE run_id = ?1 ORDER BY seq"))
        .bind(run_id)
        .fetch_all(pool)
        .await?)
}

pub async fn item(pool: &SqlitePool, id: i64) -> Result<Item> {
    sqlx::query_as(&format!("SELECT {ITEM_COLUMNS} FROM items WHERE id = ?1"))
        .bind(id)
        .fetch_optional(pool)
        .await?
        .with_context(|| format!("no item {id}"))
}

/// The dependencies of the items of run `run_id`: `(item, depends_on)`.
pub async fn item_deps(pool: &SqlitePool, run_id: i64) -> Result<Vec<(i64, i64)>> {
    Ok(sqlx::query_as(
        "SELECT d.item_id, d.depends_on FROM item_deps d JOIN items i ON i.id = d.item_id
          WHERE i.run_id = ?1 ORDER BY d.item_id, d.depends_on",
    )
    .bind(run_id)
    .fetch_all(pool)
    .await?)
}

pub async fn item_transitions(pool: &SqlitePool, item_id: i64) -> Result<Vec<ItemTransition>> {
    Ok(sqlx::query_as("SELECT * FROM item_transitions WHERE item_id = ?1 ORDER BY id").bind(item_id).fetch_all(pool).await?)
}

pub async fn integration(pool: &SqlitePool, run_id: i64) -> Result<RunIntegration> {
    sqlx::query_as(
        "SELECT result_mode, result_applied, forced_reason, integration_ref, integration_sha, tested_sha, fix_rounds,
                merged_sha, merged_at FROM runs WHERE id = ?1",
    )
    .bind(run_id)
    .fetch_optional(pool)
    .await?
    .with_context(|| format!("no run #{run_id}"))
}

pub async fn add_review(
    pool: &SqlitePool,
    run_id: i64,
    sha: &str,
    task_id: &str,
    runner: Option<&str>,
    findings_json: &str,
    high: i64,
) -> Result<i64> {
    serde_json::from_str::<serde_json::Value>(findings_json).context("review findings are not JSON")?;
    Ok(sqlx::query(
        "INSERT INTO run_reviews (run_id, sha, task_id, runner, findings_json, high, created_at) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
    )
    .bind(run_id)
    .bind(sha)
    .bind(task_id)
    .bind(runner)
    .bind(findings_json)
    .bind(high)
    .bind(crate::timestamp::now())
    .execute(pool)
    .await?
    .last_insert_rowid())
}

pub async fn reviews(pool: &SqlitePool, run_id: i64) -> Result<Vec<RunReview>> {
    Ok(sqlx::query_as("SELECT * FROM run_reviews WHERE run_id = ?1 ORDER BY id").bind(run_id).fetch_all(pool).await?)
}

/// An item of an approved plan, before it is stored.
#[derive(Debug, Clone)]
pub struct NewItem<'a> {
    pub key: &'a str,
    pub title: &'a str,
    pub goal: &'a str,
    /// `hard` or `simple` for a plan item (ruling Q12: `lead` only on
    /// `resolve` items, which code creates later).
    pub level: &'a str,
    /// Keys of items of the same plan.
    pub depends_on: Vec<&'a str>,
}

/// Store the items of an approved plan of run `run_id` in `tx` (the
/// transaction that changes the run's state), in `waiting`, with their
/// dependencies. Refused, with nothing written by this function, when the
/// run already has items, a key is not `[a-z0-9-]{1,32}` or repeats, a
/// level is not `hard` or `simple`, there are more than `max_items`, or a
/// dependency names an unknown key, the item itself, or makes a cycle.
/// Returns the new ids in plan order.
pub async fn insert_plan_items(tx: &mut Tx<'_>, run_id: i64, plan_version: i64, max_items: usize, plan: &[NewItem<'_>]) -> Result<Vec<i64>> {
    check_plan(plan, max_items)?;
    let have: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM items WHERE run_id = ?1").bind(run_id).fetch_one(&mut **tx).await?;
    if have > 0 {
        bail!("run #{run_id} already has {have} item(s)");
    }
    let now = crate::timestamp::now();
    let mut ids = HashMap::new();
    let mut out = Vec::new();
    for (i, it) in plan.iter().enumerate() {
        let id = sqlx::query(
            "INSERT INTO items (run_id, seq, key, kind, title, goal, level, state, plan_version, created_at, updated_at)
             VALUES (?1, ?2, ?3, 'plan', ?4, ?5, ?6, 'waiting', ?7, ?8, ?8)",
        )
        .bind(run_id)
        .bind(i as i64 + 1)
        .bind(it.key)
        .bind(it.title)
        .bind(it.goal)
        .bind(it.level)
        .bind(plan_version)
        .bind(&now)
        .execute(&mut **tx)
        .await?
        .last_insert_rowid();
        log_item(tx, id, None, ItemState::Waiting, Who::Code, &format!("plan v{plan_version} approved"), &now).await?;
        ids.insert(it.key, id);
        out.push(id);
    }
    for it in plan {
        for dep in &it.depends_on {
            sqlx::query("INSERT INTO item_deps (item_id, depends_on) VALUES (?1, ?2)")
                .bind(ids[it.key])
                .bind(ids[dep])
                .execute(&mut **tx)
                .await?;
        }
    }
    Ok(out)
}

/// The checks of [`insert_plan_items`] on the plan alone.
pub fn check_plan(plan: &[NewItem<'_>], max_items: usize) -> Result<()> {
    if plan.is_empty() {
        bail!("a plan has at least one item");
    }
    if plan.len() > max_items {
        bail!("the plan has {} items; at most {max_items} are allowed", plan.len());
    }
    let mut keys = HashSet::new();
    for it in plan {
        let ok = !it.key.is_empty() && it.key.len() <= 32 && it.key.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-');
        if !ok {
            bail!("item key {:?} is not 1 to 32 characters of a-z, 0-9 and -", it.key);
        }
        if !keys.insert(it.key) {
            bail!("item key {:?} is used twice", it.key);
        }
        if !matches!(it.level, "hard" | "simple") {
            bail!("item {:?} has level {:?}; a plan item is hard or simple", it.key, it.level);
        }
    }
    for it in plan {
        for dep in &it.depends_on {
            if *dep == it.key {
                bail!("item {:?} depends on itself", it.key);
            }
            if !keys.contains(dep) {
                bail!("item {:?} depends on {:?}, which is not in the plan", it.key, dep);
            }
        }
    }
    // A cycle: repeatedly remove items whose dependencies are all removed.
    let mut left: Vec<&NewItem> = plan.iter().collect();
    let mut done: HashSet<&str> = HashSet::new();
    while !left.is_empty() {
        let before = left.len();
        left.retain(|it| {
            if it.depends_on.iter().all(|d| done.contains(d)) {
                done.insert(it.key);
                false
            } else {
                true
            }
        });
        if left.len() == before {
            let names: Vec<&str> = left.iter().map(|i| i.key).collect();
            bail!("the dependencies of items {names:?} form a cycle");
        }
    }
    Ok(())
}

/// Move item `id` from `from` by `ev`, caused by `who`, setting `set` in the
/// same statement and logging the change, in one transaction. Returns false
/// when the item is no longer in `from`; an event the item table does not
/// allow (or not for `who`) is an error.
pub async fn advance_item(
    pool: &SqlitePool,
    id: i64,
    from: ItemState,
    ev: ItemEvent,
    who: Who,
    reason: &str,
    set: Vec<(&str, Val)>,
) -> Result<bool> {
    let to = item_transition(from, ev, who)?;
    let mut parts = Vec::new();
    for (i, (col, _)) in set.iter().enumerate() {
        if !ITEM_SETTABLE.contains(col) {
            bail!("item column {col:?} cannot be set");
        }
        parts.push(format!(", {col} = ?{}", 5 + i));
    }
    let now = crate::timestamp::now();
    let sql = format!("UPDATE items SET state = ?2, updated_at = ?3{} WHERE id = ?1 AND state = ?4", parts.concat());
    let mut tx = pool.begin_with("BEGIN IMMEDIATE").await?;
    let q = sqlx::query(&sql).bind(id).bind(to.as_str()).bind(&now).bind(from.as_str());
    let moved = bind_vals(q, &set).execute(&mut *tx).await?.rows_affected() == 1;
    if moved {
        log_item(&mut tx, id, Some(from), to, who, reason, &now).await?;
    }
    tx.commit().await?;
    Ok(moved)
}

const ITEM_SETTABLE: &[&str] = &[
    "host",
    "clone_path",
    "base_sha",
    "commit_ref",
    "head_sha",
    "build_status",
    "build_output",
    "join_sha",
    "conflict_json",
    "current_task_id",
    "last_task_id",
    "attempts",
    "error",
    "build_sandboxed",
    "builder_runner",
];

async fn log_item(tx: &mut Tx<'_>, id: i64, from: Option<ItemState>, to: ItemState, who: Who, reason: &str, now: &str) -> Result<()> {
    sqlx::query("INSERT INTO item_transitions (item_id, at, from_state, to_state, who, reason) VALUES (?1, ?2, ?3, ?4, ?5, ?6)")
        .bind(id)
        .bind(now)
        .bind(from.map(|s| s.as_str()))
        .bind(to.as_str())
        .bind(who.as_str())
        .bind(reason)
        .execute(&mut **tx)
        .await?;
    Ok(())
}

/// Claim item `id`'s task slot before its builder task is created (ADR-049
/// P5): a compare-and-set that succeeds only while the item is `ready` with
/// no current task, so two ticks never both start a builder for one item.
/// Returns the claim (the same form as the run's,
/// [`super::CLAIM_PREFIX`]).
pub async fn claim_item_slot(pool: &SqlitePool, id: i64) -> Result<Option<String>> {
    claim_item_in(pool, id, ItemState::Ready).await
}

/// Claim a collected item for its build check (ADR-049 P6): the same
/// compare-and-set, so two ticks never run one item's check twice.
pub async fn claim_item_check(pool: &SqlitePool, id: i64) -> Result<Option<String>> {
    claim_item_in(pool, id, ItemState::Collected).await
}

async fn claim_item_in(pool: &SqlitePool, id: i64, state: ItemState) -> Result<Option<String>> {
    let claim = format!("{}{}:{}", super::CLAIM_PREFIX, chrono::Utc::now().timestamp(), uuid::Uuid::new_v4().simple());
    let won = sqlx::query("UPDATE items SET current_task_id = ?2 WHERE id = ?1 AND state = ?3 AND current_task_id IS NULL")
        .bind(id)
        .bind(&claim)
        .bind(state.as_str())
        .execute(pool)
        .await?
        .rows_affected()
        == 1;
    Ok(won.then_some(claim))
}

/// Claim a building item whose task is done, for its collection (the
/// import): its task id becomes a claim only while the item is building
/// with that task, and the task id is kept in `last_task_id`, so two ticks
/// never import one item twice.
pub async fn claim_item_collect(pool: &SqlitePool, id: i64, task_id: &str) -> Result<Option<String>> {
    let claim = format!("{}{}:{}", super::CLAIM_PREFIX, chrono::Utc::now().timestamp(), uuid::Uuid::new_v4().simple());
    let won = sqlx::query(
        "UPDATE items SET current_task_id = ?2, last_task_id = ?3 WHERE id = ?1 AND state = 'building' AND current_task_id = ?3",
    )
    .bind(id)
    .bind(&claim)
    .bind(task_id)
    .execute(pool)
    .await?
    .rows_affected()
        == 1;
    Ok(won.then_some(claim))
}

/// Give a collection claim back: the item's task id (kept in
/// `last_task_id`) is its current task again, and the next tick collects it.
pub async fn return_collect_claim(pool: &SqlitePool, id: i64, claim: &str) -> Result<()> {
    sqlx::query("UPDATE items SET current_task_id = last_task_id WHERE id = ?1 AND current_task_id = ?2").bind(id).bind(claim).execute(pool).await?;
    Ok(())
}

/// Give back an item's claim (its builder could not be started).
pub async fn release_item_claim(pool: &SqlitePool, id: i64, claim: &str) -> Result<()> {
    sqlx::query("UPDATE items SET current_task_id = NULL WHERE id = ?1 AND current_task_id = ?2").bind(id).bind(claim).execute(pool).await?;
    Ok(())
}

/// The builder task of item `id` started: `ready → building` (the item
/// table's `builder_started`, code), only while the item still holds
/// `claim`; the task id replaces the claim, and the clone and its base are
/// recorded, in one transaction with the logged transition. False when the
/// claim is gone.
/// `host`: the node that holds the clone (ADR-049 P8); `None`: the control
/// plane.
pub async fn start_item(pool: &SqlitePool, id: i64, claim: &str, task_id: &str, clone_path: &str, base_sha: &str, host: Option<&str>) -> Result<bool> {
    let to = item_transition(ItemState::Ready, ItemEvent::BuilderStarted, Who::Code)?;
    let now = crate::timestamp::now();
    let mut tx = pool.begin_with("BEGIN IMMEDIATE").await?;
    let moved = sqlx::query(
        "UPDATE items SET state = ?2, current_task_id = ?3, clone_path = ?4, base_sha = ?5, updated_at = ?6, host = ?8
          WHERE id = ?1 AND state = 'ready' AND current_task_id = ?7",
    )
    .bind(id)
    .bind(to.as_str())
    .bind(task_id)
    .bind(clone_path)
    .bind(base_sha)
    .bind(&now)
    .bind(claim)
    .bind(host)
    .execute(&mut *tx)
    .await?
    .rows_affected()
        == 1;
    if moved {
        log_item(&mut tx, id, Some(ItemState::Ready), to, Who::Code, &format!("builder task {task_id} started"), &now).await?;
    }
    tx.commit().await?;
    Ok(moved)
}

/// Runs in a terminal stage whose clone is to be removed or whose notices
/// are still to be settled (the cleanup pass of the tick).
/// What the gates of a run read (ADR-049 P9): only stored results, each
/// bound to the commit it is about.
#[derive(Debug, Clone, Default, sqlx::FromRow)]
pub struct GateFacts {
    pub integration_sha: Option<String>,
    pub tested_sha: Option<String>,
    pub tests_status: Option<String>,
    pub secrets_sha: Option<String>,
    pub secrets_status: Option<String>,
    pub fix_rounds: i64,
    pub review_refusals: i64,
    /// The latest review: the commit it reviewed and its high findings.
    pub review_sha: Option<String>,
    pub review_high: Option<i64>,
    /// The test run on `tested_sha` ran sandboxed.
    pub tests_sandboxed: bool,
    /// Every build check that ran a command ran sandboxed.
    pub builds_sandboxed: bool,
    /// The high findings of the latest review of the integration commit by
    /// a runner of another vendor than every builder of the run (review
    /// P9-04); `None` when there is none (or a builder's runner is unknown).
    #[sqlx(skip)]
    pub independent_high: Option<i64>,
}

pub async fn gate_facts(pool: &SqlitePool, run_id: i64) -> Result<GateFacts> {
    let mut f: GateFacts = sqlx::query_as(
        "SELECT integration_sha, tested_sha, tests_status, secrets_sha, secrets_status, fix_rounds, review_refusals,
                (SELECT sha FROM run_reviews WHERE run_id = runs.id AND task_id != 'one-shot' ORDER BY id DESC LIMIT 1) AS review_sha,
                (SELECT high FROM run_reviews WHERE run_id = runs.id AND task_id != 'one-shot' ORDER BY id DESC LIMIT 1) AS review_high,
                tests_sandboxed != 0 AS tests_sandboxed,
                NOT EXISTS (SELECT 1 FROM items i WHERE i.run_id = runs.id AND i.build_status IN ('passed', 'failed', 'timeout')
                            AND i.build_sandboxed = 0) AS builds_sandboxed
           FROM runs WHERE id = ?1",
    )
    .bind(run_id)
    .fetch_optional(pool)
    .await?
    .with_context(|| format!("no run #{run_id}"))?;
    // The builders' runners: every item that was built has one recorded.
    let builders: Vec<Option<String>> =
        sqlx::query_scalar("SELECT builder_runner FROM items WHERE run_id = ?1 AND head_sha IS NOT NULL").bind(run_id).fetch_all(pool).await?;
    if let (Some(integ), false) = (f.integration_sha.clone(), builders.iter().any(Option::is_none)) {
        let builders: Vec<String> = builders.into_iter().flatten().collect();
        let reviews: Vec<(Option<String>, i64)> = sqlx::query_as("SELECT runner, high FROM run_reviews WHERE run_id = ?1 AND sha = ?2 ORDER BY id DESC")
            .bind(run_id)
            .bind(&integ)
            .fetch_all(pool)
            .await?;
        f.independent_high = reviews
            .into_iter()
            .find(|(r, _)| r.as_deref().is_some_and(|r| r != "unknown" && !builders.iter().any(|b| b == r)))
            .map(|(_, h)| h);
    }
    Ok(f)
}

/// Record the run's test result for commit `sha`, only while the run is in
/// testing, `sha` is still its integration commit and `claim` still holds
/// its slot; the slot is released. False when any of them changed.
#[allow(clippy::too_many_arguments)]
pub async fn record_tests(pool: &SqlitePool, run_id: i64, claim: &str, sha: &str, status: &str, output: &str, sandboxed: bool) -> Result<bool> {
    Ok(sqlx::query(
        "UPDATE runs SET tested_sha = ?3, tests_status = ?4, tests_output = ?5, current_task_id = NULL, updated_at = ?6, tests_sandboxed = ?7
          WHERE id = ?1 AND stage = 'testing' AND current_task_id = ?2 AND integration_sha = ?3",
    )
    .bind(run_id)
    .bind(claim)
    .bind(sha)
    .bind(status)
    .bind(output)
    .bind(crate::timestamp::now())
    .bind(sandboxed as i64)
    .execute(pool)
    .await?
    .rows_affected()
        == 1)
}

/// Record a validated review of commit `sha` by task `task_id`, in one
/// transaction: only while the run is reviewing, `task_id` is its current
/// task and `sha` its integration commit; the slot is released and the
/// refusal count reset. False when any of them changed.
#[allow(clippy::too_many_arguments)]
pub async fn record_review(pool: &SqlitePool, run_id: i64, task_id: &str, sha: &str, runner: &str, findings_json: &str, high: i64) -> Result<bool> {
    let now = crate::timestamp::now();
    let mut tx = pool.begin_with("BEGIN IMMEDIATE").await?;
    let moved = sqlx::query(
        "UPDATE runs SET current_task_id = NULL, last_task_id = ?2, review_refusals = 0, updated_at = ?4
          WHERE id = ?1 AND stage = 'reviewing' AND current_task_id = ?2 AND integration_sha = ?3",
    )
    .bind(run_id)
    .bind(task_id)
    .bind(sha)
    .bind(&now)
    .execute(&mut *tx)
    .await?
    .rows_affected()
        == 1;
    if !moved {
        tx.rollback().await?;
        return Ok(false);
    }
    sqlx::query("INSERT INTO run_reviews (run_id, sha, task_id, runner, findings_json, high, created_at) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)")
        .bind(run_id)
        .bind(sha)
        .bind(task_id)
        .bind(runner)
        .bind(findings_json)
        .bind(high)
        .bind(&now)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(true)
}

/// Store the independent review of commit `sha` (review P9-04; a one-shot
/// run, no task), only while `sha` is the run's integration commit.
pub async fn add_independent_review(pool: &SqlitePool, run_id: i64, sha: &str, runner: &str, findings_json: &str, high: i64) -> Result<bool> {
    let now = crate::timestamp::now();
    Ok(sqlx::query(
        "INSERT INTO run_reviews (run_id, sha, task_id, runner, findings_json, high, created_at)
         SELECT ?1, ?2, 'one-shot', ?3, ?4, ?5, ?6 WHERE EXISTS (SELECT 1 FROM runs WHERE id = ?1 AND integration_sha = ?2)",
    )
    .bind(run_id)
    .bind(sha)
    .bind(runner)
    .bind(findings_json)
    .bind(high)
    .bind(&now)
    .execute(pool)
    .await?
    .rows_affected()
        == 1)
}

/// A reviewer task's output was refused (or the task did not end
/// normally): its slot is released and the refusal count raised. Returns
/// the new count; `None` when the task was no longer the run's.
pub async fn review_refused(pool: &SqlitePool, run_id: i64, task_id: &str) -> Result<Option<i64>> {
    Ok(sqlx::query_scalar(
        "UPDATE runs SET current_task_id = NULL, last_task_id = ?2, review_refusals = review_refusals + 1, updated_at = ?3
          WHERE id = ?1 AND stage = 'reviewing' AND current_task_id = ?2 RETURNING review_refusals",
    )
    .bind(run_id)
    .bind(task_id)
    .bind(crate::timestamp::now())
    .fetch_optional(pool)
    .await?)
}

/// Record the secrets gate's result for commit `sha`, only while `sha` is
/// the run's integration commit.
pub async fn record_secrets(pool: &SqlitePool, run_id: i64, sha: &str, status: &str) -> Result<bool> {
    Ok(sqlx::query("UPDATE runs SET secrets_sha = ?2, secrets_status = ?3, updated_at = ?4 WHERE id = ?1 AND integration_sha = ?2")
        .bind(run_id)
        .bind(sha)
        .bind(status)
        .bind(crate::timestamp::now())
        .execute(pool)
        .await?
        .rows_affected()
        == 1)
}

/// Start a fix round (ADR-049 P9, ruling Q8), in one transaction: the run
/// moves `from → building` by `ev` (code), `fix_rounds` goes from
/// `rounds` to `rounds + 1`, and a `fix` item is inserted after the last
/// item, `ready`, level `hard`, depending on nothing, key `fix_<round>` (an
/// underscore: plan keys cannot have it), with the code-built `title` and
/// `goal`. Returns the item's id; `None`, with nothing changed, when the run
/// moved or its round count changed meanwhile.
#[allow(clippy::too_many_arguments)]
pub async fn start_fix_round(
    pool: &SqlitePool,
    run_id: i64,
    from: crate::work::run_state::RunState,
    ev: &crate::work::run_state::RunEvent,
    rounds: i64,
    reason: &str,
    title: &str,
    goal: &str,
) -> Result<Option<i64>> {
    let to = crate::work::run_state::run_transition(from, ev, Who::Code)?;
    let now = crate::timestamp::now();
    let mut tx = pool.begin_with("BEGIN IMMEDIATE").await?;
    let moved = sqlx::query(
        "UPDATE runs SET stage = ?3, fix_rounds = fix_rounds + 1, current_task_id = NULL, updated_at = ?5
          WHERE id = ?1 AND stage = ?2 AND machine = 'run_states' AND fix_rounds = ?4",
    )
    .bind(run_id)
    .bind(from.as_str())
    .bind(to.as_str())
    .bind(rounds)
    .bind(&now)
    .execute(&mut *tx)
    .await?
    .rows_affected()
        == 1;
    if !moved {
        tx.rollback().await?;
        return Ok(None);
    }
    super::runs::log(&mut tx, run_id, Some(from), to, reason, &now).await?;
    let plan_version: i64 = sqlx::query_scalar("SELECT COALESCE(approved_version, plan_version) FROM runs WHERE id = ?1").bind(run_id).fetch_one(&mut *tx).await?;
    let next: i64 = sqlx::query_scalar("SELECT COALESCE(MAX(seq), 0) + 1 FROM items WHERE run_id = ?1").bind(run_id).fetch_one(&mut *tx).await?;
    let id = sqlx::query(
        "INSERT INTO items (run_id, seq, key, kind, title, goal, level, state, plan_version, created_at, updated_at)
         VALUES (?1, ?2, ?3, 'fix', ?4, ?5, 'hard', 'ready', ?6, ?7, ?7)",
    )
    .bind(run_id)
    .bind(next)
    .bind(format!("fix_{}", rounds + 1))
    .bind(title)
    .bind(goal)
    .bind(plan_version)
    .bind(&now)
    .execute(&mut *tx)
    .await?
    .last_insert_rowid();
    log_item(&mut tx, id, None, ItemState::Ready, Who::Code, &format!("fix round {}", rounds + 1), &now).await?;
    tx.commit().await?;
    Ok(Some(id))
}

/// Record the run's integration ref and its first commit (the run's base),
/// once (ADR-049 §3.2). False when the run already has one.
pub async fn set_integration(pool: &SqlitePool, run_id: i64, integration_ref: &str, sha: &str) -> Result<bool> {
    Ok(sqlx::query("UPDATE runs SET integration_ref = ?2, integration_sha = ?3 WHERE id = ?1 AND integration_sha IS NULL")
        .bind(run_id)
        .bind(integration_ref)
        .bind(sha)
        .execute(pool)
        .await?
        .rows_affected()
        == 1)
}

/// Record the join of item `item_id` (ADR-049 §3.2), in one transaction:
/// the run's integration commit moves from `old` to `new` (only while it is
/// `old`), the item moves `built → joined` with `join_sha = new`, and, for a
/// resolve item, the conflicted item it resolves moves `conflict → joined`
/// with the same commit. False, with nothing changed, when any of them had
/// moved meanwhile.
pub async fn record_join(pool: &SqlitePool, run_id: i64, item_id: i64, old: &str, new: &str, resolves: Option<i64>) -> Result<bool> {
    let joined = item_transition(ItemState::Built, ItemEvent::JoinedClean, Who::Code)?;
    let now = crate::timestamp::now();
    let mut tx = pool.begin_with("BEGIN IMMEDIATE").await?;
    let run_moved = sqlx::query("UPDATE runs SET integration_sha = ?3, updated_at = ?4 WHERE id = ?1 AND integration_sha = ?2")
        .bind(run_id)
        .bind(old)
        .bind(new)
        .bind(&now)
        .execute(&mut *tx)
        .await?
        .rows_affected()
        == 1;
    let item_moved = run_moved
        && sqlx::query("UPDATE items SET state = ?2, join_sha = ?3, updated_at = ?4 WHERE id = ?1 AND run_id = ?5 AND state = 'built'")
            .bind(item_id)
            .bind(joined.as_str())
            .bind(new)
            .bind(&now)
            .bind(run_id)
            .execute(&mut *tx)
            .await?
            .rows_affected()
            == 1;
    if !item_moved {
        tx.rollback().await?;
        return Ok(false);
    }
    log_item(&mut tx, item_id, Some(ItemState::Built), joined, Who::Code, &format!("joined as {}", &new[..12.min(new.len())]), &now).await?;
    // The join intent is finished with the item's state change (P7-02).
    sqlx::query("DELETE FROM join_intents WHERE run_id = ?1 AND new_sha = ?2").bind(run_id).bind(new).execute(&mut *tx).await?;
    if let Some(c) = resolves {
        let to = item_transition(ItemState::Conflict, ItemEvent::ResolutionJoined, Who::Lead)?;
        let moved = sqlx::query("UPDATE items SET state = ?2, join_sha = ?3, updated_at = ?4 WHERE id = ?1 AND run_id = ?5 AND state = 'conflict'")
            .bind(c)
            .bind(to.as_str())
            .bind(new)
            .bind(&now)
            .bind(run_id)
            .execute(&mut *tx)
            .await?
            .rows_affected()
            == 1;
        if !moved {
            tx.rollback().await?;
            return Ok(false);
        }
        log_item(&mut tx, c, Some(ItemState::Conflict), to, Who::Lead, "the resolution was joined", &now).await?;
    }
    tx.commit().await?;
    Ok(true)
}

/// Record a join conflict of item `item_id` (ADR-049 §3.3), in one
/// transaction: the item moves `built → conflict` with `conflict_json`, and
/// a `resolve` item is inserted after the last item, `ready`, level `lead`,
/// depending on nothing, with a code-owned key, title and goal. Returns the
/// resolve item's id; `None`, with nothing changed, when the item had moved.
pub async fn record_conflict(pool: &SqlitePool, run_id: i64, item_id: i64, conflict_json: &str) -> Result<Option<i64>> {
    let to = item_transition(ItemState::Built, ItemEvent::JoinConflict, Who::Code)?;
    let now = crate::timestamp::now();
    let mut tx = pool.begin_with("BEGIN IMMEDIATE").await?;
    let row: Option<(i64, i64)> = sqlx::query_as("SELECT seq, plan_version FROM items WHERE id = ?1 AND run_id = ?2 AND state = 'built'")
        .bind(item_id)
        .bind(run_id)
        .fetch_optional(&mut *tx)
        .await?;
    let Some((seq, plan_version)) = row else {
        tx.rollback().await?;
        return Ok(None);
    };
    sqlx::query("UPDATE items SET state = ?2, conflict_json = ?3, updated_at = ?4 WHERE id = ?1")
        .bind(item_id)
        .bind(to.as_str())
        .bind(conflict_json)
        .bind(&now)
        .execute(&mut *tx)
        .await?;
    log_item(&mut tx, item_id, Some(ItemState::Built), to, Who::Code, "merge-tree reported a conflict", &now).await?;
    let next: i64 = sqlx::query_scalar("SELECT COALESCE(MAX(seq), 0) + 1 FROM items WHERE run_id = ?1").bind(run_id).fetch_one(&mut *tx).await?;
    let id = sqlx::query(
        "INSERT INTO items (run_id, seq, key, kind, title, goal, level, state, plan_version, created_at, updated_at)
         VALUES (?1, ?2, ?3, 'resolve', ?4, ?5, 'lead', 'ready', ?6, ?7, ?7)",
    )
    .bind(run_id)
    .bind(next)
    // An underscore: plan keys are `[a-z0-9-]`, so no plan item has it.
    .bind(format!("resolve_{seq}"))
    .bind(format!("Resolve the join conflict of item {seq}"))
    .bind(format!("Resolve the conflicted files of item {seq} so that the joined work keeps the goals of every item."))
    .bind(plan_version)
    .bind(&now)
    .execute(&mut *tx)
    .await?
    .last_insert_rowid();
    log_item(&mut tx, id, None, ItemState::Ready, Who::Code, &format!("created to resolve the conflict of item {seq}"), &now).await?;
    tx.commit().await?;
    Ok(Some(id))
}

/// A join intent (review P7-02).
#[derive(Debug, Clone, PartialEq, Eq, sqlx::FromRow)]
pub struct JoinIntent {
    pub run_id: i64,
    pub item_id: i64,
    pub old_sha: String,
    pub new_sha: String,
    pub tree: String,
}

/// Record the commit a join is about to put under the run's integration
/// ref, before the ref moves (one intent per run; a newer one replaces an
/// abandoned one).
pub async fn put_join_intent(pool: &SqlitePool, run_id: i64, item_id: i64, old: &str, new: &str, tree: &str) -> Result<()> {
    sqlx::query("INSERT OR REPLACE INTO join_intents (run_id, item_id, old_sha, new_sha, tree, created_at) VALUES (?1, ?2, ?3, ?4, ?5, ?6)")
        .bind(run_id)
        .bind(item_id)
        .bind(old)
        .bind(new)
        .bind(tree)
        .bind(crate::timestamp::now())
        .execute(pool)
        .await?;
    Ok(())
}

pub async fn join_intent(pool: &SqlitePool, run_id: i64) -> Result<Option<JoinIntent>> {
    Ok(sqlx::query_as("SELECT run_id, item_id, old_sha, new_sha, tree FROM join_intents WHERE run_id = ?1").bind(run_id).fetch_optional(pool).await?)
}

/// Abandon the intent for commit `new` (the ref did not move to it, or was
/// moved back).
pub async fn abandon_join_intent(pool: &SqlitePool, run_id: i64, new: &str) -> Result<()> {
    sqlx::query("DELETE FROM join_intents WHERE run_id = ?1 AND new_sha = ?2").bind(run_id).bind(new).execute(pool).await?;
    Ok(())
}

/// Store the push intent (review P10-01): only while the run is in
/// publishing, `sha` is its integration commit, the stored test result and
/// secrets result are about `sha` (tests passed or not run, secrets clean),
/// and no other intent is outstanding. False: the run changed (a cancel, a
/// rejoin, another tick) and nothing may be pushed.
pub async fn claim_push_intent(pool: &SqlitePool, run_id: i64, sha: &str, target: &str) -> Result<bool> {
    Ok(sqlx::query(
        "UPDATE runs SET push_intent = ?2, push_target = ?3, updated_at = ?4
          WHERE id = ?1 AND stage = 'publishing' AND machine = 'run_states' AND integration_sha = ?2
            AND tested_sha = ?2 AND tests_status IN ('passed', 'not_run') AND secrets_sha = ?2 AND secrets_status = 'clean'
            AND push_intent IS NULL",
    )
    .bind(run_id)
    .bind(sha)
    .bind(target)
    .bind(crate::timestamp::now())
    .execute(pool)
    .await?
    .rows_affected()
        == 1)
}

/// A rejoin intent (ADR-049 P10, ruling Q11).
#[derive(Debug, Clone, PartialEq, Eq, sqlx::FromRow)]
pub struct RejoinIntent {
    pub run_id: i64,
    pub old_integration: String,
    pub new_integration: String,
    pub new_base: String,
    /// `[[item id, new join commit], …]`.
    pub joins_json: String,
}

/// Record the rejoin a run is about to make, before the integration ref
/// moves.
pub async fn put_rejoin_intent(pool: &SqlitePool, r: &RejoinIntent) -> Result<()> {
    sqlx::query(
        "INSERT OR REPLACE INTO rejoin_intents (run_id, old_integration, new_integration, new_base, joins_json, created_at) VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
    )
    .bind(r.run_id)
    .bind(&r.old_integration)
    .bind(&r.new_integration)
    .bind(&r.new_base)
    .bind(&r.joins_json)
    .bind(crate::timestamp::now())
    .execute(pool)
    .await?;
    Ok(())
}

pub async fn rejoin_intent(pool: &SqlitePool, run_id: i64) -> Result<Option<RejoinIntent>> {
    Ok(sqlx::query_as("SELECT run_id, old_integration, new_integration, new_base, joins_json FROM rejoin_intents WHERE run_id = ?1")
        .bind(run_id)
        .fetch_optional(pool)
        .await?)
}

/// Record a rejoin onto a moved default branch (ruling Q11), in one
/// transaction: the run moves publishing → building (`default_branch_moved`,
/// code) with its base and integration commit replaced and `rejoins` raised,
/// only while its integration commit is still the intent's old one; each
/// item's join commit becomes its replayed one; the intent is finished.
pub async fn record_rejoin(pool: &SqlitePool, r: &RejoinIntent, reason: &str) -> Result<bool> {
    use crate::work::run_state::{run_transition, RunEvent, RunState};
    let to = run_transition(RunState::Publishing, &RunEvent::DefaultBranchMoved, Who::Code)?;
    let now = crate::timestamp::now();
    let mut tx = pool.begin_with("BEGIN IMMEDIATE").await?;
    let moved = sqlx::query(
        "UPDATE runs SET stage = ?2, base_sha = ?3, integration_sha = ?4, rejoins = rejoins + 1, push_intent = NULL, updated_at = ?6
          WHERE id = ?1 AND stage = 'publishing' AND integration_sha = ?5",
    )
    .bind(r.run_id)
    .bind(to.as_str())
    .bind(&r.new_base)
    .bind(&r.new_integration)
    .bind(&r.old_integration)
    .bind(&now)
    .execute(&mut *tx)
    .await?
    .rows_affected()
        == 1;
    if !moved {
        tx.rollback().await?;
        return Ok(false);
    }
    super::runs::log(&mut tx, r.run_id, Some(RunState::Publishing), to, reason, &now).await?;
    let joins: Vec<(i64, String)> = serde_json::from_str(&r.joins_json)?;
    for (item, sha) in joins {
        sqlx::query("UPDATE items SET join_sha = ?2, updated_at = ?3 WHERE id = ?1 AND run_id = ?4").bind(item).bind(sha).bind(&now).bind(r.run_id).execute(&mut *tx).await?;
    }
    sqlx::query("DELETE FROM rejoin_intents WHERE run_id = ?1").bind(r.run_id).execute(&mut *tx).await?;
    tx.commit().await?;
    Ok(true)
}

/// The clean-up state of a finished run (review P7-03).
pub async fn cleanup_state(pool: &SqlitePool, run_id: i64) -> Result<(Option<String>, i64)> {
    Ok(sqlx::query_as("SELECT cleanup_state, cleanup_passes FROM runs WHERE id = ?1").bind(run_id).fetch_one(pool).await?)
}

/// Record a clean-up pass: `state` set (`done`, `incomplete`) or the pass
/// count raised when the pass found something (`found`).
pub async fn cleanup_progress(pool: &SqlitePool, run_id: i64, found: bool, state: Option<&str>) -> Result<()> {
    sqlx::query("UPDATE runs SET cleanup_passes = cleanup_passes + ?2, cleanup_state = COALESCE(?3, cleanup_state) WHERE id = ?1")
        .bind(run_id)
        .bind(found as i64)
        .bind(state)
        .execute(pool)
        .await?;
    Ok(())
}

/// When the run entered its current state (its latest transition to it).
pub async fn terminal_since(pool: &SqlitePool, run_id: i64) -> Result<Option<String>> {
    Ok(sqlx::query_scalar("SELECT MAX(t.at) FROM run_transitions t JOIN runs r ON r.id = t.run_id WHERE t.run_id = ?1 AND t.to_stage = r.stage")
        .bind(run_id)
        .fetch_one(pool)
        .await?)
}

pub async fn cleanup_candidates(pool: &SqlitePool) -> Result<Vec<i64>> {
    Ok(sqlx::query_scalar(&format!(
        "SELECT id FROM runs WHERE stage IN {}
            AND (EXISTS (SELECT 1 FROM items it WHERE it.run_id = runs.id AND it.clone_path IS NOT NULL)
                 OR (runs.machine = 'run_states' AND runs.cleanup_state IS NULL)
                 OR EXISTS (SELECT 1 FROM run_messages m WHERE m.run_id = runs.id AND m.wa_state IS NULL))",
        OldStage::terminal_sql()
    ))
    .fetch_all(pool)
    .await?)
}

// ── one-item runs of the old stages (removed by P11) ────────────────────

/// What of a run the old stages drive decides its one item.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OldProgress {
    pub stage: OldStage,
    /// The stage a failed or blocked run stopped in.
    pub failed_stage: Option<OldStage>,
    /// The stage a held run was held in.
    pub hold_stage: Option<OldStage>,
    /// A task of the run runs (`current_task_id`).
    pub has_task: bool,
    /// Nucleus imported the run's commit (`head_sha`).
    pub has_head: bool,
}

/// The state of the one item of a run that the old stages drive (plan
/// §2.4): eval and refinement (and queued) → waiting; implementation with a
/// task → building, without → ready; pr, in_review, merged, not_merged →
/// joined; failed or blocked → by the stage it stopped in (no task runs for
/// a stopped run); held → by the stage it was held in (a hold comes before
/// an agent starts); closed, cancelled, stale → joined when a commit was
/// imported, else cancelled. Total over the old stages: a new stage does
/// not compile until it is mapped here.
pub fn item_state_for_old_stage(p: OldProgress) -> ItemState {
    fn by(stage: OldStage, p: &OldProgress, depth: u8) -> ItemState {
        let stopped = |s: Option<OldStage>| match s {
            Some(s) if depth < 2 => by(s, &OldProgress { has_task: false, ..*p }, depth + 1),
            _ => ItemState::Waiting,
        };
        match stage {
            OldStage::Queued | OldStage::Eval | OldStage::Refinement => ItemState::Waiting,
            OldStage::Implementation if p.has_task => ItemState::Building,
            OldStage::Implementation => ItemState::Ready,
            OldStage::Pr | OldStage::InReview | OldStage::Merged | OldStage::NotMerged => ItemState::Joined,
            OldStage::Failed | OldStage::Blocked => stopped(p.failed_stage),
            OldStage::Held => stopped(p.hold_stage),
            OldStage::Closed | OldStage::Cancelled | OldStage::Stale if p.has_head => ItemState::Joined,
            OldStage::Closed | OldStage::Cancelled | OldStage::Stale => ItemState::Cancelled,
        }
    }
    by(p.stage, &p, 0)
}

/// The run columns the one item is derived from.
struct OldRun {
    stage: OldStage,
    failed_stage: Option<OldStage>,
    hold_stage: Option<OldStage>,
    current_task_id: Option<String>,
    classification: Option<String>,
    approved_plan: Option<String>,
    approved_version: Option<i64>,
    tests_status: Option<String>,
    base_sha: Option<String>,
    title: String,
}

async fn old_run(tx: &mut Tx<'_>, run_id: i64) -> Result<OldRun> {
    let r = sqlx::query(
        "SELECT stage, failed_stage, hold_stage, current_task_id, classification, approved_plan, approved_version,
                tests_status, base_sha, title FROM runs WHERE id = ?1",
    )
    .bind(run_id)
    .fetch_optional(&mut **tx)
    .await?
    .with_context(|| format!("no run #{run_id}"))?;
    let stage_of = |col: &str| -> Result<Option<OldStage>> {
        Ok(r.try_get::<Option<String>, _>(col)?.as_deref().and_then(OldStage::parse))
    };
    Ok(OldRun {
        stage: stage_of("stage")?.with_context(|| format!("run #{run_id} has an unknown stage"))?,
        failed_stage: stage_of("failed_stage")?,
        hold_stage: stage_of("hold_stage")?,
        current_task_id: r.try_get("current_task_id")?,
        classification: r.try_get("classification")?,
        approved_plan: r.try_get("approved_plan")?,
        approved_version: r.try_get("approved_version")?,
        tests_status: r.try_get("tests_status")?,
        base_sha: r.try_get("base_sha")?,
        title: r.try_get("title")?,
    })
}

/// The item fields derived from the run (plan §2.4).
struct Derived {
    state: ItemState,
    level: &'static str,
    goal: String,
    current_task_id: Option<String>,
    join_sha: Option<String>,
}

fn derive(r: &OldRun, head_sha: Option<&str>) -> Derived {
    let state = item_state_for_old_stage(OldProgress {
        stage: r.stage,
        failed_stage: r.failed_stage,
        hold_stage: r.hold_stage,
        has_task: r.current_task_id.is_some(),
        has_head: head_sha.is_some(),
    });
    Derived {
        state,
        level: if r.classification.as_deref() == Some("simple") { "simple" } else { "hard" },
        goal: r.approved_plan.clone().unwrap_or_default(),
        current_task_id: if r.stage == OldStage::Implementation { r.current_task_id.clone() } else { None },
        join_sha: if state == ItemState::Joined { head_sha.map(str::to_string) } else { None },
    }
}

/// Insert the one item of run `run_id` (seq 1, key `item-1`, kind `plan`)
/// derived from the run, with its clone path and imported commit, and set
/// the run's result mode (`draft_pr`, what the issue pipeline publishes) and
/// integration ref (`refs/nucleus/item-<n>`, the ref the mirror already
/// holds). Used by migration 17 and by the bridge for a new run.
pub(super) async fn insert_first_item(tx: &mut Tx<'_>, run_id: i64, clone_path: Option<&str>, head_sha: Option<&str>, reason: &str) -> Result<i64> {
    let r = old_run(tx, run_id).await?;
    let d = derive(&r, head_sha);
    let now = crate::timestamp::now();
    let id = sqlx::query(
        "INSERT INTO items (run_id, seq, key, kind, title, goal, level, state, plan_version, clone_path, base_sha,
                            commit_ref, head_sha, build_status, join_sha, current_task_id, created_at, updated_at)
         VALUES (?1, 1, 'item-1', 'plan', ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?14)",
    )
    .bind(run_id)
    .bind(&r.title)
    .bind(&d.goal)
    .bind(d.level)
    .bind(d.state.as_str())
    .bind(r.approved_version)
    .bind(clone_path)
    .bind(&r.base_sha)
    .bind(format!("refs/nucleus/item-{run_id}"))
    .bind(head_sha)
    .bind(&r.tests_status)
    .bind(&d.join_sha)
    .bind(&d.current_task_id)
    .bind(&now)
    .execute(&mut **tx)
    .await?
    .last_insert_rowid();
    log_item(tx, id, None, d.state, Who::Code, reason, &now).await?;
    sqlx::query(
        "UPDATE runs SET result_mode = 'draft_pr', result_applied = 'draft_pr', integration_ref = ?2,
                         integration_sha = ?3, tested_sha = CASE WHEN tests_status IS NOT NULL THEN ?3 END
          WHERE id = ?1",
    )
    .bind(run_id)
    .bind(format!("refs/nucleus/item-{run_id}"))
    .bind(head_sha)
    .execute(&mut **tx)
    .await?;
    Ok(id)
}

/// The run columns that the old stages write and that live on the item:
/// `worktree` is `items.clone_path`, `head_sha` is `items.head_sha`.
pub(super) const OLD_ITEM_COLUMNS: &[(&str, &str)] = &[("worktree", "clone_path"), ("head_sha", "head_sha")];

/// Item columns to write, under their item names.
pub(super) type ItemSet = Vec<(&'static str, Val)>;

/// Split a run `set` list into the run's own columns and the ones that live
/// on its item ([`OLD_ITEM_COLUMNS`]), the latter under their item names.
pub(super) fn split_item_set(set: Vec<(&str, Val)>) -> (Vec<(&str, Val)>, ItemSet) {
    let mut run = Vec::new();
    let mut item = Vec::new();
    for (col, v) in set {
        match OLD_ITEM_COLUMNS.iter().find(|(old, _)| *old == col) {
            Some((_, new)) => item.push((*new, v)),
            None => run.push((col, v)),
        }
    }
    (run, item)
}

/// THE BRIDGE between the old issue-pipeline stages and the run data model.
/// Package P11 deletes this function, together with every call of it (a test
/// lists them: `the_bridge_has_exactly_the_listed_callers`).
///
/// Called inside every transaction in which the old path writes a run
/// (created, stage changed, columns set, a refinement turn recorded, a task
/// recorded), after the run's own write: it creates the run's one item when
/// it has none, writes `item_set` (`clone_path`, `head_sha`) to it, derives
/// the item's state and fields from the run ([`item_state_for_old_stage`],
/// plan §2.4), logs a state change in `item_transitions` (reason
/// `one-item run: stage <stage>`, who `code`), sets the run's
/// `integration_sha` and `tested_sha` from the item's commit, and names the
/// item and the role on the run's tasks. Refused for a run with more than
/// one item: it exists only for one-item runs driven by the old path. An
/// error rolls back the caller's transaction with it.
pub(super) async fn follow_old_stage_for_one_item_run(tx: &mut Tx<'_>, run_id: i64, item_set: &[(&'static str, Val)], reason: &str) -> Result<()> {
    let machine: String = sqlx::query_scalar("SELECT machine FROM runs WHERE id = ?1").bind(run_id).fetch_one(&mut **tx).await?;
    if machine != super::MACHINE_ISSUE_STAGES {
        bail!("run #{run_id} is driven by the run states; only a run of the old stages follows them");
    }
    let ids: Vec<i64> = sqlx::query_scalar("SELECT id FROM items WHERE run_id = ?1 ORDER BY seq").bind(run_id).fetch_all(&mut **tx).await?;
    let id = match ids.as_slice() {
        [] => insert_first_item(tx, run_id, None, None, reason).await?,
        [one] => *one,
        many => bail!("run #{run_id} has {} items; only a one-item run follows the old stages", many.len()),
    };
    for (col, v) in item_set {
        let sql = format!("UPDATE items SET {col} = ?2 WHERE id = ?1");
        let q = sqlx::query(&sql).bind(id);
        let q = match v {
            Val::Text(t) => q.bind(t.clone()),
            Val::Int(n) => q.bind(*n),
        };
        q.execute(&mut **tx).await?;
    }
    let (state_before, head): (String, Option<String>) =
        sqlx::query_as("SELECT state, head_sha FROM items WHERE id = ?1").bind(id).fetch_one(&mut **tx).await?;
    let r = old_run(tx, run_id).await?;
    let d = derive(&r, head.as_deref());
    let now = crate::timestamp::now();
    sqlx::query(
        "UPDATE items SET state = ?2, level = ?3, goal = ?4, plan_version = ?5, base_sha = ?6, build_status = ?7,
                          current_task_id = ?8, join_sha = ?9, updated_at = ?10 WHERE id = ?1",
    )
    .bind(id)
    .bind(d.state.as_str())
    .bind(d.level)
    .bind(&d.goal)
    .bind(r.approved_version)
    .bind(&r.base_sha)
    .bind(&r.tests_status)
    .bind(&d.current_task_id)
    .bind(&d.join_sha)
    .bind(&now)
    .execute(&mut **tx)
    .await?;
    let before = ItemState::parse(&state_before);
    if before != Some(d.state) {
        log_item(tx, id, before, d.state, Who::Code, &format!("one-item run: stage {}", r.stage.as_str()), &now).await?;
    }
    sqlx::query("UPDATE runs SET integration_sha = ?2, tested_sha = CASE WHEN tests_status IS NOT NULL THEN ?2 END WHERE id = ?1")
        .bind(run_id)
        .bind(&head)
        .execute(&mut **tx)
        .await?;
    sqlx::query(
        "UPDATE run_tasks SET item_id = ?2, role = CASE stage WHEN 'implementation' THEN 'builder' ELSE 'lead' END
          WHERE run_id = ?1 AND item_id IS NULL",
    )
    .bind(run_id)
    .bind(id)
    .execute(&mut **tx)
    .await?;
    Ok(())
}

#[cfg(test)]
pub(crate) mod tests;
