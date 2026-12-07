//! Operation ids (ADR-051, "Operation ids and the three outcomes").
//!
//! Every change the Mac sends to the homelab carries an operation id that
//! the Mac made. The ledger records each applied operation in the table
//! `operations`, in the same transaction as the change itself, with the
//! SHA-256 of the operation's content (command and input):
//!
//! - the same id with the same content again returns the stored result and
//!   changes nothing;
//! - the same id with other content is refused ([`OperationReused`]); a
//!   pending file in that state moves to `failed/`, it is never dropped;
//! - an id the Mac gave up on ([`resolve`] with `give_up`) is recorded as
//!   `given_up`, so the operation cannot be applied after the Mac reported
//!   it as not made ([`OperationGivenUp`]).
//!
//! A refusal by the list's rules is not recorded: it changed nothing, and
//! a later question about the id finds no row.
use anyhow::{Context, Result};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest as _, Sha256};
use sqlx::{SqliteConnection, SqlitePool};

/// The operation id was used before for different content.
#[derive(Debug, thiserror::Error)]
#[error("the operation id {0} was used before for a different change; this change was not made")]
pub struct OperationReused(pub String);

/// The sender gave the operation up before it arrived.
#[derive(Debug, thiserror::Error)]
#[error("the operation {0} was given up by its sender before it arrived (it was reported as not made); it was not made now either")]
pub struct OperationGivenUp(pub String);

/// One operation as the caller names it.
#[derive(Debug, Clone)]
pub struct Op<'a> {
    pub id: &'a str,
    /// The command name, for the record.
    pub command: &'a str,
    /// The operation's content; its digest identifies the operation.
    pub payload: &'a Value,
    /// When the sender asked for it.
    pub requested_at: DateTime<Utc>,
}

/// `value` with every object's keys in sorted order, so equal content has
/// equal text whatever the key order of the input was.
pub fn canonical(value: &Value) -> Value {
    match value {
        Value::Object(map) => {
            let mut keys: Vec<&String> = map.keys().collect();
            keys.sort();
            let mut out = serde_json::Map::new();
            for key in keys {
                out.insert(key.clone(), canonical(&map[key]));
            }
            Value::Object(out)
        }
        Value::Array(items) => Value::Array(items.iter().map(canonical).collect()),
        other => other.clone(),
    }
}

/// SHA-256 of the command and its canonical content.
pub fn digest(command: &str, payload: &Value) -> String {
    let text = serde_json::json!({"command": command, "payload": canonical(payload)}).to_string();
    Sha256::digest(text.as_bytes()).iter().map(|b| format!("{b:02x}")).collect()
}

fn stamp(time: DateTime<Utc>) -> String {
    time.to_rfc3339_opts(chrono::SecondsFormat::Micros, true)
}

pub(crate) fn check_id(id: &str) -> Result<()> {
    if id.trim().is_empty() || id.len() > 100 || id.contains('\0') {
        return Err(super::Refused("an operation id has 1 to 100 bytes".into()).into());
    }
    Ok(())
}

/// The stored row of an operation.
struct Stored {
    payload_sha256: Option<String>,
    outcome: String,
    result: Option<String>,
}

async fn stored(conn: &mut SqliteConnection, id: &str) -> Result<Option<Stored>> {
    let row: Option<(Option<String>, String, Option<String>)> =
        sqlx::query_as("SELECT payload_sha256, outcome, result FROM operations WHERE op_id = ?")
            .bind(id)
            .fetch_optional(&mut *conn)
            .await?;
    Ok(row.map(|(payload_sha256, outcome, result)| Stored { payload_sha256, outcome, result }))
}

/// Run `change` in one `BEGIN IMMEDIATE` transaction. With `op`, the
/// operation table is read first in the same transaction (a repeat returns
/// the stored result, other content or a given-up id is refused) and the
/// applied operation is recorded before the commit. A failed `change`
/// rolls everything back and records nothing.
pub(crate) async fn run<F>(db: &SqlitePool, op: Option<Op<'_>>, change: F) -> Result<Value>
where
    F: AsyncFnOnce(&mut SqliteConnection) -> Result<Value>,
{
    let mut tx = db.begin_with("BEGIN IMMEDIATE").await?;
    super::handover::refuse_if_handed_over(&mut tx).await?;
    let digest = match &op {
        Some(op) => {
            check_id(op.id)?;
            let digest = digest(op.command, op.payload);
            if let Some(found) = stored(&mut tx, op.id).await? {
                if found.outcome == "given_up" {
                    return Err(OperationGivenUp(op.id.to_owned()).into());
                }
                if found.payload_sha256.as_deref() != Some(digest.as_str()) {
                    return Err(OperationReused(op.id.to_owned()).into());
                }
                let result: Value = serde_json::from_str(found.result.as_deref().unwrap_or("null"))
                    .context("reading the stored result of the operation")?;
                tx.commit().await?;
                return Ok(result);
            }
            Some(digest)
        }
        None => None,
    };
    let result = change(&mut tx).await?;
    if let (Some(op), Some(digest)) = (&op, digest) {
        sqlx::query(
            "INSERT INTO operations(op_id, command, payload_sha256, outcome, result, requested_at, recorded_at)
             VALUES (?,?,?,'applied',?,?,?)",
        )
        .bind(op.id)
        .bind(op.command)
        .bind(digest)
        .bind(result.to_string())
        .bind(stamp(op.requested_at))
        .bind(stamp(Utc::now()))
        .execute(&mut *tx)
        .await?;
    }
    tx.commit().await?;
    Ok(result)
}

/// What the ledger knows about an operation id.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, ts_rs::TS)]
#[ts(export, rename = "OperationResolution")]
pub struct Resolution {
    pub op_id: String,
    /// `applied`, `not_applied` (given up, so it can no longer be applied)
    /// or `unknown` (no record yet; only from a question that does not give
    /// up, or from the snapshot).
    pub outcome: String,
    /// For `applied`: the stored result.
    #[ts(optional, type = "unknown")]
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub result: Option<Value>,
}

/// Answer for each id. With `give_up`, an id without a record is recorded
/// as `given_up` in the same transaction, so the answer `not_applied` stays
/// true: the operation, if it arrives later, is refused. Without
/// `give_up`, an id without a record is `unknown` and nothing is written.
pub async fn resolve(db: &SqlitePool, ids: &[String], give_up: bool) -> Result<Vec<Resolution>> {
    if ids.is_empty() {
        return Ok(Vec::new());
    }
    let mut conn = if give_up { db.begin_with("BEGIN IMMEDIATE").await? } else { db.begin().await? };
    if give_up {
        super::handover::refuse_if_handed_over(&mut conn).await?;
    }
    let mut out = Vec::new();
    for id in ids {
        check_id(id)?;
        let resolution = match stored(&mut conn, id).await? {
            Some(found) if found.outcome == "applied" => Resolution {
                op_id: id.clone(),
                outcome: "applied".into(),
                result: found.result.as_deref().map(serde_json::from_str).transpose()?,
            },
            Some(_) => Resolution { op_id: id.clone(), outcome: "not_applied".into(), result: None },
            None if give_up => {
                sqlx::query(
                    "INSERT INTO operations(op_id, command, payload_sha256, outcome, result, requested_at, recorded_at)
                     VALUES (?, 'unknown', NULL, 'given_up', NULL, NULL, ?)",
                )
                .bind(id)
                .bind(stamp(Utc::now()))
                .execute(&mut *conn)
                .await?;
                Resolution { op_id: id.clone(), outcome: "not_applied".into(), result: None }
            }
            None => Resolution { op_id: id.clone(), outcome: "unknown".into(), result: None },
        };
        out.push(resolution);
    }
    conn.commit().await?;
    Ok(out)
}

/// The ids among `ids` that the ledger applied.
pub(crate) async fn applied_among(conn: &mut SqliteConnection, ids: &[String]) -> Result<Vec<String>> {
    let mut found = Vec::new();
    for id in ids {
        let hit: Option<String> =
            sqlx::query_scalar("SELECT op_id FROM operations WHERE op_id = ? AND outcome = 'applied'")
                .bind(id)
                .fetch_optional(&mut *conn)
                .await?;
        found.extend(hit);
    }
    Ok(found)
}

/// [`resolve`] without giving up, on a read-only copy (the snapshot).
pub(crate) async fn known(conn: &mut SqliteConnection, ids: &[String]) -> Result<Vec<Resolution>> {
    let mut out = Vec::new();
    for id in ids {
        let resolution = match stored(conn, id).await? {
            Some(found) if found.outcome == "applied" => Resolution {
                op_id: id.clone(),
                outcome: "applied".into(),
                result: found.result.as_deref().map(serde_json::from_str).transpose()?,
            },
            Some(_) => Resolution { op_id: id.clone(), outcome: "not_applied".into(), result: None },
            None => Resolution { op_id: id.clone(), outcome: "unknown".into(), result: None },
        };
        out.push(resolution);
    }
    Ok(out)
}
