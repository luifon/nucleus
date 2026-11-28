//! Reconciliation by an agent, and the operator once (ADR-049 §2.5,
//! package S11, ruling D-S11.1).
//!
//! The records no rule covers reach the primary over S10's change route
//! marked for the agent ([`hold`]); the primary keeps them in `swarm.db`
//! (`held_records`, one `returns` row per return of a node) and answers
//! "held" until each is decided and applied. The returning node stays
//! returning until its last record is closed; the primary serves throughout.
//!
//! [`step`] runs on the primary after every stored answer while it holds a
//! permit: it starts one agent run per return at a time, at most `[swarm]
//! reconcile_agent_runs` per return (default 0): a task (ADR-033) at level
//! `hard` with the read-only profile, whose brief is code-built ([`brief`]):
//! the instruction names only table kinds and the closed actions; every row
//! value is inside the data fence. The answer is a closed JSON list
//! ([`parse_answer`]): one action per record from that record's offered
//! actions; anything else refuses the whole answer and the records wait for
//! the operator.
//!
//! An action is offered for a record only when its inverse can be computed
//! ([`options`]); the inverse is stored before the action is applied
//! ([`apply_decision`]), and applying goes through the owning module's write
//! function (`changes::apply_record` with [`Rule::Exact`]), like a rule's
//! result: it changes rows only and causes no outward act by itself.
//!
//! Records marked "ask operator", and records left after a refused or failed
//! run or after the last run, wait for the operator: one needs-you item per
//! return (`needs_you`'s swarm source), decided with `nucleus swarm return
//! decide` from his terminal ([`decide`]); the dashboard page and routes are
//! added at the join (see the implementation notes).
//!
//! Fix round of S11. A multi-row object (a work run with its rows, an intake
//! arrival with its assignment, a document, an automatic edit with its
//! review) is decided by code rules, never by the agent ([`object_rule`]):
//! one only on the returning node is added whole (a run blocked with the
//! reason [`RETURNED_REASON`]); one on both nodes keeps the primary's version
//! and the returning node's version is stored as bounded evidence with its
//! facts, listed in the return's item. The agent is a one-shot session with
//! no tools ([`SessionRunner`]). Each decision is written to the target
//! database (`swarm_decisions`, cloned with it) before it is applied, so a
//! stop after the action and a new primary both continue from it.

use std::path::Path;

use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use super::changes::{self, Applied, ChangeRecord};
use super::compare::Op;
use super::rules::{self, Rule};

mod return_state;
pub mod stale;
pub mod superseded;
pub(super) use return_state::refresh as refresh_returns;

/// The closed set of actions (D-S11.1).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, ts_rs::TS)]
#[ts(export, rename = "ReconcileAction")]
#[serde(rename_all = "kebab-case")]
pub enum Action {
    /// Add the returning node's row as a row of its own (with a new id when
    /// its id is taken). Inverse: delete that row.
    InsertAsNew,
    /// Keep the primary's row; nothing changes. Inverse: nothing.
    KeepPrimary,
    /// Replace the primary's row with the returning node's version.
    /// Inverse: the primary's row as it was.
    ApplyUpdate,
    /// The agent only: the operator decides.
    AskOperator,
}

impl Action {
    pub const ALL: [Action; 4] = [Action::InsertAsNew, Action::KeepPrimary, Action::ApplyUpdate, Action::AskOperator];

    pub fn word(self) -> &'static str {
        match self {
            Action::InsertAsNew => "insert-as-new",
            Action::KeepPrimary => "keep-primary",
            Action::ApplyUpdate => "apply-update",
            Action::AskOperator => "ask-operator",
        }
    }

    pub fn parse(s: &str) -> Option<Action> {
        Action::ALL.into_iter().find(|a| a.word() == s)
    }

    /// The code-owned meaning shown with the action (brief, terminal).
    pub fn meaning(self) -> &'static str {
        match self {
            Action::InsertAsNew => "add the returning node's row as a separate row",
            Action::KeepPrimary => "keep the primary's row; the returning node's change is dropped",
            Action::ApplyUpdate => "replace the primary's row with the returning node's version",
            Action::AskOperator => "leave the decision to the operator",
        }
    }
}

/// What the primary answers the returning node about a held record.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Held {
    Waiting,
    /// Decided and applied (a row changed); `new_id` for D-S10.1.
    Applied { new_id: Option<(String, String)> },
    /// Decided: the primary's row stays.
    KeptPrimary,
}

pub const PENDING: &str = "pending";
pub const IN_RUN: &str = "in_run";
pub const OPERATOR: &str = "operator";
pub const DECIDED: &str = "decided";
pub const APPLIED: &str = "applied";

/// Fix round of S11, H1: the code-owned reason of a run added from a
/// returning node (it is added blocked; the operator retries or cancels it).
pub const RETURNED_REASON: &str = "returned from another node";

/// Fix round of S11, M2 and M4: the decisions of held records, in the target
/// database (cloned with the rows they changed): a stop after the action and
/// a new primary read them.
pub const DECISIONS_TABLE: &str = "swarm_decisions";

/// Fix round of S11, H5: the largest brief of one agent run.
pub const BRIEF_MAX: usize = crate::tasks::MAX_BRIEF_CHARS;

/// Fix round of S11, M5: at most this many pending records of one return are
/// read per step.
const READ_MAX: i64 = 500;

/// The evidence of a kept version is cut to this many characters.
const EVIDENCE_MAX: usize = 4_000;

fn now_ms() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

/// A return has the same operator item on each serving node. Keep the
/// number within the range that the dashboard represents exactly.
pub(crate) fn stable_return_id(node: &str, term: i64) -> i64 {
    use sha2::{Digest, Sha256};
    let digest = Sha256::digest(format!("{node}|{term}").as_bytes());
    let bytes = <[u8; 8]>::try_from(&digest[..8]).expect("SHA-256 contains eight bytes");
    (i64::from_be_bytes(bytes) & ((1_i64 << 52) - 1)) | (1_i64 << 52)
}

/// The return of `node` that began in `term` (one row for the return's whole
/// life, reopened when a record arrives after it closed); with no term (an
/// older sender), the open return or a new one.
async fn return_of(pool: &sqlx::SqlitePool, node: &str, term: Option<i64>) -> Result<i64> {
    if let Some(t) = term {
        let id = stable_return_id(node, t);
        use sqlx::Connection as _;
        let mut conn = pool.acquire().await?;
        let mut txn = conn.begin_with("BEGIN IMMEDIATE").await?;
        sqlx::query("INSERT INTO returns (id, node, opened_at, term)
                      SELECT ?1, ?2, ?3, ?4 WHERE NOT EXISTS (SELECT 1 FROM returns WHERE node = ?2 AND term = ?4)")
            .bind(id).bind(node).bind(now_ms()).bind(t).execute(&mut *txn).await?;
        let ret = sqlx::query_scalar("UPDATE returns SET closed_at = NULL, active_here = 1, closed_reason = NULL, end_published = 0
                    WHERE id = (SELECT id FROM returns WHERE node = ?1 AND term = ?2 ORDER BY id LIMIT 1)
                      AND closed_reason IS NOT ?3 RETURNING id")
            .bind(node).bind(t).bind(super::changes::DISCARDED).fetch_one(&mut *txn).await?;
        superseded::reopened(&mut txn, ret).await?;
        txn.commit().await?;
        return Ok(ret);
    }
    if let Some(id) = sqlx::query_scalar::<_, i64>("SELECT id FROM returns WHERE node = ?1 AND term IS NULL AND closed_at IS NULL ORDER BY id DESC LIMIT 1")
        .bind(node)
        .fetch_optional(pool)
        .await?
    {
        return Ok(id);
    }
    Ok(sqlx::query("INSERT INTO returns (node, opened_at) VALUES (?1, ?2)").bind(node).bind(now_ms()).execute(pool).await?.last_insert_rowid())
}

/// The stored decision of record `id` in the target database, if one.
async fn stored_decision(ws: &Path, db: &str, id: &str) -> Option<(String, Option<String>, String)> {
    let path = ws.join("memory").join(db);
    if !path.exists() {
        return None;
    }
    let pool = crate::db::open_read_only(&path).await.ok()?;
    let r = sqlx::query_as::<_, (String, Option<String>, String)>(&format!("SELECT action, new_id, decided_by FROM {DECISIONS_TABLE} WHERE record = ?1"))
        .bind(id)
        .fetch_optional(&pool)
        .await
        .ok()
        .flatten();
    pool.close().await;
    r
}

/// Write the decision of record `id` into its target database (before the
/// action is applied).
async fn store_decision(ws: &Path, db: &str, id: &str, node: &str, plan: &Plan, by: &str) -> Result<()> {
    let pool = crate::db::open(&ws.join("memory").join(db)).await?;
    let r = async {
        sqlx::query(&format!(
            "CREATE TABLE IF NOT EXISTS {DECISIONS_TABLE} (record TEXT PRIMARY KEY, node TEXT NOT NULL, action TEXT NOT NULL, decided_by TEXT NOT NULL,
               forward TEXT, inverse TEXT, new_id TEXT, at_wall INTEGER NOT NULL)"
        ))
        .execute(&pool)
        .await?;
        sqlx::query(&format!(
            "INSERT INTO {DECISIONS_TABLE} (record, node, action, decided_by, forward, inverse, new_id, at_wall) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
             ON CONFLICT(record) DO UPDATE SET action = excluded.action, decided_by = excluded.decided_by, forward = excluded.forward,
               inverse = excluded.inverse, new_id = excluded.new_id, at_wall = excluded.at_wall"
        ))
        .bind(id)
        .bind(node)
        .bind(plan.action.word())
        .bind(by)
        .bind(plan.forward.as_ref().map(serde_json::to_string).transpose()?)
        .bind(plan.inverse.as_ref().map(serde_json::to_string).transpose()?)
        .bind(plan.new_id.as_ref().map(serde_json::to_string).transpose()?)
        .bind(now_ms())
        .execute(&pool)
        .await?;
        anyhow::Ok(())
    }
    .await;
    pool.close().await;
    r
}

async fn stored_inverse(ws: &Path, db: &str, id: &str) -> Result<Option<String>> {
    let pool = crate::db::open_read_only(&ws.join("memory").join(db)).await?;
    let inverse = sqlx::query_scalar(&format!("SELECT inverse FROM {DECISIONS_TABLE} WHERE record = ?1"))
        .bind(id)
        .fetch_one(&pool)
        .await;
    pool.close().await;
    Ok(inverse?)
}

/// Remove the decision of record `id` from its target database (an undo).
async fn forget_decision(ws: &Path, db: &str, id: &str) -> Result<()> {
    let pool = crate::db::open(&ws.join("memory").join(db)).await?;
    let _ = sqlx::query(&format!("DELETE FROM {DECISIONS_TABLE} WHERE record = ?1")).bind(id).execute(&pool).await;
    pool.close().await;
    Ok(())
}

/// The route's side on the primary: keep `rec` of `from` for a decision,
/// or answer its decision. Idempotent by the record's id. A record decided
/// by an earlier primary (its decision is in the target database, cloned
/// here) is answered from that decision, never decided again (M4).
pub async fn hold(ws: &Path, from: &str, rec: &ChangeRecord) -> Result<Held> {
    let earlier = stored_decision(ws, &rec.db, &rec.id).await;
    let pool = super::store::open(ws).await?;
    let r = async {
        if let Some(term) = rec.return_scope()? {
            return_state::refresh(ws, &pool).await?;
            let terminal: bool = sqlx::query_scalar("SELECT EXISTS (
                SELECT 1 FROM returns WHERE node = ?1 AND term = ?2 AND closed_at IS NOT NULL AND closed_reason NOT LIKE 'superseded:%' AND end_published = 1)")
                .bind(from).bind(term).fetch_one(&pool).await?;
            if terminal {
                return Ok(match &earlier {
                    Some((action, new_id, _)) if action != Action::KeepPrimary.word() => Held::Applied {
                        new_id: new_id.as_deref().and_then(|id| serde_json::from_str(id).ok()),
                    },
                    _ => Held::KeptPrimary,
                });
            }
            let urgent = rec.operator_only && !follows_object_without_base(rec);
            return_state::publish_hold(ws, from, rec, if urgent { OPERATOR } else { PENDING }, None).await?;
            let old: Option<(i64, i64)> = sqlx::query_as("SELECT r.active_here, r.id FROM returns r
                JOIN held_records h ON h.return_id = r.id WHERE h.id = ?1")
                .bind(&rec.id).fetch_optional(&pool).await?;
            let old = old.map(|(active, _)| active);
            if old == Some(0) {
                // M6: the closed return is reopened by its record: the notice
                // of its closing is no longer owed.
                let ret = return_of(&pool, from, rec.return_scope()?).await?;
                let (state, action, new_id, by) = match earlier.as_ref() {
                    Some((action, new_id, by)) => (DECIDED, Some(action), new_id.as_deref(), Some(by)),
                    None => (if urgent { OPERATOR } else { PENDING }, None, None, None),
                };
                sqlx::query("UPDATE held_records SET return_id = ?2, state = ?3, action = ?4,
                    new_id = ?5, decided_by = ?6, forward = NULL, inverse = NULL WHERE id = ?1")
                    .bind(&rec.id).bind(ret).bind(state).bind(action).bind(new_id).bind(by)
                    .execute(&pool).await?;
            }
        }
        let row: Option<(String, Option<String>, Option<String>)> =
            sqlx::query_as("SELECT state, action, new_id FROM held_records WHERE id = ?1").bind(&rec.id).fetch_optional(&pool).await?;
        Ok(match row {
            None => {
                let ret = return_of(&pool, from, rec.return_scope()?).await?;
                let (state, action, new_id, by) = match &earlier {
                    // Applied by an earlier primary when the decision is
                    // there; `decided` is settled by the next step (M2).
                    Some((a, n, b)) => (DECIDED, Some(a.clone()), n.clone(), Some(b.clone())),
                    None => (PENDING, None, None, None),
                };
                sqlx::query(
                    "INSERT INTO held_records (id, return_id, node, db, tbl, op, record, state, action, new_id, decided_by, at_wall)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12) ON CONFLICT(id) DO NOTHING",
                )
                .bind(&rec.id)
                .bind(ret)
                .bind(from)
                .bind(&rec.db)
                .bind(&rec.table)
                .bind(rec.op.word())
                .bind(serde_json::to_string(rec)?)
                .bind(if rec.operator_only && !follows_object_without_base(rec) && state == PENDING { OPERATOR } else { state })
                .bind(action)
                .bind(new_id)
                .bind(by)
                .bind(now_ms())
                .execute(&pool)
                .await?;
                Held::Waiting
            }
            Some((state, action, new_id)) if state == APPLIED => match action.as_deref().and_then(Action::parse) {
                Some(Action::KeepPrimary) => Held::KeptPrimary,
                _ => Held::Applied { new_id: new_id.and_then(|t| serde_json::from_str(&t).ok()) },
            },
            Some((state,_,_)) if rec.operator_only && !follows_object_without_base(rec) && matches!(state.as_str(),PENDING|IN_RUN|OPERATOR)=>{
                sqlx::query("UPDATE held_records SET record=?2,state='operator',error='the return now requires the operator' WHERE id=?1")
                    .bind(&rec.id).bind(serde_json::to_string(rec)?).execute(&pool).await?;
                Held::Waiting
            },
            Some((state, _, _)) => {
                // A resend before the decision replaces the stored record
                // (its references may be rewritten since).
                if state == PENDING || state == OPERATOR {
                    sqlx::query("UPDATE held_records SET record = ?2 WHERE id = ?1 AND state IN ('pending', 'operator')")
                        .bind(&rec.id)
                        .bind(serde_json::to_string(rec)?)
                        .execute(&pool)
                        .await?;
                }
                Held::Waiting
            }
        })
    }
    .await;
    pool.close().await;
    r
}

// ── the options and their inverses ──────────────────────────────────────

/// One offered action: the change it applies and the change that undoes it,
/// both as change records applied with [`Rule::Exact`] (`None`: no change).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Plan {
    pub action: Action,
    pub forward: Option<ChangeRecord>,
    pub inverse: Option<ChangeRecord>,
    #[serde(default)]
    pub cannot_undo: Option<String>,
    /// D-S10.1: the old and new id when the row gets a new id.
    pub new_id: Option<(String, String)>,
}

fn derived_id(base: &str, what: &str) -> String {
    use sha2::{Digest, Sha256};
    Sha256::digest(format!("{base}|{what}").as_bytes()).iter().take(16).map(|b| format!("{b:02x}")).collect()
}

/// The primary's row of `rec`'s key now, and its integer key column (when
/// the table has a single integer primary key).
async fn primary_row(ws: &Path, rec: &ChangeRecord) -> Result<(Option<Map<String, Value>>, Option<String>, i64)> {
    let path = ws.join("memory").join(&rec.db);
    if !path.exists() {
        return Ok((None, None, 0));
    }
    let pool = crate::db::open_read_only(&path).await?;
    let r = async {
        let mut c = pool.acquire().await?;
        let cols: Vec<(String, String, i64)> = sqlx::query_as(&format!("SELECT name, type, pk FROM pragma_table_info('{}')", rec.table)).fetch_all(&mut *c).await?;
        let pk: Vec<&(String, String, i64)> = cols.iter().filter(|(_, _, p)| *p > 0).collect();
        let int_pk = (pk.len() == 1 && pk[0].1.to_uppercase().contains("INT")).then(|| pk[0].0.clone());
        let max: i64 = match &int_pk {
            Some(k) => sqlx::query_scalar(&format!("SELECT COALESCE(MAX(\"{k}\"), 0) FROM \"{}\"", rec.table)).fetch_one(&mut *c).await.unwrap_or(0),
            None => 0,
        };
        let row = if rec.key.contains_key("rowid") || rec.key.is_empty() {
            None
        } else {
            let mut key = rec.key.clone();
            if let (Some(origin), [pk]) = (&rec.origin, pk.as_slice()) {
                if let Some(remote) = origin.key.get(&pk.0) {
                    if let Some(local) = changes::local_key_of(ws, &rec.db, &rec.table, &origin.node, remote).await {
                        key.insert(pk.0.clone(), local);
                    }
                }
            }
            let by: Vec<(String, Value)> = key.into_iter().collect();
            changes::select_row(&mut c, &rec.table, &by).await?
        };
        anyhow::Ok((row, int_pk, max))
    }
    .await;
    pool.close().await;
    r
}

/// F-O: whether `row` would take a unique key (other than the primary key)
/// that a row of the primary already has: inserting it would fail (an
/// outbound message with the same `dedup_key` is the same message). A key
/// with a NULL part never conflicts; a partial unique index counts as a
/// conflict when any row matches (the safe side: the row is then not
/// offered as new). Not counting the row `except` (review L7: an update of
/// the primary's row may keep its own unique key).
async fn unique_taken_except(ws: &Path, db: &str, table: &str, row: &Map<String, Value>, except: Option<&Map<String, Value>>) -> Result<bool> {
    Ok(unique_taken_by(ws, db, table, row, except).await?.is_some())
}

/// Finding 6 after the acceptance on the final build: the columns of the
/// first unique key the row would take (names from the table's schema, no
/// value), or None.
async fn unique_taken_by(ws: &Path, db: &str, table: &str, row: &Map<String, Value>, except: Option<&Map<String, Value>>) -> Result<Option<Vec<String>>> {
    let path = ws.join("memory").join(db);
    if !path.exists() {
        return Ok(None);
    }
    let pool = crate::db::open_read_only(&path).await?;
    let r = async {
        let mut c = pool.acquire().await?;
        let idx: Vec<(String, i64, String)> =
            sqlx::query_as(&format!("SELECT name, \"unique\", origin FROM pragma_index_list('{table}')")).fetch_all(&mut *c).await?;
        for (name, unique, origin) in idx {
            if unique == 0 || origin == "pk" {
                continue;
            }
            let cols: Vec<(String,)> = sqlx::query_as(&format!("SELECT name FROM pragma_index_info('{name}')")).fetch_all(&mut *c).await?;
            let by: Vec<(String, Value)> = cols.into_iter().map(|(col,)| { let v = row.get(&col).cloned().unwrap_or(Value::Null); (col, v) }).collect();
            if by.is_empty() || by.iter().any(|(_, v)| v.is_null()) {
                continue;
            }
            match changes::select_row(&mut c, table, &by).await? {
                Some(found) if Some(&found) != except => return anyhow::Ok(Some(by.into_iter().map(|(col, _)| col).collect())),
                _ => {}
            }
        }
        anyhow::Ok(None)
    }
    .await;
    pool.close().await;
    r
}

async fn primary_for_record(ws:&Path,rec:&ChangeRecord)->Result<Option<Map<String,Value>>> {
    let mut resolved=rec.clone();
    if let Some(key)=changes::resolve_origin_key(ws,rec).await?{resolved.key=key;}
    Ok(primary_row(ws,&resolved).await?.0)
}

/// The actions offered for `rec` with their changes and inverses: only an
/// action whose inverse can be computed. `agent`: whether "ask operator" is
/// offered (to the agent, not to the operator).
pub async fn options(ws: &Path, rec: &ChangeRecord, agent: bool) -> Result<Vec<Plan>> {
    Ok(options_explained(ws, rec, agent).await?.0)
}

/// The code-owned line that says why "insert as new" is not offered for a
/// row: the primary holds a row with the same unique key.
pub fn insert_withheld_text(table: &str, columns: &[String]) -> String {
    format!(
        "'insert as new' is not offered: this node already holds a row of {table} with the same {} (a unique key), so the insert would fail",
        columns.join(", ")
    )
}

/// [`options`], and why "insert as new" is not among them when a unique key
/// of the primary's rows withholds it (finding 6).
pub async fn options_explained(ws: &Path, rec: &ChangeRecord, agent: bool) -> Result<(Vec<Plan>, Option<String>)> {
    let mut withheld: Option<String> = None;
    let mut resolved=rec.clone();
    let identity=changes::resolve_origin_key(ws,rec).await?;
    if let Some(key)=&identity {
        resolved.key=key.clone();
        if let Some(after)=resolved.after.as_mut(){for(k,v)in key{after.insert(k.clone(),v.clone());}}
    }
    let rec=&resolved;
    let (row, int_pk, max) = primary_row(ws, rec).await?;
    let mut out = vec![Plan { action: Action::KeepPrimary, forward: None, inverse: None, cannot_undo: None, new_id: None }];
    let keyed = !rec.key.contains_key("rowid") && !rec.key.is_empty();
    // A new decision after an undo gets new outcome ids. A partial
    // decision instead reuses its stored journal, below.
    let revision=uuid::Uuid::new_v4().simple().to_string();
    if let (Some(after), true) = (rec.after.clone(), keyed && !(identity.is_some() && row.is_none())) {
        let at = |key: Map<String, Value>, after: Map<String, Value>, op: Op, what: &str| ChangeRecord {
            transfer: None,
            id: derived_id(&format!("{}|{revision}",rec.id), what),
            db: rec.db.clone(),
            table: rec.table.clone(),
            op,
            key,
            before: None,
            after: Some(after),
            for_agent: false,
            operator_only: false,
            dependencies: Vec::new(),
            // Fix round of S10: a decision's change carries the record's
            // origin and references (resolved on this node); an inverse
            // names rows of this node only.
            origin: if what == "forward" { rec.origin.clone() } else { None },
            refs: if what == "forward" { rec.refs.clone() } else { Vec::new() },
            here: None,
            return_term: rec.return_term,
            return_generation: rec.return_generation,
            no_base: false,
            object_member: false,
        };
        let free_taken = if row.is_none() { unique_taken_by(ws, &rec.db, &rec.table, &after, None).await? } else { None };
        match &row {
            // The key is free here: insert under it; undo by deleting it.
            None if free_taken.is_some() => {
                withheld = free_taken.as_deref().map(|cols| insert_withheld_text(&rec.table, cols));
            }
            None => {
                let fwd = at(rec.key.clone(), after.clone(), Op::Insert, "forward");
                let mut inv = at(rec.key.clone(), Map::new(), Op::Delete, "inverse");
                inv.after = None;
                out.push(Plan { action: Action::InsertAsNew, forward: Some(fwd), inverse: Some(inv), cannot_undo: None, new_id: None });
            }
            Some(primary) => {
                // A taken integer key: insert under the next free one.
                let independent_key = int_pk.as_ref().filter(|k| {
                    !rules::refs_of(&rec.db, &rec.table).any(|reference| reference.column == k.as_str())
                });
                let taken = unique_taken_by(ws, &rec.db, &rec.table, &after, None).await?;
                if let (Some(_), Op::Insert | Op::Update, None, Some(cols)) = (independent_key, rec.op, &identity, &taken) {
                    withheld = Some(insert_withheld_text(&rec.table, cols));
                }
                if let (Some(k), Op::Insert | Op::Update, None, None) = (independent_key, rec.op, &identity, &taken) {
                    let new = max + 1;
                    let mut key = Map::new();
                    key.insert(k.clone(), Value::from(new));
                    let mut a = after.clone();
                    a.insert(k.clone(), Value::from(new));
                    let old = rec.key.get(k).map(|v| match v {
                        Value::String(s) => s.clone(),
                        o => o.to_string(),
                    });
                    let fwd = at(key.clone(), a, Op::Insert, "forward");
                    let mut inv = at(key, Map::new(), Op::Delete, "inverse");
                    inv.after = None;
                    out.push(Plan { action: Action::InsertAsNew, forward: Some(fwd), inverse: Some(inv), cannot_undo: None, new_id: old.map(|o| (o, new.to_string())) });
                }
                // Replace the primary's row; undo by writing it back.
                // Review L7: not when the updated row would take a unique
                // key another row of the primary holds (it would fail when
                // applied).
                if rec.op != Op::Delete
                    && primary != &after
                    && !rules::reopens_final(&rec.db, &rec.table, primary, Some(&after))
                    && !unique_taken_except(ws, &rec.db, &rec.table, &after, Some(primary)).await?
                {
                    let mut fwd = at(rec.key.clone(), after.clone(), Op::Update, "forward");
                    fwd.before = Some(primary.clone());
                    let inv = at(rec.key.clone(), primary.clone(), Op::Update, "inverse");
                    out.push(Plan { action: Action::ApplyUpdate, forward: Some(fwd), inverse: Some(inv), cannot_undo: None, new_id: None });
                }
            }
        }
    }
    if !rec.dependencies.is_empty() {
        let mut forwards=Vec::new();let mut inverses=Vec::new();let mut possible=true;
        for parent in &rec.dependencies {
            let known=changes::resolve_origin_key(ws,parent).await?;
            if let Some(key)=known {
                let mut p=parent.clone();p.key=key;
                if primary_row(ws,&p).await?.0.is_none(){possible=false;break;}
                continue;
            }
            let plans=Box::pin(options(ws,parent,false)).await?;
            let Some(plan)=plans.into_iter().find(|p|p.action==Action::InsertAsNew) else {possible=false;break;};
            if let Some(p)=plan.forward {forwards.push(p);}
            if let Some(p)=plan.inverse {inverses.push(p);}
        }
        if possible {
            for plan in out.iter_mut().filter(|p|p.action!=Action::KeepPrimary) {
                if let Some(f)=plan.forward.as_mut(){f.dependencies=forwards.clone();}
                if let Some(i)=plan.inverse.as_mut(){i.dependencies=inverses.clone();}
            }
        } else {out.retain(|p|p.action==Action::KeepPrimary);}
    }
    for plan in &mut out {
        if let (Some(fwd),Some(inv))=(&mut plan.forward,&mut plan.inverse) {
            reserve_group_keys(ws,fwd,inv,&mut std::collections::BTreeSet::new()).await?;
        }
    }
    let mut permitted=Vec::new();
    let mut irreversible=false;
    for mut plan in out {
        if let Some(fwd)=plan.forward.as_mut(){normalize_group(fwd);}
        if let Some(fwd)=&plan.forward {
            let before=if fwd.op==Op::Insert && fwd.key!=rec.key {None} else {row.as_ref()};
            if changes::check_floor(&rec.db,&rec.table,before,fwd.after.as_ref()).is_err(){continue;}
            plan.cannot_undo=plan.inverse.as_ref().and_then(|inv| changes::check_floor(&rec.db,&rec.table,fwd.after.as_ref(),inv.after.as_ref()).err());
            if plan.cannot_undo.is_none() {
                plan.cannot_undo=group_inverse_floor(fwd,plan.inverse.as_ref());
            }
        }
        if agent && plan.cannot_undo.is_some(){irreversible=true;continue;}
        permitted.push(plan);
    }
    let mut out=permitted;
    if agent && irreversible && !out.iter().any(|p|p.forward.is_some()){out.clear();}
    if agent {
        out.push(Plan { action: Action::AskOperator, forward: None, inverse: None, cannot_undo: None, new_id: None });
    }
    // Said only while "insert as new" is indeed missing.
    let withheld = withheld.filter(|_| !out.iter().any(|p| p.action == Action::InsertAsNew));
    Ok((out, withheld))
}

/// Reserve distinct integer keys for an entire journalled group, before
/// any member is applied. Its references still resolve by origin, not by
/// these provisional numbers.
fn reserve_group_keys<'a>(ws:&'a Path,forward:&'a mut ChangeRecord,inverse:&'a mut ChangeRecord,used:&'a mut std::collections::BTreeSet<(String,String,String)>)->std::pin::Pin<Box<dyn std::future::Future<Output=Result<()>>+Send+'a>> {
    Box::pin(async move {
        for (parent,undo) in forward.dependencies.iter_mut().zip(&mut inverse.dependencies) {
            reserve_group_keys(ws,parent,undo,used).await?;
        }
        if forward.op==Op::Insert {
            let token=|r:&ChangeRecord|(r.db.clone(),r.table.clone(),serde_json::to_string(&r.key).unwrap());
            if used.contains(&token(forward)) {
                let (_,integer,max)=primary_row(ws,forward).await?;
                let Some(column)=integer else {bail!("dependency group has conflicting noninteger keys");};
                let mut n=max+1;
                loop {
                    forward.key.insert(column.clone(),Value::from(n));
                    if !used.contains(&token(forward)){break;}n+=1;
                }
                if let Some(row)=forward.after.as_mut(){row.insert(column.clone(),Value::from(n));}
                inverse.key=forward.key.clone();
                if let Some(row)=inverse.after.as_mut(){row.insert(column,Value::from(n));}
            }
            used.insert(token(forward));
        }
        Ok(())
    })
}

fn group_inverse_floor(forward:&ChangeRecord,inverse:Option<&ChangeRecord>)->Option<String> {
    for (i,parent) in forward.dependencies.iter().enumerate() {
        let inverse=inverse.and_then(|r|r.dependencies.get(i));
        if let Err(why)=changes::check_floor(&parent.db,&parent.table,parent.after.as_ref(),inverse.and_then(|r|r.after.as_ref())){return Some(why);}
        if let Some(why)=group_inverse_floor(parent,inverse){return Some(why);}
    }
    None
}

fn normalize_group(rec:&mut ChangeRecord) {
    if rec.db=="whatsapp.db" || rec.db=="jobs.db" {crate::whatsapp_queue::settle(rec,Rule::Exact);}
    if rec.db=="tasks.db" {crate::tasks::settle_swarm_change(rec,Rule::Exact);}
    for parent in &mut rec.dependencies {normalize_group(parent);}
}

/// Store `plan` (its inverse first) for held record `id`, then apply it
/// through the owning module. On a failed application the record waits for
/// the operator with the error. `evidence`: the record, the primary's row
/// at the decision and who decided (stored with the decision). The decision
/// is written to the target database before the action (M2, M4).
pub async fn apply_decision(ws: &Path, id: &str, plan: &Plan, by: &str, evidence: &Value) -> Result<()> {
    let pool = super::store::open(ws).await?;
    let r = async {
        let (db, node): (String, String) = sqlx::query_as("SELECT db, node FROM held_records WHERE id = ?1").bind(id).fetch_one(&pool).await?;
        // H3: the inverse applies only while the row is what the action
        // wrote (its before-image is the action's after-image).
        let mut plan = plan.clone();
        if let (Some(inv), Some(fwd)) = (plan.inverse.as_mut(), plan.forward.as_ref()) {
            inv.before = fwd.after.clone();
        }
        // Each decision's changes have their own ids: a record decided again
        // after an undo is applied again (the owning module answers a
        // repeated id from its stored outcome).
        let nonce = now_ms();
        if let Some(f) = plan.forward.as_mut() {
            f.id = derived_id(id, &format!("forward:{nonce}"));
        }
        if let Some(i) = plan.inverse.as_mut() {
            i.id = derived_id(id, &format!("inverse:{nonce}"));
        }
        // Store the local transition before making it visible to the applier.
        let n = sqlx::query(
            "UPDATE held_records SET state = 'decided', action = ?2, decided_by = ?3, evidence = ?4, inverse = ?5, forward = ?6, new_id = ?7, decided_at = ?8, cannot_undo = ?9, error = NULL
              WHERE id = ?1 AND state IN ('pending', 'in_run', 'operator')",
        )
        .bind(id)
        .bind(plan.action.word())
        .bind(by)
        .bind(evidence.to_string())
        .bind(plan.inverse.as_ref().map(serde_json::to_string).transpose()?)
        .bind(plan.forward.as_ref().map(serde_json::to_string).transpose()?)
        .bind(plan.new_id.as_ref().map(serde_json::to_string).transpose()?)
        .bind(now_ms())
        .bind(&plan.cannot_undo)
        .execute(&pool)
        .await?
        .rows_affected();
        if n == 0 {
            bail!("record {id} is not waiting for a decision");
        }
        store_decision(ws, &db, id, &node, &plan, by).await?;
        settle_decided(ws, &pool, id).await
    }
    .await;
    pool.close().await;
    r
}

/// Apply the stored forward of a `decided` record (again: the owning module
/// answers a forward applied before from its stored outcome) and mark it
/// applied, or give it to the operator with the error (M2).
async fn settle_decided(ws: &Path, pool: &sqlx::SqlitePool, id: &str) -> Result<()> {
    let row: Option<(String, String, String, String, Option<String>, Option<String>, Option<String>, Option<String>, String)> =
        sqlx::query_as("SELECT db, node, action, decided_by, forward, inverse, new_id, cannot_undo, record
                         FROM held_records WHERE id = ?1 AND state = 'decided'")
            .bind(id).fetch_optional(pool).await?;
    let Some((db, node, action, by, forward, inverse, new_id, cannot_undo, record)) = row else { return Ok(()) };
    let forward: Option<ChangeRecord> = forward.as_deref().map(serde_json::from_str).transpose()?;
    // A stop between the local transition and the shared write must never
    // apply a forward without first making its inverse durable.
    if stored_decision(ws, &db, id).await.is_none() {
        let plan = Plan {
            action: Action::parse(&action).context("unknown stored decision action")?,
            forward: forward.clone(),
            inverse: inverse.as_deref().map(serde_json::from_str).transpose()?,
            new_id: new_id.as_deref().map(serde_json::from_str).transpose()?,
            cannot_undo,
        };
        store_decision(ws, &db, id, &node, &plan, &by).await?;
    }
    let applied = match forward {
        None => Ok(Applied::Already),
        Some(forward) => changes::apply_record_group(ws, &forward, false).await,
    };
    match applied {
        Ok(_) => {
            return_state::publish_hold(ws, &node, &serde_json::from_str(&record)?, APPLIED, None).await?;
            sqlx::query("UPDATE held_records SET state = 'applied', applied_at = ?2 WHERE id = ?1 AND state = 'decided'").bind(id).bind(now_ms()).execute(pool).await?;
            Ok(())
        }
        Err(why) => {
            sqlx::query("UPDATE held_records SET state = 'operator', error = ?2 WHERE id = ?1").bind(id).bind(why.chars().take(500).collect::<String>()).execute(pool).await?;
            bail!("the decision could not be applied: {why}")
        }
    }
}

/// Undo the applied decision of held record `id` with its stored inverse
/// (the record then waits for the operator again). H3: only while the row
/// is exactly what the decision wrote; otherwise refused with
/// [`changes::ROW_CHANGED`] or [`changes::ROW_GONE`], and nothing changes.
pub async fn undo(ws: &Path, id: &str) -> Result<()> {
    let pool = super::store::open(ws).await?;
    let r = async {
        let (state, inverse, cannot_undo, db, ret, record): (String, Option<String>, Option<String>, String, i64, String) = sqlx::query_as("SELECT state, inverse, cannot_undo, db, return_id, record FROM held_records WHERE id = ?1").bind(id).fetch_one(&pool).await?;
        if object_parent(&serde_json::from_str(&record)?).is_some() {
            bail!("a single row of a multi-row object cannot be undone");
        }
        if state != APPLIED {
            bail!("record {id} has no applied decision");
        }
        if let Some(why)=cannot_undo {bail!("cannot be undone: {why}");}
        if let Some(inv) = inverse {
            let inv: ChangeRecord = serde_json::from_str(&inv)?;
            changes::check_group_inverse(ws, &inv).await?;
            changes::apply_record_group(ws, &inv, true).await.map_err(anyhow::Error::msg)?;
        }
        forget_decision(ws, &db, id).await?;
        let record = serde_json::from_str(&record)?;
        let node: String = sqlx::query_scalar("SELECT node FROM held_records WHERE id = ?1")
            .bind(id).fetch_one(&pool).await?;
        return_state::publish_hold(ws, &node, &record, OPERATOR, Some("undone")).await?;
        sqlx::query("UPDATE held_records SET state = 'operator', action = NULL, decided_by = NULL, applied_at = NULL, error = 'undone' WHERE id = ?1")
            .bind(id)
            .execute(&pool)
            .await?;
        // L1: the record waits in an open return (its item lists it).
        sqlx::query("UPDATE returns SET closed_at = NULL, closed_reason = NULL, end_published = 0, active_here = 1 WHERE id = ?1").bind(ret).execute(&pool).await?;
        Ok(())
    }
    .await;
    pool.close().await;
    r
}

// ── the brief and the answer ────────────────────────────────────────────

/// One record as the agent sees it.
pub struct Offered {
    pub rec: ChangeRecord,
    pub primary: Option<Map<String, Value>>,
    pub actions: Vec<Action>,
}

/// The brief of one agent run. The instruction part is code-owned and names
/// only table kinds (the database, the table and its rule's reason, all
/// from code) and the closed actions; every value of a row is inside the
/// data fence.
pub fn brief(records: &[Offered]) -> String {
    let f = crate::work::briefs::Fence::new();
    let mut out = String::new();
    out.push_str(
        "You help Nucleus reconcile its own databases after a node returned that had been cut off from the others \
         and served on its own (ADR-049). Each record below is one row: the version the returning node wrote, and the \
         row the primary (this node) has now. For each record choose exactly one of the actions listed for that record.\n\n",
    );
    out.push_str(&crate::work::briefs::data_rules_text(&f));
    out.push_str("\n\nThe actions:\n");
    for a in Action::ALL {
        out.push_str(&format!("- {}: {}.\n", a.word(), a.meaning()));
    }
    out.push_str(
        "\nChoose ask-operator when the rows do not show which version is right. Answer with only this JSON, one entry \
         per record and no other keys or text:\n{\"decisions\": [{\"record\": \"<record id>\", \"action\": \"<action>\"}]}\n\nThe records:\n",
    );
    for o in records {
        let kind = rules::rule_of(&o.rec.db, &o.rec.table).map(|r| r.why).unwrap_or("a table with no rule");
        let actions: Vec<&str> = o.actions.iter().map(|a| a.word()).collect();
        out.push_str(&format!(
            "\nRecord {}: table {} in {} ({kind}); the returning node's change: {}; actions: {}.\n",
            o.rec.id,
            o.rec.table,
            o.rec.db,
            o.rec.op.word(),
            actions.join(", ")
        ));
        let data = serde_json::json!({
            "returning_before": o.rec.before,
            "returning_after": o.rec.after,
            "primary_now": o.primary,
        });
        out.push_str(&f.wrap(&format!("record {}", o.rec.id), &serde_json::to_string_pretty(&data).unwrap_or_default()));
        out.push('\n');
    }
    out
}

/// Why an answer was refused (the records then wait for the operator).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Refused(pub String);

/// Parse the agent's answer against the offered records: exactly one
/// decision per record, each an action offered for it, no other keys.
pub fn parse_answer(text: &str, offered: &[(String, Vec<Action>)]) -> std::result::Result<Vec<(String, Action)>, Refused> {
    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Raw {
        decisions: Vec<RawDecision>,
    }
    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct RawDecision {
        record: String,
        action: String,
    }
    let no = |why: &str| Refused(why.to_string());
    let t = text.trim();
    let t = t.strip_prefix("```json").or_else(|| t.strip_prefix("```")).unwrap_or(t);
    let t = t.strip_suffix("```").unwrap_or(t).trim();
    let raw: Raw = serde_json::from_str(t).map_err(|_| no("the answer is not the closed JSON list"))?;
    let mut out = Vec::new();
    for d in raw.decisions {
        let Some((_, allowed)) = offered.iter().find(|(id, _)| *id == d.record) else {
            return Err(no("a decision names a record that is not in the list"));
        };
        let Some(a) = Action::parse(&d.action) else {
            return Err(no("a decision names an unknown action"));
        };
        if !allowed.contains(&a) {
            return Err(no("a decision names an action not offered for its record"));
        }
        if out.iter().any(|(id, _): &(String, Action)| *id == d.record) {
            return Err(no("a record is decided twice"));
        }
        out.push((d.record, a));
    }
    if out.len() != offered.len() {
        return Err(no("a record of the list has no decision"));
    }
    Ok(out)
}

// ── the runs ────────────────────────────────────────────────────────────

/// How an agent run starts and is read. Production: [`SessionRunner`].
#[async_trait::async_trait]
pub trait Runner: Send + Sync {
    /// Start a run with `brief`: its run id. An error counts as a run that
    /// ended without an answer (H5).
    async fn start(&self, ws: &Path, title: &str, brief: &str) -> Result<Option<String>>;
    /// The run's state.
    async fn poll(&self, ws: &Path, run: &str) -> Result<Polled>;
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Polled {
    Running,
    /// The final answer.
    Done(String),
    /// Ended without an answer (failed, cancelled, refused).
    Ended(String),
}

/// Fix round of S11, H2: the runs as one-shot sessions with no tools
/// ([`session_profile`]): the session reads the brief and answers in text and
/// can do nothing else (no built-in tool, no MCP server, no skill, no added
/// directory). It runs in this process; its answer is written to
/// `memory/swarm/agent-work/<run>.json`. A run whose process ended before
/// the answer is read as ended.
pub struct SessionRunner {
    pub claude: crate::config::ClaudeConfig,
}

pub const TASK_KIND: &str = "swarm-reconcile";
const WORK_DIR: &str = "memory/swarm/agent-work";
const RECONCILE_TMUX: &str = "nucleus-reconcile";

/// The reconcile session's profile: `one_shot_no_tools` (tested by its
/// arguments).
pub fn session_profile(ctx: &crate::session_profile::ProfileContext) -> crate::session_profile::SessionProfile {
    crate::session_profile::SessionProfile::one_shot_no_tools(ctx).max_wait(std::time::Duration::from_secs(600))
}

fn live_runs() -> &'static std::sync::Mutex<std::collections::HashSet<String>> {
    static LIVE: std::sync::OnceLock<std::sync::Mutex<std::collections::HashSet<String>>> = std::sync::OnceLock::new();
    LIVE.get_or_init(Default::default)
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
enum RunFile {
    Done(String),
    Ended(String),
}

#[async_trait::async_trait]
impl Runner for SessionRunner {
    async fn start(&self, ws: &Path, _title: &str, brief: &str) -> Result<Option<String>> {
        let mut table = crate::models::table_at(ws)?;
        table.providers.retain(|provider| provider.runner == "claude-code");
        if let Err(error) = crate::usage::ingest_limits(ws).await {
            tracing::warn!(%error, "swarm agent: current limit readings could not be stored");
        }
        let guard = crate::usage::guard::verdict_at(ws, chrono::Utc::now()).await.ok().map(|(_, v)| v);
        let pool = crate::tasks::open(ws).await?;
        let rows: Vec<(String, i64)> = sqlx::query_as(
            "SELECT l.target, COUNT(*) FROM task_links l JOIN tasks t ON t.id = l.task_id
             WHERE l.rel = ?1 AND t.status IN ('queued','running') GROUP BY l.target",
        ).bind(crate::models::PROVIDER_LINK).fetch_all(&pool).await?;
        pool.close().await;
        let live = live_runs().lock().unwrap_or_else(|e| e.into_inner()).len() as u32;
        let mut sessions: std::collections::HashMap<String, u32> = rows.into_iter()
            .map(|(provider, count)| (provider, (count.max(0) as u32).saturating_add(live))).collect();
        for provider in &table.providers {
            sessions.entry(provider.name.clone()).or_insert(live);
        }
        let facts = crate::models::Facts { sessions, guard, ..Default::default() };
        let crate::models::Chosen::Use(choice) = crate::models::choose(&table, "hard", &facts, &[]) else {
            return Ok(None);
        };
        let _permit = super::gate::act(ws, &super::gate::Action { kind: super::gate::ActionKind::ReconcileTask, max: crate::claude_session::SESSION_START_MAX })?;
        let dir = ws.join(WORK_DIR);
        std::fs::create_dir_all(&dir)?;
        let run = derived_id(&format!("{}-{}", now_ms(), std::process::id()), brief);
        live_runs().lock().unwrap_or_else(|e| e.into_inner()).insert(run.clone());
        let (ws, claude, brief, id) = (ws.to_path_buf(), self.claude.clone(), brief.to_string(), run.clone());
        tokio::spawn(async move {
            let ctx = crate::session_profile::ProfileContext { workspace_root: &ws, claude: &claude, tmux_session: RECONCILE_TMUX, agent_label: TASK_KIND };
            let out = match session_profile(&ctx).state_root(&ws).window_name("reconcile")
                .runner_and_model(choice.runner, choice.model).provider(choice.provider).run_one_shot(&brief).await {
                Ok(o) if o.ended_clean => RunFile::Done(o.reply),
                Ok(_) => RunFile::Ended("the session did not end with a clean reply".into()),
                Err(e) => RunFile::Ended(format!("{e:#}").chars().take(300).collect()),
            };
            let path = ws.join(WORK_DIR).join(format!("{id}.json"));
            let tmp = path.with_extension("tmp");
            let stored = (|| -> Result<()> {
                std::fs::write(&tmp, serde_json::to_vec(&out)?)?;
                std::fs::rename(&tmp, &path)?;
                Ok(())
            })();
            if let Err(error) = stored {
                tracing::warn!(run = %id, %error, "reconciliation reply could not be stored");
            }
            live_runs().lock().unwrap_or_else(|e| e.into_inner()).remove(&id);
        });
        Ok(Some(run))
    }

    async fn poll(&self, ws: &Path, run: &str) -> Result<Polled> {
        let path = ws.join(WORK_DIR).join(format!("{run}.json"));
        if let Ok(b) = std::fs::read(&path) {
            return Ok(match serde_json::from_slice(&b) {
                Ok(RunFile::Done(t)) => Polled::Done(t),
                Ok(RunFile::Ended(w)) => Polled::Ended(w),
                Err(_) => Polled::Ended("the run's answer file does not parse".into()),
            });
        }
        if live_runs().lock().unwrap_or_else(|e| e.into_inner()).contains(run) {
            return Ok(Polled::Running);
        }
        Ok(Polled::Ended("the process that ran the session ended before its answer".into()))
    }
}

struct StepClaim(&'static std::sync::atomic::AtomicBool);

impl StepClaim {
    fn take(running: &'static std::sync::atomic::AtomicBool) -> Option<Self> {
        if running.swap(true, std::sync::atomic::Ordering::AcqRel) {
            None
        } else {
            Some(Self(running))
        }
    }
}

impl Drop for StepClaim {
    fn drop(&mut self) {
        self.0.store(false, std::sync::atomic::Ordering::Release);
    }
}

#[cfg(test)]
#[test]
fn a_panicking_step_releases_its_claim() {
    static RUNNING: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
    let failure = std::panic::catch_unwind(|| {
        let _claim = StepClaim::take(&RUNNING).unwrap();
        assert!(StepClaim::take(&RUNNING).is_none());
        panic!("step failed");
    });
    assert!(failure.is_err());
    assert!(StepClaim::take(&RUNNING).is_some());
}

/// Fix round of S11, M5: run [`step`] as its own unit, outside the report
/// loop: at most one at a time, ended after `[swarm] act_max` × 10 (every
/// decision takes its own permit, so none is applied after the term ends).
pub fn spawn_step(ws: &Path, local: &super::role::Local) {
    static RUNNING: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
    let Some(claim) = StepClaim::take(&RUNNING) else { return };
    let (ws, local) = (ws.to_path_buf(), local.clone());
    tokio::spawn(async move {
        let _claim = claim;
        let max = local.cfg.timing().map(|t| t.act_max * 10).unwrap_or(std::time::Duration::from_secs(400));
        let claude = crate::config::Settings::load().map(|s| s.claude).ok();
        match claude {
            Some(claude) => match tokio::time::timeout(max, step(&ws, &local, &SessionRunner { claude })).await {
                Ok(Ok(_)) => {}
                Ok(Err(e)) => eprintln!("swarm report: the agent step: {e:#}"),
                Err(_) => eprintln!("swarm report: the agent step reached its time limit; the next round continues it"),
            },
            None => eprintln!("swarm report: the agent step: the settings cannot be read"),
        }
    });
}

/// What one step did (tests).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Stepped {
    pub started: u32,
    pub decided: u32,
    pub to_operator: u32,
    pub closed_returns: u32,
    /// Records decided by an object rule (H1).
    pub by_code: u32,
}

impl Stepped {
    fn add(&mut self, o: Stepped) {
        self.started += o.started;
        self.decided += o.decided;
        self.to_operator += o.to_operator;
        self.closed_returns += o.closed_returns;
        self.by_code += o.by_code;
    }
}

fn permit(_ws: &Path, local: &super::role::Local) -> std::result::Result<(), String> {
    let max = local.cfg.timing().map(|t| t.act_max).unwrap_or(std::time::Duration::from_secs(40));
    {
        #[cfg(test)]
        let permit = super::gate::permit_with(_ws, local, &swarm_proto::clock::SystemClock, &super::gate::Action { kind: super::gate::ActionKind::ReconcileTask, max });
        #[cfg(not(test))]
        let permit = super::gate::permit_for(&super::gate::Action { kind: super::gate::ActionKind::ReconcileTask, max });
        permit
    }
        .map(|_| ())
        .map_err(|r| r.text())
}

/// One step on the primary: for every open return, settle decided records,
/// apply the object rules, read its running runs or start the next pass,
/// give what is left to the operator after the last pass, close a return
/// whose records are all applied. Every decision is applied under a permit
/// taken for it (M5); one return's error never stops another's step (H5).
pub async fn step(ws: &Path, local: &super::role::Local, runner: &dyn Runner) -> Result<Stepped> {
    let mut out = Stepped::default();
    if let Err(why) = permit(ws, local) {
        tracing::debug!(why = %why, "swarm agent: no permit; the step waits");
        return Ok(out);
    }
    let pool = super::store::open(ws).await?;
    return_state::refresh(ws, &pool).await?;
    if let Err(error) = return_state::publish_closed(ws, &pool).await {
        tracing::warn!(%error, "swarm agent: publishing return closures will retry");
    }
    // M6: the operator's decisions a closing of an interrupted return left
    // to apply.
    if let Err(e) = superseded::settle(ws, &local.node, &pool).await {
        tracing::warn!(err = %format!("{e:#}"), "swarm agent: the decisions of closed returns were not settled; the next step tries again");
    }
    changes::resume_completions(ws, local, &pool).await?;
    let returns: Vec<(i64, String)> = sqlx::query_as("SELECT id, node FROM returns WHERE closed_at IS NULL AND active_here = 1 ORDER BY id").fetch_all(&pool).await?;
    for (ret, node) in returns {
        match step_return(ws, local, runner, &pool, ret).await {
            Ok(o) => out.add(o),
            Err(e) => tracing::warn!(node = %node, ret, err = %format!("{e:#}"), "swarm agent: a return's step failed; the others go on"),
        }
        let holds: Vec<(String, Option<String>)> = sqlx::query_as("SELECT record, error FROM held_records
            WHERE return_id = ?1 AND state = 'operator'").bind(ret).fetch_all(&pool).await?;
        for (record, reason) in holds {
            let record = serde_json::from_str(&record)?;
            return_state::publish_hold(ws, &node, &record, OPERATOR, reason.as_deref()).await?;
        }
    }
    pool.close().await;
    Ok(out)
}

async fn step_return(ws: &Path, local: &super::role::Local, runner: &dyn Runner, pool: &sqlx::SqlitePool, ret: i64) -> Result<Stepped> {
    let mut out = Stepped::default();
    // M2: a decision written but not marked applied (a stop after the
    // action, or a decision of an earlier primary).
    let decided: Vec<String> = sqlx::query_scalar("SELECT id FROM held_records WHERE return_id = ?1 AND state = 'decided'").bind(ret).fetch_all(pool).await?;
    for id in decided {
        if permit(ws, local).is_err() {
            return Ok(out);
        }
        let has_forward: bool = sqlx::query_scalar::<_, Option<String>>("SELECT forward FROM held_records WHERE id = ?1").bind(&id).fetch_one(pool).await?.is_some();
        let (db, action): (String, Option<String>) = sqlx::query_as("SELECT db, action FROM held_records WHERE id = ?1").bind(&id).fetch_one(pool).await?;
        // A decision of an earlier primary carries no forward here: the
        // cloned decision table has it.
        if !has_forward && action.as_deref() != Some(Action::KeepPrimary.word()) {
            if let Some(f) = stored_forward(ws, &db, &id).await {
                sqlx::query("UPDATE held_records SET forward = ?2 WHERE id = ?1").bind(&id).bind(f).execute(pool).await?;
            }
        }
        if let Err(e) = settle_decided(ws, pool, &id).await {
            tracing::warn!(record = %id, err = %format!("{e:#}"), "swarm agent: a decided record went to the operator");
            out.to_operator += 1;
        }
    }
    // A stop after ending a run can leave part of its answer unprocessed.
    out.to_operator += sqlx::query(
        "UPDATE held_records SET state = 'operator', error = 'the agent run ended before its decision was applied'
          WHERE return_id = ?1 AND state = 'in_run'
            AND NOT EXISTS (SELECT 1 FROM agent_runs WHERE id = held_records.run_id AND state = 'running')",
    )
    .bind(ret)
    .execute(pool)
    .await?
    .rows_affected() as u32;
    // A running run.
    let running: Vec<(i64, String, String)> =
        sqlx::query_as("SELECT id, task_id, records FROM agent_runs WHERE return_id = ?1 AND state = 'running' ORDER BY id").bind(ret).fetch_all(pool).await?;
    for (run, task, recs) in running {
        let offered: Vec<(String, Vec<Action>)> = serde_json::from_str(&recs)?;
        match runner.poll(ws, &task).await? {
            Polled::Running => continue,
            Polled::Done(text) => match parse_answer(&text, &offered) {
                Ok(decisions) => {
                    end_run(pool, run, "done", None).await?;
                    for (id, action) in decisions {
                        if action == Action::AskOperator {
                            to_operator(pool, &id, "the agent asked the operator").await?;
                            out.to_operator += 1;
                            continue;
                        }
                        if let Err(why) = permit(ws, local) {
                            // No permit: the record waits for the operator
                            // (the run's answer is not kept past the term).
                            to_operator(pool, &id, &format!("the agent's decision was not applied: no permit ({why})")).await?;
                            out.to_operator += 1;
                            continue;
                        }
                        match decide_inner(ws, pool, &id, action, "agent", Some(&task)).await {
                            Ok(()) => out.decided += 1,
                            Err(e) => {
                                // M1: never left in the run.
                                to_operator(pool, &id, &format!("the agent's decision was not applied: {}", format!("{e:#}").chars().take(300).collect::<String>())).await?;
                                out.to_operator += 1;
                            }
                        }
                    }
                }
                Err(Refused(why)) => {
                    end_run(pool, run, "refused", Some(&why)).await?;
                    out.to_operator += run_to_operator(pool, &offered, &format!("the agent's answer was refused: {why}")).await?;
                }
            },
            Polled::Ended(why) => {
                end_run(pool, run, "failed", Some(&why)).await?;
                out.to_operator += run_to_operator(pool, &offered, &format!("the agent run ended without an answer: {why}")).await?;
            }
        }
    }
    let node: String = sqlx::query_scalar("SELECT node FROM returns WHERE id = ?1").bind(ret).fetch_one(pool).await?;
    // H1: the object rules decide multi-row objects by code.
    let pending: Vec<String> = sqlx::query_scalar("SELECT record FROM held_records WHERE return_id = ?1 AND state = 'pending' ORDER BY at_wall, id LIMIT ?2")
        .bind(ret)
        .bind(READ_MAX)
        .fetch_all(pool)
        .await?;
    let mut for_agent = Vec::new();
    for text in pending {
        let rec: ChangeRecord = serde_json::from_str(&text)?;
        if permit(ws, local).is_err() {
            return Ok(out);
        }
        // A newly introduced intake object has no common file to hash.
        // The receiving primary's own current manifest can independently
        // establish absence, and the object rule still verifies its links.
        let missing_intake_at_promotion = changes::new_intake_at_promotion(ws, local, &rec);
        let follows_object = matches!(object_parent(&rec), Some(Some(_)));
        if rec.no_base && !missing_intake_at_promotion && !follows_object {
            let why = if rec.db == "documents.db" && rec.table == "documents" {
                "the document has no certain base or verified payload"
            } else {
                "no certain base for this return"
            };
            to_operator(pool, &rec.id, why).await?;
            out.to_operator += 1;
            continue;
        }
        if rec.operator_only && !missing_intake_at_promotion && !follows_object_without_base(&rec) {
            to_operator(pool, &rec.id, "the primary needs the operator to resolve this record").await?;
            out.to_operator += 1;
            continue;
        }
        if object_parent(&rec).is_none() {
            if rules::rule_of(&rec.db, &rec.table).is_some_and(|r| matches!(r.rule, Rule::KeptElseAgent(_))) {
                for_agent.push(rec);
            } else {
                to_operator(pool, &rec.id, "the table has no single-row agent decision rule").await?;
                out.to_operator += 1;
            }
            continue;
        }
        if rec.db == "skill_learner.db" && rec.table == "auto_edits"
            && rec.after.as_ref().or(rec.before.as_ref()).and_then(|row| row.get("review_id")).and_then(Value::as_i64).is_none()
        {
            to_operator(pool, &rec.id, "the approving review could not be identified").await?;
            out.to_operator += 1;
            continue;
        }
        match object_rule(ws, pool, ret, &node, &rec).await? {
            ObjectDecision::Operator(reason) => {
                to_operator(pool, &rec.id, reason).await?;
                out.to_operator += 1;
            }
            ObjectDecision::Wait => {
                let first: i64 = sqlx::query_scalar(
                    "UPDATE held_records SET missing_parent_since = COALESCE(missing_parent_since, ?2)
                      WHERE id = ?1 RETURNING missing_parent_since",
                )
                .bind(&rec.id)
                .bind(now_ms())
                .fetch_one(pool)
                .await?;
                if now_ms().saturating_sub(first) >= 600_000 {
                    to_operator(pool, &rec.id, "the record's object could not be identified after ten minutes").await?;
                    out.to_operator += 1;
                }
            }
            ObjectDecision::Apply { plan, facts } => {
                let evidence = serde_json::json!({ "record": rec, "decided_by": "code", "facts": facts });
                if let Some(f) = &facts {
                    sqlx::query("UPDATE held_records SET facts = ?2 WHERE id = ?1").bind(&rec.id).bind(f.to_string()).execute(pool).await?;
                }
                match apply_decision(ws, &rec.id, &plan, "code", &evidence).await {
                    Ok(()) => out.by_code += 1,
                    Err(e) => {
                        tracing::warn!(record = %rec.id, err = %format!("{e:#}"), "swarm agent: an object rule's decision went to the operator");
                        out.to_operator += 1;
                    }
                }
            }
        }
    }
    // The next pass, or the operator. M3: a pass starts only when no record
    // of the return arrived for the quiet time, so a pass covers the whole
    // return; the limit counts passes over the return.
    if !for_agent.is_empty() {
        let quiet = local.cfg.timing().map(|t| t.held_every * 3).unwrap_or(std::time::Duration::from_secs(90)).as_millis() as i64;
        let newest: i64 = sqlx::query_scalar("SELECT COALESCE(MAX(at_wall), 0) FROM held_records WHERE return_id = ?1").bind(ret).fetch_one(pool).await?;
        let any_running: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM agent_runs WHERE return_id = ?1 AND state = 'running'").bind(ret).fetch_one(pool).await?;
        let (passes, cutoff): (i64, Option<i64>) = sqlx::query_as(
            "SELECT COALESCE(MAX(pass), 0), (SELECT MAX(last_record) FROM agent_runs
                WHERE return_id = ?1 AND pass = (SELECT MAX(pass) FROM agent_runs WHERE return_id = ?1))
               FROM agent_runs WHERE return_id = ?1",
        )
        .bind(ret)
        .fetch_one(pool)
        .await?;
        let limit = local.cfg.reconcile_agent_runs as i64;
        let in_pass: Vec<ChangeRecord> = if let Some(cutoff) = cutoff {
            let eligible: std::collections::HashSet<String> = sqlx::query_scalar("SELECT id FROM held_records WHERE return_id = ?1 AND state = 'pending' AND rowid <= ?2 ORDER BY at_wall, id LIMIT ?3")
                .bind(ret).bind(cutoff).bind(READ_MAX).fetch_all(pool).await?.into_iter().collect();
            for_agent.iter().filter(|rec| eligible.contains(&rec.id)).cloned().collect()
        } else {
            Vec::new()
        };
        if passes >= limit && in_pass.is_empty() {
            for rec in &for_agent {
                to_operator(pool, &rec.id, "the agent's passes over this return are used up").await?;
                out.to_operator += 1;
            }
        } else if any_running == 0 && (!in_pass.is_empty() || now_ms() - newest >= quiet) {
            let (pass, records, last_record) = if in_pass.is_empty() {
                let last_record: i64 = sqlx::query_scalar("SELECT COALESCE(MAX(rowid), 0) FROM held_records WHERE return_id = ?1")
                    .bind(ret).fetch_one(pool).await?;
                (passes + 1, for_agent, last_record)
            } else {
                (passes, in_pass, cutoff.unwrap_or_default())
            };
            let (batches, too_large) = batches(ws, records).await?;
            for id in too_large {
                to_operator(pool, &id, "the record does not fit in one agent brief").await?;
                out.to_operator += 1;
            }
            for batch in batches {
                let list: Vec<(String, Vec<Action>)> = batch.iter().map(|o| (o.rec.id.clone(), o.actions.clone())).collect();
                let title = format!("Reconcile {} record(s) of a node's return", batch.len());
                if permit(ws, local).is_err() {
                    return Ok(out);
                }
                let max = local.cfg.timing().map(|t| t.act_max).unwrap_or(std::time::Duration::from_secs(40));
                let brief = brief(&batch);
                let start = tokio::time::timeout(max, runner.start(ws, &title, &brief))
                    .await
                    .unwrap_or_else(|_| Err(anyhow::anyhow!("the session start timed out")));
                match start {
                    Ok(None) => return Ok(out),
                    Ok(Some(task)) => {
                        let run = sqlx::query("INSERT INTO agent_runs (return_id, task_id, state, records, started_at, pass, last_record) VALUES (?1, ?2, 'running', ?3, ?4, ?5, ?6)")
                            .bind(ret)
                            .bind(&task)
                            .bind(serde_json::to_string(&list)?)
                            .bind(now_ms())
                            .bind(pass)
                            .bind(last_record)
                            .execute(pool)
                            .await?
                            .last_insert_rowid();
                        for (id, _) in &list {
                            sqlx::query("UPDATE held_records SET state = 'in_run', run_id = ?2 WHERE id = ?1 AND state = 'pending'").bind(id).bind(run).execute(pool).await?;
                        }
                        out.started += 1;
                    }
                    // H5: a failed start counts as a run; its records go to
                    // the operator.
                    Err(e) => {
                        let why = format!("the agent run could not start: {}", format!("{e:#}").chars().take(300).collect::<String>());
                        sqlx::query("INSERT INTO agent_runs (return_id, task_id, state, records, started_at, ended_at, why, pass, last_record) VALUES (?1, '', 'failed', ?2, ?3, ?3, ?4, ?5, ?6)")
                            .bind(ret)
                            .bind(serde_json::to_string(&list)?)
                            .bind(now_ms())
                            .bind(&why)
                            .bind(pass)
                            .bind(last_record)
                            .execute(pool)
                            .await?;
                        out.to_operator += run_to_operator(pool, &list, &why).await?;
                    }
                }
            }
        }
    }
    let closed = sqlx::query(
        "UPDATE returns SET closed_at = ?2 WHERE id = ?1 AND (term IS NULL OR acknowledged = 1)
         AND EXISTS (SELECT 1 FROM held_records WHERE return_id = ?1)
         AND NOT EXISTS (SELECT 1 FROM held_records WHERE return_id = ?1 AND state <> 'applied')",
    ).bind(ret).bind(now_ms()).execute(pool).await?;
    out.closed_returns += closed.rows_affected() as u32;
    Ok(out)
}

pub async fn complete_return(ws: &Path, node: &str, term: i64) -> Result<()> {
    let pool = super::store::open(ws).await?;
    let result = sqlx::query(
        "UPDATE returns SET closed_at = COALESCE(closed_at, ?3), acknowledged = 1, completion_problem = NULL,
          closed_reason = CASE WHEN closed_reason = 'return finished in a later report'
            THEN 'completed' ELSE COALESCE(closed_reason, 'completed') END
          WHERE node = ?1 AND term = ?2
            AND (active_here = 0 OR NOT EXISTS (SELECT 1 FROM held_records WHERE return_id = returns.id AND state <> 'applied'))",
    ).bind(node).bind(term).bind(now_ms()).execute(&pool).await?;
    if result.rows_affected() == 0 {
        let exists: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM returns WHERE node = ?1 AND term = ?2)")
            .bind(node).bind(term).fetch_one(&pool).await?;
        if exists {
            bail!("return-still-held: records are waiting for a decision");
        }
    }
    if result.rows_affected() == 0 {
        return return_state::publish_end(ws, node, term, now_ms(), "completed").await;
    }
    return_state::publish_closed(ws, &pool).await
}

pub async fn record_completion_problem(ws: &Path, node: &str, term: i64) -> Result<()> {
    let store = super::store::open(ws).await?;
    return_state::refresh(ws, &store).await?;
    let id = return_of(&store, node, Some(term)).await?;
    sqlx::query("UPDATE returns SET completion_problem = 'the serving node still lacks confirmation after comparing the return again' WHERE id = ?1")
        .bind(id).execute(&store).await?;
    Ok(())
}

/// H5: the records split into briefs of at most [`BRIEF_MAX`] characters, in
/// order; a record whose brief alone is over it is returned apart.
async fn batches(ws: &Path, recs: Vec<ChangeRecord>) -> Result<(Vec<Vec<Offered>>, Vec<String>)> {
    let mut out: Vec<Vec<Offered>> = Vec::new();
    let mut too_large = Vec::new();
    let mut cur: Vec<Offered> = Vec::new();
    for rec in recs {
        let plans = options(ws, &rec, true).await?;
        let (primary, _, _) = primary_row(ws, &rec).await?;
        let o = Offered { actions: plans.iter().map(|p| p.action).collect(), rec, primary };
        if brief(std::slice::from_ref(&o)).chars().count() > BRIEF_MAX {
            too_large.push(o.rec.id.clone());
            continue;
        }
        cur.push(o);
        if brief(&cur).chars().count() > BRIEF_MAX {
            let last = cur.pop().expect("just pushed");
            out.push(std::mem::take(&mut cur));
            cur.push(last);
        }
    }
    if !cur.is_empty() {
        out.push(cur);
    }
    Ok((out, too_large))
}

async fn stored_forward(ws: &Path, db: &str, id: &str) -> Option<String> {
    let pool = crate::db::open_read_only(&ws.join("memory").join(db)).await.ok()?;
    let f: Option<String> = sqlx::query_scalar(&format!("SELECT forward FROM {DECISIONS_TABLE} WHERE record = ?1")).bind(id).fetch_optional(&pool).await.ok().flatten().flatten();
    pool.close().await;
    f
}

async fn end_run(pool: &sqlx::SqlitePool, run: i64, state: &str, why: Option<&str>) -> Result<()> {
    sqlx::query("UPDATE agent_runs SET state = ?2, ended_at = ?3, why = ?4 WHERE id = ?1").bind(run).bind(state).bind(now_ms()).bind(why).execute(pool).await?;
    Ok(())
}

async fn to_operator(pool: &sqlx::SqlitePool, id: &str, why: &str) -> Result<()> {
    sqlx::query("UPDATE held_records SET state = 'operator', error = ?2 WHERE id = ?1 AND state IN ('pending', 'in_run')").bind(id).bind(why).execute(pool).await?;
    Ok(())
}

async fn run_to_operator(pool: &sqlx::SqlitePool, offered: &[(String, Vec<Action>)], why: &str) -> Result<u32> {
    let mut n = 0;
    for (id, _) in offered {
        to_operator(pool, id, why).await?;
        n += 1;
    }
    Ok(n)
}

// ── the object rules (fix round of S11, H1) ─────────────────────────────

/// A multi-row object's table: its parent column (`None` for the object's
/// root row). The work run's 14 tables, an intake arrival with its
/// assignment, a document, an automatic edit with its review (both name
/// their suggestion).
pub const OBJECTS: &[(&str, &str, Option<&str>)] = &[
    ("work.db", "runs", None),
    ("tasks.db", "tasks", Some("origin_ref")),
    ("tasks.db", "task_events", Some("task_id")),
    ("tasks.db", "task_links", Some("task_id")),
    ("tasks.db", "task_outbox", Some("task_id")),
    ("work.db", "run_transitions", Some("run_id")),
    ("work.db", "run_messages", Some("run_id")),
    ("work.db", "run_comments", Some("run_id")),
    ("work.db", "run_reviews", Some("run_id")),
    ("work.db", "run_tasks", Some("run_id")),
    ("work.db", "items", Some("run_id")),
    ("work.db", "item_transitions", Some("item_id")),
    ("work.db", "item_deps", Some("item_id")),
    ("work.db", "plan_versions", Some("run_id")),
    ("work.db", "inbound_commands", Some("item_key")),
    ("work.db", "join_intents", Some("run_id")),
    ("work.db", "rejoin_intents", Some("run_id")),
    ("work.db", "level_choices", Some("run_id")),
    ("intake.db", "arrivals", None),
    ("intake.db", "assignments", Some("arrival_id")),
    ("documents.db", "documents", None),
    ("documents.db", "document_parts", Some("doc_id")),
    ("documents.db", "doc_audit", Some("doc_id")),
    ("skill_learner.db", "auto_edits", None),
    ("skill_learner.db", "auto_reviews", Some("suggestion_id")),
];

pub fn object_of(db: &str, table: &str) -> Option<Option<&'static str>> {
    OBJECTS.iter().find(|(d, t, _)| *d == db && *t == table).map(|(_, _, p)| *p)
}

fn object_parent(rec: &ChangeRecord) -> Option<Option<&'static str>> {
    if (rec.db == "tasks.db" || (rec.db == "documents.db" && rec.table == "doc_audit"))
        && !rec.object_member
    {
        return None;
    }
    object_of(&rec.db, &rec.table)
}

fn follows_object_without_base(rec: &ChangeRecord) -> bool {
    rec.no_base && rec.dependencies.is_empty() && matches!(object_parent(rec), Some(Some(_)))
}

/// What an object rule decided for one record.
pub enum ObjectDecision {
    /// Its parent is still waiting for its own decision.
    Wait,
    /// The object cannot be identified automatically.
    Operator(&'static str),
    /// Apply `plan`; `facts`: the evidence of a kept version (H1 b).
    Apply { plan: Plan, facts: Option<Value> },
}

fn keep(facts: Option<Value>) -> ObjectDecision {
    ObjectDecision::Apply { plan: Plan { action: Action::KeepPrimary, forward: None, inverse: None, cannot_undo: None, new_id: None }, facts }
}

fn bounded(v: &Option<Map<String, Value>>) -> Value {
    let t = serde_json::to_string(v).unwrap_or_default();
    Value::from(if t.chars().count() > EVIDENCE_MAX { format!("{}…", t.chars().take(EVIDENCE_MAX).collect::<String>()) } else { t })
}

/// The facts of a kept version: for a run, its two states, whether the
/// returning node pushed a commit or opened a pull request the primary's run
/// does not record, and the place of its clone; for every object, the
/// returning node's version, cut to [`EVIDENCE_MAX`] characters.
fn facts_of(rec: &ChangeRecord, primary: &Option<Map<String, Value>>) -> Value {
    let returning = rec.after.as_ref().or(rec.before.as_ref()).cloned();
    let a = returning.clone().unwrap_or_default();
    let p = primary.clone().unwrap_or_default();
    let text = |m: &Map<String, Value>, c: &str| m.get(c).and_then(|v| v.as_str()).map(String::from);
    let mut f = serde_json::json!({ "table": rec.table, "returning_version": bounded(&returning) });
    if rec.table == "runs" {
        let differs = |c: &str| text(&a, c).is_some() && text(&a, c) != text(&p, c);
        f["returning_state"] = text(&a, "stage").map(Value::from).unwrap_or(Value::Null);
        f["primary_state"] = text(&p, "stage").map(Value::from).unwrap_or(Value::Null);
        f["pushed_unrecorded"] = Value::from(differs("pushed_sha"));
        f["pr_unrecorded"] = Value::from(differs("pr_url"));
        f["clone"] = text(&a, "worktree").map(Value::from).unwrap_or(Value::Null);
    }
    f
}

/// The object rule of `rec` (a table of [`OBJECTS`]), on the primary:
/// - a root row only on the returning node is added whole (a new id when its
///   id is taken; a run blocked with [`RETURNED_REASON`]);
/// - a root row on both nodes keeps the primary's version; the returning
///   node's version is kept as evidence with its facts;
/// - a child row follows its root: added when the root was added from the
///   returning node; dropped (the primary's object stands) when the root is
///   on both nodes or was not added; it waits while its root waits.
pub async fn object_rule(ws: &Path, pool: &sqlx::SqlitePool, ret: i64, node: &str, rec: &ChangeRecord) -> Result<ObjectDecision> {
    let Some(mut parent) = object_parent(rec) else { bail!("{}:{} is not an object table", rec.db, rec.table) };
    if rec.db == "skill_learner.db" && rec.table == "auto_reviews"
        && rec.after.as_ref().and_then(|row| row.get("edit_id")).and_then(Value::as_i64).is_some()
    {
        parent = Some("edit_id");
    }
    let insert_as_new = |plans: Vec<Plan>| plans.into_iter().find(|p| p.action == Action::InsertAsNew);
    match parent {
        None => {
            let on_both = match &rec.origin {
                Some(o) => {
                    let pk = o.key.values().next().cloned().unwrap_or(Value::Null);
                    changes::local_key_of(ws, &rec.db, &rec.table, &o.node, &pk).await.is_some()
                }
                None => false,
            };
            if rec.op != Op::Insert || on_both {
                let (primary, _, _) = primary_row(ws, rec).await?;
                return Ok(keep(Some(facts_of(rec, &primary))));
            }
            let Some(mut plan) = insert_as_new(options(ws, rec, false).await?) else {
                let (primary, _, _) = primary_row(ws, rec).await?;
                return Ok(keep(Some(facts_of(rec, &primary))));
            };
            if rec.db == "work.db" && rec.table == "runs" {
                if let Some(a) = plan.forward.as_mut().and_then(|f| f.after.as_mut()) {
                    let stage = a.get("stage").cloned().unwrap_or(Value::Null);
                    let terminal = stage.as_str().and_then(crate::work::run_state::RunState::parse)
                        .is_some_and(crate::work::run_state::RunState::is_terminal);
                    if rec.return_term.is_some() || !terminal {
                        a.insert("failed_stage".into(), stage);
                        a.insert("stage".into(), Value::from("blocked"));
                    }
                    let reason = if rec.return_term.is_some() { changes::TRANSFER_PENDING } else { RETURNED_REASON };
                    a.insert("error".into(), Value::from(reason));
                    a.insert("current_task_id".into(), Value::Null);
                }
            }
            if let Some(term) = rec.return_term {
                let forward = plan.forward.as_mut().context("object insert missing its forward record")?;
                match (rec.db.as_str(), rec.table.as_str()) {
                    ("work.db", "runs") => {
                        // The active task is cleared. The historical task
                        // ID is checked against tasks.db at completion.
                        forward.refs.retain(|r| r.target_db != "tasks.db");
                    }
                    ("intake.db", "arrivals") => {
                        let after = forward.after.as_mut().context("object insert missing its row")?;
                        after.insert("state".into(), Value::from("failed"));
                        after.insert("note".into(), Value::from(changes::TRANSFER_PENDING));
                    }
                    ("skill_learner.db", "auto_edits") => {
                        forward.after.as_mut().context("edit insert missing its row")?.insert("review_id".into(), Value::Null);
                    }
                    ("documents.db", "documents") => {
                        let after = forward.after.as_mut().context("document insert missing its row")?;
                        if after.get("status").and_then(Value::as_str) != Some("deleted") {
                            after.insert("status".into(), Value::from(changes::TRANSFER_PENDING));
                        }
                    }
                    _ => return Ok(ObjectDecision::Apply { plan, facts: None }),
                }
                forward.transfer = Some(changes::Transfer { node: node.into(), term });
            }
            Ok(ObjectDecision::Apply { plan, facts: None })
        }
        Some(column) => {
            let linking_review = rec.db == "skill_learner.db" && rec.table == "auto_reviews"
                && column == "edit_id" && rec.op == Op::Update
                && rec.before.as_ref().and_then(|row| row.get("edit_id")).is_none_or(Value::is_null);
            if rec.op != Op::Insert && !linking_review {
                let (primary, _, _) = primary_row(ws, rec).await?;
                return Ok(keep(Some(facts_of(rec, &primary))));
            }
            let r = rec.refs.iter().find(|r| r.column == column);
            let Some((r, ident)) = r.and_then(|r| r.idents.first().map(|i| (r, i))) else {
                return Ok(ObjectDecision::Operator("the row has no reference to its parent object"));
            };
            let mut child = rec.clone();
            {
                let changes::Ident::Node { node: n, key } = ident else {
                    let (primary, _, _) = primary_row(ws, rec).await?;
                    return Ok(keep(Some(facts_of(rec, &primary))));
                };
                let Some(local) = changes::local_key_of(ws, &r.target_db, &r.target_table, n, key).await else {
                    if parent_kept_from(pool, ret, r, n, key).await? {
                        return Ok(keep(Some(facts_of(rec, &None))));
                    }
                    return Ok(ObjectDecision::Wait);
                };
                let applied_here = parent_added_from(pool, ret, &r.target_db, &r.target_table, n, key, node).await?;
                let applied_before = match rec.return_term {
                    Some(term) if !applied_here && n.starts_with(&format!("{node}@")) => {
                        cloned_object_parent(ws, r, n, key, node, term, rec.return_generation).await?
                    }
                    _ => false,
                };
                if !applied_here && !applied_before {
                    let (primary, _, _) = primary_row(ws, rec).await?;
                    return Ok(keep(Some(facts_of(rec, &primary))));
                }
                // A referencing key is the parent's resolved key. It has no
                // separate integer sequence from which to allocate an id.
                if let Some(k) = child.key.get_mut(column) {
                    *k = local.clone();
                }
                if let Some(after) = child.after.as_mut() {
                    if column == "origin_ref" && rec.db == "tasks.db" {
                        after.insert(column.into(), Value::from(format!("work:{local}")));
                    } else {
                        after.insert(column.into(), local);
                    }
                }
            }
            for reference in &child.refs {
                for ident in &reference.idents {
                    if let changes::Ident::Node { node, key } = ident {
                        if changes::local_key_of(ws, &reference.target_db, &reference.target_table, node, key).await.is_none() {
                            return Ok(ObjectDecision::Wait);
                        }
                    }
                }
            }
            // A base snapshot can contain the approval before it was
            // linked to the edit. Reuse that review only if it still has
            // the same before-image. Otherwise preserve the primary's row.
            if linking_review {
                let (primary, _, _) = primary_row(ws, &child).await?;
                let unchanged = match (primary.as_ref(), child.before.as_ref()) {
                    (Some(primary), Some(before)) => before.iter().all(|(column, value)| primary.get(column) == Some(value)),
                    _ => false,
                };
                if unchanged {
                    let plan = options(ws, &child, false).await?.into_iter().find(|plan| plan.action == Action::ApplyUpdate);
                    return Ok(plan.map_or_else(|| keep(None), |plan| ObjectDecision::Apply { plan, facts: None }));
                }
                child.op = Op::Insert;
            }
            Ok(match insert_as_new(options(ws, &child, false).await?) {
                Some(mut plan) => {
                    if let (Some(term), "tasks.db", "tasks") = (rec.return_term, rec.db.as_str(), rec.table.as_str()) {
                        let forward = plan.forward.as_mut().context("task insert missing its forward record")?;
                        let after = forward.after.as_mut().context("task insert missing its row")?;
                        if matches!(after.get("status").and_then(Value::as_str), Some("queued" | "running")) {
                            after.insert("status".into(), Value::from("interrupted"));
                            after.insert("error".into(), Value::from(RETURNED_REASON));
                        }
                        forward.transfer = Some(changes::Transfer { node: node.into(), term });
                    }
                    ObjectDecision::Apply { plan, facts: None }
                }
                None => keep(Some(facts_of(rec, &None))),
            })
        }
    }
}

/// Whether the parent `db`:`table` row of key `key` of node identity
/// `ident` was added on this node from the returning node `node` (a decision
/// of this return inserted it; the node's own rows were never added).
async fn parent_added_from(pool: &sqlx::SqlitePool, ret: i64, db: &str, table: &str, ident: &str, key: &Value, node: &str) -> Result<bool> {
    if !ident.starts_with(&format!("{node}@")) {
        return Ok(false);
    }
    let rows: Vec<(String,)> = sqlx::query_as("SELECT record FROM held_records WHERE return_id = ?1 AND db = ?2 AND tbl = ?3 AND state = 'applied' AND action = 'insert-as-new'")
        .bind(ret)
        .bind(db)
        .bind(table)
        .fetch_all(pool)
        .await?;
    Ok(rows.iter().any(|(t,)| serde_json::from_str::<ChangeRecord>(t).ok().is_some_and(|r| r.key.values().next() == Some(key))))
}

async fn parent_kept_from(pool: &sqlx::SqlitePool, ret: i64, reference: &changes::RefVal, origin: &str, key: &Value) -> Result<bool> {
    let rows: Vec<String> = sqlx::query_scalar("SELECT record FROM held_records
        WHERE return_id = ?1 AND db = ?2 AND tbl = ?3 AND state = 'applied' AND action = 'keep-primary'")
        .bind(ret).bind(&reference.target_db).bind(&reference.target_table).fetch_all(pool).await?;
    for row in rows {
        let record: ChangeRecord = serde_json::from_str(&row)?;
        if record.origin.as_ref().is_some_and(|e| e.node == origin && e.key.values().next() == Some(key)) {
            return Ok(true);
        }
    }
    Ok(false)
}

/// A returning node may have closed its parent's record before failover.
/// Both the origin and the decision must identify this return.
async fn cloned_object_parent(ws: &Path, reference: &changes::RefVal, origin: &str, key: &Value, node: &str, term: u64, generation: u32) -> Result<bool> {
    let pool = crate::db::open_read_only(&ws.join("memory").join(&reference.target_db)).await?;
    let origins = rules::ORIGINS_TABLE;
    let tables: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM sqlite_schema WHERE name IN (?1, ?2)")
        .bind(origins).bind(DECISIONS_TABLE).fetch_one(&pool).await?;
    if tables != 2 {
        return Ok(false);
    }
    Ok(sqlx::query_scalar(&format!(
        "SELECT EXISTS(
            SELECT 1 FROM {origins} o
              JOIN {DECISIONS_TABLE} d ON json_extract(d.forward, '$.id') = o.record
              JOIN json_each(o.origin_key) k
             WHERE o.tbl = ?1 AND o.origin_node = ?2 AND json_quote(k.value) = ?3
               AND d.node = ?4 AND json_extract(d.forward, '$.return_term') = ?5
               AND COALESCE(json_extract(d.forward, '$.return_generation'), 0) = ?6
               AND d.action = 'insert-as-new')"
    )).bind(&reference.target_table).bind(origin).bind(key.to_string())
      .bind(node).bind(i64::try_from(term)?).bind(generation).fetch_one(&pool).await?)
}

/// Decide held record `id` with `action` (the options are computed again
/// now, so the inverse matches the primary's row at this moment).
async fn decide_inner(ws: &Path, pool: &sqlx::SqlitePool, id: &str, action: Action, by: &str, task: Option<&str>) -> Result<()> {
    let text: String = sqlx::query_scalar("SELECT record FROM held_records WHERE id = ?1").bind(id).fetch_one(pool).await?;
    let rec: ChangeRecord = serde_json::from_str(&text)?;
    if object_parent(&rec).is_some() && by == "agent" {
        bail!("a row of a multi-row object cannot be decided by the agent");
    }
    if by=="agent" && rec.operator_only {bail!("this return record now requires the operator; an earlier agent offer cannot decide it");}
    // A group may have committed a parent before a later owner refused.
    // Retry the exact stored journal, preserving the original inverse.
    let prior: (Option<String>,Option<String>,Option<String>,Option<String>,Option<String>,Option<i64>)=
        sqlx::query_as("SELECT action,forward,inverse,new_id,cannot_undo,applied_at FROM held_records WHERE id=?1").bind(id).fetch_one(pool).await?;
    let prior_forward=prior.1.as_ref().map(|s|serde_json::from_str::<ChangeRecord>(s)).transpose()?;
    if prior.0.is_some() && prior.5.is_none() && match &prior_forward {Some(f)=>group_has_outcome(ws,f).await?,None=>false} {
        if action==Action::KeepPrimary && by=="operator" {
            let journal=serde_json::json!({"action":prior.0,"forward":prior_forward,"inverse":prior.2,"new_id":prior.3,"cannot_undo":prior.4});
            let plan=Plan{action,forward:None,inverse:None,new_id:None,cannot_undo:Some("the operator retained committed members of a partial dependency group; this acknowledgement cannot undo them".into())};
            return apply_decision(ws,id,&plan,by,&serde_json::json!({"retained_partial_journal":journal,"record":rec,"decided_by":by})).await;
        }
        if prior.0.as_deref()!=Some(action.word()){bail!("a partial dependency decision must be resumed with its original action");}
        let plan=Plan{action,forward:prior.1.map(|s|serde_json::from_str(&s)).transpose()?,inverse:prior.2.map(|s|serde_json::from_str(&s)).transpose()?,new_id:prior.3.map(|s|serde_json::from_str(&s)).transpose()?,cannot_undo:prior.4};
        return apply_decision(ws,id,&plan,by,&serde_json::json!({"resumed_journal":true,"record":rec})).await;
    }
    let plans = if object_parent(&rec).is_some() {
        operator_object_plans(ws, pool, &rec).await?
    } else {
        options(ws, &rec, by == "agent").await?
    };
    let plan = plans.into_iter().find(|p| p.action == action).with_context(|| format!("{} is not offered for record {id} now", action.word()))?;
    let primary=primary_for_record(ws,&rec).await?;
    let evidence = serde_json::json!({
        "record": rec,
        "primary_at_decision": primary,
        "decided_by": by,
        "agent_task": task,
    });
    if action == Action::KeepPrimary && object_parent(&rec).is_some() {
        let facts = facts_of(&rec, &primary);
        sqlx::query("UPDATE held_records SET facts = ?2 WHERE id = ?1")
            .bind(id).bind(facts.to_string()).execute(pool).await?;
    }
    apply_decision(ws, id, &plan, by, &evidence).await
}

fn group_has_outcome<'a>(ws:&'a Path,record:&'a ChangeRecord)->std::pin::Pin<Box<dyn std::future::Future<Output=Result<bool>>+Send+'a>> {
    Box::pin(async move {
        for parent in &record.dependencies {if group_has_outcome(ws,parent).await?{return Ok(true);}}
        let path=ws.join("memory").join(&record.db);
        if !path.exists(){return Ok(false);}
        let mut connection=super::compare::open_ro(&path).await?;
        let outcome=changes::stored_outcome(&mut connection,&record.id).await;
        use sqlx::Connection;connection.close().await?;
        match outcome {Ok(value)=>Ok(value.is_some()),Err(e) if e.to_string().contains("no such table")=>Ok(false),Err(e)=>Err(e.into())}
    })
}

async fn operator_object_plans(ws: &Path, pool: &sqlx::SqlitePool, rec: &ChangeRecord) -> Result<Vec<Plan>> {
    let (ret, node): (i64, String) = sqlx::query_as("SELECT return_id, node FROM held_records WHERE id = ?1")
        .bind(&rec.id).fetch_one(pool).await?;
    let ObjectDecision::Apply { plan: keep, .. } = keep(None) else { unreachable!() };
    let mut plans = vec![keep];
    if rec.no_base && object_parent(rec) == Some(None) && rec.op == Op::Insert {
        if let ObjectDecision::Apply { plan, .. } = object_rule(ws, pool, ret, &node, rec).await? {
            if plan.action == Action::InsertAsNew {
                plans.push(plan);
            }
        }
    }
    Ok(plans)
}

// ── the operator's side ─────────────────────────────────────────────────

/// One record waiting for the operator, with the code-built options.
#[derive(Debug, Clone, PartialEq, Serialize, ts_rs::TS)]
#[ts(export)]
pub struct OpenRecord {
    pub id: String,
    pub node: String,
    pub db: String,
    pub table: String,
    pub op: String,
    /// Code-owned: why it waits for him.
    pub why: Option<String>,
    pub options: Vec<Action>,
    pub cannot_undo: std::collections::BTreeMap<String,String>,
    #[ts(type = "Record<string, unknown> | null")]
    pub returning_after: Option<Map<String, Value>>,
    #[ts(type = "Record<string, unknown> | null")]
    pub primary_now: Option<Map<String, Value>>,
    #[ts(type="Array<{db: string, table: string, row: Record<string, unknown> | null}>")]
    pub dependencies: Vec<DependencyView>,
    /// Code-owned: why "insert as new" is not offered (a unique key of
    /// this node's rows is taken), when that is the reason.
    pub insert_withheld: Option<String>,
}
#[derive(Debug,Clone,PartialEq,Serialize)]
pub struct DependencyView {pub db:String,pub table:String,pub row:Option<Map<String,Value>>}

/// The records waiting for the operator, per return (a page and the
/// terminal list them; nothing of a row is markup).
pub async fn open_records(ws: &Path) -> Result<Vec<OpenRecord>> {
    if !return_state::board_visible(ws) {
        return Ok(Vec::new());
    }
    let pool = super::store::open(ws).await?;
    return_state::refresh(ws, &pool).await?;
    let rows: Vec<(String, String, String, Option<String>)> =
        sqlx::query_as("SELECT h.id, h.node, h.record, h.error FROM held_records h JOIN returns r ON r.id = h.return_id
                     WHERE h.state = 'operator' AND r.active_here = 1 AND r.closed_at IS NULL ORDER BY h.return_id, h.at_wall, h.id").fetch_all(&pool).await.unwrap_or_default();
    let mut out = Vec::new();
    for (id, node, text, why) in rows {
        // Finding 7: a record this build cannot read is listed with its
        // return (stale::list), not an error of the whole list.
        let Ok(rec) = serde_json::from_str::<ChangeRecord>(&text) else { continue };
        let (plans, insert_withheld) = if object_parent(&rec).is_some() {
            (operator_object_plans(ws, &pool, &rec).await?, None)
        } else {
            options_explained(ws, &rec, false).await?
        };
        let cannot_undo=plans.iter().filter_map(|p|p.cannot_undo.as_ref().map(|why|(p.action.word().to_string(),why.clone()))).collect();
        let options = plans.into_iter().map(|p|p.action).collect();
        let primary=primary_for_record(ws,&rec).await?;
        out.push(OpenRecord { id, node, db: rec.db.clone(), table: rec.table.clone(), op: rec.op.word().into(), why, options, cannot_undo, returning_after: rec.after.clone(), primary_now: primary, dependencies: dependency_views(&rec), insert_withheld });
    }
    Ok(out)
}

fn dependency_views(rec:&ChangeRecord)->Vec<DependencyView> {
    let mut out=Vec::new();
    for p in &rec.dependencies {out.extend(dependency_views(p));out.push(DependencyView{db:p.db.clone(),table:p.table.clone(),row:p.after.clone()});}
    out
}

/// The operator's decision of held record `id` (the terminal; a page at the
/// join). "ask operator" is not his action.
pub async fn decide(ws: &Path, id: &str, action: Action) -> Result<()> {
    if action == Action::AskOperator {
        bail!("ask-operator is the agent's action; choose one of the record's options");
    }
    let pool = super::store::open(ws).await?;
    return_state::refresh(ws, &pool).await?;
    let r = async {
        let state: Option<String> = sqlx::query_scalar("SELECT h.state FROM held_records h JOIN returns r ON r.id = h.return_id
            WHERE h.id = ?1 AND r.active_here = 1 AND r.closed_at IS NULL").bind(id).fetch_optional(&pool).await?;
        match state.as_deref() {
            None => bail!("no held record {id}"),
            Some(OPERATOR) => decide_inner(ws, &pool, id, action, "operator", None).await,
            Some(s) => bail!("record {id} does not wait for the operator (it is {s})"),
        }
    }
    .await;
    pool.close().await;
    r
}

#[derive(sqlx::FromRow)]
pub struct TransferIssue {
    db: String,
    pub node: String,
    pub term: i64,
    pub object_id: String,
    pub reason: String,
}

pub async fn transfer_issues(ws: &Path) -> Result<Vec<TransferIssue>> {
    let mut issues = Vec::new();
    for db in ["documents.db", "skill_learner.db"] {
        let path = ws.join("memory").join(db);
        if !path.exists() {
            continue;
        }
        let pool = crate::db::open_read_only(&path).await?;
        let has_table: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE name = ?1)")
            .bind(changes::TRANSFER_ISSUES).fetch_one(&pool).await?;
        if has_table {
            issues.extend(sqlx::query_as::<_, TransferIssue>(&format!(
                "SELECT ?1 AS db, node, term, object_id, reason FROM {}
                    WHERE seen_at IS NULL ORDER BY node, term, object_id", changes::TRANSFER_ISSUES
            )).bind(db).fetch_all(&pool).await?);
        }
        pool.close().await;
    }
    Ok(issues)
}

/// The needs-you items: one per return (keyed by its id for the return's
/// whole life) while records of it wait for the operator or versions it kept
/// from the primary are not marked seen: the return, the node, when it
/// opened, how many records wait, how many versions were kept.
pub async fn waiting_returns(ws: &Path) -> Result<Vec<(i64, String, i64, i64, i64, Vec<String>)>> {
    if !return_state::board_visible(ws) {
        return Ok(Vec::new());
    }
    let pool = super::store::open(ws).await?;
    return_state::refresh(ws, &pool).await?;
    let rows: Vec<(i64, String, i64, i64, i64, Option<String>)> = sqlx::query_as(
        "SELECT r.id, r.node, r.opened_at,
                (SELECT COUNT(*) FROM held_records h WHERE h.return_id = r.id AND h.state = 'operator'),
                CASE WHEN r.seen_at IS NULL THEN (SELECT COUNT(*) FROM held_records h WHERE h.return_id = r.id AND h.facts IS NOT NULL) ELSE 0 END,
                r.completion_problem
           FROM returns r WHERE r.active_here = 1 ORDER BY r.id"
    ).fetch_all(&pool).await?;
    let mut board = std::collections::BTreeMap::new();
    for (id, node, opened, waiting, kept, problem) in rows {
        board.insert(id, (id, node, opened, waiting, kept, problem.into_iter().collect::<Vec<_>>()));
    }
    // Finding 7: a return this build cannot complete says so, with the
    // operator's command that closes it.
    for s in stale::list(ws, &pool).await? {
        if let Some(entry) = board.get_mut(&s.id) {
            entry.5.push(s.line());
        }
    }
    for issue in transfer_issues(ws).await? {
        let id = stable_return_id(&issue.node, issue.term);
        let entry = board.entry(id).or_insert_with(|| (id, issue.node, now_ms(), 0, 0, Vec::new()));
        if !entry.5.contains(&issue.reason) {
            entry.5.push(issue.reason);
        }
    }
    pool.close().await;
    Ok(board.into_values().filter(|item| item.3 > 0 || item.4 > 0 || !item.5.is_empty()).collect())
}

/// One version a return kept from the primary (H1 b), with its facts.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct KeptVersion {
    pub return_id: i64,
    pub record: String,
    pub node: String,
    pub db: String,
    pub table: String,
    pub facts: Value,
}

/// The kept versions of returns the operator has not marked seen.
pub async fn kept_versions(ws: &Path) -> Result<Vec<KeptVersion>> {
    if !return_state::board_visible(ws) {
        return Ok(Vec::new());
    }
    let pool = super::store::open(ws).await?;
    return_state::refresh(ws, &pool).await?;
    let rows: Vec<(i64, String, String, String, String, String)> = sqlx::query_as(
        "SELECT h.return_id, h.id, h.node, h.db, h.tbl, h.facts FROM held_records h JOIN returns r ON r.id = h.return_id
          WHERE h.facts IS NOT NULL AND r.seen_at IS NULL AND r.active_here = 1 ORDER BY h.return_id, h.at_wall, h.id",
    )
    .fetch_all(&pool)
    .await
    .unwrap_or_default();
    pool.close().await;
    Ok(rows.into_iter().map(|(return_id, record, node, db, table, f)| KeptVersion { return_id, record, node, db, table, facts: serde_json::from_str(&f).unwrap_or(Value::Null) }).collect())
}

/// The operator marks the kept versions of return `id` seen (his terminal).
pub async fn mark_seen(ws: &Path, id: i64) -> Result<()> {
    let pool = super::store::open(ws).await?;
    let mut n = sqlx::query("UPDATE returns SET seen_at = ?2 WHERE id = ?1").bind(id).bind(now_ms()).execute(&pool).await?.rows_affected();
    pool.close().await;
    for issue in transfer_issues(ws).await? {
        if stable_return_id(&issue.node, issue.term) != id {
            continue;
        }
        let shared = crate::db::open(&ws.join("memory").join(&issue.db)).await?;
        n += sqlx::query(&format!("UPDATE {} SET seen_at = ?4 WHERE node = ?1 AND term = ?2 AND object_id = ?3", changes::TRANSFER_ISSUES))
            .bind(issue.node).bind(issue.term).bind(issue.object_id).bind(now_ms()).execute(&shared).await?.rows_affected();
        shared.close().await;
    }
    if n == 0 {
        bail!("no return {id}");
    }
    Ok(())
}

/// The rule used to apply a decision (for the owning modules).
pub const DECISION_RULE: Rule = Rule::Exact;

/// Stored decisions and evidence; read without creating any state.
#[derive(Debug, Serialize, sqlx::FromRow, ts_rs::TS)]
#[ts(export)]
pub struct DecisionHistory {
    pub id: String,
    pub node: String,
    pub state: String,
    pub action: Option<String>,
    pub decided_by: Option<String>,
    pub evidence: Option<String>,
    pub cannot_undo: Option<String>,
    #[ts(type = "number | null")]
    pub decided_at: Option<i64>,
}

pub async fn decision_history(ws: &Path) -> Result<Vec<DecisionHistory>> {
    let path = ws.join(super::store::DB_PATH);
    if !path.exists() { return Ok(Vec::new()); }
    let pool = crate::db::open_read_only(&path).await?;
    let result = sqlx::query_as("SELECT id, node, state, action, decided_by, evidence, cannot_undo, decided_at FROM held_records WHERE decided_at IS NOT NULL ORDER BY decided_at DESC, id LIMIT 200").fetch_all(&pool).await;
    pool.close().await;
    Ok(result?)
}

/// F-O (takeover acceptance preparation): "insert as new" is not offered
/// for a row the primary already holds under another unique key (an
/// outbound message with the same `dedup_key` is the same message: applying
/// it failed with a UNIQUE constraint); it is offered for a row whose unique
/// keys are free.
#[cfg(test)]
#[tokio::test]
async fn f_o_insert_as_new_is_not_offered_when_a_unique_key_is_taken() {
    let d = tempfile::tempdir().unwrap();
    let ws = d.path();
    std::fs::create_dir_all(ws.join("memory")).unwrap();
    let pool = crate::whatsapp_queue::open(ws).await.unwrap();
    sqlx::query("INSERT INTO outbound_queue (id, target, body, source, enqueued_at, status, attempts, kind, dedup_key) VALUES (1, 't', 'b', 's', 'x', 'sent', 1, 'text', 'k1')")
        .execute(&pool)
        .await
        .unwrap();
    pool.close().await;
    let rec = |dedup: &str| {
        let mut key = Map::new();
        key.insert("id".into(), Value::from(5));
        let after: Map<String, Value> = serde_json::from_value(serde_json::json!({
            "id": 5, "target": "t", "body": "b", "source": "s", "enqueued_at": "x", "status": "pending", "attempts": 0, "kind": "text", "dedup_key": dedup
        }))
        .unwrap();
        ChangeRecord {
            transfer: None,
            id: "r1".into(),
            db: "whatsapp.db".into(),
            table: "outbound_queue".into(),
            op: Op::Insert,
            key,
            before: None,
            after: Some(after),
            for_agent: false,
            operator_only: false,
            dependencies: Vec::new(),
            origin: None,
            refs: Vec::new(),
            here: None,
            return_term: None, return_generation: 0,
            no_base: false,
            object_member: false,
        }
    };
    let offered = |plans: Vec<Plan>| plans.iter().any(|p| p.action == Action::InsertAsNew);
    assert!(!offered(options(ws, &rec("k1"), false).await.unwrap()), "the dedup key is taken on the primary");
    assert!(offered(options(ws, &rec("k2"), false).await.unwrap()), "a free dedup key");
    // Review L7: "apply update" of the primary's row 5 onto the dedup key
    // row 1 holds is not offered; keeping its own key, or a free one, is.
    let pool = crate::whatsapp_queue::open(ws).await.unwrap();
    sqlx::query("INSERT INTO outbound_queue (id, target, body, source, enqueued_at, status, attempts, kind, dedup_key) VALUES (5, 't', 'old', 's', 'x', 'pending', 0, 'text', 'k5')")
        .execute(&pool)
        .await
        .unwrap();
    pool.close().await;
    let update = |dedup: &str| ChangeRecord { op: Op::Update, ..rec(dedup) };
    let updates = |plans: Vec<Plan>| plans.iter().any(|p| p.action == Action::ApplyUpdate);
    assert!(!updates(options(ws, &update("k1"), false).await.unwrap()), "onto row 1's dedup key");
    assert!(updates(options(ws, &update("k5"), false).await.unwrap()), "its own dedup key");
    assert!(updates(options(ws, &update("k9"), false).await.unwrap()), "a free dedup key");
}

/// Finding 6 after the acceptance on the final build: the list says why
/// "insert as new" is not offered when a unique key is taken; otherwise it
/// says nothing.
#[tokio::test]
async fn f6_the_list_says_why_insert_as_new_is_not_offered() {
    let d = tempfile::tempdir().unwrap();
    let ws = d.path();
    std::fs::create_dir_all(ws.join("memory")).unwrap();
    let pool = crate::whatsapp_queue::open(ws).await.unwrap();
    sqlx::query("INSERT INTO outbound_queue (id, target, body, source, enqueued_at, status, attempts, kind, dedup_key) VALUES (1, 't', 'b', 's', 'x', 'sent', 1, 'text', 'k1')")
        .execute(&pool).await.unwrap();
    pool.close().await;
    let rec = |id: i64, dedup: &str| {
        let mut key = Map::new();
        key.insert("id".into(), Value::from(id));
        let after: Map<String, Value> = serde_json::from_value(serde_json::json!({
            "id": id, "target": "t", "body": "b2", "source": "s", "enqueued_at": "x", "status": "pending", "attempts": 0, "kind": "text", "dedup_key": dedup
        })).unwrap();
        ChangeRecord { transfer: None, id: "r1".into(), db: "whatsapp.db".into(), table: "outbound_queue".into(), op: Op::Insert, key, before: None,
            after: Some(after), for_agent: false, operator_only: false, dependencies: Vec::new(), origin: None, refs: Vec::new(), here: None,
            return_term: None, return_generation: 0, no_base: false, object_member: false }
    };
    // A free id, a taken unique key.
    let (plans, why) = options_explained(ws, &rec(5, "k1"), false).await.unwrap();
    assert!(!plans.iter().any(|p| p.action == Action::InsertAsNew));
    assert_eq!(why.as_deref(), Some(insert_withheld_text("outbound_queue", &["dedup_key".into()]).as_str()));
    assert!(why.unwrap().contains("'insert as new' is not offered") );
    // A taken id (renumbered as new) with a taken unique key.
    let (plans, why) = options_explained(ws, &rec(1, "k1"), false).await.unwrap();
    assert!(!plans.iter().any(|p| p.action == Action::InsertAsNew));
    assert!(why.is_some_and(|w| w.contains("dedup_key")));
    // Free: offered, nothing said.
    let (plans, why) = options_explained(ws, &rec(5, "k2"), false).await.unwrap();
    assert!(plans.iter().any(|p| p.action == Action::InsertAsNew) && why.is_none());
}
