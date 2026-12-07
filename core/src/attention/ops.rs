//! Operation ids (ADR-051, "Operation ids").
//!
//! Every change the Mac sends to the homelab carries an operation id that
//! the Mac made. The ledger records each applied operation in the table
//! `operations`, in the same transaction as the change itself, with the
//! SHA-256 of the operation's content (command and input):
//!
//! - the same id with the same content again returns the stored result and
//!   changes nothing, so the Mac can send a change again after a lost reply;
//! - the same id with other content is refused ([`OperationReused`]).
//!
//! A refusal by the list's rules is not recorded: it changed nothing.
//!
//! The Mac keeps no record of an operation. It repeats an unanswered
//! change with the same id only inside the same command, a few seconds, so
//! a record older than [`KEEP_FOR`] is never asked for again and the
//! homelab job deletes it ([`prune`]).
use anyhow::{Context, Result};
use chrono::{DateTime, TimeDelta, Utc};
use serde_json::Value;
use sha2::{Digest as _, Sha256};
use sqlx::{SqliteConnection, SqlitePool};

/// How long the record of an operation is kept.
pub const KEEP_FOR: TimeDelta = TimeDelta::days(30);

/// The operation id was used before for different content.
#[derive(Debug, thiserror::Error)]
#[error("the operation id {0} was used before for a different change; this change was not made")]
pub struct OperationReused(pub String);

/// One operation as the caller names it.
#[derive(Debug, Clone)]
pub struct Op<'a> {
    pub id: &'a str,
    /// The command name, for the record.
    pub command: &'a str,
    /// The operation's content; its digest identifies the operation.
    pub payload: &'a Value,
    /// When the sender asked for it (recorded, not part of the digest).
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

/// Run `change` in one `BEGIN IMMEDIATE` transaction. With `op`, the
/// operation table is read first in the same transaction (a repeat returns
/// the stored result, other content is refused) and the applied operation
/// is recorded before the commit. A failed `change` rolls everything back
/// and records nothing.
pub(crate) async fn run<F>(db: &SqlitePool, op: Option<Op<'_>>, change: F) -> Result<Value>
where
    F: AsyncFnOnce(&mut SqliteConnection) -> Result<Value>,
{
    let mut tx = super::begin_write(db).await?;
    let digest = match &op {
        Some(op) => {
            check_id(op.id)?;
            let digest = digest(op.command, op.payload);
            if let Some((stored_digest, result)) = stored_in(&mut tx, op.id).await? {
                if stored_digest != digest {
                    return Err(OperationReused(op.id.to_owned()).into());
                }
                let result: Value =
                    serde_json::from_str(&result).context("reading the stored result of the operation")?;
                tx.commit().await?;
                return Ok(result);
            }
            Some(digest)
        }
        None => None,
    };
    let result = change(&mut tx).await?;
    if let (Some(op), Some(digest)) = (&op, digest) {
        record_in(&mut tx, op.id, op.command, &digest, &result, op.requested_at).await?;
    }
    tx.commit().await?;
    Ok(result)
}

/// The stored digest and result text of the operation `id`, read inside the
/// caller's transaction.
pub(crate) async fn stored_in(conn: &mut SqliteConnection, id: &str) -> Result<Option<(String, String)>> {
    Ok(sqlx::query_as("SELECT payload_sha256, result FROM operations WHERE op_id = ?")
        .bind(id)
        .fetch_optional(&mut *conn)
        .await?)
}

/// Record the applied operation `id` inside the caller's transaction. The
/// filing of an offline note records the add that the note carries this
/// way, with the digest the Mac computed for that add.
pub(crate) async fn record_in(
    conn: &mut SqliteConnection,
    id: &str,
    command: &str,
    digest: &str,
    result: &Value,
    requested_at: DateTime<Utc>,
) -> Result<()> {
    check_id(id)?;
    sqlx::query(
        "INSERT INTO operations(op_id, command, payload_sha256, result, requested_at, recorded_at)
         VALUES (?,?,?,?,?,?)",
    )
    .bind(id)
    .bind(command)
    .bind(digest)
    .bind(result.to_string())
    .bind(stamp(requested_at))
    .bind(stamp(Utc::now()))
    .execute(&mut *conn)
    .await?;
    Ok(())
}

/// The operation id of an add. An add with a source key (the dashboard's
/// form sends one per form) gets an id derived from its source and key, so
/// the same request sent again, also after it was written as an offline
/// note and filed from it, is the same operation. Any other add gets a new
/// id.
pub fn add_op_id(source: &str, source_key: Option<&str>) -> String {
    match source_key {
        Some(key) => {
            let digest: String = Sha256::digest(format!("{source}\0{key}").as_bytes())
                .iter()
                .map(|b| format!("{b:02x}"))
                .collect();
            format!("add-{}", &digest[..40])
        }
        None => uuid::Uuid::new_v4().to_string(),
    }
}

/// What the ledger knows about `id`, without writing: `{"op_id", "outcome":
/// "applied", "result"}` or `{"op_id", "outcome": "unknown"}`.
pub async fn status(db: &SqlitePool, id: &str) -> Result<Value> {
    check_id(id)?;
    let result: Option<String> = sqlx::query_scalar("SELECT result FROM operations WHERE op_id = ?")
        .bind(id)
        .fetch_optional(db)
        .await?;
    Ok(match result {
        Some(text) => serde_json::json!({
            "op_id": id,
            "outcome": "applied",
            "result": serde_json::from_str::<Value>(&text).context("reading the stored result of the operation")?,
        }),
        None => serde_json::json!({"op_id": id, "outcome": "unknown"}),
    })
}

/// Delete the records of operations recorded before `now - KEEP_FOR`.
/// Returns the number deleted.
pub async fn prune(db: &SqlitePool, now: DateTime<Utc>) -> Result<u64> {
    let mut tx = super::begin_write(db).await?;
    let deleted = sqlx::query("DELETE FROM operations WHERE recorded_at < ?")
        .bind(stamp(now - KEEP_FOR))
        .execute(&mut *tx)
        .await?
        .rows_affected();
    tx.commit().await?;
    Ok(deleted)
}
