//! Finding 7 after the acceptance on the final build: returns opened by an
//! older build that this build can never complete. The code has no
//! automatic "no base" fallback (the primary's copy stays, the returning
//! node's rows set aside), so such a return is listed by `nucleus swarm
//! return list` (and its needs-you line) with the operator's command that
//! closes it that way: [`close`] (`nucleus swarm return close-stale <id>`).
use std::path::Path;

use anyhow::{bail, Result};
use sqlx::SqlitePool;

use super::ChangeRecord;
use crate::swarm::role;

/// Where a closed stale return's records are kept (never pruned).
pub const STALE_DIR: &str = "memory/swarm/stale-returns";

/// Why this build cannot complete a return: a closed list.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Cause {
    /// Opened by a build before returns were keyed by their term: this
    /// build's completion is keyed by the node and the term.
    NoTerm,
    /// A held record this build cannot read (an older record format).
    Unreadable,
    /// The returning node has since reported a later term with no return of
    /// this term in progress: the completion that closes it never comes.
    Superseded,
}

impl Cause {
    pub fn text(self) -> &'static str {
        match self {
            Cause::NoTerm => "it was opened by an older build without the return's term, which this build's completion needs",
            Cause::Unreadable => "it holds records in a format this build cannot read",
            Cause::Superseded => "the returning node has finished or left this return (it reports a later term and no return of this term), so it never completes",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StaleReturn {
    pub id: i64,
    pub node: String,
    pub term: Option<i64>,
    pub cause: Cause,
}

impl StaleReturn {
    /// The line `return list` and the needs-you item show.
    pub fn line(&self) -> String {
        format!(
            "cannot complete with this build: {}. Close it with 'nucleus swarm return close-stale {}' (this node's rows stay as they are; the returning node's records are kept in {STALE_DIR}/)",
            self.cause.text(),
            self.id
        )
    }
}

/// The open returns of this node's board that this build cannot complete.
pub async fn list(ws: &Path, pool: &SqlitePool) -> Result<Vec<StaleReturn>> {
    let rows: Vec<(i64, String, Option<i64>)> = sqlx::query_as(
        "SELECT r.id, r.node, r.term FROM returns r
          WHERE r.closed_at IS NULL AND r.active_here = 1
            AND EXISTS (SELECT 1 FROM held_records h WHERE h.return_id = r.id AND h.state <> 'applied')
          ORDER BY r.id",
    )
    .fetch_all(pool)
    .await?;
    let answer = role::Local::load(ws).ok().and_then(|local| {
        let stored = role::load(ws).ok()??;
        role::verified(&local, &stored).ok()
    });
    let mut out = Vec::new();
    for (id, node, term) in rows {
        let records: Vec<String> = sqlx::query_scalar("SELECT record FROM held_records WHERE return_id = ?1 AND state <> 'applied'")
            .bind(id)
            .fetch_all(pool)
            .await?;
        let cause = if records.iter().any(|r| serde_json::from_str::<ChangeRecord>(r).is_err()) {
            Some(Cause::Unreadable)
        } else if term.is_none() {
            // L7 (review after the acceptance): this build still completes a
            // term-less return once all its records are applied, so it is
            // one that cannot complete only when its node reports no return
            // in progress (as for Superseded).
            let left = answer.as_ref().is_some_and(|a| {
                a.observations.iter().any(|o| o.report.node == node && !o.report.operator.return_unknown && o.report.operator.return_id.is_none())
            });
            left.then_some(Cause::NoTerm)
        } else {
            let t = super::changes::scope_term(term.unwrap_or_default()) as i64;
            let superseded = answer.as_ref().is_some_and(|a| {
                a.observations.iter().any(|o| {
                    o.report.node == node
                        && !o.report.operator.return_unknown
                        && i64::try_from(o.report.term_seen).is_ok_and(|seen| seen > t)
                        && o.report.operator.return_id.as_deref().and_then(|r| r.split_once('-')).and_then(|(rt, _)| rt.parse::<i64>().ok()) != Some(t)
                })
            });
            superseded.then_some(Cause::Superseded)
        };
        if let Some(cause) = cause {
            out.push(StaleReturn { id, node, term, cause });
        }
    }
    Ok(out)
}

/// Close stale return `id` (the operator's terminal): this node's rows stay
/// as they are (nothing of the return is applied); every record still held
/// is written to a dated file under [`STALE_DIR`] and recorded as decided
/// keep-primary by the operator; the return is closed here and, with a
/// term, its end is published in the shared databases (as a completed
/// return's is), so the other nodes close it at their next projection.
/// Returns the file written.
pub async fn close(ws: &Path, id: i64) -> Result<std::path::PathBuf> {
    // L6 (review after the acceptance): only the node whose board is
    // visible (the serving node) closes a return; a worker's shared
    // databases are clones of the primary's and are not written here.
    if !super::return_state::board_visible(ws) {
        bail!("this node does not serve: its returns are closed on the serving node ('nucleus swarm return list' there)");
    }
    let pool = crate::swarm::store::open(ws).await?;
    let r = async {
        let Some(stale) = list(ws, &pool).await?.into_iter().find(|s| s.id == id) else {
            bail!("return {id} is not one this build cannot complete ('nucleus swarm return list' names those); decide its records instead");
        };
        // L6: the check and the update in one immediate transaction; a
        // record being decided or applied is not closed under it.
        use sqlx::Connection as _;
        let mut conn = pool.acquire().await?;
        let mut txn = conn.begin_with("BEGIN IMMEDIATE").await?;
        let open: Option<i64> = sqlx::query_scalar("SELECT closed_at FROM returns WHERE id = ?1").bind(id).fetch_optional(&mut *txn).await?.flatten();
        if open.is_some() {
            bail!("return {id} was closed meanwhile");
        }
        let busy: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM held_records WHERE return_id = ?1 AND state IN ('decided', 'in_run')")
            .bind(id)
            .fetch_one(&mut *txn)
            .await?;
        if busy > 0 {
            bail!("{busy} record(s) of return {id} are being decided or applied now; try again when the agent's step has settled them");
        }
        let records: Vec<(String, String, String)> =
            sqlx::query_as("SELECT id, state, record FROM held_records WHERE return_id = ?1 AND state <> 'applied' ORDER BY at_wall, id")
                .bind(id)
                .fetch_all(&mut *txn)
                .await?;
        let now = chrono::Utc::now();
        let doc = serde_json::json!({
            "return": id,
            "node": stale.node,
            "term": stale.term,
            "cause": stale.cause.text(),
            "closed_at": now.to_rfc3339(),
            "kept": "this node's rows stayed as they were; these are the returning node's records, not applied",
            "records": records.iter().map(|(rid, state, text)| serde_json::json!({
                "id": rid,
                "state": state,
                "record": serde_json::from_str::<serde_json::Value>(text).unwrap_or_else(|_| serde_json::Value::String(text.clone())),
            })).collect::<Vec<_>>(),
        });
        let dir = ws.join(STALE_DIR);
        std::fs::create_dir_all(&dir)?;
        let file = dir.join(format!("return-{id}-{}.json", now.format("%Y%m%dT%H%M%SZ")));
        role::write_private(&file, &serde_json::to_vec_pretty(&doc)?)?;
        let at = now.timestamp_millis();
        sqlx::query("UPDATE held_records SET state = 'applied', action = 'keep-primary', decided_by = 'operator',
                        decided_at = ?2, applied_at = ?2, error = 'closed as stale; kept in the stale-returns file'
                      WHERE return_id = ?1 AND state <> 'applied'")
            .bind(id)
            .bind(at)
            .execute(&mut *txn)
            .await?;
        sqlx::query("UPDATE returns SET closed_at = ?2, acknowledged = 1, active_here = 0, completion_problem = NULL, closed_reason = 'closed as stale by operator' WHERE id = ?1")
            .bind(id)
            .bind(at)
            .execute(&mut *txn)
            .await?;
        txn.commit().await?;
        drop(conn);
        if stale.term.is_some() {
            super::return_state::publish_closed(ws, &pool).await?;
        }
        anyhow::Ok(file)
    }
    .await;
    pool.close().await;
    r
}

/// Archive the unapplied records of a test node's authenticated discard.
pub(in crate::swarm) async fn discard(ws: &Path, pool: &SqlitePool, node: &str, id: i64, term: i64) -> Result<()> {
    use crate::swarm::changes::DISCARDED;
    let now = chrono::Utc::now();
    let at = now.timestamp_millis();
    let mut txn = pool.begin_with("BEGIN IMMEDIATE").await?;
    sqlx::query("INSERT INTO returns (id, node, opened_at, term)
                 SELECT ?1, ?2, ?3, ?4 WHERE NOT EXISTS (SELECT 1 FROM returns WHERE node = ?2 AND term = ?4)
                 ON CONFLICT DO NOTHING")
        .bind(id).bind(node).bind(at).bind(term).execute(&mut *txn).await?;
    let canonical: i64 = sqlx::query_scalar(
        "SELECT id FROM returns WHERE node = ?1 AND term = ?2 ORDER BY id LIMIT 1",
    ).bind(node).bind(term).fetch_one(&mut *txn).await?;
    let (discarded, busy): (bool, bool) = sqlx::query_as(
        "SELECT NOT EXISTS(SELECT 1 FROM returns WHERE node = ?1 AND term = ?2 AND closed_reason IS NOT ?3),
                EXISTS(SELECT 1 FROM held_records h JOIN returns r ON r.id = h.return_id
                    WHERE r.node = ?1 AND r.term = ?2 AND h.state IN ('decided', 'in_run'))",
    ).bind(node).bind(term).bind(DISCARDED).fetch_one(&mut *txn).await?;
    if busy {
        bail!("the return has a decision in progress");
    }
    if !discarded {
        for (record_id, status, json, held_at) in super::return_state::unresolved_holds(ws, node, term).await? {
            let record: ChangeRecord = serde_json::from_str(&json)?;
            sqlx::query("INSERT INTO held_records (id,return_id,node,db,tbl,op,record,state,at_wall)
                VALUES (?,?,?,?,?,?,?,?,?) ON CONFLICT(id) DO NOTHING")
                .bind(record_id).bind(canonical).bind(node).bind(&record.db).bind(&record.table)
                .bind(record.op.word()).bind(json).bind(status).bind(held_at).execute(&mut *txn).await?;
        }
        let records: Vec<(String, String, String)> = sqlx::query_as(
            "SELECT h.id, h.state, h.record FROM held_records h JOIN returns r ON r.id = h.return_id
             WHERE r.node = ?1 AND r.term = ?2 AND (h.state <> 'applied' OR h.error LIKE 'superseded:%')
             ORDER BY h.at_wall, h.id",
        ).bind(node).bind(term).fetch_all(&mut *txn).await?;
        if !records.is_empty() {
            let file = ws.join(STALE_DIR).join(format!("discard-{id}.json"));
            let doc = serde_json::json!({
                "return": id, "node": node, "term": super::changes::scope_term(term), "cause": DISCARDED, "closed_at": now.to_rfc3339(),
                "records": records.iter().map(|(id, state, record)| serde_json::json!({
                    "id": id, "state": state,
                    "record": serde_json::from_str::<serde_json::Value>(record)
                        .unwrap_or_else(|_| serde_json::Value::String(record.clone())),
                })).collect::<Vec<_>>(),
            });
            role::write_private(&file, &serde_json::to_vec_pretty(&doc)?)?;
        }
        sqlx::query("UPDATE held_records SET state = 'applied', action = 'keep-primary', decided_by = 'code',
                      decided_at = ?3, applied_at = ?3, error = ?4
                      WHERE return_id IN (SELECT id FROM returns WHERE node = ?1 AND term = ?2)
                        AND (state <> 'applied' OR error LIKE 'superseded:%')")
            .bind(node).bind(term).bind(at).bind(DISCARDED).execute(&mut *txn).await?;
        sqlx::query("UPDATE returns SET closed_at = ?3, acknowledged = 1, active_here = 0,
                      completion_problem = NULL, closed_reason = ?4, end_published = 0 WHERE node = ?1 AND term = ?2")
            .bind(node).bind(term).bind(at).bind(DISCARDED).execute(&mut *txn).await?;
        sqlx::query("DELETE FROM superseded_notices WHERE return_id IN (SELECT id FROM returns WHERE node = ?1 AND term = ?2)")
            .bind(node).bind(term).execute(&mut *txn).await?;
    }
    txn.commit().await?;
    super::return_state::publish_closed(ws, pool).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::swarm::compare::Op;
    fn record(id: &str) -> String {
        let mut key = serde_json::Map::new();
        key.insert("id".into(), serde_json::Value::from(7));
        serde_json::to_string(&ChangeRecord {
            transfer: None, id: id.into(), db: "reminders.db".into(), table: "reminders".into(), op: Op::Insert, key, before: None,
            after: Some(serde_json::from_value(serde_json::json!({"id": 7, "body": "written on the returning node"})).unwrap()),
            for_agent: false, operator_only: true, dependencies: Vec::new(), origin: None, refs: Vec::new(), here: None,
            return_term: None, return_generation: 0, no_base: false, object_member: false,
        })
        .unwrap()
    }
    async fn hold(pool: &SqlitePool, ret: i64, term: Option<i64>, id: &str, text: &str) {
        sqlx::query("INSERT OR IGNORE INTO returns (id, node, opened_at, term) VALUES (?1, 'node-b', 1, ?2)")
            .bind(ret).bind(term).execute(pool).await.unwrap();
        sqlx::query("INSERT INTO held_records (id, return_id, node, db, tbl, op, record, state, at_wall) VALUES (?1, ?2, 'node-b', 'reminders.db', 'reminders', 'insert', ?3, 'operator', 1)")
            .bind(id).bind(ret).bind(text).execute(pool).await.unwrap();
    }
    #[tokio::test]
    async fn f7_a_return_this_build_cannot_complete_is_listed_and_closed_by_the_operators_command() {
        let d = tempfile::tempdir().unwrap();
        let ws = d.path();
        std::fs::create_dir_all(ws.join("memory")).unwrap();
        crate::swarm::test_support::set_gate(ws, crate::swarm::test_support::Gate::Off, "");
        let pool = crate::swarm::store::open(ws).await.unwrap();
        hold(&pool, 1, None, "a1", &record("a1")).await;
        hold(&pool, 2, Some(12), "b1", r#"{"id":"b1","an_older_field":true}"#).await;
        hold(&pool, 3, Some(17), "c1", &record("c1")).await;
        let stale = list(ws, &pool).await.unwrap();
        assert_eq!(stale.iter().map(|s| (s.id, s.cause)).collect::<Vec<_>>(), [(2, Cause::Unreadable)],
            "a current return (term 17, readable, its node not past it) is not listed; L7: nor a term-less one whose node is not known to have left it");
        let line = stale[0].line();
        assert!(line.contains("cannot complete with this build") && line.contains("'nucleus swarm return close-stale 2'") && line.contains(STALE_DIR), "{line}");
        pool.close().await;
        assert!(close(ws, 3).await.is_err(), "a return this build can complete is not closed this way");
        let file = close(ws, 2).await.unwrap();
        let kept: serde_json::Value = serde_json::from_slice(&std::fs::read(&file).unwrap()).unwrap();
        assert_eq!(kept["records"][0]["id"], "b1");
        assert_eq!(kept["records"][0]["record"]["an_older_field"], true, "the returning node's record is kept whole");
        assert!(file.file_name().unwrap().to_str().unwrap().starts_with("return-2-"));
        let pool = crate::swarm::store::open(ws).await.unwrap();
        let (closed, active): (Option<i64>, i64) = sqlx::query_as("SELECT closed_at, active_here FROM returns WHERE id = 2").fetch_one(&pool).await.unwrap();
        assert!(closed.is_some() && active == 0);
        let (state, action): (String, String) = sqlx::query_as("SELECT state, action FROM held_records WHERE id = 'b1'").fetch_one(&pool).await.unwrap();
        assert_eq!((state.as_str(), action.as_str()), ("applied", "keep-primary"), "this node's rows stay: nothing was applied");
        assert!(list(ws, &pool).await.unwrap().is_empty());
        pool.close().await;
    }

    /// L6 (review after the acceptance): close-stale runs only where the
    /// board is visible (the serving node), and never closes a record that
    /// is being decided or applied.
    #[tokio::test]
    async fn l6_close_stale_refuses_on_a_worker_and_under_a_record_being_applied() {
        use crate::swarm::test_support::{set_gate, Gate};
        let d = tempfile::tempdir().unwrap();
        let ws = d.path();
        std::fs::create_dir_all(ws.join("memory")).unwrap();
        set_gate(ws, Gate::NotPrimary, "");
        let pool = crate::swarm::store::open(ws).await.unwrap();
        hold(&pool, 2, Some(12), "b1", r#"{"id":"b1","an_older_field":true}"#).await;
        pool.close().await;
        let e = close(ws, 2).await.unwrap_err();
        assert!(format!("{e:#}").contains("does not serve"), "{e:#}");
        let pool = crate::swarm::store::open(ws).await.unwrap();
        let open: Option<i64> = sqlx::query_scalar("SELECT closed_at FROM returns WHERE id = 2").fetch_one(&pool).await.unwrap();
        assert_eq!(open, None, "nothing changed on the worker");
        pool.close().await;
        // On a node whose board is visible, a record in state decided
        // blocks the close.
        set_gate(ws, Gate::Off, "");
        let pool = crate::swarm::store::open(ws).await.unwrap();
        sqlx::query("INSERT INTO held_records (id, return_id, node, db, tbl, op, record, state, at_wall) VALUES ('b2', 2, 'node-b', 'reminders.db', 'reminders', 'insert', ?1, 'decided', 1)")
            .bind(record("b2")).execute(&pool).await.unwrap();
        pool.close().await;
        let e = close(ws, 2).await.unwrap_err();
        assert!(format!("{e:#}").contains("being decided or applied"), "{e:#}");
        let pool = crate::swarm::store::open(ws).await.unwrap();
        let state: String = sqlx::query_scalar("SELECT state FROM held_records WHERE id = 'b2'").fetch_one(&pool).await.unwrap();
        assert_eq!(state, "decided");
        pool.close().await;
    }

    /// The returning node reports a later term and no return of this term.
    #[tokio::test]
    async fn f7_a_return_its_node_has_left_is_listed() {
        use swarm_proto::clock::{Clock, SystemClock};
        use swarm_proto::keys::SigningKey;
        use swarm_proto::wire::*;
        let d = tempfile::tempdir().unwrap();
        let ws = d.path();
        let k = SigningKey::from_pkcs8(&SigningKey::generate().unwrap()).unwrap();
        std::fs::write(ws.join("nucleus.toml"), format!("[swarm]\nenabled=true\ndecider_key=\"{}\"\n[nodes]\nname=\"node-a\"\n[instance]\ntest=true\n", k.public_key_b64())).unwrap();
        let c = SystemClock;
        let report = |return_id: Option<String>| Report {
            operator: OperatorStatus { return_id, ..Default::default() },
            node: "node-b".into(), instance_kind: InstanceKind::Test, seq: 1, sent_at_wall: c.wall_ms(),
            self_check: SelfCheck { internet: Check::Ok, disk: Check::Ok, jobs: Check::Ok, ticks: Check::Ok, whatsapp: Check::Ok },
            state: NodeState { working: true, may_be_primary: true, why: vec![], copy: None },
            term_seen: 20, list_version: None, clone: Default::default(), want_validity_ms: None, reconciling: None, broker_nonce: None,
        };
        let store = |return_id: Option<String>| {
            let a = Answer {
                observations: vec![Observation { report: report(return_id), received_wall: c.wall_ms(), problems: vec![], down_since_wall: None, return_since_wall: None }],
                history: vec![], push_receipts: vec![], to: "node-a".into(), seq: 1, instance_kind: InstanceKind::Test,
                primary: Some("node-a".into()), term: 20, validity_ms: 60_000, list_version: "v".into(),
                nodes: vec![NodeKey { name: "node-a".into(), public_key: "a".into() }, NodeKey { name: "node-b".into(), public_key: "b".into() }],
                as_of_wall: c.wall_ms(), note: None, broker_nonce: None,
            };
            role::store(ws, &role::StoredAnswer { format: role::ANSWER_FORMAT, answer: seal(&k, &a), sent_at_boot_ms: c.now().as_millis() as u64,
                boot_id: c.boot_id().unwrap(), sent_at_wall: c.wall_ms(), received_at_wall: c.wall_ms(), highest_term: 20, named_since_boot_ms: None, named_term: Some(20) }).unwrap();
        };
        std::fs::create_dir_all(ws.join("memory")).unwrap();
        let pool = crate::swarm::store::open(ws).await.unwrap();
        // The board's projection is of the serving term already.
        sqlx::query("INSERT INTO return_projection VALUES (1, 20)").execute(&pool).await.unwrap();
        hold(&pool, 6, Some(6), "d1", &record("d1")).await;
        store(Some(format!("6-{}", c.wall_ms())));
        assert!(list(ws, &pool).await.unwrap().is_empty(), "its node is still in this return");
        store(None);
        assert_eq!(list(ws, &pool).await.unwrap().iter().map(|s| s.cause).collect::<Vec<_>>(), [Cause::Superseded]);
        store(Some(format!("19-{}", c.wall_ms())));
        assert_eq!(list(ws, &pool).await.unwrap().len(), 1, "a later return of the node supersedes this one");
        // L7: a term-less return is listed only once its node reports no
        // return in progress (this build still completes one otherwise).
        hold(&pool, 9, None, "n1", &record("n1")).await;
        assert!(!list(ws, &pool).await.unwrap().iter().any(|s| s.id == 9), "its node is in a return: it may still complete");
        store(None);
        assert!(list(ws, &pool).await.unwrap().iter().any(|s| s.id == 9 && s.cause == Cause::NoTerm));
        store(Some(format!("19-{}", c.wall_ms())));
        // A record of an older format no longer breaks the whole list.
        hold(&pool, 7, Some(7), "e1", r#"{"id":"e1","an_older_field":true}"#).await;
        pool.close().await;
        let open = super::super::open_records(ws).await.expect("the list is not an error");
        assert!(open.iter().any(|r| r.id == "d1") && !open.iter().any(|r| r.id == "e1"));
        let waiting = super::super::waiting_returns(ws).await.unwrap();
        assert!(waiting.iter().any(|w| w.0 == 7 && w.5.iter().any(|p| p.contains("close-stale 7"))), "{waiting:?}");
    }
}
