//! Reconciliation of queued work after a snapshot restore (ADR-043 §4,
//! review H5).
//!
//! A restore brings back the queue rows of the snapshot. An action that a
//! row describes may have happened after the snapshot (a Discord message
//! posted, a reminder fired, a task run, a WhatsApp notice queued): the
//! restored row shows it as still to do, and the restarted services would
//! do it again.
//!
//! The evidence is the copy of the live database that the rollback saved
//! just before the restore (`replaced-dbs/`): it holds the completion
//! receipts (`status = 'sent'`, `message_id`, `last_fired_at`, the outbound
//! row of a notice). For each queue table a [`Rule`] says how a row is
//! matched and when the saved row proves the action happened; then the
//! restored row takes the saved row's completion columns ("marked done"),
//! and a receipt row missing from the restored database is copied back.
//! When the saved row shows the action in flight with no receipt (a send
//! attempted, a task running), the outcome is unknown: the restored row is
//! held (set to the table's code-owned held state, which its consumer never
//! runs again) and listed for the operator.
//!
//! The writers are stopped and the restore gate is closed while this runs,
//! so no queue is processed before it ends. `memory/whatsapp.db` (the
//! outbound queue the WhatsApp bot drains) is never restored; producers that
//! queue into it with a dedup key (tasks, work notices, alerts) cannot queue
//! a message twice.

use crate::schema::open_existing;
use crate::snapshot::q;
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::path::Path;

/// How one queue table is reconciled.
#[derive(Debug, Clone, Copy)]
pub struct Rule {
    pub db: &'static str,
    pub table: &'static str,
    /// Columns that identify a row in both versions.
    pub key: &'static [&'static str],
    /// SQL on the saved row `p` and the restored row `r`: the action
    /// happened after the snapshot, and the saved row records it.
    pub done: &'static str,
    /// Columns the restored row takes from the saved row when `done`.
    /// Columns missing from either version are skipped. Empty: every column
    /// both versions have, except the key.
    pub carry: &'static [&'static str],
    /// Copy a saved row that the restored database does not have when this
    /// SQL on the saved row `p` holds (a receipt).
    pub insert_missing: Option<&'static str>,
    /// SQL on `p` and `r`: the outcome is unknown, so the restored row is
    /// held. Checked only for rows that are not `done`.
    pub uncertain: Option<&'static str>,
    /// The SET clause that holds a row (code-owned text, `{why}` is the
    /// reason).
    pub hold: Option<&'static str>,
}

const HELD_WHY: &str = "held after a snapshot restore (ADR-043): the action may have happened after the snapshot; check it and redo it by hand if needed";

/// The queue tables of the registered databases. Tables a rule names that
/// do not exist in a database are skipped.
pub const RULES: &[Rule] = &[
    // Discord posts of task results (core/src/tasks.rs `outbox_send`).
    // `unknown` is the outbox's own "never sent again" state.
    Rule {
        db: "memory/tasks.db",
        table: "task_outbox",
        key: &["key"],
        done: "p.status IN ('sent', 'unknown') AND r.status NOT IN ('sent', 'unknown')",
        carry: &["status", "message_id", "attempts", "last_error", "sent_at"],
        insert_missing: Some("p.status IN ('sent', 'unknown')"),
        uncertain: Some("p.status = 'pending' AND p.attempts > r.attempts"),
        hold: Some("status = 'unknown', last_error = '{why}'"),
    },
    // Tasks: a task that finished, or whose result was delivered, after the
    // snapshot is not run or delivered again.
    Rule {
        db: "memory/tasks.db",
        table: "tasks",
        key: &["id"],
        done: "(p.status IN ('done', 'failed', 'cancelled', 'interrupted') AND r.status IN ('queued', 'running'))
               OR (p.delivered_at IS NOT NULL AND r.delivered_at IS NULL)
               OR (p.delivery_queued_at IS NOT NULL AND r.delivery_queued_at IS NULL)",
        carry: &[],
        insert_missing: None,
        uncertain: Some("p.status = 'running' AND r.status IN ('queued', 'running')"),
        hold: Some("status = 'interrupted', error = '{why}', finished_at = strftime('%Y-%m-%dT%H:%M:%fZ', 'now')"),
    },
    // Reminders: a fire after the snapshot moved last_fired_at.
    Rule {
        db: "memory/reminders.db",
        table: "reminders",
        key: &["id"],
        done: "COALESCE(p.last_fired_at, '') > COALESCE(r.last_fired_at, '')",
        carry: &["status", "next_fire_at", "last_fired_at", "paused_until"],
        insert_missing: None,
        uncertain: None,
        hold: None,
    },
    Rule {
        db: "memory/reminders.db",
        table: "reminder_channels",
        key: &["reminder_id", "channel"],
        done: "r.status = 'pending' AND p.status != 'pending'",
        carry: &["status", "attempts", "last_error", "last_attempt_at"],
        insert_missing: None,
        uncertain: Some("r.status = 'pending' AND p.status = 'pending' AND p.attempts > r.attempts"),
        hold: Some("status = 'failed', last_error = '{why}'"),
    },
    Rule {
        db: "memory/reminders.db",
        table: "reminder_fires",
        key: &["id"],
        done: "0",
        carry: &[],
        insert_missing: Some("1"),
        uncertain: None,
        hold: None,
    },
    // Work notices: a notice queued into whatsapp.db after the snapshot.
    Rule {
        db: "memory/work.db",
        table: "item_messages",
        key: &["id"],
        done: "r.wa_state IS NULL AND p.wa_state IS NOT NULL",
        carry: &["wa_state", "wa_outbound", "wa_hold"],
        insert_missing: None,
        uncertain: None,
        hold: None,
    },
];

/// What reconciliation did in one table.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct TableReport {
    pub db: String,
    pub table: String,
    /// Restored rows marked done from the saved receipts.
    pub marked_done: u64,
    /// Receipt rows copied back.
    pub receipts_copied: u64,
    /// Rows held, with their keys, for the operator.
    pub held: Vec<String>,
}

impl TableReport {
    pub fn is_empty(&self) -> bool {
        self.marked_done == 0 && self.receipts_copied == 0 && self.held.is_empty()
    }
}

fn columns(c: &rusqlite::Connection, schema: &str, table: &str) -> Result<Vec<String>> {
    let mut stmt = c.prepare(&format!("SELECT name FROM pragma_table_info(?1, '{schema}') ORDER BY cid"))?;
    let v = stmt.query_map([table], |r| r.get::<_, String>(0))?.collect::<std::result::Result<Vec<_>, _>>()?;
    Ok(v)
}

/// Reconcile the restored database `live` (relative name `db`) against the
/// copy `saved` taken just before the restore.
pub fn reconcile_db(db: &str, live: &Path, saved: &Path) -> Result<Vec<TableReport>> {
    let mut out = Vec::new();
    let rules: Vec<&Rule> = RULES.iter().filter(|r| r.db == db).collect();
    if rules.is_empty() {
        return Ok(out);
    }
    let c = open_existing(live)?;
    c.execute("ATTACH DATABASE ?1 AS prior", [saved.to_string_lossy().as_ref()])?;
    let tx = c.unchecked_transaction()?;
    for rule in rules {
        let live_cols = columns(&tx, "main", rule.table)?;
        let prior_cols = columns(&tx, "prior", rule.table)?;
        if live_cols.is_empty() || prior_cols.is_empty() || !rule.key.iter().all(|k| live_cols.iter().any(|c| c == k) && prior_cols.iter().any(|c| c == k)) {
            continue;
        }
        let both: Vec<&String> = live_cols.iter().filter(|c| prior_cols.contains(c)).collect();
        let t = q(rule.table);
        let on = rule.key.iter().map(|k| format!("p.{0} = r.{0}", q(k))).collect::<Vec<_>>().join(" AND ");
        let on_main = rule.key.iter().map(|k| format!("p.{0} = main.{t}.{0}", q(k))).collect::<Vec<_>>().join(" AND ");
        let mut report = TableReport { db: db.to_string(), table: rule.table.to_string(), ..Default::default() };

        // Columns a predicate names must exist in both versions; a rule
        // whose predicate fails on this schema is an error, not a skip.
        let carry: Vec<String> = if rule.carry.is_empty() {
            both.iter().filter(|c| !rule.key.contains(&c.as_str())).map(|c| c.to_string()).collect()
        } else {
            rule.carry.iter().filter(|c| both.iter().any(|b| b == *c)).map(|c| c.to_string()).collect()
        };
        let done_rows = format!(
            "SELECT {keys} FROM main.{t} r JOIN prior.{t} p ON {on} WHERE {done}",
            keys = rule.key.iter().map(|k| format!("r.{}", q(k))).collect::<Vec<_>>().join(", "),
            done = rule.done
        );
        // 1. Mark done.
        if !carry.is_empty() {
            let set = carry.iter().map(|c| q(c)).collect::<Vec<_>>().join(", ");
            let n = tx
                .execute(
                    &format!(
                        "UPDATE main.{t} SET ({set}) = (SELECT {set} FROM prior.{t} p WHERE {on_main})
                          WHERE ({keys}) IN ({done_rows})",
                        keys = rule.key.iter().map(|k| q(k)).collect::<Vec<_>>().join(", ")
                    ),
                    [],
                )
                .with_context(|| format!("{db} {}: marking done", rule.table))?;
            report.marked_done = n as u64;
        }
        // 2. Hold uncertain rows.
        if let (Some(unc), Some(hold)) = (rule.uncertain, rule.hold) {
            let keys_sel = rule.key.iter().map(|k| format!("r.{}", q(k))).collect::<Vec<_>>();
            let sel = format!("SELECT {} FROM main.{t} r JOIN prior.{t} p ON {on} WHERE ({unc}) AND NOT ({})", keys_sel.join(", "), rule.done);
            let mut stmt = tx.prepare(&sel)?;
            let n = rule.key.len();
            let held: Vec<Vec<rusqlite::types::Value>> = stmt
                .query_map([], |row| (0..n).map(|i| row.get::<_, rusqlite::types::Value>(i)).collect::<std::result::Result<Vec<_>, _>>())?
                .collect::<std::result::Result<_, _>>()?;
            drop(stmt);
            let set = hold.replace("{why}", HELD_WHY);
            let where_key = rule.key.iter().enumerate().map(|(i, k)| format!("{} = ?{}", q(k), i + 1)).collect::<Vec<_>>().join(" AND ");
            for k in held {
                tx.execute(&format!("UPDATE main.{t} SET {set} WHERE {where_key}"), rusqlite::params_from_iter(k.iter()))?;
                report.held.push(k.iter().map(value_text).collect::<Vec<_>>().join("/"));
            }
        }
        // 3. Receipts missing from the restored database.
        if let Some(cond) = rule.insert_missing {
            let list = both.iter().map(|c| q(c)).collect::<Vec<_>>().join(", ");
            let plist = both.iter().map(|c| format!("p.{}", q(c))).collect::<Vec<_>>().join(", ");
            let missing = rule.key.iter().map(|k| format!("r.{0} = p.{0}", q(k))).collect::<Vec<_>>().join(" AND ");
            let n = tx
                .execute(
                    &format!(
                        "INSERT INTO main.{t} ({list}) SELECT {plist} FROM prior.{t} p
                          WHERE ({cond}) AND NOT EXISTS (SELECT 1 FROM main.{t} r WHERE {missing})"
                    ),
                    [],
                )
                .with_context(|| format!("{db} {}: copying receipts", rule.table))?;
            report.receipts_copied = n as u64;
        }
        if !report.is_empty() {
            out.push(report);
        }
    }
    tx.commit()?;
    Ok(out)
}

fn value_text(v: &rusqlite::types::Value) -> String {
    use rusqlite::types::Value;
    match v {
        Value::Null => "NULL".into(),
        Value::Integer(i) => i.to_string(),
        Value::Real(f) => f.to_string(),
        Value::Text(s) => s.clone(),
        Value::Blob(b) => format!("<{} bytes>", b.len()),
    }
}

/// The reconciliation as text lines, one per table.
pub fn describe(reports: &[TableReport]) -> String {
    reports
        .iter()
        .map(|r| {
            let mut parts = Vec::new();
            if r.marked_done > 0 {
                parts.push(format!("{} already done, marked done (not run again)", r.marked_done));
            }
            if r.receipts_copied > 0 {
                parts.push(format!("{} receipts kept", r.receipts_copied));
            }
            if !r.held.is_empty() {
                parts.push(format!("held for you, outcome unknown: {}", r.held.join(", ")));
            }
            format!("{} {}: {}", r.db, r.table, parts.join("; "))
        })
        .collect::<Vec<_>>()
        .join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;
    use rusqlite::Connection;

    const OUTBOX: &str = "CREATE TABLE task_outbox (key TEXT PRIMARY KEY, task_id TEXT NOT NULL, channel TEXT NOT NULL, body TEXT NOT NULL,
        status TEXT NOT NULL, message_id TEXT, attempts INTEGER NOT NULL DEFAULT 0, last_error TEXT, created_at TEXT NOT NULL, sent_at TEXT);
        CREATE TABLE tasks (id TEXT PRIMARY KEY, status TEXT NOT NULL, result TEXT, error TEXT, finished_at TEXT,
        delivered_at TEXT, delivery_queued_at TEXT);";

    #[test]
    fn a_message_sent_after_the_snapshot_is_marked_sent_and_uncertain_rows_are_held() {
        // Review H5: the snapshot has a pending outbox row; the candidate
        // posted it and marked it sent. The restored row must not post again.
        let t = tempfile::tempdir().unwrap();
        let live = t.path().join("tasks.db");
        let saved = t.path().join("saved.db");
        let snap = "INSERT INTO task_outbox VALUES ('t1:result', 't1', 'c', 'body', 'pending', NULL, 0, NULL, 'x', NULL),
                                               ('t2:result', 't2', 'c', 'body', 'pending', NULL, 0, NULL, 'x', NULL);
                    INSERT INTO tasks VALUES ('t1', 'running', NULL, NULL, NULL, NULL, NULL),
                                             ('t2', 'queued', NULL, NULL, NULL, NULL, NULL),
                                             ('t3', 'queued', NULL, NULL, NULL, NULL, NULL);";
        Connection::open(&live).unwrap().execute_batch(&format!("{OUTBOX}{snap}")).unwrap();
        Connection::open(&saved)
            .unwrap()
            .execute_batch(&format!(
                "{OUTBOX}
                 INSERT INTO task_outbox VALUES ('t1:result', 't1', 'c', 'body', 'sent', 'm-1', 1, NULL, 'x', 'y'),
                                                ('t2:result', 't2', 'c', 'body', 'pending', NULL, 1, 'timeout', 'x', NULL),
                                                ('t3:note', 't3', 'c', 'body', 'sent', 'm-3', 1, NULL, 'x', 'y');
                 INSERT INTO tasks VALUES ('t1', 'done', 'r', NULL, 'z', 'z', 'z'),
                                          ('t2', 'running', NULL, NULL, NULL, NULL, NULL),
                                          ('t3', 'queued', NULL, NULL, NULL, NULL, NULL);"
            ))
            .unwrap();
        let reports = reconcile_db("memory/tasks.db", &live, &saved).unwrap();
        let c = Connection::open(&live).unwrap();
        let row = |k: &str| -> (String, Option<String>) {
            c.query_row("SELECT status, message_id FROM task_outbox WHERE key = ?1", [k], |r| Ok((r.get(0)?, r.get(1)?))).unwrap()
        };
        assert_eq!(row("t1:result"), ("sent".into(), Some("m-1".into())), "marked sent, never resent");
        assert_eq!(row("t2:result").0, "unknown", "a send attempted with no receipt is held, never resent");
        assert_eq!(row("t3:note"), ("sent".into(), Some("m-3".into())), "a receipt missing from the snapshot is copied back");
        let task = |id: &str| -> String { c.query_row("SELECT status FROM tasks WHERE id = ?1", [id], |r| r.get(0)).unwrap() };
        assert_eq!(task("t1"), "done", "a task finished after the snapshot is not run again");
        assert_eq!(task("t2"), "interrupted", "a task running at the restore is held");
        assert_eq!(task("t3"), "queued", "a task with no progress stays queued");
        let text = describe(&reports);
        assert!(text.contains("task_outbox: 1 already done") && text.contains("held for you, outcome unknown: t2:result"), "{text}");
        assert!(text.contains("tasks: 1 already done") && text.contains("held for you, outcome unknown: t2"), "{text}");
    }

    #[test]
    fn a_reminder_fired_after_the_snapshot_does_not_fire_again() {
        let t = tempfile::tempdir().unwrap();
        let schema = "CREATE TABLE reminders (id INTEGER PRIMARY KEY AUTOINCREMENT, body TEXT, status TEXT, next_fire_at TEXT, last_fired_at TEXT, paused_until TEXT);
            CREATE TABLE reminder_channels (reminder_id INTEGER, channel TEXT, status TEXT, attempts INTEGER, last_error TEXT, last_attempt_at TEXT, PRIMARY KEY (reminder_id, channel));
            CREATE TABLE reminder_fires (id INTEGER PRIMARY KEY AUTOINCREMENT, reminder_id INTEGER, fired_at TEXT, channel TEXT, success INTEGER, msg_id TEXT, error TEXT);";
        let live = t.path().join("reminders.db");
        let saved = t.path().join("saved.db");
        Connection::open(&live)
            .unwrap()
            .execute_batch(&format!(
                "{schema} INSERT INTO reminders VALUES (1, 'dentist', 'active', '2026-11-11T10:00:00Z', NULL, NULL);
                 INSERT INTO reminder_channels VALUES (1, 'whatsapp-dm', 'pending', 0, NULL, NULL);"
            ))
            .unwrap();
        Connection::open(&saved)
            .unwrap()
            .execute_batch(&format!(
                "{schema} INSERT INTO reminders VALUES (1, 'dentist', 'fired', NULL, '2026-11-11T10:00:05Z', NULL);
                 INSERT INTO reminder_channels VALUES (1, 'whatsapp-dm', 'sent', 1, NULL, 'x');
                 INSERT INTO reminder_fires VALUES (1, 1, '2026-11-11T10:00:05Z', 'whatsapp-dm', 1, 'q-9', NULL);"
            ))
            .unwrap();
        reconcile_db("memory/reminders.db", &live, &saved).unwrap();
        let c = Connection::open(&live).unwrap();
        let (status, next): (String, Option<String>) =
            c.query_row("SELECT status, next_fire_at FROM reminders WHERE id = 1", [], |r| Ok((r.get(0)?, r.get(1)?))).unwrap();
        assert_eq!((status.as_str(), next), ("fired", None));
        let ch: String = c.query_row("SELECT status FROM reminder_channels", [], |r| r.get(0)).unwrap();
        assert_eq!(ch, "sent");
        let fires: i64 = c.query_row("SELECT count(*) FROM reminder_fires", [], |r| r.get(0)).unwrap();
        assert_eq!(fires, 1, "the fire receipt is kept");
    }
}
