//! `memory/intake.db` (ADR-049 C11, ruling D11.3): every arrival and its
//! assignment. This module is its one writer; every write is one
//! `BEGIN IMMEDIATE` transaction with the old state in its `WHERE`.
//!
//! An arrival is deduplicated by `(source, external_id)`, as the event
//! store does: a second report of the same thing is the same arrival. It
//! is assigned at most once (`new → assigned`, compare-and-set) and started
//! at most once (`assigned → started`, compare-and-set); the start itself
//! is idempotent through the arrival's own reference in the run's event or
//! the task's link (`super::start`), so a crash between the two writes
//! starts nothing twice.

use anyhow::{Context, Result};
use serde::Serialize;
use sqlx::SqlitePool;
use std::path::Path;

pub const INTAKE_DB_PATH: &str = "memory/intake.db";

const SCHEMA_V1: &str = "CREATE TABLE arrivals (
    id           INTEGER PRIMARY KEY AUTOINCREMENT,
    source       TEXT NOT NULL,
    external_id  TEXT NOT NULL,
    origin       TEXT NOT NULL CHECK (origin IN ('issue', 'alert', 'scheduled', 'work_start', 'words')),
    words        TEXT,
    event_id     INTEGER,
    repo         TEXT,
    service      TEXT,
    agent        TEXT,
    received_at  TEXT NOT NULL,
    state        TEXT NOT NULL CHECK (state IN ('new', 'assigned', 'started', 'unassigned', 'unclear')),
    note         TEXT,
    UNIQUE (source, external_id)
);
CREATE INDEX idx_arrivals_state ON arrivals(state, id);
CREATE TABLE assignments (
    arrival_id   INTEGER PRIMARY KEY REFERENCES arrivals(id),
    kind         TEXT NOT NULL CHECK (kind IN ('reply', 'task', 'run')),
    profile      TEXT NOT NULL,
    level        TEXT NOT NULL CHECK (level IN ('lead', 'hard', 'simple')),
    repo         TEXT,
    decided_by   TEXT NOT NULL,
    reading_json TEXT,
    assigned_at  TEXT NOT NULL,
    started_ref  TEXT,
    started_at   TEXT
);";

/// Migration 2 (ADR-049 C11 fix round): the final state `failed` with the
/// failed starts counted (review C11-04); `may_start`, whether the emitter
/// of an alert may make it start work (review C11-02); one start per
/// arrival and one arrival per started task or run, by a unique index
/// (review C11-01). The tables are rebuilt for the new state list; child
/// first, so the foreign key holds throughout.
const SCHEMA_V2: &str = "ALTER TABLE assignments RENAME TO assignments_v1;
ALTER TABLE arrivals RENAME TO arrivals_v1;
CREATE TABLE arrivals (
    id           INTEGER PRIMARY KEY AUTOINCREMENT,
    source       TEXT NOT NULL,
    external_id  TEXT NOT NULL,
    origin       TEXT NOT NULL CHECK (origin IN ('issue', 'alert', 'scheduled', 'work_start', 'words')),
    words        TEXT,
    event_id     INTEGER,
    repo         TEXT,
    service      TEXT,
    agent        TEXT,
    received_at  TEXT NOT NULL,
    state        TEXT NOT NULL CHECK (state IN ('new', 'assigned', 'started', 'unassigned', 'unclear', 'failed')),
    note         TEXT,
    may_start    INTEGER NOT NULL DEFAULT 0,
    failures     INTEGER NOT NULL DEFAULT 0,
    UNIQUE (source, external_id)
);
INSERT INTO arrivals (id, source, external_id, origin, words, event_id, repo, service, agent, received_at, state, note, may_start)
  SELECT id, source, external_id, origin, words, event_id, repo, service, agent, received_at, state, note,
         CASE WHEN origin = 'alert' THEN 0 ELSE 1 END FROM arrivals_v1;
CREATE TABLE assignments (
    arrival_id   INTEGER PRIMARY KEY REFERENCES arrivals(id),
    kind         TEXT NOT NULL CHECK (kind IN ('reply', 'task', 'run')),
    profile      TEXT NOT NULL,
    level        TEXT NOT NULL CHECK (level IN ('lead', 'hard', 'simple')),
    repo         TEXT,
    decided_by   TEXT NOT NULL,
    reading_json TEXT,
    assigned_at  TEXT NOT NULL,
    started_ref  TEXT,
    started_at   TEXT
);
INSERT INTO assignments SELECT * FROM assignments_v1;
DROP TABLE assignments_v1;
DROP TABLE arrivals_v1;
CREATE INDEX idx_arrivals_state ON arrivals(state, id);
CREATE UNIQUE INDEX idx_assignments_started ON assignments(started_ref) WHERE started_ref IS NOT NULL;";

/// Migration 3 (ADR-049 C12): an arrival whose reading waits for the
/// operator's confirmation (his voice note or a forwarded message) is not
/// started until he confirms.
const SCHEMA_V3: &str = "ALTER TABLE arrivals ADD COLUMN confirm INTEGER NOT NULL DEFAULT 0;";

pub const MIGRATIONS: &[crate::migrate::Migration] = &[
    crate::migrate::Migration { version: 1, name: "arrivals and assignments", step: crate::migrate::Step::Sql(SCHEMA_V1) },
    crate::migrate::Migration { version: 2, name: "failed arrivals, alert emitters, one start per arrival", step: crate::migrate::Step::Sql(SCHEMA_V2) },
    crate::migrate::Migration { version: 3, name: "arrivals that wait for a confirmation", step: crate::migrate::Step::Sql(SCHEMA_V3) },
];

/// This database and its migrations.
pub const SCHEMA: crate::migrate::Schema = crate::migrate::Schema { db: INTAKE_DB_PATH, migrations: MIGRATIONS };

/// Open (creating and migrating) intake.db, through the one database
/// opening module.
pub async fn open(workspace_root: &Path) -> Result<SqlitePool> {
    let pool = crate::db::open(&workspace_root.join(INTAKE_DB_PATH)).await?;
    crate::migrate::migrate(&pool, &SCHEMA).await.context("migrating intake.db")?;
    Ok(pool)
}

/// Where an arrival came from (a closed list).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub enum Origin {
    /// A labelled GitHub issue (`admit_one`).
    Issue,
    /// A script's event of kind `alert` naming a service.
    Alert,
    /// A scheduled job naming an agent (package C12, D12.3).
    Scheduled,
    /// `nucleus work start`.
    WorkStart,
    /// The operator's own free words.
    Words,
}

impl Origin {
    pub fn as_str(self) -> &'static str {
        match self {
            Origin::Issue => "issue",
            Origin::Alert => "alert",
            Origin::Scheduled => "scheduled",
            Origin::WorkStart => "work_start",
            Origin::Words => "words",
        }
    }
    pub fn parse(s: &str) -> Option<Origin> {
        [Origin::Issue, Origin::Alert, Origin::Scheduled, Origin::WorkStart, Origin::Words].into_iter().find(|o| o.as_str() == s)
    }
}

/// A new arrival. `words` only for [`Origin::Words`] (the operator's own
/// text); outside text never is stored here, only the fields a rule names.
#[derive(Debug, Clone)]
pub struct NewArrival<'a> {
    pub source: &'a str,
    pub external_id: &'a str,
    pub origin: Origin,
    pub words: Option<&'a str>,
    pub event_id: Option<i64>,
    pub repo: Option<&'a str>,
    pub service: Option<&'a str>,
    pub agent: Option<&'a str>,
    /// See [`Arrival::may_start`].
    pub may_start: bool,
    /// See [`Arrival::confirm`].
    pub confirm: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, sqlx::FromRow)]
pub struct Arrival {
    pub id: i64,
    pub source: String,
    pub external_id: String,
    pub origin: String,
    pub words: Option<String>,
    pub event_id: Option<i64>,
    pub repo: Option<String>,
    pub service: Option<String>,
    pub agent: Option<String>,
    pub received_at: String,
    pub state: String,
    pub note: Option<String>,
    /// An alert's emitter may make it start work (review C11-02); true for
    /// every other origin.
    pub may_start: bool,
    /// Failed starts so far (review C11-04).
    pub failures: i64,
    /// The reading waits for the operator's confirmation (ADR-049 C12).
    pub confirm: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, sqlx::FromRow)]
pub struct AssignmentRow {
    pub arrival_id: i64,
    pub kind: String,
    pub profile: String,
    pub level: String,
    pub repo: Option<String>,
    pub decided_by: String,
    pub reading_json: Option<String>,
    pub assigned_at: String,
    pub started_ref: Option<String>,
    pub started_at: Option<String>,
}

const ARRIVAL_COLUMNS: &str = "id, source, external_id, origin, words, event_id, repo, service, agent, received_at, state, note, may_start, failures, confirm";

/// Record an arrival; `(id, true)` when it is new, `(id, false)` when the
/// same `(source, external_id)` arrived before (nothing changes).
pub async fn arrive(pool: &SqlitePool, a: &NewArrival<'_>) -> Result<(i64, bool)> {
    let mut tx = pool.begin_with("BEGIN IMMEDIATE").await?;
    let res = sqlx::query(
        "INSERT OR IGNORE INTO arrivals (source, external_id, origin, words, event_id, repo, service, agent, received_at, state, may_start, confirm)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, 'new', ?10, ?11)",
    )
    .bind(a.source)
    .bind(a.external_id)
    .bind(a.origin.as_str())
    .bind(a.words)
    .bind(a.event_id)
    .bind(a.repo)
    .bind(a.service)
    .bind(a.agent)
    .bind(crate::timestamp::now())
    .bind(a.may_start)
    .bind(a.confirm)
    .execute(&mut *tx)
    .await?;
    let inserted = res.rows_affected() == 1;
    let id: i64 = sqlx::query_scalar("SELECT id FROM arrivals WHERE source = ?1 AND external_id = ?2")
        .bind(a.source)
        .bind(a.external_id)
        .fetch_one(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok((id, inserted))
}

/// The arrival `(source, external_id)`, if it exists.
pub async fn arrival_by_ref(pool: &SqlitePool, source: &str, external_id: &str) -> Result<Option<Arrival>> {
    Ok(sqlx::query_as(&format!("SELECT {ARRIVAL_COLUMNS} FROM arrivals WHERE source = ?1 AND external_id = ?2 AND note IS NOT ?3"))
        .bind(source)
        .bind(external_id)
        .bind(crate::swarm::changes::TRANSFER_PENDING)
        .fetch_optional(pool)
        .await?)
}

pub async fn arrival(pool: &SqlitePool, id: i64) -> Result<Arrival> {
    sqlx::query_as(&format!("SELECT {ARRIVAL_COLUMNS} FROM arrivals WHERE id = ?1 AND note IS NOT ?2"))
        .bind(id)
        .bind(crate::swarm::changes::TRANSFER_PENDING)
        .fetch_optional(pool)
        .await?
        .with_context(|| format!("no arrival #{id}"))
}

/// Arrivals waiting for a rule or a reading, oldest first.
pub async fn new_arrivals(pool: &SqlitePool) -> Result<Vec<Arrival>> {
    Ok(sqlx::query_as(&format!("SELECT {ARRIVAL_COLUMNS} FROM arrivals WHERE state = 'new' ORDER BY id")).fetch_all(pool).await?)
}

/// Assigned arrivals whose work is not recorded as started (a crash
/// between the two), oldest first.
pub async fn assigned_unstarted(pool: &SqlitePool) -> Result<Vec<(Arrival, AssignmentRow)>> {
    let arrivals: Vec<Arrival> =
        sqlx::query_as(&format!("SELECT {ARRIVAL_COLUMNS} FROM arrivals WHERE state = 'assigned' AND confirm = 0 ORDER BY id")).fetch_all(pool).await?;
    let mut out = Vec::new();
    for a in arrivals {
        if let Some(s) = assignment(pool, a.id).await? {
            out.push((a, s));
        }
    }
    Ok(out)
}

pub async fn assignment(pool: &SqlitePool, arrival_id: i64) -> Result<Option<AssignmentRow>> {
    Ok(sqlx::query_as("SELECT * FROM assignments WHERE arrival_id = ?1").bind(arrival_id).fetch_optional(pool).await?)
}

/// What an arrival is assigned to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Assignment {
    pub kind: super::Kind,
    pub profile: String,
    pub level: String,
    pub repo: Option<String>,
}

/// Assign arrival `id` (`new → assigned`), in one transaction with its
/// assignment row; false when it was assigned or settled before.
pub async fn assign(pool: &SqlitePool, id: i64, a: &Assignment, decided_by: &str, reading_json: Option<&str>) -> Result<bool> {
    let now = crate::timestamp::now();
    let mut tx = pool.begin_with("BEGIN IMMEDIATE").await?;
    let moved = sqlx::query("UPDATE arrivals SET state = 'assigned' WHERE id = ?1 AND state = 'new'")
        .bind(id)
        .execute(&mut *tx)
        .await?
        .rows_affected()
        == 1;
    if !moved {
        tx.rollback().await?;
        return Ok(false);
    }
    sqlx::query(
        "INSERT INTO assignments (arrival_id, kind, profile, level, repo, decided_by, reading_json, assigned_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
    )
    .bind(id)
    .bind(a.kind.as_str())
    .bind(&a.profile)
    .bind(&a.level)
    .bind(&a.repo)
    .bind(decided_by)
    .bind(reading_json)
    .bind(&now)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(true)
}

/// Settle arrival `id` without work (`new → unassigned | unclear`) with a
/// code-owned note.
pub async fn settle(pool: &SqlitePool, id: i64, state: &str, note: &str) -> Result<bool> {
    anyhow::ensure!(matches!(state, "unassigned" | "unclear"), "not a settled state: {state}");
    let mut tx = pool.begin_with("BEGIN IMMEDIATE").await?;
    let moved = sqlx::query("UPDATE arrivals SET state = ?2, note = ?3 WHERE id = ?1 AND state = 'new'")
        .bind(id)
        .bind(state)
        .bind(note)
        .execute(&mut *tx)
        .await?
        .rows_affected()
        == 1;
    tx.commit().await?;
    Ok(moved)
}

/// The operator confirmed arrival `id` (ADR-049 C12): its assigned work may
/// start. False when it does not wait for a confirmation.
pub async fn confirm_arrival(pool: &SqlitePool, id: i64) -> Result<bool> {
    Ok(sqlx::query("UPDATE arrivals SET confirm = 0 WHERE id = ?1 AND state = 'assigned' AND confirm = 1").bind(id).execute(pool).await?.rows_affected() == 1)
}

/// Settle a new arrival without reading it (review C12-01: a forwarded
/// message): `new → unassigned` with `note`.
pub async fn settle_unread(pool: &SqlitePool, id: i64, note: &str) -> Result<bool> {
    Ok(sqlx::query("UPDATE arrivals SET state = 'unassigned', note = ?2 WHERE id = ?1 AND state = 'new'")
        .bind(id)
        .bind(note)
        .execute(pool)
        .await?
        .rows_affected()
        == 1)
}

/// The operator declined arrival `id`, or its question expired: nothing
/// starts.
pub async fn decline_arrival(pool: &SqlitePool, id: i64, note: &str) -> Result<bool> {
    Ok(sqlx::query("UPDATE arrivals SET state = 'unassigned', note = ?2 WHERE id = ?1 AND state = 'assigned' AND confirm = 1")
        .bind(id)
        .bind(note)
        .execute(pool)
        .await?
        .rows_affected()
        == 1)
}

/// Count a failed start of arrival `id` (review C11-04); at `limit` failures
/// it goes to the final state `failed` with `note`. Returns whether it
/// failed for good.
pub async fn start_failed(pool: &SqlitePool, id: i64, limit: i64, note: &str) -> Result<bool> {
    let mut tx = pool.begin_with("BEGIN IMMEDIATE").await?;
    sqlx::query("UPDATE arrivals SET failures = failures + 1 WHERE id = ?1 AND state = 'assigned'").bind(id).execute(&mut *tx).await?;
    let gave_up = sqlx::query("UPDATE arrivals SET state = 'failed', note = ?2 WHERE id = ?1 AND state = 'assigned' AND failures >= ?3")
        .bind(id)
        .bind(note)
        .bind(limit)
        .execute(&mut *tx)
        .await?
        .rows_affected()
        == 1;
    tx.commit().await?;
    Ok(gave_up)
}

/// Arrivals that failed for good, oldest first (the needs-you lines).
pub async fn failed_arrivals(pool: &SqlitePool) -> Result<Vec<Arrival>> {
    Ok(sqlx::query_as(&format!("SELECT {ARRIVAL_COLUMNS} FROM arrivals WHERE state = 'failed' AND note IS NOT ?1 ORDER BY id")).bind(crate::swarm::changes::TRANSFER_PENDING).fetch_all(pool).await?)
}

/// Settle the operator's words left `new` before `before` (review C11-05):
/// the call that brought them has ended; nothing interprets them later.
pub async fn settle_stale_words(pool: &SqlitePool, before: &str, note: &str) -> Result<u64> {
    Ok(sqlx::query("UPDATE arrivals SET state = 'unclear', note = ?2 WHERE origin = 'words' AND state = 'new' AND received_at < ?1")
        .bind(before)
        .bind(note)
        .execute(pool)
        .await?
        .rows_affected())
}

/// Record the started work of arrival `id` (`assigned → started`): a run
/// (`run:<n>`) or a task (`task:<id>`).
pub async fn started(pool: &SqlitePool, id: i64, started_ref: &str) -> Result<bool> {
    let now = crate::timestamp::now();
    let mut tx = pool.begin_with("BEGIN IMMEDIATE").await?;
    let moved = sqlx::query("UPDATE arrivals SET state = 'started' WHERE id = ?1 AND state = 'assigned'")
        .bind(id)
        .execute(&mut *tx)
        .await?
        .rows_affected()
        == 1;
    if moved {
        sqlx::query("UPDATE assignments SET started_ref = ?2, started_at = ?3 WHERE arrival_id = ?1")
            .bind(id)
            .bind(started_ref)
            .bind(&now)
            .execute(&mut *tx)
            .await?;
    }
    tx.commit().await?;
    Ok(moved)
}

/// The latest arrivals, newest first (`nucleus intake show`).
pub async fn recent(pool: &SqlitePool, limit: i64) -> Result<Vec<(Arrival, Option<AssignmentRow>)>> {
    let arrivals: Vec<Arrival> = sqlx::query_as(&format!("SELECT {ARRIVAL_COLUMNS} FROM arrivals WHERE note IS NOT ?2 ORDER BY id DESC LIMIT ?1"))
        .bind(limit)
        .bind(crate::swarm::changes::TRANSFER_PENDING)
        .fetch_all(pool)
        .await?;
    let mut out = Vec::new();
    for a in arrivals {
        let s = assignment(pool, a.id).await?;
        out.push((a, s));
    }
    Ok(out)
}

/// ADR-049 S11: a decision of the agent or the operator about an arrival or
/// its assignment of a returning node, applied exactly (the store's CHECK
/// constraints and unique keys apply). Only decisions: both tables are
/// decided by the agent.
pub async fn apply_change(
    workspace_root: &Path,
    rec: &crate::swarm::changes::ChangeRecord,
    rule: crate::swarm::rules::Rule,
) -> std::result::Result<crate::swarm::changes::Applied, String> {
    if rule != crate::swarm::rules::Rule::Exact || !matches!(rec.table.as_str(), "arrivals" | "assignments") {
        return Err(format!("intake.db:{} takes decisions only", rec.table));
    }
    let pool = open(workspace_root).await.map_err(|e| format!("{e:#}"))?;
    let r = crate::swarm::changes::apply_with(&pool, rec, rule, &|_| Ok(())).await;
    pool.close().await;
    r
}
