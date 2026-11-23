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

fn serving_answer(ws: &Path) -> Option<swarm_proto::wire::Answer> {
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
    let Some(term) = record.return_term else { return Ok(()) };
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
             status=excluded.status, reason=excluded.reason
         WHERE excluded.status != 'pending'
           AND ({HOLDS}.status != 'applied' OR excluded.status = 'applied' OR excluded.reason = 'undone')"))
        .bind(node).bind(term as i64).bind(&record.id).bind(serde_json::to_string(record)?)
        .bind(status).bind(why).bind(now_ms()).execute(&pool).await?;
    pool.close().await;
    Ok(())
}

pub(super) async fn publish_end(ws: &Path, node: &str, term: i64) -> Result<()> {
    let ended_at = now_ms();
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
        sqlx::query(&format!("INSERT OR IGNORE INTO {ENDS} VALUES (?1, ?2, ?3)"))
            .bind(node).bind(term).bind(ended_at).execute(&mut *txn).await?;
        let exists: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE name = ?1)")
            .bind(HOLDS).fetch_one(&mut *txn).await?;
        if exists {
            sqlx::query(&format!("DELETE FROM {HOLDS} WHERE node = ?1 AND term = ?2"))
                .bind(node).bind(term).execute(&mut *txn).await?;
        }
        txn.commit().await?;
        pool.close().await;
    }
    Ok(())
}

async fn table_present(pool: &SqlitePool, table: &str) -> Result<bool> {
    Ok(sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE name = ?1)")
        .bind(table).fetch_one(pool).await?)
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
    let mut ended = BTreeMap::<(String, i64), i64>::new();
    let mut holds = Vec::new();
    for db in shared::shared_names() {
        let path = ws.join("memory").join(db);
        if !path.exists() {
            continue;
        }
        let pool = crate::db::open_read_only(&path).await?;
        if table_present(&pool, ENDS).await? {
            let rows: Vec<(String, i64, i64)> = sqlx::query_as(&format!("SELECT node, term, at_wall FROM {ENDS}"))
                .fetch_all(&pool).await?;
            ended.extend(rows.into_iter().map(|(node, term, at)| ((node, term), at)));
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
        for ((node, term), at) in &ended {
            sqlx::query("UPDATE returns SET closed_at = COALESCE(closed_at, ?3), acknowledged = 1
                WHERE node = ?1 AND term = ?2")
                .bind(node).bind(term).bind(at).execute(&mut *txn).await?;
        }
        for (node, term, json, status, reason, at) in holds {
            let acknowledged = ended.contains_key(&(node.clone(), term));
            let reported_finished = answer.observations.iter().any(|observation| {
                observation.report.node == node
                    && observation.received_wall >= at
                    && i64::try_from(observation.report.term_seen).is_ok_and(|term_seen| term_seen > term)
                    && !observation.report.operator.return_unknown
                    && observation.report.operator.return_id.is_none()
                    && observation.report.reconciling.is_none()
            });
            if (acknowledged || reported_finished) && reason.as_deref() != Some("undone") {
                continue;
            }
            let record: ChangeRecord = serde_json::from_str(&json)?;
            let id = super::stable_return_id(&node, term);
            sqlx::query("INSERT INTO returns (id, node, term, opened_at, active_here)
                SELECT ?1, ?2, ?3, ?4, 1 WHERE NOT EXISTS (SELECT 1 FROM returns WHERE node = ?2 AND term = ?3)")
                .bind(id).bind(&node).bind(term).bind(at).execute(&mut *txn).await?;
            sqlx::query("UPDATE returns SET active_here = 1, closed_at = NULL,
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
        // F-7b: a return that stays inactive was interrupted by this term;
        // it is closed here, in the same transaction (`super::superseded`).
        let node = role::Local::load(ws).map(|l| l.node)?;
        let now = now_ms();
        let closed = super::superseded::close_inactive(&mut txn, ws, &node, &super::superseded::reason_for_term(serving), now).await?;
        sqlx::query("INSERT INTO return_projection VALUES (1, ?1)
            ON CONFLICT(singleton) DO UPDATE SET term=excluded.term")
            .bind(serving).execute(&mut *txn).await?;
        // M3: the notices the closing owes were written in this transaction.
        txn.commit().await?;
        let _ = closed;
        return Ok(());
    }
    txn.commit().await?;
    Ok(())
}
