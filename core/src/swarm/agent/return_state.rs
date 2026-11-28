//! Records that wait for an operator and completion markers travel with
//! the databases involved in a return. swarm.db keeps the local agent's
//! work journal and a projection for the operator's board.

use anyhow::Result;
use sqlx::SqlitePool;
use std::{collections::BTreeMap, path::Path};

use super::{ChangeRecord, now_ms};
use crate::swarm::{role, shared};

const HOLDS: &str = "swarm_return_holds";
const ENDS: &str = "swarm_return_ends";
const END_REASONS: &str = "swarm_return_end_reasons";

pub(super) fn serving_answer(ws: &Path) -> Option<swarm_proto::wire::Answer> {
    let local = role::Local::load(ws).ok()?;
    let stored = role::load(ws).ok()??;
    let answer = role::verified(&local, &stored).ok()?;
    (answer.primary.as_deref() == Some(local.node.as_str())).then_some(answer)
}

/// Whether this node serves (its verified answer names it primary).
pub(in crate::swarm) fn serving(ws: &Path) -> bool {
    serving_answer(ws).is_some()
}

pub(super) fn board_visible(ws: &Path) -> bool {
    match role::Local::load(ws) {
        Ok(local) if !local.cfg.enabled => ws.join(crate::swarm::store::DB_PATH).exists(),
        Ok(_) => serving_answer(ws).is_some(),
        Err(_) => false,
    }
}

pub(super) async fn publish_hold(
    ws: &Path,
    node: &str,
    record: &ChangeRecord,
    status: &str,
    why: Option<&str>,
) -> Result<()> {
    let Some(term) = record.return_scope()? else { return Ok(()) };
    let path = ws.join("memory").join(&record.db);
    if shared::shared_name(&record.db).is_none() || !path.exists() {
        return Ok(());
    }
    let pool = crate::db::open(&path).await?;
    sqlx::query(&format!("CREATE TABLE IF NOT EXISTS {HOLDS} (
        node TEXT NOT NULL, term INTEGER NOT NULL, id TEXT NOT NULL, record TEXT NOT NULL,
        status TEXT NOT NULL, reason TEXT, at_wall INTEGER NOT NULL, PRIMARY KEY (node, term, id)
    )")).execute(&pool).await?;
    sqlx::query(&format!("INSERT INTO {HOLDS} (node, term, id, record, status, reason, at_wall)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
         ON CONFLICT(node, term, id) DO UPDATE SET record=excluded.record,
             status=excluded.status, reason=excluded.reason,
             at_wall=CASE WHEN excluded.reason = 'undone' THEN excluded.at_wall ELSE {HOLDS}.at_wall END
         WHERE excluded.status != 'pending'
           AND ({HOLDS}.status != 'applied' OR excluded.status = 'applied' OR excluded.reason = 'undone')"))
        .bind(node).bind(term).bind(&record.id).bind(serde_json::to_string(record)?)
        .bind(status).bind(why).bind(now_ms()).execute(&pool).await?;
    pool.close().await;
    Ok(())
}

pub(super) async fn publish_end(ws: &Path, node: &str, term: i64, ended_at: i64, reason: &str) -> Result<()> {
    for db in shared::shared_names() {
        let path = ws.join("memory").join(db);
        if !path.exists() {
            continue;
        }
        let pool = crate::db::open(&path).await?;
        let mut txn = pool.begin().await?;
        sqlx::query(&format!("CREATE TABLE IF NOT EXISTS {ENDS} (
            node TEXT NOT NULL, term INTEGER NOT NULL, at_wall INTEGER NOT NULL, PRIMARY KEY (node, term)
        )")).execute(&mut *txn).await?;
        let newer = sqlx::query(&format!("INSERT INTO {ENDS} VALUES (?1, ?2, ?3)
            ON CONFLICT(node, term) DO UPDATE SET at_wall = excluded.at_wall
            WHERE excluded.at_wall > {ENDS}.at_wall"))
            .bind(node).bind(term).bind(ended_at).execute(&mut *txn).await?.rows_affected() > 0;
        sqlx::query(&format!("CREATE TABLE IF NOT EXISTS {END_REASONS} (
            node TEXT NOT NULL, term INTEGER NOT NULL, reason TEXT NOT NULL, PRIMARY KEY (node, term)
        )")).execute(&mut *txn).await?;
        sqlx::query(&format!("INSERT INTO {END_REASONS} VALUES (?1, ?2, ?3)
            ON CONFLICT(node, term) DO UPDATE SET reason = excluded.reason WHERE ?4"))
            .bind(node).bind(term).bind(reason).bind(newer).execute(&mut *txn).await?;
        let exists: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE name = ?1)")
            .bind(HOLDS).fetch_one(&mut *txn).await?;
        if exists {
            sqlx::query(&format!("DELETE FROM {HOLDS} WHERE node = ?1 AND term = ?2 AND at_wall <= ?3"))
                .bind(node).bind(term).bind(ended_at).execute(&mut *txn).await?;
        }
        txn.commit().await?;
        pool.close().await;
    }
    Ok(())
}

/// Retry any local terminal state until every existing shared database
/// carries it. The journal row is updated only after all writes succeed.
pub(super) async fn publish_closed(ws: &Path, store: &SqlitePool) -> Result<()> {
    let closed: Vec<(i64, String, i64, i64, String)> = sqlx::query_as(
        "SELECT id, node, term, closed_at, closed_reason FROM returns
         WHERE term IS NOT NULL AND closed_at IS NOT NULL AND closed_reason IS NOT NULL
           AND closed_reason NOT LIKE 'superseded:%' AND closed_reason <> 'return finished in a later report'
           AND end_published = 0 ORDER BY id",
    ).fetch_all(store).await?;
    for (id, node, term, at, reason) in closed {
        publish_end(ws, &node, term, at, &reason).await?;
        sqlx::query("UPDATE returns SET end_published = 1 WHERE id = ?1 AND closed_at = ?2")
            .bind(id).bind(at).execute(store).await?;
    }
    Ok(())
}

async fn table_present(pool: &SqlitePool, table: &str) -> Result<bool> {
    Ok(sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE name = ?1)")
        .bind(table).fetch_one(pool).await?)
}

/// A telemetry-only closure may have skipped the local projection.
pub(super) async fn unresolved_holds(ws: &Path, node: &str, scope: i64) -> Result<Vec<(String, String, String, i64)>> {
    let mut records = Vec::new();
    for db in shared::shared_names() {
        let path = ws.join("memory").join(db);
        if !path.try_exists()? {
            continue;
        }
        let pool = crate::db::open_read_only(&path).await?;
        if table_present(&pool, HOLDS).await? {
            records.extend(sqlx::query_as(&format!(
                "SELECT id, status, record, at_wall FROM {HOLDS} WHERE node = ? AND term = ? AND status <> 'applied'"
            )).bind(node).bind(scope).fetch_all(&pool).await?);
        }
        pool.close().await;
    }
    Ok(records)
}

/// Only the serving node projects its current return data. It rebuilds
/// that projection before dispatching or exposing operator decisions.
pub(in crate::swarm) async fn refresh(ws: &Path, local_store: &SqlitePool) -> Result<()> {
    let Some(answer) = serving_answer(ws) else { return Ok(()) };
    let serving = i64::try_from(answer.term)?;
    let known: Option<i64> = sqlx::query_scalar("SELECT term FROM return_projection WHERE singleton = 1")
        .fetch_optional(local_store).await?;
    if known == Some(serving) {
        return Ok(());
    }
    let mut ended = BTreeMap::<(String, i64), (i64, Option<String>)>::new();
    let mut holds = Vec::new();
    for db in shared::shared_names() {
        let path = ws.join("memory").join(db);
        if !path.exists() {
            continue;
        }
        let pool = crate::db::open_read_only(&path).await?;
        if table_present(&pool, ENDS).await? {
            let rows: Vec<(String, i64, i64, Option<String>)> =
                if table_present(&pool, END_REASONS).await? {
                    sqlx::query_as(&format!(
                        "SELECT e.node, e.term, e.at_wall, r.reason FROM {ENDS} e
                         LEFT JOIN {END_REASONS} r USING(node, term)"
                    )).fetch_all(&pool).await?
                } else {
                    sqlx::query_as(&format!("SELECT node, term, at_wall, NULL FROM {ENDS}"))
                        .fetch_all(&pool).await?
                };
            for (node, term, at, reason) in rows {
                // Older builds published these local interruptions as ends.
                if reason.as_deref().is_some_and(|reason| reason.starts_with("superseded:")) {
                    continue;
                }
                let entry = ended.entry((node, term)).or_insert((at, None));
                if at > entry.0 || (at == entry.0 && entry.1.is_none()) {
                    *entry = (at, reason);
                }
            }
        }
        if table_present(&pool, HOLDS).await? {
            let rows: Vec<(String, i64, String, String, Option<String>, i64)> = sqlx::query_as(&format!(
                "SELECT node, term, record, status, reason, at_wall FROM {HOLDS}"
            )).fetch_all(&pool).await?;
            holds.extend(rows);
        }
        pool.close().await;
    }
    use sqlx::Connection as _;
    let mut conn = local_store.acquire().await?;
    let mut txn = conn.begin_with("BEGIN IMMEDIATE").await?;
    let known: Option<i64> = sqlx::query_scalar("SELECT term FROM return_projection WHERE singleton = 1")
        .fetch_optional(&mut *txn).await?;
    if known != Some(serving) {
        // Old local holds are historical until a clone or the returning
        // node itself confirms the return. A cloned end closes them.
        sqlx::query("UPDATE returns SET active_here = 0 WHERE term IS NOT NULL")
            .execute(&mut *txn).await?;
        for ((node, term), (at, reason)) in &ended {
            sqlx::query("INSERT INTO returns (id, node, term, opened_at, active_here)
                SELECT ?1, ?2, ?3, ?4, 0 WHERE NOT EXISTS (SELECT 1 FROM returns WHERE node = ?2 AND term = ?3)")
                .bind(super::stable_return_id(node, *term)).bind(node).bind(term).bind(at)
                .execute(&mut *txn).await?;
            // Cloned closure supersedes stale local questions, including any
            // legacy projection that had not actually served this return.
            sqlx::query("UPDATE held_records SET state = 'applied', action = 'keep-primary', error = ?3,
                        forward = NULL, inverse = NULL
                        WHERE state <> 'applied' AND return_id IN (
                            SELECT id FROM returns WHERE node = ?1 AND term = ?2 AND closed_at IS NULL)")
                .bind(node).bind(term).bind(reason.as_deref().unwrap_or("completed"))
                .execute(&mut *txn).await?;
            sqlx::query("UPDATE returns SET closed_at = ?3, acknowledged = 1, active_here = 0,
                        closed_reason = COALESCE(?4, closed_reason, 'completed'), end_published = 1,
                        completion_problem = NULL WHERE node = ?1 AND term = ?2")
                .bind(node).bind(term).bind(at).bind(reason).execute(&mut *txn).await?;
        }
        for (node, term, json, status, reason, at) in holds {
            let end = ended.get(&(node.clone(), term));
            let acknowledged = end.is_some();
            let explicit_undo = reason.as_deref() == Some("undone")
                && end.is_none_or(|(closed_at, _)| at > *closed_at);
            let reported_finished = answer.observations.iter().any(|observation| {
                observation.report.node == node
                    && observation.received_wall >= at
                    && observation.report.term_seen > super::changes::scope_term(term)
                    && !observation.report.operator.return_unknown
                    && observation.report.operator.return_id.is_none()
                    && observation.report.reconciling.is_none()
            });
            if acknowledged && !explicit_undo {
                continue;
            }
            if reported_finished && !explicit_undo {
                // An earlier build can have cloned a hold without an end.
                // A later signed report from its author establishes that
                // the return is over. Repair the projection without
                // opening a second operator question.
                sqlx::query("INSERT INTO returns (id, node, term, opened_at, closed_at, closed_reason, acknowledged, active_here)
                    SELECT ?1, ?2, ?3, ?4, ?5, 'return finished in a later report', 1, 0
                    WHERE NOT EXISTS (SELECT 1 FROM returns WHERE node = ?2 AND term = ?3)")
                    .bind(super::stable_return_id(&node, term)).bind(&node).bind(term).bind(at)
                    .bind(answer.as_of_wall).execute(&mut *txn).await?;
                // Pre-stable IDs may already have a local row for this return.
                sqlx::query("UPDATE returns SET closed_at = COALESCE(closed_at, ?3),
                    closed_reason = CASE WHEN closed_reason IS NULL OR closed_reason LIKE 'superseded:%'
                        THEN 'return finished in a later report' ELSE closed_reason END,
                    acknowledged = 1, active_here = 0, completion_problem = NULL
                    WHERE node = ?1 AND term = ?2")
                    .bind(&node).bind(term).bind(answer.as_of_wall).execute(&mut *txn).await?;
                continue;
            }
            let known_terminal: bool = sqlx::query_scalar("SELECT EXISTS(
                SELECT 1 FROM returns WHERE node = ?1 AND term = ?2 AND closed_reason NOT LIKE 'superseded:%' AND closed_at IS NOT NULL)")
                .bind(&node).bind(term).fetch_one(&mut *txn).await?;
            if known_terminal && !explicit_undo {
                continue;
            }
            let record: ChangeRecord = serde_json::from_str(&json)?;
            let id = super::stable_return_id(&node, term);
            sqlx::query("INSERT INTO returns (id, node, term, opened_at, active_here)
                SELECT ?1, ?2, ?3, ?4, 1 WHERE NOT EXISTS (SELECT 1 FROM returns WHERE node = ?2 AND term = ?3)")
                .bind(id).bind(&node).bind(term).bind(at).execute(&mut *txn).await?;
            sqlx::query("UPDATE returns SET active_here = 1, closed_at = NULL, closed_reason = NULL, end_published = 0,
                        acknowledged = MAX(acknowledged, ?3) WHERE node = ?1 AND term = ?2")
                .bind(&node).bind(term).bind(acknowledged).execute(&mut *txn).await?;
            let ret: i64 = sqlx::query_scalar("SELECT id FROM returns WHERE node = ?1 AND term = ?2")
                .bind(&node).bind(term).fetch_one(&mut *txn).await?;
            // M6: held again, so the notice of an earlier closing is not
            // owed any more (the return's own notice covers it).
            super::superseded::reopened(&mut txn, ret).await?;
            let decision = super::stored_decision(ws, &record.db, &record.id).await;
            let (state, action, new_id, by) = match (status.as_str(), &decision) {
                ("applied", Some((action, new_id, by))) => ("applied", Some(action), new_id.as_deref(), Some(by)),
                (_, Some((action, new_id, by))) => ("decided", Some(action), new_id.as_deref(), Some(by)),
                ("operator", None) => ("operator", None, None, None),
                _ => ("pending", None, None, None),
            };
            sqlx::query("INSERT INTO held_records (id, return_id, node, db, tbl, op, record, state, at_wall, error, action, new_id, decided_by)
                VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13)
                ON CONFLICT(id) DO UPDATE SET return_id=excluded.return_id, state=excluded.state,
                    error=excluded.error, action=excluded.action, new_id=excluded.new_id, decided_by=excluded.decided_by,
                    forward=NULL, inverse=NULL")
                .bind(&record.id).bind(ret).bind(&node).bind(&record.db).bind(&record.table).bind(record.op.word())
                .bind(json).bind(state).bind(at).bind(reason).bind(action).bind(new_id).bind(by)
                .execute(&mut *txn).await?;
        }
        archive_removed(&mut txn, &answer, ws, &super::superseded::reason_for_term(serving), now_ms()).await?;
        sqlx::query("INSERT INTO return_projection VALUES (1, ?1)
            ON CONFLICT(singleton) DO UPDATE SET term=excluded.term")
            .bind(serving).execute(&mut *txn).await?;
        // M3: the notices the closing owes were written in this transaction.
        txn.commit().await?;
        return Ok(());
    }
    txn.commit().await?;
    Ok(())
}

/// Archive projected returns whose authors have been removed from the signed list.
pub(super) async fn archive_removed(txn: &mut sqlx::SqliteConnection, answer: &swarm_proto::wire::Answer, ws: &Path, reason: &str, now: i64) -> Result<super::superseded::Closed> {
    let open: Vec<(i64, String)> = sqlx::query_as(
        "SELECT id, node FROM returns WHERE term IS NOT NULL AND closed_at IS NULL AND active_here = 1",
    ).fetch_all(&mut *txn).await?;
    let removed: Vec<i64> = open.into_iter()
        .filter(|(_, node)| *node != answer.to && !answer.nodes.iter().any(|peer| peer.name == *node))
        .map(|(id, _)| id)
        .collect();
    for id in &removed {
        sqlx::query("UPDATE returns SET active_here = 0 WHERE id = ?1")
            .bind(id).execute(&mut *txn).await?;
    }
    let closed = super::superseded::close_inactive(txn, ws, &answer.to, reason, now).await?;
    for id in removed {
        sqlx::query("UPDATE returns SET closed_reason = 'return author removed from the decider list' WHERE id = ?1")
            .bind(id).execute(&mut *txn).await?;
    }
    Ok(closed)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_cloned_end_closes_a_legacy_active_projection() {
        use crate::swarm::test_support::{Gate, set_gate};
        let source = tempfile::tempdir().unwrap();
        let target = tempfile::tempdir().unwrap();
        for ws in [source.path(), target.path()] {
            set_gate(ws, Gate::Off, "");
            std::fs::create_dir_all(ws.join("memory")).unwrap();
        }
        let source_db = source.path().join("memory/reminders.db");
        crate::db::open(&source_db).await.unwrap().close().await;
        let source_store = crate::swarm::store::open(source.path()).await.unwrap();
        sqlx::query("INSERT INTO returns (id, node, term, opened_at, closed_at, closed_reason, active_here)
                    VALUES (5, 'node-b', 3, 1, 123, 'closed as stale by operator', 0)")
            .execute(&source_store).await.unwrap();
        publish_closed(source.path(), &source_store).await.unwrap();
        source_store.close().await;
        assert!(!shared::is_shared(&source.path().join("memory/swarm.db")));
        assert!(shared::is_shared(&source_db));
        std::fs::copy(source_db, target.path().join("memory/reminders.db")).unwrap();
        // A different shared database can still contain an older clone.
        // The end takes precedence even if the hold cannot be read here.
        let stale_clone = crate::db::open(&target.path().join("memory/chat.db")).await.unwrap();
        sqlx::query("CREATE TABLE swarm_return_holds (
            node TEXT, term INTEGER, id TEXT, record TEXT, status TEXT, reason TEXT, at_wall INTEGER
        )").execute(&stale_clone).await.unwrap();
        sqlx::query("INSERT INTO swarm_return_holds VALUES ('node-b', 3, 'legacy', '{}', 'operator', NULL, 1)")
            .execute(&stale_clone).await.unwrap();
        stale_clone.close().await;
        let store = crate::swarm::store::open(target.path()).await.unwrap();
        sqlx::query("INSERT INTO returns (id, node, term, opened_at, active_here) VALUES (5, 'node-b', 3, 1, 1)")
            .execute(&store).await.unwrap();
        sqlx::query("INSERT INTO held_records (id, return_id, node, db, tbl, op, record, state, at_wall)
                    VALUES ('legacy', 5, 'node-b', 'reminders.db', 'reminders', 'insert', '{}', 'operator', 1)")
            .execute(&store).await.unwrap();
        set_gate(target.path(), crate::swarm::test_support::PRIMARY, "");
        refresh(target.path(), &store).await.unwrap();
        let result: (Option<i64>, Option<String>, i64) = sqlx::query_as("SELECT closed_at, closed_reason, active_here FROM returns WHERE id = 5")
            .fetch_one(&store).await.unwrap();
        assert_eq!(result, (Some(123), Some("closed as stale by operator".into()), 0));
        assert!(super::super::open_records(target.path()).await.unwrap().is_empty());
        assert!(crate::swarm::notices::return_waits(target.path()).await.unwrap().is_empty());
        assert!(super::super::superseded::owed(target.path()).await.unwrap().is_empty());
    }
}
