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
use std::path::{Path, PathBuf};

use anyhow::Result;
use serde::{Deserialize, Serialize};
use sqlx::SqliteConnection;

use super::stale::STALE_DIR;
use crate::swarm::role;

/// The notices that wait to be sent (one per closing that kept records).
pub const MARKER: &str = "memory/swarm/superseded-returns.json";

/// One closing that kept records: the one notice it owes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Kept {
    /// The notice's key (`swarm:superseded:<node>:<time>`).
    pub key: String,
    /// The file, relative to the workspace.
    pub file: String,
    pub records: u64,
    pub returns: u64,
    pub at_wall: i64,
}

/// What one closing did.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Closed {
    /// (return id, node, term) of each return closed.
    pub returns: Vec<(i64, String, Option<i64>)>,
    /// The file, when records were kept.
    pub file: Option<PathBuf>,
    pub kept: u64,
}

/// Close every open return that is not active on this node, inside the
/// caller's transaction. `reason` is recorded on each.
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
    for (id, node, term) in &rows {
        if node == local_node {
            continue;
        }
        let records: Vec<(String, String, String)> =
            sqlx::query_as("SELECT id, state, record FROM held_records WHERE return_id = ?1 AND state <> 'applied' ORDER BY at_wall, id")
                .bind(id)
                .fetch_all(&mut *txn)
                .await?;
        if records.is_empty() {
            continue;
        }
        kept.push(serde_json::json!({
            "return": id,
            "node": node,
            "term": term,
            "records": records.iter().map(|(rid, state, text)| serde_json::json!({
                "id": rid,
                "state": state,
                "record": serde_json::from_str::<serde_json::Value>(text).unwrap_or_else(|_| serde_json::Value::String(text.clone())),
            })).collect::<Vec<_>>(),
        }));
        out.kept += records.len() as u64;
    }
    // The file first: a closing whose records cannot be kept does not
    // happen (the transaction is not committed).
    if !kept.is_empty() {
        let when = chrono::DateTime::from_timestamp_millis(now).unwrap_or_else(chrono::Utc::now);
        let doc = serde_json::json!({
            "closed_at": when.to_rfc3339(),
            "reason": reason,
            "kept": "the returning node's records that were not applied on this node; this node's rows stayed as they were",
            "who_wrote": "not recorded: every record not applied is kept",
            "returns": kept,
        });
        let dir = ws.join(STALE_DIR);
        std::fs::create_dir_all(&dir)?;
        let file = dir.join(format!("superseded-{}-{}.json", when.format("%Y%m%dT%H%M%S%.3fZ"), local_node));
        role::write_private(&file, &serde_json::to_vec_pretty(&doc)?)?;
        out.file = Some(file);
    }
    for (id, node, term) in rows {
        sqlx::query(
            "UPDATE held_records SET state = 'applied', action = 'keep-primary', decided_by = NULL,
                    decided_at = ?2, applied_at = ?2, error = ?3, forward = NULL, inverse = NULL
              WHERE return_id = ?1 AND state <> 'applied'",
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
        out.returns.push((id, node, term));
    }
    Ok(out)
}

/// After the transaction committed: the one notice this closing owes.
pub(super) fn owe_notice(ws: &Path, local_node: &str, closed: &Closed, now: i64) {
    let Some(file) = &closed.file else { return };
    let rel = file.strip_prefix(ws).unwrap_or(file).display().to_string();
    let mut all = pending(ws);
    all.push(Kept {
        key: format!("swarm:superseded:{local_node}:{now}"),
        file: rel,
        records: closed.kept,
        returns: closed.returns.iter().filter(|(_, n, _)| n != local_node).count() as u64,
        at_wall: now,
    });
    let _ = save(ws, &all);
}

/// The notices still owed.
pub fn pending(ws: &Path) -> Vec<Kept> {
    std::fs::read_to_string(ws.join(MARKER)).ok().and_then(|t| serde_json::from_str(&t).ok()).unwrap_or_default()
}

fn save(ws: &Path, all: &[Kept]) -> Result<()> {
    if all.is_empty() {
        match std::fs::remove_file(ws.join(MARKER)) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(e.into()),
            _ => return Ok(()),
        }
    }
    role::write_private(&ws.join(MARKER), &serde_json::to_vec(all)?)
}

/// Drop the owed notices whose message was sent.
pub fn sent(ws: &Path, keys: &[String]) -> Result<()> {
    let all = pending(ws);
    let left: Vec<Kept> = all.iter().filter(|k| !keys.contains(&k.key)).cloned().collect();
    if left.len() != all.len() {
        save(ws, &left)?;
    }
    Ok(())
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
    let r = async {
        use sqlx::Connection as _;
        let mut conn = pool.acquire().await?;
        let mut txn = conn.begin_with("BEGIN IMMEDIATE").await?;
        let now = chrono::Utc::now().timestamp_millis();
        let closed = close_inactive(&mut txn, ws, &local.node, AT_START, now).await?;
        txn.commit().await?;
        owe_notice(ws, &local.node, &closed, now);
        anyhow::Ok(closed)
    }
    .await;
    pool.close().await;
    r
}

#[cfg(test)]
mod tests;
