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
//! reconcile_agent_runs` per return (default 2): a task (ADR-033) at level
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

use std::path::Path;

use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use super::changes::{self, Applied, ChangeRecord};
use super::compare::Op;
use super::rules::{self, Rule};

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

fn now_ms() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

/// The open return of `node`, or a new one.
async fn return_of(pool: &sqlx::SqlitePool, node: &str) -> Result<i64> {
    if let Some(id) = sqlx::query_scalar::<_, i64>("SELECT id FROM returns WHERE node = ?1 AND closed_at IS NULL ORDER BY id DESC LIMIT 1")
        .bind(node)
        .fetch_optional(pool)
        .await?
    {
        return Ok(id);
    }
    Ok(sqlx::query("INSERT INTO returns (node, opened_at) VALUES (?1, ?2)").bind(node).bind(now_ms()).execute(pool).await?.last_insert_rowid())
}

/// The route's side on the primary: keep `rec` of `from` for a decision,
/// or answer its decision. Idempotent by the record's id.
pub async fn hold(ws: &Path, from: &str, rec: &ChangeRecord) -> Result<Held> {
    let pool = super::store::open(ws).await?;
    let r = async {
        let row: Option<(String, Option<String>, Option<String>)> =
            sqlx::query_as("SELECT state, action, new_id FROM held_records WHERE id = ?1").bind(&rec.id).fetch_optional(&pool).await?;
        Ok(match row {
            None => {
                let ret = return_of(&pool, from).await?;
                sqlx::query(
                    "INSERT INTO held_records (id, return_id, node, db, tbl, op, record, state, at_wall)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9) ON CONFLICT(id) DO NOTHING",
                )
                .bind(&rec.id)
                .bind(ret)
                .bind(from)
                .bind(&rec.db)
                .bind(&rec.table)
                .bind(rec.op.word())
                .bind(serde_json::to_string(rec)?)
                .bind(if rec.operator_only {OPERATOR} else {PENDING})
                .bind(now_ms())
                .execute(&pool)
                .await?;
                Held::Waiting
            }
            Some((state, action, new_id)) if state == APPLIED => match action.as_deref().and_then(Action::parse) {
                Some(Action::KeepPrimary) => Held::KeptPrimary,
                _ => Held::Applied { new_id: new_id.and_then(|t| serde_json::from_str(&t).ok()) },
            },
            Some((state,_,_)) if rec.operator_only && matches!(state.as_str(),PENDING|IN_RUN|OPERATOR)=>{
                sqlx::query("UPDATE held_records SET record=?2,state='operator',error='the return now requires the operator' WHERE id=?1")
                    .bind(&rec.id).bind(serde_json::to_string(rec)?).execute(&pool).await?;
                Held::Waiting
            },
            Some(_) => Held::Waiting,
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
            let by: Vec<(String, Value)> = rec.key.clone().into_iter().collect();
            changes::select_row(&mut c, &rec.table, &by).await?
        };
        anyhow::Ok((row, int_pk, max))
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
        };
        match &row {
            // The key is free here: insert under it; undo by deleting it.
            None => {
                let fwd = at(rec.key.clone(), after.clone(), Op::Insert, "forward");
                let mut inv = at(rec.key.clone(), Map::new(), Op::Delete, "inverse");
                inv.after = None;
                out.push(Plan { action: Action::InsertAsNew, forward: Some(fwd), inverse: Some(inv), cannot_undo: None, new_id: None });
            }
            Some(primary) => {
                // A taken integer key: insert under the next free one.
                if let (Some(k), Op::Insert | Op::Update, None) = (&int_pk, rec.op, &identity) {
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
                if rec.op != Op::Delete && primary != &after {
                    let fwd = at(rec.key.clone(), after.clone(), Op::Update, "forward");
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
    Ok(out)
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
/// at the decision and who decided (stored with the decision).
pub async fn apply_decision(ws: &Path, id: &str, plan: &Plan, by: &str, evidence: &Value) -> Result<()> {
    let pool = super::store::open(ws).await?;
    let r = async {
        // The inverse is stored before the action is applied.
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
        let applied = match &plan.forward {
            None => Ok(Applied::Already),
            Some(f) => changes::apply_record_group(ws, f, false).await,
        };
        match applied {
            Ok(_) => {
                sqlx::query("UPDATE held_records SET state = 'applied', applied_at = ?2 WHERE id = ?1").bind(id).bind(now_ms()).execute(&pool).await?;
                Ok(())
            }
            Err(why) => {
                let why=if let Some(forward)=&plan.forward {
                    if group_has_outcome(ws,forward).await? {format!("{why}; committed group members are retained: keep-primary acknowledges them and closes this record, or retry the original action") }else{why}
                }else{why};
                sqlx::query("UPDATE held_records SET state = 'operator', error = ?2 WHERE id = ?1").bind(id).bind(why.chars().take(500).collect::<String>()).execute(&pool).await?;
                bail!("the decision could not be applied: {why}")
            }
        }
    }
    .await;
    pool.close().await;
    r
}

/// Undo the applied decision of held record `id` with its stored inverse
/// (the record then waits for the operator again).
pub async fn undo(ws: &Path, id: &str) -> Result<()> {
    let pool = super::store::open(ws).await?;
    let r = async {
        let (state, inverse, cannot_undo): (String, Option<String>, Option<String>) = sqlx::query_as("SELECT state, inverse, cannot_undo FROM held_records WHERE id = ?1").bind(id).fetch_one(&pool).await?;
        if state != APPLIED {
            bail!("record {id} has no applied decision");
        }
        if let Some(why)=cannot_undo {bail!("cannot be undone: {why}");}
        if let Some(inv) = inverse {
            let inv: ChangeRecord = serde_json::from_str(&inv)?;
            changes::apply_record_group(ws, &inv, true).await.map_err(anyhow::Error::msg)?;
        }
        sqlx::query("UPDATE held_records SET state = 'operator', action = NULL, decided_by = NULL, applied_at = NULL, error = 'undone' WHERE id = ?1")
            .bind(id)
            .execute(&pool)
            .await?;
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

/// How an agent run starts and is read. Production: [`TaskRunner`].
#[async_trait::async_trait]
pub trait Runner: Send + Sync {
    /// Start a run with `brief`: its task id, or `None` when it cannot start
    /// now (no model of the level can start, the usage guard holds it); it
    /// is tried again at the next step and does not count.
    async fn start(&self, ws: &Path, title: &str, brief: &str) -> Result<Option<String>>;
    /// The run's state.
    async fn poll(&self, ws: &Path, task: &str) -> Result<Polled>;
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Polled {
    Running,
    /// The final answer.
    Done(String),
    /// Ended without an answer (failed, cancelled, refused).
    Ended(String),
}

/// The runs as ADR-033 tasks: level `hard` through the table of models and
/// the usage guard (`models::table_at`, `usage::ingest_limits`,
/// `usage::guard::verdict_at`, `models::choose`), created with
/// `tasks::create_dispatched` (the choice in its links) with the read-only
/// profile in an empty working folder, launched with `tasks::launch_worker`.
pub struct TaskRunner;

pub const TASK_KIND: &str = "swarm-reconcile";
const WORK_DIR: &str = "memory/swarm/agent-work";

#[async_trait::async_trait]
impl Runner for TaskRunner {
    async fn start(&self, ws: &Path, title: &str, brief: &str) -> Result<Option<String>> {
        let table = crate::models::table_at(ws)?;
        if let Err(e) = crate::usage::ingest_limits(ws).await {
            tracing::warn!(err = %format!("{e:#}"), "swarm agent: the limit readings were not stored before the guard's decision");
        }
        let guard = crate::usage::guard::verdict_at(ws, chrono::Utc::now()).await.ok().map(|(_, v)| v);
        let pool = crate::tasks::open(ws).await?;
        let rows: Vec<(String, i64)> = sqlx::query_as(
            "SELECT l.target, COUNT(*) FROM task_links l JOIN tasks t ON t.id = l.task_id
              WHERE l.rel = ?1 AND t.status IN ('queued','running') GROUP BY l.target",
        )
        .bind(crate::models::PROVIDER_LINK)
        .fetch_all(&pool)
        .await?;
        let facts = crate::models::Facts { sessions: rows.into_iter().map(|(p, n)| (p, n.max(0) as u32)).collect(), guard };
        let choice = match crate::models::choose(&table, "hard", &facts, &[]) {
            crate::models::Chosen::Use(c) => c,
            other => {
                tracing::info!(chosen = ?std::mem::discriminant(&other), "swarm agent: no session of level hard can start now");
                pool.close().await;
                return Ok(None);
            }
        };
        let _permit = super::gate::act(ws, &super::gate::Action { kind: super::gate::ActionKind::ReconcileTask, max: crate::claude_session::SESSION_START_MAX })?;
        let dir = ws.join(WORK_DIR);
        std::fs::create_dir_all(&dir)?;
        let t = crate::tasks::create_dispatched(
            &pool,
            crate::tasks::NewTask {
                kind: TASK_KIND.into(),
                title: title.into(),
                brief: brief.into(),
                origin: "pipeline".into(),
                origin_ref: None,
                parent_id: None,
                requested_by: "pipeline".into(),
                links: vec![],
                workdir: Some(dir),
                profile: crate::tasks::WorkerProfile::ReadOnly,
                agent: None,
                host_pin: None,
                requirements: crate::node::placement::Requirements { control_plane: true, ..Default::default() },
            },
            &choice.links("hard"),
        )
        .await?;
        crate::tasks::launch_worker(ws, &pool, &t.id).await?;
        pool.close().await;
        Ok(Some(t.id))
    }

    async fn poll(&self, ws: &Path, task: &str) -> Result<Polled> {
        let pool = crate::tasks::open_read_only(ws).await?;
        let t = crate::tasks::get(&pool, task, &crate::tasks::Scope::Operator).await;
        pool.close().await;
        let t = t?;
        Ok(match crate::tasks::TaskStatus::parse(&t.status) {
            Some(crate::tasks::TaskStatus::Done) => Polled::Done(t.result.unwrap_or_default()),
            Some(s) if s.is_terminal() => Polled::Ended(format!("the task ended as {}", s.as_str())),
            _ => Polled::Running,
        })
    }
}

/// What one step did (tests).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Stepped {
    pub started: u32,
    pub decided: u32,
    pub to_operator: u32,
    pub closed_returns: u32,
}

/// One step on the primary: for every open return, read its running run or
/// start the next, apply the decisions, give what is left to the operator
/// after the last run, close a return whose records are all applied.
/// Nothing is done without a permit.
pub async fn step(ws: &Path, local: &super::role::Local, runner: &dyn Runner) -> Result<Stepped> {
    let mut out = Stepped::default();
    let max = local.cfg.timing().map(|t| t.act_max).unwrap_or(std::time::Duration::from_secs(40));
    if let Err(r) = super::gate::permit_with(
        ws,
        local,
        &swarm_proto::clock::SystemClock,
        &super::gate::Action { kind: super::gate::ActionKind::ReconcileTask, max },
    ) {
        tracing::debug!(why = %r.text(), "swarm agent: no permit; the step waits");
        return Ok(out);
    }
    let limit = local.cfg.reconcile_agent_runs as i64;
    let pool = super::store::open(ws).await?;
    let returns: Vec<(i64, String)> = sqlx::query_as("SELECT id, node FROM returns WHERE closed_at IS NULL ORDER BY id").fetch_all(&pool).await?;
    for (ret, node) in returns {
        // A running run.
        let running: Option<(i64, String, String)> =
            sqlx::query_as("SELECT id, task_id, records FROM agent_runs WHERE return_id = ?1 AND state = 'running' ORDER BY id DESC LIMIT 1")
                .bind(ret)
                .fetch_optional(&pool)
                .await?;
        if let Some((run, task, recs)) = running {
            let offered: Vec<(String, Vec<Action>)> = serde_json::from_str(&recs)?;
            match runner.poll(ws, &task).await? {
                Polled::Running => continue,
                Polled::Done(text) => match parse_answer(&text, &offered) {
                    Ok(decisions) => {
                        end_run(&pool, run, "done", None).await?;
                        for (id, action) in decisions {
                            if action == Action::AskOperator {
                                to_operator(&pool, &id, "the agent asked the operator").await?;
                                out.to_operator += 1;
                                continue;
                            }
                            match decide_inner(ws, &pool, &id, action, "agent", Some(&task)).await {
                                Ok(()) => out.decided += 1,
                                Err(e) => {
                                    tracing::warn!(record = %id, err = %format!("{e:#}"), "swarm agent: a decision was not applied");
                                    out.to_operator += 1;
                                }
                            }
                        }
                    }
                    Err(Refused(why)) => {
                        end_run(&pool, run, "refused", Some(&why)).await?;
                        out.to_operator += run_to_operator(&pool, &offered, &format!("the agent's answer was refused: {why}")).await?;
                    }
                },
                Polled::Ended(why) => {
                    end_run(&pool, run, "failed", Some(&why)).await?;
                    out.to_operator += run_to_operator(&pool, &offered, &format!("the agent run ended without an answer: {why}")).await?;
                }
            }
        }
        // The next run, or the operator.
        let pending: Vec<String> =
            sqlx::query_scalar("SELECT record FROM held_records WHERE return_id = ?1 AND state = 'pending' ORDER BY at_wall, id").bind(ret).fetch_all(&pool).await?;
        if !pending.is_empty() {
            let runs: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM agent_runs WHERE return_id = ?1").bind(ret).fetch_one(&pool).await?;
            if runs >= limit {
                for text in &pending {
                    let rec: ChangeRecord = serde_json::from_str(text)?;
                    to_operator(&pool, &rec.id, "the agent's runs for this return are used up").await?;
                    out.to_operator += 1;
                }
            } else {
                let mut offered = Vec::new();
                for text in &pending {
                    let rec: ChangeRecord = serde_json::from_str(text)?;
                    let plans = options(ws, &rec, true).await?;
                    if plans.iter().all(|p|p.action==Action::AskOperator) {
                        to_operator(&pool,&rec.id,"a forward final-state decision cannot be undone; only the operator may apply it").await?;
                        out.to_operator+=1;continue;
                    }
                    let primary=primary_for_record(ws,&rec).await?;
                    offered.push(Offered { actions: plans.iter().map(|p| p.action).collect(), rec, primary });
                }
                if offered.is_empty(){continue;}
                let title = format!("Reconcile {} record(s) of a node's return", offered.len());
                if let Some(task) = runner.start(ws, &title, &brief(&offered)).await? {
                    let list: Vec<(String, Vec<Action>)> = offered.iter().map(|o| (o.rec.id.clone(), o.actions.clone())).collect();
                    let run = sqlx::query("INSERT INTO agent_runs (return_id, task_id, state, records, started_at) VALUES (?1, ?2, 'running', ?3, ?4)")
                        .bind(ret)
                        .bind(&task)
                        .bind(serde_json::to_string(&list)?)
                        .bind(now_ms())
                        .execute(&pool)
                        .await?
                        .last_insert_rowid();
                    for (id, _) in &list {
                        sqlx::query("UPDATE held_records SET state = 'in_run', run_id = ?2 WHERE id = ?1 AND state = 'pending'").bind(id).bind(run).execute(&pool).await?;
                    }
                    out.started += 1;
                }
            }
        }
        // A return whose records are all applied is closed (the returning
        // node closes its own records when it asks again).
        let left: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM held_records WHERE return_id = ?1 AND state <> 'applied'").bind(ret).fetch_one(&pool).await?;
        let any: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM held_records WHERE return_id = ?1").bind(ret).fetch_one(&pool).await?;
        if left == 0 && any > 0 {
            sqlx::query("UPDATE returns SET closed_at = ?2 WHERE id = ?1").bind(ret).bind(now_ms()).execute(&pool).await?;
            out.closed_returns += 1;
            tracing::info!(node = %node, "swarm agent: every held record of the return is applied");
        }
    }
    pool.close().await;
    Ok(out)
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

/// Decide held record `id` with `action` (the options are computed again
/// now, so the inverse matches the primary's row at this moment).
async fn decide_inner(ws: &Path, pool: &sqlx::SqlitePool, id: &str, action: Action, by: &str, task: Option<&str>) -> Result<()> {
    let text: String = sqlx::query_scalar("SELECT record FROM held_records WHERE id = ?1").bind(id).fetch_one(pool).await?;
    let rec: ChangeRecord = serde_json::from_str(&text)?;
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
    let plans = options(ws, &rec, by == "agent").await?;
    let plan = plans.into_iter().find(|p| p.action == action).with_context(|| format!("{} is not offered for record {id} now", action.word()))?;
    let primary=primary_for_record(ws,&rec).await?;
    let evidence = serde_json::json!({
        "record": rec,
        "primary_at_decision": primary,
        "decided_by": by,
        "agent_task": task,
    });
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
}
#[derive(Debug,Clone,PartialEq,Serialize)]
pub struct DependencyView {pub db:String,pub table:String,pub row:Option<Map<String,Value>>}

/// The records waiting for the operator, per return (a page and the
/// terminal list them; nothing of a row is markup).
pub async fn open_records(ws: &Path) -> Result<Vec<OpenRecord>> {
    if !ws.join(super::store::DB_PATH).exists() {
        return Ok(Vec::new());
    }
    let pool = crate::db::open_read_only(&ws.join(super::store::DB_PATH)).await?;
    let rows: Vec<(String, String, String, Option<String>)> =
        sqlx::query_as("SELECT id, node, record, error FROM held_records WHERE state = 'operator' ORDER BY return_id, at_wall, id").fetch_all(&pool).await.unwrap_or_default();
    pool.close().await;
    let mut out = Vec::new();
    for (id, node, text, why) in rows {
        let rec: ChangeRecord = serde_json::from_str(&text)?;
        let plans=options(ws,&rec,false).await?;
        let cannot_undo=plans.iter().filter_map(|p|p.cannot_undo.as_ref().map(|why|(p.action.word().to_string(),why.clone()))).collect();
        let options=plans.into_iter().map(|p|p.action).collect();
        let primary=primary_for_record(ws,&rec).await?;
        out.push(OpenRecord { id, node, db: rec.db.clone(), table: rec.table.clone(), op: rec.op.word().into(), why, options, cannot_undo, returning_after: rec.after.clone(), primary_now: primary, dependencies: dependency_views(&rec) });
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
    let r = async {
        let state: Option<String> = sqlx::query_scalar("SELECT state FROM held_records WHERE id = ?1").bind(id).fetch_optional(&pool).await?;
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

/// The needs-you count: per open return with records waiting for the
/// operator, the node and how many (one item per return).
pub async fn waiting_returns(ws: &Path) -> Result<Vec<(String, i64, i64)>> {
    if !ws.join(super::store::DB_PATH).exists() {
        return Ok(Vec::new());
    }
    let pool = crate::db::open_read_only(&ws.join(super::store::DB_PATH)).await?;
    let ok: bool = sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM sqlite_master WHERE name = 'held_records'").fetch_one(&pool).await.map(|n| n > 0).unwrap_or(false);
    let rows: Vec<(String, i64, i64)> = if ok {
        sqlx::query_as(
            "SELECT r.node, r.opened_at, COUNT(h.id) FROM returns r JOIN held_records h ON h.return_id = r.id
              WHERE r.closed_at IS NULL AND h.state = 'operator' GROUP BY r.id ORDER BY r.id",
        )
        .fetch_all(&pool)
        .await?
    } else {
        Vec::new()
    };
    pool.close().await;
    Ok(rows)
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
