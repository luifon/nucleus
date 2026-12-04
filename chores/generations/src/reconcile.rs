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
//! attempted, a reminder channel whose attempt started, a task running),
//! the outcome is unknown: the restored row is held (set to the table's
//! code-owned held state, which its consumer never runs again) and listed
//! for the operator. Unchanged counters are not taken as proof that
//! nothing happened (review H6).
//!
//! The rules run on both versions of a table whatever their layout
//! ([`Rule::cols`], review H5). The rollback runs them first on a temporary
//! copy of each snapshot against the saved copy, with the writers stopped
//! and before anything is changed; a rule that fails there stops the
//! rollback before it starts.
//!
//! The writers are stopped and the restore gate is closed while this runs,
//! so no queue is processed before it ends. If a rollback restores
//! `memory/whatsapp.db`, a saved receipt or attempt is applied only to the
//! same message in the restored queue.

use crate::schema::open_existing;
use crate::snapshot::q;
use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use std::path::Path;

/// How one queue table is reconciled.
///
/// Every column a predicate names (besides the key) is listed in `cols`.
/// The predicates run on projections of both versions in which a listed
/// column that a version does not have reads as NULL, so a rule works with
/// every valid older layout of its table (review H5): a value a version
/// cannot hold is a value it does not have.
#[derive(Debug, Clone, Copy)]
pub struct Rule {
    pub db: &'static str,
    pub table: &'static str,
    /// Columns that identify a row in both versions.
    pub key: &'static [&'static str],
    /// The columns, other than the key, that the predicates name.
    pub cols: &'static [&'static str],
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
    /// `(column, predicate)`: when the saved version has no such column (a
    /// layout from before the column recorded the evidence), this predicate
    /// replaces `uncertain`. It may name `{saved_at}`, the time the saved
    /// copy was taken.
    pub uncertain_legacy: Option<(&'static str, &'static str)>,
    /// The assignments that hold a row (code-owned text, `{why}` is the
    /// reason). The first column must exist in the restored version; the
    /// others are set when they exist.
    pub hold: &'static [(&'static str, &'static str)],
    /// Earlier names of `table`. Each side (the restored and the saved
    /// database) uses the first of `table` and these that it has, so a
    /// restore across a rename still reconciles the table.
    pub former: &'static [&'static str],
}

const HELD_WHY: &str = "held after a snapshot restore (ADR-043): the action may have happened after the snapshot; check it and redo it by hand if needed";

/// The queue tables of the registered databases. Tables a rule names that
/// do not exist in a database are skipped. Rules of one database run in
/// this order (the channel rows read the reminders before their rule
/// changes them).
pub const RULES: &[Rule] = &[
    Rule {
        db: "memory/whatsapp.db",
        table: "outbound_queue",
        key: &["id"],
        cols: &["status", "attempts", "source", "enqueued_at", "target", "body",
                "kind", "media_path", "mimetype", "filename", "quoted_json"],
        done: "r.status IN ('pending', 'in_flight') AND p.status = 'sent'",
        carry: &["status", "attempts", "sent_at", "msg_id", "wa_ts", "last_error"],
        insert_missing: None,
        uncertain: Some("r.status IN ('pending', 'in_flight') AND
            (p.status = 'in_flight' OR (p.status IN ('pending', 'failed') AND p.attempts > r.attempts))"),
        uncertain_legacy: None,
        hold: &[("status", "'failed'"), ("last_error", "'{why}'")],
        former: &[],
    },
    Rule {
        db: "memory/whatsapp.db",
        table: "session_inbox",
        key: &["id"],
        cols: &["status", "source", "enqueued_at", "chat", "sender", "payload"],
        done: "r.status IN ('pending', 'claimed') AND p.status = 'delivered'",
        carry: &["status", "attempts", "delivered_at", "last_error"],
        insert_missing: None,
        uncertain: Some("r.status IN ('pending', 'claimed') AND p.status = 'claimed'"),
        uncertain_legacy: None,
        hold: &[("status", "'failed'"), ("last_error", "'{why}'")],
        former: &[],
    },
    // Discord posts of task results (core/src/tasks.rs `outbox_send`).
    // `unknown` is the outbox's own "never sent again" state.
    Rule {
        db: "memory/tasks.db",
        table: "task_outbox",
        key: &["key"],
        cols: &["status", "attempts"],
        done: "p.status IN ('sent', 'unknown') AND r.status NOT IN ('sent', 'unknown')",
        carry: &["status", "message_id", "attempts", "last_error", "sent_at"],
        insert_missing: Some("p.status IN ('sent', 'unknown')"),
        uncertain: Some("p.status = 'pending' AND p.attempts > r.attempts"),
        uncertain_legacy: None,
        hold: &[("status", "'unknown'"), ("last_error", "'{why}'")],
        former: &[],
    },
    // Tasks: a task that finished, or whose result was delivered, after the
    // snapshot is not run or delivered again. `delivery_queued_at` exists
    // from tasks migration 3; in an older layout it reads as NULL.
    Rule {
        db: "memory/tasks.db",
        table: "tasks",
        key: &["id"],
        cols: &["status", "delivered_at", "delivery_queued_at"],
        done: "(p.status IN ('done', 'failed', 'cancelled', 'interrupted') AND r.status IN ('queued', 'running'))
               OR (p.delivered_at IS NOT NULL AND r.delivered_at IS NULL)
               OR (p.delivery_queued_at IS NOT NULL AND r.delivery_queued_at IS NULL)",
        carry: &[],
        insert_missing: None,
        uncertain: Some("p.status = 'running' AND r.status IN ('queued', 'running')"),
        uncertain_legacy: None,
        hold: &[
            ("status", "'interrupted'"),
            ("error", "'{why}'"),
            ("finished_at", "strftime('%Y-%m-%dT%H:%M:%fZ', 'now')"),
        ],
        former: &[],
    },
    // Reminder channels. Done: the saved row ended (sent/failed), or the
    // reminder fired after the snapshot (its channels were reset for the
    // next occurrence). Unknown: a recorded failed attempt, or an attempt
    // started with no outcome (reminders migration 10, review H6). A saved
    // layout without `attempt_started_at` cannot tell an attempt in flight
    // from none, so every pending channel of a reminder that was due when
    // the copy was taken is held.
    Rule {
        db: "memory/reminders.db",
        table: "reminder_channels",
        key: &["reminder_id", "channel"],
        cols: &["status", "attempts", "attempt_started_at"],
        done: "r.status = 'pending' AND (p.status != 'pending'
                 OR EXISTS (SELECT 1 FROM main.reminders rr JOIN prior.reminders pr ON pr.id = rr.id
                             WHERE rr.id = r.reminder_id AND COALESCE(pr.last_fired_at, '') > COALESCE(rr.last_fired_at, '')))",
        carry: &["status", "attempts", "last_error", "last_attempt_at", "attempt_started_at"],
        insert_missing: None,
        uncertain: Some("r.status = 'pending' AND p.status = 'pending' AND (p.attempts > r.attempts OR p.attempt_started_at IS NOT NULL)"),
        uncertain_legacy: Some((
            "attempt_started_at",
            "r.status = 'pending' AND p.status = 'pending' AND (p.attempts > r.attempts
               OR EXISTS (SELECT 1 FROM prior.reminders pr WHERE pr.id = p.reminder_id AND pr.status IN ('active', 'pending')
                           AND pr.next_fire_at IS NOT NULL AND julianday(pr.next_fire_at) <= julianday({saved_at})))",
        )),
        hold: &[("status", "'failed'"), ("last_error", "'{why}'")],
        former: &[],
    },
    Rule {
        db: "memory/reminders.db",
        table: "reminder_fires",
        key: &["id"],
        cols: &["reminder_id"],
        done: "0",
        carry: &[],
        insert_missing: Some("EXISTS (SELECT 1 FROM main.reminders r WHERE r.id = p.reminder_id)"),
        uncertain: None,
        uncertain_legacy: None,
        hold: &[],
        former: &[],
    },
    // Reminders: a fire after the snapshot moved last_fired_at.
    Rule {
        db: "memory/reminders.db",
        table: "reminders",
        key: &["id"],
        cols: &["last_fired_at"],
        done: "COALESCE(p.last_fired_at, '') > COALESCE(r.last_fired_at, '')",
        carry: &["status", "next_fire_at", "last_fired_at", "paused_until"],
        insert_missing: None,
        uncertain: None,
        uncertain_legacy: None,
        hold: &[],
        former: &[],
    },
    // Work notices: a notice queued into whatsapp.db after the snapshot.
    Rule {
        db: "memory/work.db",
        table: "run_messages",
        key: &["id"],
        cols: &["wa_state"],
        done: "r.wa_state IS NULL AND p.wa_state IS NOT NULL",
        carry: &["wa_state", "wa_outbound", "wa_hold"],
        insert_missing: None,
        uncertain: None,
        uncertain_legacy: None,
        hold: &[],
        former: &["item_messages"],
    },
];

/// What reconciliation did in one table.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct TableReport {
    pub db: String,
    pub table: String,
    /// Restored rows marked done from the saved receipts.
    pub marked_done: u64,
    /// Receipt rows copied back.
    pub receipts_copied: u64,
    /// Rows held, with their keys, for the operator.
    pub held: Vec<String>,
    /// Same-key saved receipts or attempts for a different message.
    #[serde(skip)]
    pub unmatched: Vec<String>,
}

impl TableReport {
    pub fn is_empty(&self) -> bool {
        self.marked_done == 0 && self.receipts_copied == 0 && self.held.is_empty() && self.unmatched.is_empty()
    }

    pub fn unmatched_note(&self) -> Option<String> {
        (!self.unmatched.is_empty()).then(|| format!(
            "{} saved receipt or attempt has different message details, review: {}",
            self.table, self.unmatched.join(", ")
        ))
    }
}

fn columns(c: &rusqlite::Connection, schema: &str, table: &str) -> Result<Vec<String>> {
    let mut stmt = c.prepare(&format!("SELECT name FROM pragma_table_info(?1, '{schema}') ORDER BY cid"))?;
    let v = stmt.query_map([table], |r| r.get::<_, String>(0))?.collect::<std::result::Result<Vec<_>, _>>()?;
    Ok(v)
}

/// `(SELECT <key>, <cols> FROM <schema>.<table>)` where a listed column the
/// version does not have reads as NULL.
fn projection(schema: &str, table: &str, rule: &Rule, have: &[String]) -> String {
    let mut parts: Vec<String> = rule.key.iter().map(|k| q(k)).collect();
    for c in rule.cols {
        if have.iter().any(|h| h == c) {
            parts.push(q(c));
        } else {
            parts.push(format!("NULL AS {}", q(c)));
        }
    }
    format!("(SELECT {} FROM {schema}.{})", parts.join(", "), q(table))
}

/// The name `rule`'s table has in `schema` (`table`, else the first of
/// `former` that exists there) and its columns; no columns when none exists.
fn resolve(c: &rusqlite::Connection, schema: &str, rule: &Rule) -> Result<(&'static str, Vec<String>)> {
    for name in std::iter::once(rule.table).chain(rule.former.iter().copied()) {
        let cols = columns(c, schema, name)?;
        if !cols.is_empty() {
            return Ok((name, cols));
        }
    }
    Ok((rule.table, Vec::new()))
}

fn sql_text(s: &str) -> String {
    format!("'{}'", s.replace('\'', "''"))
}

fn whatsapp_identity(rule: &Rule) -> Option<&'static str> {
    match (rule.db, rule.table) {
        ("memory/whatsapp.db", "outbound_queue") => Some(
            "p.source = r.source AND p.enqueued_at = r.enqueued_at
             AND p.target = r.target AND p.body = r.body
             AND COALESCE(p.kind, 'text') = COALESCE(r.kind, 'text')
             AND p.media_path IS r.media_path AND p.mimetype IS r.mimetype
             AND p.filename IS r.filename AND p.quoted_json IS r.quoted_json",
        ),
        ("memory/whatsapp.db", "session_inbox") => Some(
            "p.source = r.source AND p.enqueued_at = r.enqueued_at
             AND p.chat = r.chat AND p.sender = r.sender AND p.payload = r.payload",
        ),
        _ => None,
    }
}

/// Reconcile the restored database `live` (relative name `db`) against the
/// copy `saved` taken at `saved_at` (RFC 3339) just before the restore.
/// One transaction; an error changes nothing.
pub fn reconcile_db(db: &str, live: &Path, saved: &Path, saved_at: &str) -> Result<Vec<TableReport>> {
    let mut out = Vec::new();
    let rules: Vec<&Rule> = RULES.iter().filter(|r| r.db == db).collect();
    if rules.is_empty() {
        return Ok(out);
    }
    let c = open_existing(live)?;
    c.execute("ATTACH DATABASE ?1 AS prior", [saved.to_string_lossy().as_ref()])?;
    let tx = c.unchecked_transaction()?;
    for rule in rules {
        let (live_t, live_cols) = resolve(&tx, "main", rule)?;
        let (prior_t, prior_cols) = resolve(&tx, "prior", rule)?;
        if live_cols.is_empty() || prior_cols.is_empty() || !rule.key.iter().all(|k| live_cols.iter().any(|c| c == k) && prior_cols.iter().any(|c| c == k)) {
            continue;
        }
        let both: Vec<&String> = live_cols.iter().filter(|c| prior_cols.contains(c)).collect();
        let (t, pt) = (q(live_t), q(prior_t));
        let (rp, pp) = (projection("main", live_t, rule, &live_cols), projection("prior", prior_t, rule, &prior_cols));
        let on = rule.key.iter().map(|k| format!("p.{0} = r.{0}", q(k))).collect::<Vec<_>>().join(" AND ");
        let on_main = rule.key.iter().map(|k| format!("p.{0} = main.{t}.{0}", q(k))).collect::<Vec<_>>().join(" AND ");
        let keys = rule.key.iter().map(|k| q(k)).collect::<Vec<_>>().join(", ");
        let rkeys = rule.key.iter().map(|k| format!("r.{}", q(k))).collect::<Vec<_>>().join(", ");
        let saved_lit = sql_text(saved_at);
        let mut report = TableReport { db: db.to_string(), table: rule.table.to_string(), ..Default::default() };

        let carry: Vec<String> = if rule.carry.is_empty() {
            both.iter().filter(|c| !rule.key.contains(&c.as_str())).map(|c| c.to_string()).collect()
        } else {
            rule.carry.iter().filter(|c| both.iter().any(|b| b == *c)).map(|c| c.to_string()).collect()
        };
        // 1. Hold uncertain rows (decided before step 2 changes them).
        let unc = match rule.uncertain_legacy {
            Some((col, legacy)) if !prior_cols.iter().any(|c| c == col) => Some(legacy),
            _ => rule.uncertain,
        };
        let identity = whatsapp_identity(rule);
        if let Some(identity) = identity {
            let done = rule.done;
            let uncertain = unc.unwrap_or("0");
            let select = format!(
                "SELECT {rkeys} FROM {rp} r JOIN {pp} p ON {on}
                 WHERE (({done}) OR ({uncertain})) AND NOT COALESCE(({identity}), 0)
                 ORDER BY {rkeys}"
            );
            let mut stmt = tx.prepare(&select)?;
            report.unmatched = stmt
                .query_map([], |row| row.get::<_, rusqlite::types::Value>(0).map(|value| value_text(&value)))?
                .collect::<std::result::Result<_, _>>()?;
        }
        let matching = identity.unwrap_or("1");
        let done_rows = format!("SELECT {rkeys} FROM {rp} r JOIN {pp} p ON {on} WHERE ({}) AND ({matching})", rule.done);
        let mut held: Vec<Vec<rusqlite::types::Value>> = Vec::new();
        if let Some(unc) = unc {
            let unc = unc.replace("{saved_at}", &saved_lit);
            let sel = format!("SELECT {rkeys} FROM {rp} r JOIN {pp} p ON {on} WHERE ({unc}) AND ({matching}) AND NOT ({})", rule.done);
            let mut stmt = tx.prepare(&sel).with_context(|| format!("{db} {}: finding rows with an unknown outcome", rule.table))?;
            let n = rule.key.len();
            held = stmt
                .query_map([], |row| (0..n).map(|i| row.get::<_, rusqlite::types::Value>(i)).collect::<std::result::Result<Vec<_>, _>>())?
                .collect::<std::result::Result<_, _>>()?;
        }
        // 2. Mark done.
        if !carry.is_empty() {
            let set = carry.iter().map(|c| q(c)).collect::<Vec<_>>().join(", ");
            let n = tx
                .execute(
                    &format!("UPDATE main.{t} SET ({set}) = (SELECT {set} FROM prior.{pt} p WHERE {on_main}) WHERE ({keys}) IN ({done_rows})"),
                    [],
                )
                .with_context(|| format!("{db} {}: marking done", rule.table))?;
            report.marked_done = n as u64;
        }
        // 3. Apply the holds.
        if !held.is_empty() {
            let Some(((first, _), _)) = rule.hold.split_first() else {
                bail!("{db} {}: rows with an unknown outcome and no way to hold them", rule.table);
            };
            if !live_cols.iter().any(|c| c == first) {
                bail!("{db} {}: rows with an unknown outcome, and the restored table has no {first} column to hold them", rule.table);
            }
            let set = rule
                .hold
                .iter()
                .filter(|(c, _)| live_cols.iter().any(|l| l == c))
                .map(|(c, v)| format!("{} = {}", q(c), v.replace("{why}", HELD_WHY)))
                .collect::<Vec<_>>()
                .join(", ");
            let where_key = rule.key.iter().enumerate().map(|(i, k)| format!("{} = ?{}", q(k), i + 1)).collect::<Vec<_>>().join(" AND ");
            for k in held {
                tx.execute(&format!("UPDATE main.{t} SET {set} WHERE {where_key}"), rusqlite::params_from_iter(k.iter()))
                    .with_context(|| format!("{db} {}: holding a row", rule.table))?;
                report.held.push(k.iter().map(value_text).collect::<Vec<_>>().join("/"));
            }
        }
        // 4. Receipts missing from the restored database.
        if let Some(cond) = rule.insert_missing {
            let list = both.iter().map(|c| q(c)).collect::<Vec<_>>().join(", ");
            let plist = both.iter().map(|c| format!("p0.{}", q(c))).collect::<Vec<_>>().join(", ");
            let pkeys = rule.key.iter().map(|k| format!("p0.{}", q(k))).collect::<Vec<_>>().join(", ");
            let pk = rule.key.iter().map(|k| format!("p.{}", q(k))).collect::<Vec<_>>().join(", ");
            let missing = rule.key.iter().map(|k| format!("r.{0} = p0.{0}", q(k))).collect::<Vec<_>>().join(" AND ");
            let n = tx
                .execute(
                    &format!(
                        "INSERT INTO main.{t} ({list}) SELECT {plist} FROM prior.{pt} p0
                          WHERE ({pkeys}) IN (SELECT {pk} FROM {pp} p WHERE {cond})
                            AND NOT EXISTS (SELECT 1 FROM main.{t} r WHERE {missing})"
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
            if let Some(note) = r.unmatched_note() {
                parts.push(note);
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
    use std::path::Path;

    const OUTBOX: &str = "CREATE TABLE task_outbox (key TEXT PRIMARY KEY, task_id TEXT NOT NULL, channel TEXT NOT NULL, body TEXT NOT NULL,
        status TEXT NOT NULL, message_id TEXT, attempts INTEGER NOT NULL DEFAULT 0, last_error TEXT, created_at TEXT NOT NULL, sent_at TEXT);
        CREATE TABLE tasks (id TEXT PRIMARY KEY, status TEXT NOT NULL, result TEXT, error TEXT, finished_at TEXT,
        delivered_at TEXT, delivery_queued_at TEXT);";

    #[test]
    fn whatsapp_receipts_and_attempts_require_the_same_message() {
        let dir = tempfile::tempdir().unwrap();
        let live = dir.path().join("restored.db");
        let saved = dir.path().join("candidate.db");
        let restored = Connection::open(&live).unwrap();
        restored.execute_batch(
            "CREATE TABLE outbound_queue (id INTEGER PRIMARY KEY, target TEXT, body TEXT, source TEXT,
                 enqueued_at TEXT, status TEXT, attempts INTEGER);
             CREATE TABLE session_inbox (id INTEGER PRIMARY KEY, chat TEXT, sender TEXT, payload TEXT,
                 source TEXT, enqueued_at TEXT, status TEXT, attempts INTEGER, dedup_key TEXT);
             INSERT INTO outbound_queue VALUES
                 (1, 'group', 'body', 'source', 't1', 'pending', 0),
                 (2, 'group', 'body', 'source', 't1', 'pending', 0),
                 (3, 'group', 'body', 'source', 't1', 'pending', 0),
                 (4, 'group', 'body', 'source', 't1', 'pending', 0);
             INSERT INTO session_inbox VALUES
                 (1, 'dm', 'sender', 'payload', 'source', 't1', 'pending', 0, 'dedup-1'),
                 (2, 'dm', 'sender', 'payload', 'source', 't1', 'pending', 0, 'dedup-2'),
                 (3, 'dm', 'sender', 'payload', 'source', 't1', 'pending', 0, NULL),
                 (4, 'dm', 'sender', 'payload', 'source', 't1', 'pending', 0, NULL);",
        ).unwrap();
        std::fs::copy(&live, &saved).unwrap();
        Connection::open(&saved).unwrap().execute_batch(
            "ALTER TABLE outbound_queue ADD COLUMN dedup_key TEXT;
             ALTER TABLE session_inbox ADD COLUMN reply_key TEXT;
             UPDATE outbound_queue SET status = 'sent' WHERE id IN (1, 3);
             UPDATE outbound_queue SET status = 'in_flight' WHERE id IN (2, 4);
             UPDATE outbound_queue SET target = 'other group' WHERE id = 1;
             UPDATE outbound_queue SET body = 'other body' WHERE id = 2;
             UPDATE session_inbox SET status = 'delivered' WHERE id IN (1, 3);
             UPDATE session_inbox SET status = 'claimed' WHERE id IN (2, 4);
             UPDATE session_inbox SET payload = 'other payload' WHERE id IN (1, 2);",
        ).unwrap();

        let reports = reconcile_db("memory/whatsapp.db", &live, &saved, "2030-01-01T00:00:00Z").unwrap();
        for (table, expected) in [
            ("outbound_queue", "pending,pending,sent,failed"),
            ("session_inbox", "pending,pending,delivered,failed"),
        ] {
            let states: String = restored.query_row(
                &format!("SELECT group_concat(status, ',') FROM (SELECT status FROM {table} ORDER BY id)"),
                [],
                |row| row.get(0),
            ).unwrap();
            assert_eq!(states, expected, "{table}");
            let report = reports.iter().find(|r| r.table == table).unwrap();
            assert_eq!(report.marked_done, 1);
            assert_eq!(report.held, ["4"]);
            assert!(describe(std::slice::from_ref(report)).contains("different message details, review: 1, 2"));
        }
    }

    #[test]
    fn a_work_notice_queued_after_the_snapshot_is_carried_across_the_table_rename() {
        // work.db version 16 renamed item_messages to run_messages (ADR-049
        // P1). A snapshot from before that version restored while the saved
        // copy has the new name: the notice the saved copy queued must not
        // be queued again. (The saved copy is always the newer one, so the
        // other order does not occur.)
        let cols = "(id INTEGER PRIMARY KEY, body TEXT, wa_state TEXT, wa_outbound INTEGER, wa_hold TEXT)";
        let (restored, saved_name) = ("item_messages", "run_messages");
        {
            let t = tempfile::tempdir().unwrap();
            let live = t.path().join("work.db");
            let saved = t.path().join("saved.db");
            Connection::open(&live)
                .unwrap()
                .execute_batch(&format!("CREATE TABLE {restored} {cols}; INSERT INTO {restored} VALUES (1, 'n', NULL, NULL, NULL), (2, 'm', NULL, NULL, NULL);"))
                .unwrap();
            Connection::open(&saved)
                .unwrap()
                .execute_batch(&format!(
                    "CREATE TABLE {saved_name} {cols}; INSERT INTO {saved_name} VALUES (1, 'n', 'queued', 7, NULL), (2, 'm', NULL, NULL, NULL);"
                ))
                .unwrap();
            let reports = reconcile_db("memory/work.db", &live, &saved, "2026-11-11T10:00:10Z").unwrap();
            let c = Connection::open(&live).unwrap();
            let row = |id: i64| -> (Option<String>, Option<i64>) {
                c.query_row(&format!("SELECT wa_state, wa_outbound FROM {restored} WHERE id = ?1"), [id], |r| Ok((r.get(0)?, r.get(1)?))).unwrap()
            };
            assert_eq!(row(1), (Some("queued".into()), Some(7)), "restored {restored} from saved {saved_name}");
            assert_eq!(row(2), (None, None));
            assert_eq!(reports.iter().map(|r| r.marked_done).sum::<u64>(), 1);
        }
    }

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
        let reports = reconcile_db("memory/tasks.db", &live, &saved, "2026-11-11T10:00:10Z").unwrap();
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
        reconcile_db("memory/reminders.db", &live, &saved, "2026-11-11T10:00:10Z").unwrap();
        let c = Connection::open(&live).unwrap();
        let (status, next): (String, Option<String>) =
            c.query_row("SELECT status, next_fire_at FROM reminders WHERE id = 1", [], |r| Ok((r.get(0)?, r.get(1)?))).unwrap();
        assert_eq!((status.as_str(), next), ("fired", None));
        let ch: String = c.query_row("SELECT status FROM reminder_channels", [], |r| r.get(0)).unwrap();
        assert_eq!(ch, "sent");
        let fires: i64 = c.query_row("SELECT count(*) FROM reminder_fires", [], |r| r.get(0)).unwrap();
        assert_eq!(fires, 1, "the fire receipt is kept");
    }

    #[test]
    fn r2_h6_a_send_without_its_receipt_is_held() {
        // Review H6 reproduction: the calendar invite was sent, then the
        // writer stopped before record_channel_fire. Restored and saved rows
        // are both pending with attempts = 0.
        let base = "CREATE TABLE reminders(id INTEGER PRIMARY KEY, status TEXT, next_fire_at TEXT, last_fired_at TEXT, paused_until TEXT);
                    CREATE TABLE reminder_fires(id INTEGER PRIMARY KEY, reminder_id INTEGER, fired_at TEXT, channel TEXT, success INTEGER, msg_id TEXT, error TEXT);
                    INSERT INTO reminders VALUES (1, 'pending', '2026-11-11T10:00:00Z', NULL, NULL);";
        let with_mark = "CREATE TABLE reminder_channels(reminder_id INTEGER, channel TEXT, status TEXT, attempts INTEGER, last_error TEXT,
                           last_attempt_at TEXT, attempt_started_at TEXT, PRIMARY KEY (reminder_id, channel));";
        let legacy = "CREATE TABLE reminder_channels(reminder_id INTEGER, channel TEXT, status TEXT, attempts INTEGER, last_error TEXT,
                        last_attempt_at TEXT, PRIMARY KEY (reminder_id, channel));";
        let status = |p: &Path| -> String { Connection::open(p).unwrap().query_row("SELECT status FROM reminder_channels", [], |r| r.get(0)).unwrap() };

        // With the attempt mark (reminders migration 10).
        let t = tempfile::tempdir().unwrap();
        let (live, saved) = (t.path().join("live.db"), t.path().join("saved.db"));
        Connection::open(&live).unwrap().execute_batch(&format!("{base}{with_mark} INSERT INTO reminder_channels VALUES (1, 'calendar', 'pending', 0, NULL, NULL, NULL);")).unwrap();
        Connection::open(&saved)
            .unwrap()
            .execute_batch(&format!("{base}{with_mark} INSERT INTO reminder_channels VALUES (1, 'calendar', 'pending', 0, NULL, NULL, '2026-11-11T10:00:01Z');"))
            .unwrap();
        let reports = reconcile_db("memory/reminders.db", &live, &saved, "2026-11-11T10:00:30Z").unwrap();
        assert_eq!(status(&live), "failed", "held, never sent again");
        assert!(describe(&reports).contains("held for you, outcome unknown: 1/calendar"), "{}", describe(&reports));

        // A saved layout from before the mark: a due pending channel is held.
        let t = tempfile::tempdir().unwrap();
        let (live, saved) = (t.path().join("live.db"), t.path().join("saved.db"));
        Connection::open(&live).unwrap().execute_batch(&format!("{base}{legacy} INSERT INTO reminder_channels VALUES (1, 'calendar', 'pending', 0, NULL, NULL);")).unwrap();
        Connection::open(&saved).unwrap().execute_batch(&format!("{base}{legacy} INSERT INTO reminder_channels VALUES (1, 'calendar', 'pending', 0, NULL, NULL);")).unwrap();
        reconcile_db("memory/reminders.db", &live, &saved, "2026-11-11T10:00:30Z").unwrap();
        assert_eq!(status(&live), "failed");
        // The same row of a reminder not yet due when the copy was taken is
        // left pending.
        let t = tempfile::tempdir().unwrap();
        let (live, saved) = (t.path().join("live.db"), t.path().join("saved.db"));
        for p in [&live, &saved] {
            Connection::open(p).unwrap().execute_batch(&format!("{base}{legacy} INSERT INTO reminder_channels VALUES (1, 'calendar', 'pending', 0, NULL, NULL);")).unwrap();
        }
        reconcile_db("memory/reminders.db", &live, &saved, "2026-11-11T09:59:00Z").unwrap();
        assert_eq!(status(&live), "pending");
    }

    #[test]
    fn r2_h5_every_rule_runs_on_a_layout_with_only_its_key() {
        // Review H5: a rule's predicates must not fail on a valid older
        // layout. Each table holds its key columns only, with one matching
        // row in both versions.
        for rule in RULES {
            let t = tempfile::tempdir().unwrap();
            let (live, saved) = (t.path().join("live.db"), t.path().join("saved.db"));
            // The rules also read the reminders table of either version; its
            // columns there exist since reminders migration 1.
            let mut ddl = String::from("CREATE TABLE reminders (id TEXT, status TEXT, next_fire_at TEXT, last_fired_at TEXT);");
            for r in RULES.iter().filter(|r| r.db == rule.db) {
                let cols = r.key.iter().map(|k| format!("{k} TEXT")).collect::<Vec<_>>().join(", ");
                let vals = r.key.iter().map(|_| "'1'").collect::<Vec<_>>().join(", ");
                if r.table != "reminders" {
                    ddl.push_str(&format!("CREATE TABLE {} ({cols});", r.table));
                }
                ddl.push_str(&format!("INSERT INTO {} ({}) VALUES ({vals});", r.table, r.key.join(", ")));
            }
            for p in [&live, &saved] {
                Connection::open(p).unwrap().execute_batch(&ddl).unwrap();
            }
            reconcile_db(rule.db, &live, &saved, "2026-11-11T10:00:00Z").unwrap_or_else(|e| panic!("{} {}: {e:#}", rule.db, rule.table));
        }
    }
}
