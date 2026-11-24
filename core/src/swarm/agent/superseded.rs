//! F-7b after the third upgrade: a return interrupted by a new serving term.
//!
//! The serving node's projection ([`super::return_state::refresh`]) sets
//! every termed return inactive when it starts to serve a new term, then
//! makes active again the returns whose records still travel in the shared
//! holds table. A return that stays inactive was interrupted by the new
//! term, and the design says what it is:
//! - the node that was returning is this node, now the primary: its own rows
//!   are the current data, so the open records of that return are
//!   superseded (as `changes::Stepped::Superseded` does for a node named
//!   while returning);
//! - another node: its later return (into this term) sends again what is
//!   still open on its side, and a record that arrives reopens the return
//!   ([`super::hold`] resets a record of an inactive return).
//!
//! So the code closes it in the same transaction, with its reason recorded
//! (`returns.closed_reason`), and moves its held records that were not
//! applied to the terminal state F-7's close uses (`applied`, action
//! `keep-primary`, the reason in `error`; no decision is written into the
//! target database, so a resent record is held again). Nothing of it is
//! applied here. Who wrote a row (a person or a program) is not recorded,
//! so the code cannot tell; every record of ANOTHER node's return that is
//! not applied is kept in one dated file under `memory/swarm/stale-returns/`,
//! and one notice names the count and the file when the file is not empty.
//! Records of this node's own return are its current rows and are not
//! kept. Open inactive rows left by earlier builds are closed the same way
//! at the reporter's start ([`close_at_start`]).
//!
//! Review after the acceptance (M3, M4, M6, L9): the notice a closing owes
//! is a row of `superseded_notices` (swarm.db), written in the same
//! transaction that closes the return, one per closed return, and removed
//! only once the queue shows its message sent. A worker cannot send: its
//! rows travel in its report (`OperatorStatus.superseded`, the mechanism
//! the supervisor problem already uses), and the primary sends them under
//! the worker's key. A record that carries the operator's decision not yet
//! applied (`decided`) is not closed: the serving node applies it as a
//! normal apply does ([`settle`]); one that cannot be applied any more is
//! kept in a dated file with the reason and counted in the same notice.
//! The records of this node's own return are kept in the file too (L9),
//! without a notice of their own. A return reopened by a record sent again
//! drops its unsent row: the return's own notice then covers it.
use std::path::{Path, PathBuf};

use anyhow::Result;
use sqlx::SqliteConnection;

use super::stale::STALE_DIR;
use crate::swarm::role;
use crate::swarm::wire::SupersededOwed;

/// The owed notices of the build before this one (a93e075), migrated into
/// the table at the reporter's start.
pub const MARKER: &str = "memory/swarm/superseded-returns.json";

/// What one closing did.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Closed {
    /// (return id, node, term) of each return closed.
    pub returns: Vec<(i64, String, Option<i64>)>,
    /// The file, when records were kept.
    pub file: Option<PathBuf>,
    /// Records of other nodes' returns kept (not applied).
    pub kept: u64,
    /// Records with the operator's decision not yet applied, left to
    /// [`settle`].
    pub decided: u64,
}

/// The key of the one notice a closed return owes.
pub fn key_for(local_node: &str, return_id: i64) -> String {
    format!("swarm:superseded:{local_node}:{return_id}")
}

fn rel(ws: &Path, file: &Path) -> String {
    file.strip_prefix(ws).unwrap_or(file).display().to_string()
}

fn record_doc(rid: &str, state: &str, text: &str, why: Option<&str>) -> serde_json::Value {
    let mut v = serde_json::json!({
        "id": rid,
        "state": state,
        "record": serde_json::from_str::<serde_json::Value>(text).unwrap_or_else(|_| serde_json::Value::String(text.to_string())),
    });
    if let Some(w) = why {
        v["reason"] = serde_json::Value::String(w.to_string());
    }
    v
}

/// Close every open return that is not active on this node, inside the
/// caller's transaction. `reason` is recorded on each. The notice each
/// owes is written in the same transaction.
pub(super) async fn close_inactive(txn: &mut SqliteConnection, ws: &Path, local_node: &str, reason: &str, now: i64) -> Result<Closed> {
    let rows: Vec<(i64, String, Option<i64>)> =
        sqlx::query_as("SELECT id, node, term FROM returns WHERE closed_at IS NULL AND active_here = 0 ORDER BY id")
            .fetch_all(&mut *txn)
            .await?;
    let mut out = Closed::default();
    if rows.is_empty() {
        return Ok(out);
    }
    let mut kept = Vec::new();
    let mut per_return = Vec::new();
    for (id, node, term) in &rows {
        let records: Vec<(String, String, String)> = sqlx::query_as(
            "SELECT id, state, record FROM held_records WHERE return_id = ?1 AND state NOT IN ('applied', 'decided') ORDER BY at_wall, id",
        )
        .bind(id)
        .fetch_all(&mut *txn)
        .await?;
        let decided: Vec<String> = sqlx::query_scalar("SELECT id FROM held_records WHERE return_id = ?1 AND state = 'decided' ORDER BY id")
            .bind(id)
            .fetch_all(&mut *txn)
            .await?;
        let own = node == local_node;
        if !records.is_empty() {
            kept.push(serde_json::json!({
                "return": id,
                "node": node,
                "term": term,
                "own_return": own,
                "records": records.iter().map(|(rid, state, text)| record_doc(rid, state, text, None)).collect::<Vec<_>>(),
            }));
        }
        if !own {
            out.kept += records.len() as u64;
        }
        out.decided += decided.len() as u64;
        per_return.push((*id, node.clone(), records.len() as u64, decided, own));
    }
    // The file first: a closing whose records cannot be kept does not
    // happen (the transaction is not committed).
    if !kept.is_empty() {
        let when = chrono::DateTime::from_timestamp_millis(now).unwrap_or_else(chrono::Utc::now);
        let doc = serde_json::json!({
            "closed_at": when.to_rfc3339(),
            "reason": reason,
            "kept": "the records of the closed returns that were not applied on this node (own_return: this node's own return, whose rows are its current data); this node's rows stayed as they were",
            "who_wrote": "not recorded: every record not applied is kept",
            "returns": kept,
        });
        let dir = ws.join(STALE_DIR);
        std::fs::create_dir_all(&dir)?;
        let file = dir.join(format!("superseded-{}-{}.json", when.format("%Y%m%dT%H%M%S%.3fZ"), local_node));
        role::write_private(&file, &serde_json::to_vec_pretty(&doc)?)?;
        out.file = Some(file);
    }
    let file_rel = out.file.as_ref().map(|f| rel(ws, f));
    for ((id, node, term), (_, _, n_kept, decided, own)) in rows.into_iter().zip(per_return) {
        sqlx::query(
            "UPDATE held_records SET state = 'applied', action = 'keep-primary', decided_by = NULL,
                    decided_at = ?2, applied_at = ?2, error = ?3, forward = NULL, inverse = NULL
              WHERE return_id = ?1 AND state NOT IN ('applied', 'decided')",
        )
        .bind(id)
        .bind(now)
        .bind(reason)
        .execute(&mut *txn)
        .await?;
        sqlx::query("UPDATE returns SET closed_at = ?2, acknowledged = 1, closed_reason = ?3, completion_problem = NULL WHERE id = ?1")
            .bind(id)
            .bind(now)
            .bind(reason)
            .execute(&mut *txn)
            .await?;
        // The one notice of this return, in this transaction: another
        // node's records kept, or decisions of the operator still to apply.
        let owes = (!own && n_kept > 0) || !decided.is_empty();
        if owes {
            sqlx::query(
                "INSERT INTO superseded_notices (key, return_id, node, returns, kept, file, decided_ids, decided_file, at_wall)
                 VALUES (?1, ?2, ?3, 1, ?4, ?5, ?6, NULL, ?7)
                 ON CONFLICT(key) DO UPDATE SET kept = excluded.kept, file = excluded.file, decided_ids = excluded.decided_ids, at_wall = excluded.at_wall",
            )
            .bind(key_for(local_node, id))
            .bind(id)
            .bind(&node)
            .bind(if own { 0 } else { n_kept as i64 })
            .bind(if !own && n_kept > 0 { file_rel.clone() } else { None })
            .bind(serde_json::to_string(&decided)?)
            .bind(now)
            .execute(&mut *txn)
            .await?;
        }
        out.returns.push((id, node, term));
    }
    Ok(out)
}

/// Rule B (operator decision of 2026-11-23): the key part of a return
/// closed because it had no base at all with the primary.
pub const NO_BASE: &str = "no-base-";

/// The reason recorded on the records of such a return.
pub const NO_BASE_REASON: &str =
    "no base at all: this node never shared a confirmed copy with the primary and no file matches its take-over; the primary's copy stays, this node's differing rows are kept";

/// Rule B, on the returning node: close a return with no base at all by
/// code. Every record not closed by a table rule (the rows that differ and
/// would have been sent) is kept in one dated file of the closed-return
/// format (0600, [`STALE_DIR`]); in one transaction they are closed and the
/// one owed notice is written (`superseded_notices`, the outbox of closed
/// returns: a worker's row travels in its report and the primary sends
/// it). The completion then carries no applied record, and the node takes
/// clones. Nothing is asked. Zero records: no file, no notice.
pub async fn close_no_base(ws: &Path, local_node: &str, primary: &str, returning: &crate::swarm::state::Returning) -> Result<Closed> {
    let pool = crate::swarm::store::open(ws).await?;
    let r = async {
        use sqlx::Connection as _;
        let mut conn = pool.acquire().await?;
        let mut txn = conn.begin_with("BEGIN IMMEDIATE").await?;
        let records: Vec<(String, String, String)> =
            sqlx::query_as("SELECT id, state, record FROM change_records WHERE state <> 'closed' ORDER BY ord, at_wall, id").fetch_all(&mut *txn).await?;
        let mut out = Closed::default();
        if records.is_empty() {
            return anyhow::Ok(out);
        }
        let now = chrono::Utc::now().timestamp_millis();
        let when = chrono::DateTime::from_timestamp_millis(now).unwrap_or_else(chrono::Utc::now);
        let return_id = format!("{}-{}", returning.since_term, returning.at_wall);
        let doc = serde_json::json!({
            "closed_at": when.to_rfc3339(),
            "reason": NO_BASE_REASON,
            "kept": "the rows of this node that differ from the primary's copy, from a return with no base at all; the primary's rows stayed as they were",
            "who_wrote": "not recorded: every differing row is kept",
            "returns": [{
                "return": return_id,
                "node": local_node,
                "term": returning.since_term,
                "own_return": false,
                "primary": primary,
                "records": records.iter().map(|(rid, state, text)| record_doc(rid, state, text, None)).collect::<Vec<_>>(),
            }],
        });
        let dir = ws.join(STALE_DIR);
        std::fs::create_dir_all(&dir)?;
        let file = dir.join(format!("{NO_BASE}{}-{local_node}.json", when.format("%Y%m%dT%H%M%S%.3fZ")));
        role::write_private(&file, &serde_json::to_vec_pretty(&doc)?)?;
        sqlx::query("UPDATE change_records SET state = 'closed', reason = ?1 WHERE state <> 'closed'").bind(NO_BASE_REASON).execute(&mut *txn).await?;
        sqlx::query(
            "INSERT INTO superseded_notices (key, return_id, node, returns, kept, file, decided_ids, decided_file, at_wall)
             VALUES (?1, 0, ?2, 1, ?3, ?4, '[]', NULL, ?5)
             ON CONFLICT(key) DO UPDATE SET kept = excluded.kept, file = excluded.file, at_wall = excluded.at_wall",
        )
        .bind(format!("swarm:superseded:{local_node}:{NO_BASE}{}-{}", returning.since_term, returning.at_wall))
        .bind(local_node)
        .bind(records.len() as i64)
        .bind(rel(ws, &file))
        .bind(now)
        .execute(&mut *txn)
        .await?;
        txn.commit().await?;
        out.kept = records.len() as u64;
        out.file = Some(file);
        Ok(out)
    }
    .await;
    pool.close().await;
    r
}

/// M6: a closed return that is reopened (a record of it sent again, or its
/// rows held again by the shared holds table) no longer owes the notice of
/// its closing; the return's own notice covers it. Inside the caller's
/// transaction.
pub(super) async fn reopened(conn: &mut SqliteConnection, return_id: i64) -> Result<()> {
    sqlx::query("DELETE FROM superseded_notices WHERE return_id = ?1").bind(return_id).execute(&mut *conn).await?;
    Ok(())
}

/// M6: on the serving node (the agent's step), apply the operator's
/// decisions that a closing left `decided`, as a normal apply does (the
/// same [`super::settle_decided`]). One that cannot be applied any more is
/// kept in a dated file with the reason, its record closed, and counted in
/// the closed return's notice. Rows that then need nothing of the operator
/// are dropped.
pub(super) async fn settle(ws: &Path, local_node: &str, pool: &sqlx::SqlitePool) -> Result<()> {
    let has: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE name = 'superseded_notices')").fetch_one(pool).await?;
    if !has {
        return Ok(());
    }
    let decided: Vec<(String, String, Option<String>, Option<String>)> = sqlx::query_as(
        "SELECT h.id, h.db, h.action, h.forward FROM held_records h JOIN returns r ON r.id = h.return_id
          WHERE h.state = 'decided' AND r.closed_at IS NOT NULL AND r.closed_reason LIKE 'superseded:%'",
    )
    .fetch_all(pool)
    .await?;
    for (id, db, action, forward) in decided {
        // A decision of an earlier primary carries no forward here: the
        // cloned decision table has it (as the step does).
        if forward.is_none() && action.as_deref() != Some(super::Action::KeepPrimary.word()) {
            if let Some(f) = super::stored_forward(ws, &db, &id).await {
                sqlx::query("UPDATE held_records SET forward = ?2 WHERE id = ?1").bind(&id).bind(f).execute(pool).await?;
            }
        }
        if let Err(e) = super::settle_decided(ws, pool, &id).await {
            tracing::warn!(record = %id, err = %format!("{e:#}"), "swarm agent: a decision in a closed return could not be applied; it is kept");
        }
    }
    // A failed apply leaves the record waiting for the operator: in a
    // closed return nothing would list it, so it is kept and closed.
    let failed: Vec<(String, i64, String, String, Option<String>)> = sqlx::query_as(
        "SELECT h.id, h.return_id, r.node, h.record, h.error FROM held_records h JOIN returns r ON r.id = h.return_id
          WHERE h.state = 'operator' AND r.closed_at IS NOT NULL AND r.closed_reason LIKE 'superseded:%' ORDER BY h.return_id, h.id",
    )
    .fetch_all(pool)
    .await?;
    let mut by_return: std::collections::BTreeMap<i64, (String, Vec<(String, String, Option<String>)>)> = Default::default();
    for (id, ret, node, record, error) in failed {
        by_return.entry(ret).or_insert_with(|| (node, Vec::new())).1.push((id, record, error));
    }
    for (ret, (node, records)) in by_return {
        let now = chrono::Utc::now();
        let doc = serde_json::json!({
            "closed_at": now.to_rfc3339(),
            "return": ret,
            "node": node,
            "kept": "the operator's decisions in a return closed because a later serving term interrupted it, which could not be applied on this node",
            "records": records.iter().map(|(rid, text, why)| record_doc(rid, "decided", text, why.as_deref())).collect::<Vec<_>>(),
        });
        let dir = ws.join(STALE_DIR);
        std::fs::create_dir_all(&dir)?;
        let file = dir.join(format!("superseded-decisions-{}-{}-{ret}.json", now.format("%Y%m%dT%H%M%S%.3fZ"), local_node));
        role::write_private(&file, &serde_json::to_vec_pretty(&doc)?)?;
        use sqlx::Connection as _;
        let mut conn = pool.acquire().await?;
        let mut txn = conn.begin_with("BEGIN IMMEDIATE").await?;
        for (rid, _, why) in &records {
            sqlx::query(
                "UPDATE held_records SET state = 'applied', action = 'keep-primary', decided_by = NULL, applied_at = ?2,
                        error = ?3, forward = NULL, inverse = NULL WHERE id = ?1 AND state = 'operator'",
            )
            .bind(rid)
            .bind(now.timestamp_millis())
            .bind(format!("superseded; the operator's decision could not be applied: {}", why.as_deref().unwrap_or("unknown")).chars().take(500).collect::<String>())
            .execute(&mut *txn)
            .await?;
        }
        let ids: Vec<&str> = records.iter().map(|(r, _, _)| r.as_str()).collect();
        let n = sqlx::query("UPDATE superseded_notices SET decided_file = ?2 WHERE return_id = ?1")
            .bind(ret)
            .bind(rel(ws, &file))
            .execute(&mut *txn)
            .await?
            .rows_affected();
        if n == 0 {
            // Its notice was already sent (a worker's, before it served):
            // the failed decisions are a problem of their own.
            sqlx::query(
                "INSERT OR IGNORE INTO superseded_notices (key, return_id, node, returns, kept, file, decided_ids, decided_file, at_wall)
                 VALUES (?1, ?2, ?3, 1, 0, NULL, ?4, ?5, ?6)",
            )
            .bind(format!("{}:decisions", key_for(local_node, ret)))
            .bind(ret)
            .bind(&node)
            .bind(serde_json::to_string(&ids)?)
            .bind(rel(ws, &file))
            .bind(now.timestamp_millis())
            .execute(&mut *txn)
            .await?;
        }
        txn.commit().await?;
    }
    // Rows that need nothing of the operator any more: nothing kept, every
    // decision applied.
    for o in read_owed(pool, true).await? {
        if o.0.kept == 0 && o.0.failed == 0 && o.0.waiting == 0 {
            sqlx::query("DELETE FROM superseded_notices WHERE key = ?1").bind(&o.0.key).execute(pool).await?;
        }
    }
    Ok(())
}

/// Every row with its counts; the bool: whether it is due (it needs the
/// operator now).
async fn read_owed(pool: &sqlx::SqlitePool, serving: bool) -> Result<Vec<(SupersededOwed, bool)>> {
    let rows: Vec<(String, String, i64, i64, Option<String>, String, Option<String>)> =
        sqlx::query_as("SELECT key, node, returns, kept, file, decided_ids, decided_file FROM superseded_notices ORDER BY at_wall, key")
            .fetch_all(pool)
            .await?;
    let mut out = Vec::new();
    for (key, node, returns, kept, file, decided_ids, decided_file) in rows {
        let ids: Vec<String> = serde_json::from_str(&decided_ids).unwrap_or_default();
        let (mut applied, mut failed, mut waiting) = (0u64, 0u64, 0u64);
        for id in &ids {
            let row: Option<(String, Option<String>)> = sqlx::query_as("SELECT state, decided_by FROM held_records WHERE id = ?1")
                .bind(id)
                .fetch_optional(pool)
                .await?;
            match row {
                Some((state, _)) if state == "decided" || state == "operator" => waiting += 1,
                Some((state, Some(_))) if state == "applied" => applied += 1,
                Some(_) => failed += 1,
                // Moved to a reopened return: no longer this notice's.
                None => {}
            }
        }
        let o = SupersededOwed {
            key,
            return_node: node,
            returns: returns.max(0) as u64,
            kept: kept.max(0) as u64,
            file,
            applied,
            failed,
            waiting,
            decided_file,
        };
        // The serving node applies waiting decisions first; a worker cannot,
        // and says how many wait.
        let due = (o.kept > 0 || o.failed > 0) && !(serving && o.waiting > 0);
        out.push((o, due));
    }
    Ok(out)
}

/// The notices this node owes now (its needs-you lines, its report).
pub async fn owed(ws: &Path) -> Result<Vec<SupersededOwed>> {
    let path = ws.join(crate::swarm::store::DB_PATH);
    if !path.exists() {
        return Ok(Vec::new());
    }
    let serving = super::return_state::serving(ws);
    let pool = crate::db::open_read_only(&path).await?;
    let r = async {
        let has: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE name = 'superseded_notices')").fetch_one(&pool).await?;
        if !has {
            return Ok(Vec::new());
        }
        Ok(read_owed(&pool, serving).await?.into_iter().filter(|(_, due)| *due).map(|(o, _)| o).collect())
    }
    .await;
    pool.close().await;
    r
}

/// Every key this node still owes (due or not), for the sent check.
pub async fn owed_keys(ws: &Path) -> Result<Vec<String>> {
    let path = ws.join(crate::swarm::store::DB_PATH);
    if !path.exists() {
        return Ok(Vec::new());
    }
    let pool = crate::db::open_read_only(&path).await?;
    let r = async {
        let has: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE name = 'superseded_notices')").fetch_one(&pool).await?;
        if !has {
            return Ok(Vec::new());
        }
        Ok(sqlx::query_scalar("SELECT key FROM superseded_notices").fetch_all(&pool).await?)
    }
    .await;
    pool.close().await;
    r
}

/// Drop the owed notices whose message the queue shows sent (on a worker,
/// its cloned copy of the primary's queue).
pub async fn sent(ws: &Path, keys: &[String]) -> Result<()> {
    if keys.is_empty() {
        return Ok(());
    }
    let pool = crate::swarm::store::open(ws).await?;
    let r = async {
        for k in keys {
            sqlx::query("DELETE FROM superseded_notices WHERE key = ?1").bind(k).execute(&pool).await?;
        }
        anyhow::Ok(())
    }
    .await;
    pool.close().await;
    r
}

/// The text of one owed notice (`{node}`: the closing node, `{link}`), from
/// its closed words and counts only. None when a part is not well formed.
pub fn text(o: &SupersededOwed) -> Option<String> {
    let path_ok = |f: &str| !f.is_empty() && f.len() <= 200 && f.bytes().all(|c| c.is_ascii_alphanumeric() || matches!(c, b'/' | b'.' | b'-' | b'_'));
    let node_ok = o.return_node.is_empty() || (o.return_node.len() <= 64 && o.return_node.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'-' || c == b'_'));
    if !node_ok {
        return None;
    }
    let file = o.file.as_deref().filter(|f| path_ok(f)).unwrap_or(STALE_DIR);
    let decided_file = o.decided_file.as_deref().filter(|f| path_ok(f)).unwrap_or(STALE_DIR);
    // Rule B: a return closed because it had no base at all.
    if o.key.contains(&format!(":{NO_BASE}")) {
        let who = if o.return_node.is_empty() { "{node}".to_string() } else { o.return_node.clone() };
        return Some(format!(
            "Nucleus needs you to look: {who}'s return had no common base with the primary's data, so the primary's copy stays; {} record(s) of {who} that differ from it are kept in {file} on {who}. Nothing was asked. {{link}}",
            o.kept
        ));
    }
    let whose = if o.return_node.is_empty() { format!("{} return(s)", o.returns.max(1)) } else { format!("{}'s return", o.return_node) };
    let mut t = if o.kept > 0 {
        format!("Nucleus needs you to look: {} record(s) of {whose}, interrupted by a later serving term, were not applied on {{node}}; they are kept in {file}.", o.kept)
    } else {
        format!("Nucleus needs you to look: {whose} was interrupted by a later serving term on {{node}}.")
    };
    let mut parts = Vec::new();
    if o.applied > 0 {
        parts.push(format!("{} were applied", o.applied));
    }
    if o.failed > 0 {
        parts.push(format!("{} could not be applied and are kept in {decided_file} with the reason", o.failed));
    }
    if o.waiting > 0 {
        parts.push(format!("{} are not applied yet (they are applied when {{node}} serves)", o.waiting));
    }
    if !parts.is_empty() {
        t.push_str(&format!(" Of your decisions in it, {}.", parts.join(", ")));
    }
    t.push_str(" {link}");
    Some(t)
}

/// The reason recorded when the projection of serving term `term` closes a
/// return.
pub fn reason_for_term(term: i64) -> String {
    format!(
        "superseded: interrupted by serving term {term} (the returning node's later return sends again what is still open on its side; this node's own rows are the current data)"
    )
}

/// The reason recorded when the reporter's start closes a return an earlier
/// build left open and inactive.
pub const AT_START: &str =
    "superseded: inactive since a later serving term (left open by an earlier build; closed at the reporter's start)";

/// At the reporter's start: close the open, inactive returns an earlier
/// build left behind (any role), the same way.
pub async fn close_at_start(ws: &Path) -> Result<Closed> {
    if !ws.join(crate::swarm::store::DB_PATH).exists() {
        return Ok(Closed::default());
    }
    let local = role::Local::load(ws)?;
    let pool = crate::swarm::store::open(ws).await?;
    // Migration invalidates a projection inherited from a legacy build.
    // Rebuild it immediately when the stored answer still names this node.
    super::return_state::refresh(ws, &pool).await?;
    let r = async {
        use sqlx::Connection as _;
        let mut conn = pool.acquire().await?;
        let mut txn = conn.begin_with("BEGIN IMMEDIATE").await?;
        let now = chrono::Utc::now().timestamp_millis();
        let closed = match super::return_state::serving_answer(ws) {
            Some(answer) => super::return_state::archive_removed(&mut txn, &answer, ws, AT_START, now).await?,
            None => close_inactive(&mut txn, ws, &local.node, AT_START, now).await?,
        };
        // The owed notices of the build before this one (a JSON file that a
        // crash could lose) become rows of the table, once.
        let marker: Vec<serde_json::Value> = std::fs::read_to_string(ws.join(MARKER)).ok().and_then(|t| serde_json::from_str(&t).ok()).unwrap_or_default();
        for k in &marker {
            let (Some(key), Some(records)) = (k["key"].as_str(), k["records"].as_u64()) else { continue };
            sqlx::query(
                "INSERT OR IGNORE INTO superseded_notices (key, return_id, node, returns, kept, file, decided_ids, decided_file, at_wall)
                 VALUES (?1, 0, '', ?2, ?3, ?4, '[]', NULL, ?5)",
            )
            .bind(key)
            .bind(k["returns"].as_i64().unwrap_or(1))
            .bind(records as i64)
            .bind(k["file"].as_str())
            .bind(k["at_wall"].as_i64().unwrap_or(now))
            .execute(&mut *txn)
            .await?;
        }
        txn.commit().await?;
        if !marker.is_empty() || ws.join(MARKER).exists() {
            let _ = std::fs::remove_file(ws.join(MARKER));
        }
        anyhow::Ok(closed)
    }
    .await;
    pool.close().await;
    r
}

#[cfg(test)]
mod tests;
