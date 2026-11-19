//! Migration 25 (ADR-049 package P11): every run of the issue pipeline's
//! old stages moves onto the run states, and `runs.machine` is dropped, so
//! one representation of a run's progress remains.
//!
//! One `BEGIN IMMEDIATE` transaction. A second run after a crash before the
//! version row finds no `machine` column and does nothing.
//!
//! Per run (`machine = 'issue_stages'`), by the stage it is in, or for a
//! failed, blocked or held run the stage it stopped or was held in:
//!
//! | old stage | run state | its one item |
//! |---|---|---|
//! | queued | queued | removed (no item exists before a plan is approved) |
//! | eval | planning; the eval task is cancelled | removed |
//! | refinement | planning; plan versions kept; a running turn is cancelled and the messages it read are unread again | removed |
//! | implementation | building | kept: building with its task, or ready |
//! | pr, pull request open | in_review | kept (joined) |
//! | pr, no pull request | building | built (its imported commit), joined again on the run states |
//! | in_review, not_merged, merged, closed, cancelled, stale | unchanged | kept |
//!
//! A run that failed or was blocked while held is held again (a retry
//! never passes a hold). A run blocked in `queued` becomes failed in
//! `queued` (a blocked run resumes only in planning or later); a failed or
//! blocked run whose pull request is open becomes `in_review`. The run's integration commit is
//! cleared when its item is not joined, so the run driver starts the
//! integration ref at the base. A task that was alive is recorded in
//! `migrated_tasks` and cancelled by the next tick
//! (`pipeline::cancel_migrated_tasks`); an implementation task is not: it
//! stays the item's builder task and is collected when it ends. The unique
//! index of one open run per event counts `finished` as closed. Every state
//! change is logged with the reason `migrated: issue run on the run states`.

use super::Val;
use anyhow::{bail, Context, Result};
use sqlx::{Row, SqlitePool};

type Tx<'t> = sqlx::Transaction<'t, sqlx::Sqlite>;

/// The reason every change of this migration is logged with.
pub const REASON: &str = "migrated: issue run on the run states";

/// Where the run's work stands, by the old stage it is in or stopped in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Position {
    /// No agent ran (queued).
    Queued,
    /// Before an approved plan (eval, refinement).
    Planning,
    /// The implementation agent's stage.
    Building,
    /// Imported and not published: joined again on the run states.
    Rejoin,
    /// The pull request is open: read and settled as before.
    Review,
    /// Nothing changes (in review, closed, merged and the like).
    Unchanged,
}

/// The run state, stopped-in state and held-in state a run gets, and where
/// its work stands.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Target {
    pub stage: String,
    pub failed_stage: Option<String>,
    pub hold_stage: Option<String>,
    pub position: Position,
}

/// The target of one run (see the module table). `has_pr`: the run's pull
/// request URL is recorded. An old stage this code does not know fails the
/// migration (nothing is guessed).
pub fn target(stage: &str, failed_stage: Option<&str>, hold_stage: Option<&str>, has_pr: bool) -> Result<Target> {
    fn active(s: &str, has_pr: bool) -> Option<(&'static str, Position)> {
        Some(match s {
            "queued" => ("queued", Position::Queued),
            "eval" | "refinement" => ("planning", Position::Planning),
            "implementation" => ("building", Position::Building),
            "pr" if has_pr => ("in_review", Position::Review),
            "pr" => ("building", Position::Rejoin),
            _ => return None,
        })
    }
    let keep = |s: &str| Target { stage: s.to_string(), failed_stage: failed_stage.map(str::to_string), hold_stage: hold_stage.map(str::to_string), position: Position::Unchanged };
    Ok(match stage {
        "in_review" | "not_merged" | "merged" | "closed" | "cancelled" | "stale" => keep(stage),
        "queued" | "eval" | "refinement" | "implementation" | "pr" => {
            let (s, p) = active(stage, has_pr).expect("an active old stage");
            Target { stage: s.into(), failed_stage: None, hold_stage: None, position: p }
        }
        // A run that stopped while held: it waits for the release again
        // (a retry never passes a hold).
        "failed" | "blocked" if failed_stage == Some("held") => return target("held", None, hold_stage, has_pr),
        "failed" | "blocked" => match failed_stage {
            None => keep(stage),
            Some(fs) => {
                let (s, p) = active(fs, has_pr).with_context(|| format!("a {stage} run stopped in the unknown stage {fs:?}"))?;
                match (stage, s) {
                    (_, "in_review") => Target { stage: "in_review".into(), failed_stage: None, hold_stage: None, position: Position::Review },
                    ("blocked", "queued") => Target { stage: "failed".into(), failed_stage: Some("queued".into()), hold_stage: None, position: p },
                    _ => Target { stage: stage.into(), failed_stage: Some(s.into()), hold_stage: None, position: p },
                }
            }
        },
        "held" => {
            let hs = hold_stage.context("a held run has no record of the stage it was held in")?;
            let (s, p) = match active(hs, false) {
                Some((s, p)) if s != "in_review" && hs != "pr" => (s, p),
                _ => bail!("a run held in {hs:?} cannot be held on the run states"),
            };
            Target { stage: "held".into(), failed_stage: None, hold_stage: Some(s.into()), position: p }
        }
        other => bail!("unknown old stage {other:?}"),
    })
}

/// The migration step.
pub(super) fn schema_v25(pool: &SqlitePool) -> futures::future::BoxFuture<'_, Result<()>> {
    Box::pin(async move {
        let mut tx = pool.begin_with("BEGIN IMMEDIATE").await?;
        let has_machine: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM pragma_table_info('runs') WHERE name = 'machine'")
            .fetch_one(&mut *tx)
            .await?;
        if has_machine == 0 {
            tx.commit().await?;
            return Ok(());
        }
        sqlx::query(
            "CREATE TABLE migrated_tasks (
                task_id      TEXT PRIMARY KEY,
                run_id       INTEGER NOT NULL REFERENCES runs(id),
                reason       TEXT NOT NULL,
                cancelled_at TEXT
            )",
        )
        .execute(&mut *tx)
        .await?;
        let rows = sqlx::query(
            "SELECT id, stage, failed_stage, hold_stage, current_task_id, pr_url, comment_state FROM runs
              WHERE machine = 'issue_stages' ORDER BY id",
        )
        .fetch_all(&mut *tx)
        .await?;
        let now = crate::timestamp::now();
        for r in rows {
            let id: i64 = r.try_get("id")?;
            let stage: String = r.try_get("stage")?;
            let failed: Option<String> = r.try_get("failed_stage")?;
            let held: Option<String> = r.try_get("hold_stage")?;
            let task: Option<String> = r.try_get("current_task_id")?;
            let pr: Option<String> = r.try_get("pr_url")?;
            let comment: String = r.try_get("comment_state")?;
            let t = target(&stage, failed.as_deref(), held.as_deref(), pr.is_some()).with_context(|| format!("run #{id}"))?;
            migrate_run(&mut tx, id, &stage, task.as_deref(), &comment, &t, &now).await.with_context(|| format!("run #{id}"))?;
        }
        sqlx::query("ALTER TABLE runs DROP COLUMN machine").execute(&mut *tx).await?;
        // One open run per event: `finished` (result mode branch) is a
        // terminal state of the run states, so it no longer holds the event.
        sqlx::query("DROP INDEX idx_runs_open_event").execute(&mut *tx).await?;
        sqlx::query(
            "CREATE UNIQUE INDEX idx_runs_open_event ON runs(event_id)
              WHERE stage NOT IN ('closed','cancelled','stale','merged','not_merged','finished')",
        )
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(())
    })
}

async fn migrate_run(tx: &mut Tx<'_>, id: i64, stage: &str, task: Option<&str>, comment: &str, t: &Target, now: &str) -> Result<()> {
    let mut set: Vec<(&str, Val)> = vec![
        ("stage", t.stage.clone().into()),
        ("failed_stage", Val::Text(t.failed_stage.clone())),
        ("hold_stage", Val::Text(t.hold_stage.clone())),
    ];
    let items: Vec<(i64, String, Option<String>)> =
        sqlx::query_as("SELECT id, state, head_sha FROM items WHERE run_id = ?1 ORDER BY seq").bind(id).fetch_all(&mut **tx).await?;
    if items.len() > 1 {
        bail!("an issue run has {} items; it has exactly one", items.len());
    }
    let item = items.first();
    // A turn of the eval or refinement stage that was running: its task is
    // cancelled by the next tick; a refinement turn's messages are unread
    // again, so the lead's first turn answers them.
    let lead_task = task.filter(|_| matches!(stage, "eval" | "refinement"));
    if let Some(task) = lead_task {
        let what = if stage == "eval" { "the eval task" } else { "a refinement turn" };
        sqlx::query("INSERT OR IGNORE INTO migrated_tasks (task_id, run_id, reason) VALUES (?1, ?2, ?3)")
            .bind(task)
            .bind(id)
            .bind(format!("{what} of the old stages, running at migration 25"))
            .execute(&mut **tx)
            .await?;
        sqlx::query("UPDATE run_messages SET read_by_task = NULL, pending_agent = 1 WHERE run_id = ?1 AND read_by_task = ?2")
            .bind(id)
            .bind(task)
            .execute(&mut **tx)
            .await?;
        set.push(("current_task_id", Val::Text(None)));
        if !task.starts_with(super::CLAIM_PREFIX) {
            set.push(("last_task_id", task.to_string().into()));
        }
    }
    // The implementation task belongs to the item (migration 17 put it
    // there); the run's slot is for its lead and reviewer.
    if stage == "implementation" {
        set.push(("current_task_id", Val::Text(None)));
    }
    match t.position {
        Position::Queued | Position::Planning => {
            // No item exists before a plan is approved: the item migration
            // 17 derived from the run carries no work.
            if let Some((item_id, _, _)) = item {
                for sql in [
                    "UPDATE run_tasks SET item_id = NULL WHERE item_id = ?1",
                    "DELETE FROM item_transitions WHERE item_id = ?1",
                    "DELETE FROM item_deps WHERE item_id = ?1 OR depends_on = ?1",
                    "DELETE FROM items WHERE id = ?1",
                ] {
                    sqlx::query(sql).bind(item_id).execute(&mut **tx).await?;
                }
            }
            for c in ["integration_ref", "integration_sha", "tested_sha", "result_mode", "result_applied"] {
                set.push((c, Val::Text(None)));
            }
        }
        Position::Building => {
            for c in ["integration_ref", "integration_sha", "tested_sha"] {
                set.push((c, Val::Text(None)));
            }
        }
        Position::Rejoin => {
            let (item_id, state, head) = item.context("an imported run has no item")?;
            let to = if head.is_some() { "built" } else { "ready" };
            if state != to {
                sqlx::query("UPDATE items SET state = ?2, join_sha = NULL, updated_at = ?3 WHERE id = ?1")
                    .bind(item_id)
                    .bind(to)
                    .bind(now)
                    .execute(&mut **tx)
                    .await?;
                log_item(tx, *item_id, state, to, now).await?;
            }
            for c in ["integration_ref", "integration_sha", "tested_sha"] {
                set.push((c, Val::Text(None)));
            }
        }
        Position::Review | Position::Unchanged => {}
    }
    // The columns are this migration's constants (some are not settable by
    // the run functions: the state itself, the integration columns).
    let extra: Vec<String> = set.iter().enumerate().map(|(i, (c, _))| format!("{c} = ?{}", i + 3)).collect();
    let sql = format!("UPDATE runs SET updated_at = ?2, {} WHERE id = ?1", extra.join(", "));
    super::bind_vals(sqlx::query(&sql).bind(id).bind(now), &set).execute(&mut **tx).await?;
    if t.stage != stage || t.position != Position::Unchanged {
        let note = match t.position {
            Position::Review if comment != "posted" => format!("{REASON} (the pull request is open; the issue comment was not posted and is not posted now)"),
            _ => REASON.to_string(),
        };
        sqlx::query("INSERT INTO run_transitions (run_id, at, from_stage, to_stage, reason) VALUES (?1, ?2, ?3, ?4, ?5)")
            .bind(id)
            .bind(now)
            .bind(stage)
            .bind(&t.stage)
            .bind(note)
            .execute(&mut **tx)
            .await?;
    }
    Ok(())
}

async fn log_item(tx: &mut Tx<'_>, id: i64, from: &str, to: &str, now: &str) -> Result<()> {
    sqlx::query("INSERT INTO item_transitions (item_id, at, from_state, to_state, who, reason) VALUES (?1, ?2, ?3, ?4, 'code', ?5)")
        .bind(id)
        .bind(now)
        .bind(from)
        .bind(to)
        .bind(REASON)
        .execute(&mut **tx)
        .await?;
    Ok(())
}

/// The tasks migration 25 recorded as running and not yet cancelled:
/// `(task id or claim, run)`.
pub async fn pending_cancels(pool: &SqlitePool) -> Result<Vec<(String, i64)>> {
    Ok(sqlx::query_as("SELECT task_id, run_id FROM migrated_tasks WHERE cancelled_at IS NULL ORDER BY run_id, task_id").fetch_all(pool).await?)
}

/// Record that `task` was cancelled (or had already ended).
pub async fn mark_cancelled(pool: &SqlitePool, task: &str) -> Result<()> {
    sqlx::query("UPDATE migrated_tasks SET cancelled_at = ?2 WHERE task_id = ?1 AND cancelled_at IS NULL")
        .bind(task)
        .bind(crate::timestamp::now())
        .execute(pool)
        .await?;
    Ok(())
}
