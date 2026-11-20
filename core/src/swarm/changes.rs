//! The return of a node (ADR-049 §2.5, package S10): change records, their
//! transport to the current primary, and the end of the return.
//!
//! A node is returning (`swarm::state`) when it wrote the shared databases
//! as primary and stored an answer that names another node. While it is
//! returning its receiver refuses every clone. The return check runs in the
//! reporter after every round:
//!
//! 1. For each shared database it compares the current file with the base
//!    both nodes last agreed on ([`base_for`]); each changed row becomes a
//!    change record in the per-machine `memory/swarm.db`, with both versions
//!    and its table's rule (`swarm::rules`).
//! 2. It sends each record of a sending rule to the current primary over the
//!    signed node route `POST /v1/swarm/changes`, at most
//!    `[swarm] reconcile_rate` records per second. The primary applies it
//!    through the owning module's write function in one short transaction
//!    (the record's id is written in the same transaction, so a record sent
//!    twice has one effect) and signs its answer; the record is closed only
//!    on that answer. A refusal by the owning module's validation keeps the
//!    record open with its reason; the other records go on.
//! 3. When no record is open or waiting: the node moves its old files aside
//!    (`memory/swarm/returned/<time>/`, kept for `[swarm] keep_returned`),
//!    clears the returning state in the same locked step (so the receiver
//!    accepts clones again), and reports "may be primary" only after the
//!    next clone of every moved database was installed.
//!
//! The report to the decider carries counts only.

use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};
use sqlx::Row;

use super::compare::{self, Op};
use super::role::Local;
use super::rules::{self, Order, Rule};

pub const ROUTE: &str = "/v1/swarm/changes";
pub const RETURNED_DIR: &str = "memory/swarm/returned";
pub const COMPARE_DIR: &str = "memory/swarm/compare";
/// The base of each database for the return in progress, copied at its
/// first comparison: a later change of primary, a later transfer or
/// promotion does not change the base of a return that has started.
pub const RETURN_BASE_DIR: &str = "memory/swarm/return-base";
/// The databases moved aside at the end of a return whose next clone is
/// not installed yet (the node reports "may be primary" only after).
pub const AWAITING_FILE: &str = "memory/swarm/awaiting-clone.json";
/// The marker of a database with no certain base: its next clone is
/// received into [`COMPARE_DIR`] (the primary's copy), not over the file.
pub const NEED_COPY_DIR: &str = "memory/swarm/need-copy";

/// One change of the returning node, as it travels to the primary.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ChangeRecord {
    /// 32 hex: a hash of the change (the same change has the same id).
    pub id: String,
    pub db: String,
    pub table: String,
    pub op: Op,
    pub key: Map<String, Value>,
    pub before: Option<Map<String, Value>>,
    pub after: Option<Map<String, Value>>,
    /// Package S11: the record is for the agent (its table's rule is
    /// "agent", a changed row of a "kept, else agent" table, or a
    /// difference from the primary's copy when no base is certain). The
    /// primary also decides it by the table's rule; this mark can only send
    /// a record to the agent, never past it.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub for_agent: bool,
}

impl ChangeRecord {
    fn from_diff(db: &str, d: &compare::Diff) -> ChangeRecord {
        let text = serde_json::to_string(&(db, &d.table, d.op, &d.key, &d.after)).unwrap_or_default();
        let id: String = Sha256::digest(text.as_bytes()).iter().take(16).map(|b| format!("{b:02x}")).collect();
        ChangeRecord { id, db: db.to_string(), table: d.table.clone(), op: d.op, key: d.key.clone(), before: d.before.clone(), after: d.after.clone(), for_agent: false }
    }
}

// ── the base ────────────────────────────────────────────────────────────

/// The file a database is compared with.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Base {
    /// The kept file of the last transfer to the current primary, confirmed
    /// by its signed receipt: the primary installed exactly this file.
    Kept(PathBuf),
    /// The copy this node made of its replica when it was promoted: the file
    /// both it and the node it took over from descend from.
    Promotion(PathBuf),
    /// No certain base: the primary's copy, received into [`COMPARE_DIR`];
    /// every difference is a record for the agent or the operator.
    PrimaryCopy(PathBuf),
    /// No certain base and no copy of the primary's file yet.
    None,
}

/// The base of `db` for a return to `primary`: the newer of the kept file
/// for `primary` and the promotion copy (the latest state both nodes agreed
/// on); else the primary's copy; else none.
pub fn base_for(ws: &Path, primary: &str, db: &str) -> Base {
    let kept = ws.join(super::clone::SENT_DIR).join(primary).join(db);
    let promo = ws.join(super::clone::BASE_DIR).join(db);
    let mtime = |p: &Path| std::fs::metadata(p).and_then(|m| m.modified()).ok();
    match (mtime(&kept), mtime(&promo)) {
        (Some(k), Some(p)) if p > k => Base::Promotion(promo),
        (Some(_), _) => Base::Kept(kept),
        (None, Some(_)) => Base::Promotion(promo),
        (None, None) => {
            let copy = ws.join(COMPARE_DIR).join(db);
            if copy.exists() {
                Base::PrimaryCopy(copy)
            } else {
                Base::None
            }
        }
    }
}

/// Whether the next clone of `db` is received as the primary's copy (no
/// certain base; the receiver installs it into [`COMPARE_DIR`]).
pub fn wants_copy(ws: &Path, db: &str) -> bool {
    ws.join(NEED_COPY_DIR).join(db).exists()
}

// ── the records ─────────────────────────────────────────────────────────

/// The state of a record on the returning node.
pub const OPEN: &str = "open";
/// The primary's answer to a record it holds for the agent or the operator
/// (package S11).
pub const HELD: &str = "held";
/// How often a held record is asked again by default (`[swarm] held_every`).
pub const HELD_EVERY_MS: i64 = 30_000;
pub const WAITING: &str = "waiting";
pub const CLOSED: &str = "closed";

fn fingerprint(path: &Path) -> String {
    super::clone::fingerprint(path).unwrap_or_default()
}

async fn computed(pool: &sqlx::SqlitePool, db: &str) -> Option<(String, String)> {
    sqlx::query_as("SELECT base, fingerprint FROM return_dbs WHERE db = ?1").bind(db).fetch_optional(pool).await.ok().flatten()
}

/// The base of `db` for the return in progress: the copy made at its first
/// comparison with a certain base, else [`base_for`] (and a certain one
/// found now is copied).
fn return_base(ws: &Path, primary: &str, db: &str, stored_kind: Option<&str>) -> Result<Base> {
    let frozen = ws.join(RETURN_BASE_DIR).join(db);
    if frozen.exists() {
        return Ok(match stored_kind {
            Some("promotion") => Base::Promotion(frozen),
            _ => Base::Kept(frozen),
        });
    }
    let b = base_for(ws, primary, db);
    if let Base::Kept(p) | Base::Promotion(p) = &b {
        std::fs::create_dir_all(ws.join(RETURN_BASE_DIR))?;
        std::fs::copy(p, &frozen).with_context(|| format!("copying the base of {db}"))?;
        return Ok(match b {
            Base::Promotion(_) => Base::Promotion(frozen),
            _ => Base::Kept(frozen),
        });
    }
    Ok(b)
}

/// Compare every shared database with its base and store the records (once
/// per state of the file: a file that changed since, a node that served
/// again, is compared again; a change already recorded keeps its record).
pub async fn compute(ws: &Path, primary: &str) -> Result<()> {
    let pool = super::store::open(ws).await?;
    for db in super::shared::shared_names() {
        let current = ws.join("memory").join(db);
        if !current.exists() {
            continue;
        }
        let fp = fingerprint(&current);
        let stored = computed(&pool, db).await;
        let base = return_base(ws, primary, db, stored.as_ref().map(|(k, _)| k.as_str()))?;
        let kind = match &base {
            Base::Kept(_) => "kept",
            Base::Promotion(_) => "promotion",
            Base::PrimaryCopy(_) => "primary-copy",
            Base::None => "none",
        };
        if stored.as_ref().map(|(_, f)| f.as_str()) == Some(&format!("{fp}|{kind}")) {
            continue;
        }
        let (diffs, certain) = match &base {
            Base::Kept(p) | Base::Promotion(p) => (compare::compare(p, &current).await?, true),
            Base::PrimaryCopy(p) => (compare::compare(p, &current).await?, false),
            Base::None => {
                std::fs::create_dir_all(ws.join(NEED_COPY_DIR))?;
                std::fs::write(ws.join(NEED_COPY_DIR).join(db), b"")?;
                (Vec::new(), false)
            }
        };
        if !matches!(base, Base::None) {
            let _ = std::fs::remove_file(ws.join(NEED_COPY_DIR).join(db));
        }
        let depth = if diffs.is_empty() { Default::default() } else { compare::depths(&current).await.unwrap_or_default() };
        for d in &diffs {
            let mut rec = ChangeRecord::from_diff(db, d);
            let table_rule = rules::rule_of(db, &d.table).map(|r| r.rule).unwrap_or(Rule::Agent);
            // Package S11: with no certain base every difference is two
            // versions of one row, for the agent.
            let rule = if certain { table_rule.for_op(d.op) } else { Rule::Agent };
            rec.for_agent = rule == Rule::Agent;
            let (state, reason) = match rule {
                Rule::PrimaryWins => (CLOSED, Some("primary wins: not sent".to_string())),
                Rule::BothKept | Rule::KeptBy(_) if d.op != Op::Insert => (CLOSED, Some("kept from both: an update or delete is not sent".to_string())),
                _ => (OPEN, None),
            };
            sqlx::query(
                "INSERT INTO change_records (id, db, tbl, op, record, rule, state, reason, at_wall, ord)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10) ON CONFLICT(id) DO NOTHING",
            )
            .bind(&rec.id)
            .bind(db)
            .bind(&d.table)
            .bind(d.op.word())
            .bind(serde_json::to_string(&rec)?)
            .bind(rule.word())
            .bind(state)
            .bind(reason)
            .bind(chrono::Utc::now().timestamp_millis())
            .bind(depth.get(&d.table).copied().unwrap_or(0))
            .execute(&pool)
            .await?;
        }
        sqlx::query(
            "INSERT INTO return_dbs (db, base, fingerprint) VALUES (?1, ?2, ?3)
             ON CONFLICT(db) DO UPDATE SET base = excluded.base, fingerprint = excluded.fingerprint",
        )
        .bind(db)
        .bind(kind)
        .bind(format!("{fp}|{kind}"))
        .execute(&pool)
        .await?;
    }
    pool.close().await;
    Ok(())
}

/// The counts of the records (and of databases waiting for the primary's
/// copy, counted as waiting). A record held on the primary for the agent or
/// the operator is waiting.
pub async fn counts(ws: &Path) -> swarm_proto::wire::ReconcileCounts {
    let mut c = swarm_proto::wire::ReconcileCounts::default();
    if !ws.join(super::store::DB_PATH).exists() {
        return c;
    }
    if let Ok(pool) = crate::db::open_read_only(&ws.join(super::store::DB_PATH)).await {
        let rows: Vec<(String, i64)> = sqlx::query_as("SELECT state, COUNT(*) FROM change_records GROUP BY state").fetch_all(&pool).await.unwrap_or_default();
        for (s, n) in rows {
            match s.as_str() {
                OPEN => c.open = n as u64,
                WAITING => c.waiting = n as u64,
                _ => c.closed += n as u64,
            }
        }
        pool.close().await;
    }
    c.waiting += std::fs::read_dir(ws.join(NEED_COPY_DIR)).map(|d| d.count() as u64).unwrap_or(0);
    c
}

/// Whether this node may be primary now, and the counts to report: not
/// while it is returning, nor while a database moved aside at the end of
/// its return waits for its next clone.
pub async fn report_state(ws: &Path) -> (bool, Option<swarm_proto::wire::ReconcileCounts>) {
    let returning = !matches!(super::state::returning(ws), Ok(None));
    let awaiting = !awaiting(ws).is_empty();
    if returning || awaiting {
        (false, Some(counts(ws).await))
    } else {
        (true, None)
    }
}

fn awaiting(ws: &Path) -> Vec<String> {
    std::fs::read(ws.join(AWAITING_FILE)).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default()
}

/// The receiver installed the clone of `db`: it no longer waits.
pub fn clone_installed(ws: &Path, db: &str) {
    let mut a = awaiting(ws);
    if a.iter().any(|d| d == db) {
        a.retain(|d| d != db);
        let _ = super::role::write_private(&ws.join(AWAITING_FILE), &serde_json::to_vec(&a).unwrap_or_default());
    }
}

// ── the step (the returning node) ───────────────────────────────────────

/// Sends records to the current primary. Production: [`NodeSender`].
#[async_trait::async_trait]
pub trait Sender: Send + Sync {
    async fn send(&self, primary: &str, rec: &ChangeRecord) -> Result<swarm_proto::wire::Signed>;
}

/// The node daemons of `[nodes] peers`.
pub struct NodeSender<'a> {
    pub clients: &'a [crate::node::client::NodeClient],
}

#[async_trait::async_trait]
impl Sender for NodeSender<'_> {
    async fn send(&self, primary: &str, rec: &ChangeRecord) -> Result<swarm_proto::wire::Signed> {
        let c = self.clients.iter().find(|c| c.node() == primary).with_context(|| format!("{primary} is not in [nodes] peers"))?;
        c.swarm_change(rec).await
    }
}

/// What one step did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Stepped {
    /// Not returning.
    Idle,
    /// No other node is named: nothing is sent (a node named itself serves
    /// and keeps its records).
    Holding,
    /// Records sent this step and how many are left.
    Sent { sent: u64, left: swarm_proto::wire::ReconcileCounts },
    /// Every record closed: the return ended.
    Ended,
}

/// One step of the return: compare, send at most `max` records at the
/// configured rate, end the return when nothing is left.
pub async fn step(ws: &Path, local: &Local, sender: &dyn Sender, max: usize) -> Result<Stepped> {
    let Ok(Some(returning)) = super::state::returning(ws) else { return Ok(Stepped::Idle) };
    let stored = super::role::load(ws).ok().flatten().context("no stored answer")?;
    let a = super::role::verified(local, &stored).map_err(|e| anyhow::anyhow!(e.why))?;
    let current = a.primary.clone().filter(|p| *p != local.node);
    // The base is chosen for the primary the return began with (its kept
    // file is what that node installed), whoever is primary now.
    if let Some(first) = returning.primary.clone().filter(|p| *p != local.node).or_else(|| current.clone()) {
        compute(ws, &first).await?;
    }
    let Some(primary) = current else { return Ok(Stepped::Holding) };
    let rate = local.cfg.reconcile_rate.max(1);
    let pool = super::store::open(ws).await?;
    let retry_before = chrono::Utc::now().timestamp_millis() - 600_000;
    // Package S11: a record held for the agent or the operator is asked
    // again every HELD_EVERY until the primary answers with its decision.
    let held_every = local.cfg.timing().map(|t| t.held_every.as_millis() as i64).unwrap_or(HELD_EVERY_MS);
    let held_before = chrono::Utc::now().timestamp_millis() - held_every;
    let open: Vec<String> = sqlx::query_scalar(
        "SELECT record FROM change_records
          WHERE (state = 'open' AND (attempted_at IS NULL OR attempted_at < ?1))
             OR (state = 'waiting' AND rule = 'agent' AND (attempted_at IS NULL OR attempted_at < ?3))
          ORDER BY ord, at_wall, id LIMIT ?2",
    )
    .bind(retry_before)
    .bind(max as i64)
    .bind(held_before)
    .fetch_all(&pool)
    .await?;
    let mut sent = 0;
    for text in open {
        let rec: ChangeRecord = serde_json::from_str(&text)?;
        if sent > 0 {
            tokio::time::sleep(Duration::from_millis(1000 / rate as u64)).await;
        }
        let signed = match sender.send(&primary, &rec).await {
            Ok(s) => s,
            // No answer: the record stays open and is sent again later
            // (the primary applies it once).
            Err(e) => {
                tracing::info!(record = %rec.id, err = %format!("{e:#}"), "swarm return: no answer from the primary");
                break;
            }
        };
        sent += 1;
        let key = a.nodes.iter().find(|n| n.name == primary).map(|n| n.public_key.clone()).unwrap_or_default();
        let ans: swarm_proto::wire::ChangeAnswer = match swarm_proto::wire::open(&key, local.instance, &signed) {
            Ok(x) => x,
            Err(e) => {
                tracing::warn!(record = %rec.id, err = %e, "swarm return: the answer does not verify");
                continue;
            }
        };
        if ans.record != rec.id || ans.node != primary || ans.to != local.node {
            continue;
        }
        match ans.outcome.as_str() {
            "applied" | "already" => {
                sqlx::query("UPDATE change_records SET state = 'closed', answer = ?2, reason = NULL WHERE id = ?1")
                    .bind(&rec.id)
                    .bind(serde_json::to_string(&signed)?)
                    .execute(&pool)
                    .await?;
                if let Some((old, new)) = &ans.new_id {
                    rewrite_references(ws, &pool, &rec, old, new).await?;
                }
            }
            HELD => {
                sqlx::query("UPDATE change_records SET state = 'waiting', reason = ?2, attempted_at = ?3 WHERE id = ?1")
                    .bind(&rec.id)
                    .bind(format!("held on {primary} for the agent and the operator"))
                    .bind(chrono::Utc::now().timestamp_millis())
                    .execute(&pool)
                    .await?;
            }
            _ => {
                sqlx::query("UPDATE change_records SET reason = ?2, attempted_at = ?3 WHERE id = ?1")
                    .bind(&rec.id)
                    .bind(ans.reason.unwrap_or_else(|| "refused".into()))
                    .bind(chrono::Utc::now().timestamp_millis())
                    .execute(&pool)
                    .await?;
            }
        }
    }
    pool.close().await;
    let left = counts(ws).await;
    if left.open == 0 && left.waiting == 0 {
        finish(ws, local).await?;
        return Ok(Stepped::Ended);
    }
    Ok(Stepped::Sent { sent, left })
}

/// D-S10.1 on the returning node: the primary inserted `rec`'s row with a
/// new id; open records of the same database that refer to the old id (by
/// the file's foreign keys) now refer to the new one, and the mapping is
/// recorded.
async fn rewrite_references(ws: &Path, pool: &sqlx::SqlitePool, rec: &ChangeRecord, old: &str, new: &str) -> Result<()> {
    sqlx::query("INSERT OR REPLACE INTO id_map (db, tbl, old_id, new_id, at_wall) VALUES (?1, ?2, ?3, ?4, ?5)")
        .bind(&rec.db)
        .bind(&rec.table)
        .bind(old)
        .bind(new)
        .bind(chrono::Utc::now().timestamp_millis())
        .execute(pool)
        .await?;
    let file = crate::db::open_read_only(&ws.join("memory").join(&rec.db)).await?;
    let mut conn = file.acquire().await?;
    let mut refs: Vec<(String, String)> = Vec::new();
    for t in compare::tables(&mut conn).await? {
        let fks: Vec<(String, String)> = sqlx::query_as(&format!("SELECT \"table\", \"from\" FROM pragma_foreign_key_list('{t}')")).fetch_all(&mut *conn).await.unwrap_or_default();
        for (parent, from) in fks {
            if parent == rec.table {
                refs.push((t.clone(), from));
            }
        }
    }
    drop(conn);
    file.close().await;
    let rows: Vec<(String, String)> = sqlx::query_as("SELECT id, record FROM change_records WHERE db = ?1 AND state IN ('open', 'waiting')").bind(&rec.db).fetch_all(pool).await?;
    for (id, text) in rows {
        let mut r: ChangeRecord = serde_json::from_str(&text)?;
        let mut changed = false;
        for (t, col) in &refs {
            if &r.table != t {
                continue;
            }
            for m in [r.after.as_mut(), Some(&mut r.key)].into_iter().flatten() {
                if let Some(v) = m.get_mut(col) {
                    if value_text(v) == old {
                        *v = new.parse::<i64>().map(Value::from).unwrap_or_else(|_| Value::from(new));
                        changed = true;
                    }
                }
            }
        }
        if changed {
            sqlx::query("UPDATE change_records SET record = ?2 WHERE id = ?1").bind(&id).bind(serde_json::to_string(&r)?).execute(pool).await?;
        }
    }
    Ok(())
}

fn value_text(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        other => other.to_string(),
    }
}

/// The end of the return, under the role lock: the old files moved aside,
/// the returning state and the marks cleared, the moved databases listed as
/// waiting for their next clone.
async fn finish(ws: &Path, local: &Local) -> Result<()> {
    let stamp = chrono::Utc::now().format("%Y%m%dT%H%M%SZ").to_string();
    let dir = ws.join(RETURNED_DIR).join(&stamp);
    std::fs::create_dir_all(&dir)?;
    // The records, for the history.
    let pool = super::store::open(ws).await?;
    let all: Vec<(String, String, Option<String>, Option<String>)> =
        sqlx::query_as("SELECT record, state, reason, answer FROM change_records ORDER BY at_wall").fetch_all(&pool).await?;
    std::fs::write(dir.join("records.json"), serde_json::to_vec_pretty(&all)?)?;
    let _lock = super::state::role_lock(ws)?;
    let mut moved = Vec::new();
    for db in super::shared::shared_names() {
        let file = ws.join("memory").join(db);
        if !file.exists() {
            continue;
        }
        for suffix in ["", "-wal", "-shm", "-journal"] {
            let p = PathBuf::from(format!("{}{suffix}", file.display()));
            if p.exists() {
                std::fs::rename(&p, dir.join(format!("{db}{suffix}")))?;
            }
        }
        moved.push(db.to_string());
    }
    super::role::write_private(&ws.join(AWAITING_FILE), &serde_json::to_vec(&moved)?)?;
    sqlx::query("DELETE FROM change_records").execute(&pool).await?;
    sqlx::query("DELETE FROM return_dbs").execute(&pool).await?;
    pool.close().await;
    let _ = std::fs::remove_dir_all(ws.join(COMPARE_DIR));
    let _ = std::fs::remove_dir_all(ws.join(RETURN_BASE_DIR));
    let _ = std::fs::remove_dir_all(ws.join(NEED_COPY_DIR));
    super::state::end_return_locked(ws, local)?;
    prune_returned(ws, local);
    Ok(())
}

fn prune_returned(ws: &Path, local: &Local) {
    let keep = local.cfg.timing().map(|t| t.keep_returned).unwrap_or(Duration::from_secs(7 * 86_400));
    if let Ok(rd) = std::fs::read_dir(ws.join(RETURNED_DIR)) {
        for e in rd.flatten() {
            let old = e.metadata().and_then(|m| m.modified()).ok().and_then(|t| t.elapsed().ok()).is_some_and(|age| age > keep);
            if old {
                let _ = std::fs::remove_dir_all(e.path());
            }
        }
    }
}

// ── the primary's side of the route ─────────────────────────────────────

/// What applying a record did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Applied {
    Applied,
    /// The primary already has the row (or applied this record before).
    Already,
    /// D-S10.1: inserted with a new id.
    NewId { old: String, new: String },
}

/// The owning module's write function for the records of one database.
#[async_trait::async_trait]
pub trait Applier: Send + Sync {
    fn db(&self) -> &'static str;
    /// Apply `rec` under `rule` in one transaction; `Err` is the owning
    /// module's refusal (the record stays open with it).
    async fn apply(&self, ws: &Path, rec: &ChangeRecord, rule: Rule) -> std::result::Result<Applied, String>;
}

type Registry = std::sync::Mutex<Vec<std::sync::Arc<dyn Applier>>>;

fn registry() -> &'static Registry {
    static R: std::sync::OnceLock<Registry> = std::sync::OnceLock::new();
    R.get_or_init(|| std::sync::Mutex::new(Vec::new()))
}

/// Register the applier of a database owned outside this crate (the
/// reminders and news crates register theirs at the binary's start).
pub fn register(a: std::sync::Arc<dyn Applier>) {
    let mut r = registry().lock().unwrap_or_else(|e| e.into_inner());
    r.retain(|x| x.db() != a.db());
    r.push(a);
}

/// Package S11: a decision of the agent or the operator (or its inverse)
/// applied exactly through the owning module's write function.
pub async fn apply_record_exact(ws: &Path, rec: &ChangeRecord) -> std::result::Result<Applied, String> {
    apply_record(ws, rec, Rule::Exact).await
}

async fn apply_record(ws: &Path, rec: &ChangeRecord, rule: Rule) -> std::result::Result<Applied, String> {
    if rec.table == super::forward::REQUEST_TABLE {
        return super::forward::apply_request_row(ws, rec, rule).await;
    }
    let registered = registry().lock().unwrap_or_else(|e| e.into_inner()).iter().find(|a| a.db() == rec.db).cloned();
    if let Some(a) = registered {
        return a.apply(ws, rec, rule).await;
    }
    match rec.db.as_str() {
        "tasks.db" => crate::tasks::apply_change(ws, rec, rule).await,
        "whatsapp.db" => crate::whatsapp_queue::apply_change(ws, rec, rule).await,
        "agent_messages.db" => crate::agent_msg::apply_change(ws, rec, rule).await,
        "work.db" => crate::work::store::apply_change(ws, rec, rule).await,
        "models.db" => crate::models::check::apply_change(ws, rec, rule).await,
        "skill_learner.db" => crate::skill_learner::uses::apply_change(ws, rec, rule).await,
        "jobs.db" | "documents.db" => crate::whatsapp_queue::apply_package_change(ws, rec, rule).await,
        "intake.db" => crate::intake::store::apply_change(ws, rec, rule).await,
        other => Err(format!("no write function applies records of {other}")),
    }
}

/// The primary's answer to one record, or the route's refusal (status and
/// text). Accepted only while this node holds a permit, from a node of the
/// decider's list, for a table whose rule sends and a database this node's
/// owning modules apply.
pub async fn serve(ws: &Path, from: &str, rec: ChangeRecord) -> std::result::Result<swarm_proto::wire::Signed, (u16, String)> {
    let local = Local::load(ws).map_err(|e| (403, format!("the [swarm] settings cannot be read: {e:#}")))?;
    if !local.cfg.enabled {
        return Err((403, "swarm-off: [swarm] enabled = false on this node".into()));
    }
    let stored = super::role::load(ws).ok().flatten().ok_or((409, "this node has no stored answer".to_string()))?;
    let a = super::role::verified(&local, &stored).map_err(|e| (409, e.why))?;
    if !a.nodes.iter().any(|n| n.name == from) {
        return Err((403, format!("{from} is not a node of the decider's list")));
    }
    let max = local.cfg.timing().map(|t| t.act_max).unwrap_or(Duration::from_secs(40));
    if let Err(r) = super::gate::permit_with(ws, &local, &swarm_proto::clock::SystemClock, &super::gate::Action { kind: super::gate::ActionKind::ForwardedCommand, max }) {
        return Err((409, format!("not-primary: this node has no permit: {}", r.text())));
    }
    if !super::forward::valid_id(&rec.id) || super::shared::shared_name(&rec.db).is_none() {
        return Err((403, "not a change record of a shared database".into()));
    }
    let Some(table_rule) = rules::rule_of(&rec.db, &rec.table).map(|r| r.rule).filter(|r| r.sends()) else {
        return Err((403, format!("{}:{} takes no records (its rule does not send)", rec.db, rec.table)));
    };
    let rule = table_rule.for_op(rec.op);
    let (outcome, reason, new_id) = if rec.for_agent || rule == Rule::Agent {
        // Package S11: held until the agent or the operator decided it and
        // the decision was applied.
        match super::agent::hold(ws, from, &rec).await {
            Ok(super::agent::Held::Waiting) => (HELD, None, None),
            Ok(super::agent::Held::Applied { new_id }) => ("applied", None, new_id),
            Ok(super::agent::Held::KeptPrimary) => ("already", None, None),
            Err(e) => return Err((500, format!("the record could not be held: {e:#}"))),
        }
    } else if super::forward::recorded(ws, &rec.id).await.is_some() {
        ("already", None, None)
    } else {
        match apply_record(ws, &rec, rule).await {
            Ok(Applied::Applied) => ("applied", None, None),
            Ok(Applied::Already) => ("already", None, None),
            Ok(Applied::NewId { old, new }) => ("applied", None, Some((old, new))),
            Err(why) => ("refused", Some(why), None),
        }
    };
    let key = swarm_proto::keys::SigningKey::load(&crate::config::expand_home(&local.cfg.key_file)).map_err(|e| (500, format!("the reporter key: {e}")))?;
    let ans = swarm_proto::wire::ChangeAnswer {
        node: local.node.clone(),
        to: from.to_string(),
        instance_kind: local.instance,
        record: rec.id.clone(),
        outcome: outcome.to_string(),
        reason,
        new_id,
    };
    Ok(swarm_proto::wire::seal(&key, &ans))
}

// ── the generic apply, called by the owning modules ─────────────────────

/// Apply `rec` under `rule` to the table in `pool`'s database in one
/// `BEGIN IMMEDIATE` transaction, with the record's id written in the same
/// transaction (`forward::record_writes`). `validate` is the owning
/// module's check of the row's values (as it checks any caller's values).
/// [`Order::Reminder`] is not handled here (the reminders store does it).
pub async fn apply_with(
    pool: &sqlx::SqlitePool,
    rec: &ChangeRecord,
    rule: Rule,
    validate: &(dyn Fn(&Map<String, Value>) -> std::result::Result<(), String> + Send + Sync),
) -> std::result::Result<Applied, String> {
    let err = |e: sqlx::Error| format!("{e}");
    if !rec.table.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') {
        return Err("not a table name".into());
    }
    // Package S11: a record's own rule; "kept by the primary key" is
    // "both kept".
    let rule = match rule.for_op(rec.op) {
        Rule::KeptBy(cols) if cols.is_empty() => Rule::BothKept,
        Rule::Agent => return Err("a record for the agent is applied only as a decision".into()),
        r => r,
    };
    let mut conn = pool.acquire().await.map_err(err)?;
    super::forward::record_writes(&mut conn, &rec.id, "swarm-change").await.map_err(err)?;
    let cols: Vec<(String, String, i64)> = sqlx::query_as(&format!("SELECT name, type, pk FROM pragma_table_info('{}')", rec.table))
        .fetch_all(&mut *conn)
        .await
        .map_err(err)?;
    if cols.is_empty() {
        return Err(format!("{} has no table {}", rec.db, rec.table));
    }
    let names: Vec<&str> = cols.iter().map(|(n, _, _)| n.as_str()).collect();
    let pk: Vec<&(String, String, i64)> = cols.iter().filter(|(_, _, p)| *p > 0).collect();
    let int_pk = pk.len() == 1 && pk[0].1.to_uppercase().contains("INT");
    if let Some(after) = &rec.after {
        validate(after)?;
    }
    sqlx::query("BEGIN IMMEDIATE").execute(&mut *conn).await.map_err(err)?;
    let r: std::result::Result<Applied, String> = async {
        // The existing row, by the record's key (or by every column when the
        // key is the rowid, which differs between nodes).
        let by: Map<String, Value> = if rec.key.contains_key("rowid") { rec.after.clone().or(rec.before.clone()).unwrap_or_default() } else { rec.key.clone() };
        let by: Vec<(String, Value)> = by.into_iter().filter(|(k, _)| names.contains(&k.as_str())).collect();
        let existing = select_row(&mut conn, &rec.table, &by).await.map_err(err)?;
        let after = rec.after.clone().unwrap_or_default();
        // Package S11: the natural key, and the exact application of a
        // decision.
        if let Rule::KeptBy(cols) = rule {
            if rec.op != Op::Insert {
                return Ok(Applied::Already);
            }
            let natural: Vec<(String, Value)> = cols.iter().map(|c| (c.to_string(), after.get(*c).cloned().unwrap_or(Value::Null))).collect();
            if select_row(&mut conn, &rec.table, &natural).await.map_err(err)?.is_some() {
                return Ok(Applied::Already);
            }
            return match existing {
                None => {
                    insert_row(&mut conn, &rec.table, &after, &names, None).await.map_err(err)?;
                    Ok(Applied::Applied)
                }
                Some(_) if int_pk => {
                    let skip = pk[0].0.clone();
                    let new = insert_row(&mut conn, &rec.table, &after, &names, Some(&skip)).await.map_err(err)?;
                    Ok(Applied::NewId { old: after.get(&skip).map(value_text).unwrap_or_default(), new: new.to_string() })
                }
                Some(_) => Ok(Applied::Already),
            };
        }
        if let Rule::LaterState(Order::Settled { column, open }) = rule {
            let is_open = |m: &Map<String, Value>| m.get(column).and_then(|v| v.as_str()).is_some_and(|v| open.contains(&v));
            return match (rec.op, existing) {
                (Op::Delete, _) => Ok(Applied::Already),
                (_, None) => {
                    insert_row(&mut conn, &rec.table, &after, &names, None).await.map_err(err)?;
                    Ok(Applied::Applied)
                }
                (_, Some(row)) if is_open(&row) && !is_open(&after) => {
                    update_row(&mut conn, &rec.table, &after, &names, &by).await.map_err(err)?;
                    Ok(Applied::Applied)
                }
                (_, Some(_)) => Ok(Applied::Already),
            };
        }
        if rule == Rule::Exact {
            return match (rec.op, existing) {
                (Op::Insert, None) => {
                    insert_row(&mut conn, &rec.table, &after, &names, None).await.map_err(err)?;
                    Ok(Applied::Applied)
                }
                (Op::Insert, Some(_)) => Err("the row's key is taken on this node".into()),
                (Op::Update, Some(_)) => {
                    update_row(&mut conn, &rec.table, &after, &names, &by).await.map_err(err)?;
                    Ok(Applied::Applied)
                }
                (Op::Delete, Some(_)) => {
                    let (w, vals) = where_clause(&by);
                    let sql = format!("DELETE FROM \"{}\" WHERE {w}", rec.table);
                    let mut q = sqlx::query(&sql);
                    for v in &vals {
                        q = compare::bind_value(q, v);
                    }
                    q.execute(&mut *conn).await.map_err(err)?;
                    Ok(Applied::Applied)
                }
                (_, None) => Err("this node has no row with the key".into()),
            };
        }
        match (rule, rec.op, existing) {
            (Rule::BothKept, Op::Insert, None) | (Rule::LaterState(_), Op::Insert | Op::Update, None) | (Rule::ReturningWins, Op::Insert | Op::Update, None) => {
                insert_row(&mut conn, &rec.table, rec.after.as_ref().unwrap_or(&Map::new()), &names, None).await.map_err(err)?;
                Ok(Applied::Applied)
            }
            // D-S10.1: an insert record is a row the base did not have; a
            // row of the primary under the same integer id with other
            // content is another row (both nodes took the next id): the
            // record's row is added under a new id.
            (Rule::LaterState(Order::Status { .. }) | Rule::ReturningWins, Op::Insert, Some(row)) if int_pk && !same(&row, rec.after.as_ref().unwrap_or(&Map::new())) => {
                let after = rec.after.clone().unwrap_or_default();
                let skip = pk[0].0.clone();
                let new = insert_row(&mut conn, &rec.table, &after, &names, Some(&skip)).await.map_err(err)?;
                let old = after.get(&skip).map(value_text).unwrap_or_default();
                Ok(Applied::NewId { old, new: new.to_string() })
            }
            (Rule::BothKept, Op::Insert, Some(row)) => {
                let after = rec.after.clone().unwrap_or_default();
                if same(&row, &after) {
                    Ok(Applied::Already)
                } else if int_pk {
                    let skip = pk[0].0.clone();
                    let new = insert_row(&mut conn, &rec.table, &after, &names, Some(&skip)).await.map_err(err)?;
                    let old = after.get(&skip).map(value_text).unwrap_or_default();
                    Ok(Applied::NewId { old, new: new.to_string() })
                } else {
                    // The same key on both nodes names the same thing (a
                    // message id, a source and id): both are kept as one.
                    Ok(Applied::Already)
                }
            }
            (Rule::LaterState(Order::Status { column, states }), Op::Insert | Op::Update, Some(row)) => {
                let rank = |m: &Map<String, Value>| m.get(column).and_then(|v| v.as_str()).and_then(|s| states.iter().position(|x| *x == s)).map(|p| p as i64).unwrap_or(-1);
                let after = rec.after.clone().unwrap_or_default();
                if rank(&after) > rank(&row) {
                    update_row(&mut conn, &rec.table, &after, &names, &by).await.map_err(err)?;
                    Ok(Applied::Applied)
                } else {
                    Ok(Applied::Already)
                }
            }
            (Rule::ReturningWins, Op::Insert | Op::Update, Some(_)) => {
                update_row(&mut conn, &rec.table, rec.after.as_ref().unwrap_or(&Map::new()), &names, &by).await.map_err(err)?;
                Ok(Applied::Applied)
            }
            (Rule::ReturningWins, Op::Delete, Some(_)) => {
                let (w, vals) = where_clause(&by);
                let sql = format!("DELETE FROM \"{}\" WHERE {w}", rec.table);
                let mut q = sqlx::query(&sql);
                for v in &vals {
                    q = compare::bind_value(q, v);
                }
                q.execute(&mut *conn).await.map_err(err)?;
                Ok(Applied::Applied)
            }
            (Rule::LaterState(Order::Reminder), _, _) => Err("the reminders store applies reminder records".into()),
            _ => Ok(Applied::Already),
        }
    }
    .await;
    match &r {
        Ok(_) => {
            sqlx::query("COMMIT").execute(&mut *conn).await.map_err(err)?;
        }
        Err(_) => {
            let _ = sqlx::query("ROLLBACK").execute(&mut *conn).await;
        }
    }
    r
}

fn same(row: &Map<String, Value>, after: &Map<String, Value>) -> bool {
    after.iter().all(|(k, v)| row.get(k).is_none_or(|r| r == v))
}

fn where_clause(by: &[(String, Value)]) -> (String, Vec<Value>) {
    let w = by.iter().enumerate().map(|(i, (k, _))| format!("\"{k}\" IS ?{}", i + 1)).collect::<Vec<_>>().join(" AND ");
    (if w.is_empty() { "0".into() } else { w }, by.iter().map(|(_, v)| v.clone()).collect())
}

/// The row of `table` matching `by`, as JSON.
pub async fn select_row(conn: &mut sqlx::SqliteConnection, table: &str, by: &[(String, Value)]) -> sqlx::Result<Option<Map<String, Value>>> {
    let (w, vals) = where_clause(by);
    let sql = format!("SELECT * FROM \"{table}\" WHERE {w} LIMIT 1");
    let mut q = sqlx::query(&sql);
    for v in &vals {
        q = compare::bind_value(q, v);
    }
    let Some(row) = q.fetch_optional(&mut *conn).await? else { return Ok(None) };
    let mut m = Map::new();
    for (i, c) in sqlx::Row::columns(&row).iter().enumerate() {
        use sqlx::Column;
        m.insert(c.name().to_string(), row_cell(&row, i));
    }
    Ok(Some(m))
}

fn row_cell(row: &sqlx::sqlite::SqliteRow, i: usize) -> Value {
    use sqlx::{TypeInfo, ValueRef};
    let Ok(raw) = row.try_get_raw(i) else { return Value::Null };
    if raw.is_null() {
        return Value::Null;
    }
    match raw.type_info().name() {
        "INTEGER" => row.try_get::<i64, _>(i).map(Value::from).unwrap_or(Value::Null),
        "REAL" => row.try_get::<f64, _>(i).ok().and_then(serde_json::Number::from_f64).map(Value::Number).unwrap_or(Value::Null),
        "BLOB" => serde_json::json!({ "$blob": row.try_get::<Vec<u8>, _>(i).unwrap_or_default().iter().map(|x| format!("{x:02x}")).collect::<String>() }),
        _ => row.try_get::<String, _>(i).map(Value::from).unwrap_or(Value::Null),
    }
}

/// Insert `row`'s columns that the table has (without `skip`); the new rowid.
pub async fn insert_row(conn: &mut sqlx::SqliteConnection, table: &str, row: &Map<String, Value>, names: &[&str], skip: Option<&str>) -> sqlx::Result<i64> {
    let cols: Vec<(&String, &Value)> = row.iter().filter(|(k, _)| names.contains(&k.as_str()) && Some(k.as_str()) != skip).collect();
    let list = cols.iter().map(|(k, _)| format!("\"{k}\"")).collect::<Vec<_>>().join(", ");
    let marks = (1..=cols.len()).map(|i| format!("?{i}")).collect::<Vec<_>>().join(", ");
    let sql = format!("INSERT INTO \"{table}\" ({list}) VALUES ({marks})");
    let mut q = sqlx::query(&sql);
    for (_, v) in &cols {
        q = compare::bind_value(q, v);
    }
    Ok(q.execute(&mut *conn).await?.last_insert_rowid())
}

/// Update the row matching `by` to `row`'s columns (the key columns kept).
pub async fn update_row(conn: &mut sqlx::SqliteConnection, table: &str, row: &Map<String, Value>, names: &[&str], by: &[(String, Value)]) -> sqlx::Result<()> {
    let cols: Vec<(&String, &Value)> = row.iter().filter(|(k, _)| names.contains(&k.as_str()) && !by.iter().any(|(b, _)| b == *k)).collect();
    if cols.is_empty() {
        return Ok(());
    }
    let set = cols.iter().enumerate().map(|(i, (k, _))| format!("\"{k}\" = ?{}", i + 1)).collect::<Vec<_>>().join(", ");
    let w = by.iter().enumerate().map(|(i, (k, _))| format!("\"{k}\" IS ?{}", cols.len() + i + 1)).collect::<Vec<_>>().join(" AND ");
    let sql = format!("UPDATE \"{table}\" SET {set} WHERE {w}");
    let mut q = sqlx::query(&sql);
    for (_, v) in &cols {
        q = compare::bind_value(q, v);
    }
    for (_, v) in by {
        q = compare::bind_value(q, v);
    }
    q.execute(&mut *conn).await?;
    Ok(())
}

/// A status value check for owning modules: the column's value, when
/// present, is one of `states`.
pub fn check_state(row: &Map<String, Value>, column: &str, states: &[&str]) -> std::result::Result<(), String> {
    match row.get(column) {
        None | Some(Value::Null) => Ok(()),
        Some(Value::String(s)) if states.contains(&s.as_str()) => Ok(()),
        Some(v) => Err(format!("{column} = {v} is not one of {states:?}")),
    }
}
