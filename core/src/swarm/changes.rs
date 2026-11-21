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
/// The content hashes of the files this node took over with (fix round of
/// S10, H4), written at each promotion.
pub const TAKE_OVER_FILE: &str = "memory/swarm/take-over.json";
/// The route of the take-over hashes.
pub const TAKE_OVER_ROUTE: &str = "/v1/swarm/take-over";

/// The journal of the last step of a return (fix round of S10, M4).
pub const END_JOURNAL: &str = "memory/swarm/return-end.json";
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
    /// Fix round of S10, H5: where the row came from when it reached the
    /// sender through another node's record (that node and its key there,
    /// from the sender's row origins); `None`: the sender's own row. The
    /// primary sets it to the sender for a record that has none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub origin: Option<Origin>,
    /// Fix round of S10, H1 and H6: the record's references
    /// (`rules::REFS`), each as the identity of the row it names, resolved
    /// on the primary; the raw numbers in `after` are never trusted.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub refs: Vec<RefVal>,
    /// The applying node's name (set by the primary; never on the wire).
    #[serde(skip)]
    pub here: Option<String>,
}

/// A row's origin: the node that wrote it first and its key there. `node`
/// is the node's identity, `<name>@<generation>` (`identity`): a key is
/// valid only while that node serves the same files.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Origin {
    pub node: String,
    pub key: Map<String, Value>,
}

/// One reference of a record: the column and the identities of the rows it
/// names (one, or several for a list).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RefVal {
    pub column: String,
    pub target_db: String,
    pub target_table: String,
    pub idents: Vec<Ident>,
}

/// The identity of a named row.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case", deny_unknown_fields)]
pub enum Ident {
    /// A row both nodes had at the base: the same key on both.
    Base { key: Value },
    /// A row first written by `node`, with this key there.
    Node { node: String, key: Value },
}

impl ChangeRecord {
    fn from_diff(db: &str, d: &compare::Diff) -> ChangeRecord {
        let text = serde_json::to_string(&(db, &d.table, d.op, &d.key, &d.after)).unwrap_or_default();
        let id: String = Sha256::digest(text.as_bytes()).iter().take(16).map(|b| format!("{b:02x}")).collect();
        ChangeRecord {
            id,
            db: db.to_string(),
            table: d.table.clone(),
            op: d.op,
            key: d.key.clone(),
            before: d.before.clone(),
            after: d.after.clone(),
            for_agent: false,
            origin: None,
            refs: Vec::new(),
            here: None,
        }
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

/// The base of `db` for the return in progress (fix round of S10, H4): the
/// file frozen at the first comparison, else the file of this node whose
/// content hash equals the hash of the file the current primary took over
/// with (`take_over`): a kept file, an unconfirmed candidate (kept until a
/// later confirmation) or the promotion copy. No equal hash: no certain base
/// (the primary's copy, every difference for the agent or the operator).
/// The frozen copy is written to a temporary name and renamed (L1).
pub fn base_by_hash(ws: &Path, db: &str, take_over: Option<&str>) -> Result<Base> {
    let frozen = ws.join(RETURN_BASE_DIR).join(db);
    if frozen.exists() {
        return Ok(Base::Kept(frozen));
    }
    if let Some(h) = take_over {
        let mut files: Vec<PathBuf> = vec![ws.join(super::clone::BASE_DIR).join(db)];
        if let Ok(rd) = std::fs::read_dir(ws.join(super::clone::SENT_DIR)) {
            for peer in rd.flatten() {
                files.push(peer.path().join(db));
                files.push(peer.path().join(super::clone::CANDIDATE_DIR).join(db));
                files.push(peer.path().join(super::clone::UNCONFIRMED_DIR).join(db));
            }
        }
        for f in files.into_iter().filter(|f| f.is_file()) {
            if super::receive::content_sha256(&f).ok().as_deref() == Some(h) {
                std::fs::create_dir_all(ws.join(RETURN_BASE_DIR))?;
                let tmp = ws.join(RETURN_BASE_DIR).join(format!(".{db}.tmp"));
                std::fs::copy(&f, &tmp).with_context(|| format!("copying the base of {db}"))?;
                std::fs::rename(&tmp, &frozen)?;
                return Ok(Base::Kept(frozen));
            }
        }
    }
    let copy = ws.join(COMPARE_DIR).join(db);
    Ok(if copy.exists() { Base::PrimaryCopy(copy) } else { Base::None })
}

/// The identities a record carries (fix round of S10, H1, H5, H6), read
/// from this node's files: the row origins in the current file and the rows
/// of the frozen base.
struct Idents<'a> {
    ws: &'a Path,
    me: &'a str,
    conns: std::collections::HashMap<PathBuf, Option<sqlx::SqliteConnection>>,
}

impl Idents<'_> {
    async fn conn(&mut self, path: PathBuf) -> Option<&mut sqlx::SqliteConnection> {
        if !self.conns.contains_key(&path) {
            let c = if path.exists() { compare::open_ro(&path).await.ok() } else { None };
            self.conns.insert(path.clone(), c);
        }
        self.conns.get_mut(&path).and_then(|c| c.as_mut())
    }

    async fn pk(&mut self, db: &str, table: &str) -> Option<String> {
        let c = self.conn(self.ws.join("memory").join(db)).await?;
        let pk: Vec<String> = sqlx::query_scalar(&format!("SELECT name FROM pragma_table_info('{table}') WHERE pk > 0")).fetch_all(&mut *c).await.ok()?;
        (pk.len() == 1).then(|| pk[0].clone())
    }

    /// The origin of `table`'s row `key` in `db`'s current file.
    async fn origin(&mut self, db: &str, table: &str, key: &Map<String, Value>) -> Option<Origin> {
        let c = self.conn(self.ws.join("memory").join(db)).await?;
        let r: Option<(String, String)> = sqlx::query_as(&format!("SELECT origin_node, origin_key FROM {} WHERE tbl = ?1 AND key = ?2", rules::ORIGINS_TABLE))
            .bind(table)
            .bind(serde_json::to_string(key).ok()?)
            .fetch_optional(&mut *c)
            .await
            .ok()
            .flatten();
        let (node, k) = r?;
        Some(Origin { node, key: serde_json::from_str(&k).ok()? })
    }

    async fn ident(&mut self, db: &str, table: &str, v: Value) -> Ident {
        let Some(pk) = self.pk(db, table).await else { return Ident::Node { node: self.me.into(), key: v } };
        let mut key = Map::new();
        key.insert(pk.clone(), v.clone());
        if let Some(o) = self.origin(db, table, &key).await {
            if let Some(k) = o.key.get(&pk) {
                return Ident::Node { node: o.node, key: k.clone() };
            }
        }
        // A reference to a row this node does not have either stays as
        // written (nothing to resolve).
        let sql = format!("SELECT 1 FROM \"{table}\" WHERE \"{pk}\" = ?1");
        if let Some(c) = self.conn(self.ws.join("memory").join(db)).await {
            let mut q = sqlx::query(&sql);
            q = compare::bind_value(q, &v);
            if !q.fetch_optional(&mut *c).await.ok().flatten().is_some() {
                return Ident::Base { key: v };
            }
        }
        // No certain base for `db`: a row that is the same on the primary's
        // copy (every column the two have) is the same row; any other row
        // is identified by this node (its record goes to the operator,
        // whose decision records where it went).
        let copy = self.ws.join(COMPARE_DIR).join(db);
        if !self.ws.join(RETURN_BASE_DIR).join(db).exists() && copy.exists() {
            let mine = match self.conn(self.ws.join("memory").join(db)).await {
                Some(c) => compare::row_by(c, table, &pk, &v).await,
                None => None,
            };
            let theirs = match self.conn(copy).await {
                Some(c) => compare::row_by(c, table, &pk, &v).await,
                None => None,
            };
            if let (Some(a), Some(b)) = (mine, theirs) {
                let local = rules::machine_local(db, table);
                if a.iter().filter(|(c, _)| !local.contains(&c.as_str()) && b.contains_key(*c)).all(|(c, x)| b.get(c) == Some(x)) {
                    return Ident::Base { key: v };
                }
            }
        }
        let base = self.ws.join(RETURN_BASE_DIR).join(db);
        if let Some(c) = self.conn(base).await {
            let sql = format!("SELECT 1 FROM \"{table}\" WHERE \"{pk}\" = ?1");
            let mut q = sqlx::query(&sql);
            q = compare::bind_value(q, &v);
            if q.fetch_optional(&mut *c).await.ok().flatten().is_some() {
                return Ident::Base { key: v };
            }
        }
        Ident::Node { node: self.me.into(), key: v }
    }

    /// The record's origin and references.
    async fn annotate(&mut self, rec: &mut ChangeRecord) {
        if !rec.key.contains_key("rowid") {
            rec.origin = Some(match self.origin(&rec.db, &rec.table, &rec.key).await {
                Some(o) => o,
                None => Origin { node: self.me.to_string(), key: rec.key.clone() },
            });
        }
        let Some(after) = rec.after.clone() else { return };
        for r in rules::refs_of(&rec.db, &rec.table) {
            if let Some((col, val)) = r.when {
                if after.get(col).and_then(|v| v.as_str()) != Some(val) {
                    continue;
                }
            }
            let Some(raw) = after.get(r.column).filter(|v| !v.is_null()) else { continue };
            let ids: Vec<Value> = match r.form {
                rules::RefForm::Id => vec![raw.clone()],
                rules::RefForm::IdList => raw.as_str().and_then(|t| serde_json::from_str::<Vec<Value>>(t).ok()).or_else(|| raw.as_array().cloned()).unwrap_or_default(),
                rules::RefForm::Prefixed(p) => match raw.as_str().and_then(|t| t.strip_prefix(p)) {
                    Some(rest) => vec![rest.parse::<i64>().map(Value::from).unwrap_or_else(|_| Value::from(rest))],
                    None => continue,
                },
                rules::RefForm::NumericText => match raw.as_str().and_then(|t| t.parse::<i64>().ok()).or_else(|| raw.as_i64()) {
                    Some(n) => vec![Value::from(n)],
                    None => continue,
                },
            };
            let mut idents = Vec::new();
            for v in ids {
                idents.push(self.ident(r.target_db, r.target_table, v).await);
            }
            rec.refs.push(RefVal { column: r.column.into(), target_db: r.target_db.into(), target_table: r.target_table.into(), idents });
        }
    }
}

/// Compare every shared database with its base and store the records:
/// once per return (fix round of S10, M3): the node does not write its
/// shared databases while it is returning, and a node that is named while
/// returning ends its return (H3). `take_over`: the hashes of the files the
/// current primary took over with (H4). `me`: this node's name.
pub async fn compute(ws: &Path, me: &str, take_over: &std::collections::BTreeMap<String, String>) -> Result<()> {
    let me_id = identity(ws, me);
    let me = me_id.as_str();
    let pool = super::store::open(ws).await?;
    // Every database's base first (frozen when certain): a reference names
    // rows of another database, identified against that database's base.
    // A database with no base waits for the primary's copy, and the others
    // wait with it (their references are identified against it).
    let mut missing = Vec::new();
    for db in super::shared::shared_names() {
        if ws.join("memory").join(db).exists() && computed(&pool, db).await.is_none_or(|(k, _)| k == "none") && base_by_hash(ws, db, take_over.get(db).map(String::as_str))? == Base::None {
            missing.push(db);
        }
    }
    if !missing.is_empty() {
        std::fs::create_dir_all(ws.join(NEED_COPY_DIR))?;
        for db in missing {
            std::fs::write(ws.join(NEED_COPY_DIR).join(db), b"")?;
        }
        pool.close().await;
        return Ok(());
    }
    for db in super::shared::shared_names() {
        let current = ws.join("memory").join(db);
        if !current.exists() {
            continue;
        }
        let stored = computed(&pool, db).await;
        if stored.as_ref().is_some_and(|(k, _)| k != "none") {
            continue;
        }
        let base = base_by_hash(ws, db, take_over.get(db).map(String::as_str))?;
        let kind = match &base {
            Base::Kept(_) | Base::Promotion(_) => "hash",
            Base::PrimaryCopy(_) => "primary-copy",
            Base::None => "none",
        };
        if stored.as_ref().is_some_and(|(k, _)| k == "none") && kind == "none" {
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
        let mut idents = Idents { ws, me, conns: Default::default() };
        for d in &diffs {
            let mut rec = ChangeRecord::from_diff(db, d);
            let table_rule = rules::rule_of(db, &d.table).map(|r| r.rule).unwrap_or(Rule::Agent);
            // Package S11: with no certain base every difference is two
            // versions of one row, for the agent; a table whose rule sends
            // nothing (the schema ledger, counters) sends nothing in either
            // case (found by the fix round's property test); the request
            // table needs no base either (a request id names one request on
            // every node).
            let rule = if certain || !table_rule.sends() || d.table == super::forward::REQUEST_TABLE { table_rule.for_op(d.op) } else { Rule::Agent };
            rec.for_agent = rule == Rule::Agent;
            let (state, reason) = match rule {
                Rule::PrimaryWins => (CLOSED, Some("primary wins: not sent".to_string())),
                Rule::BothKept | Rule::KeptBy(_) if d.op != Op::Insert => (CLOSED, Some("kept from both: an update or delete is not sent".to_string())),
                _ => (OPEN, None),
            };
            if state == OPEN {
                idents.annotate(&mut rec).await;
            }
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
            .bind(rules::depth(db, &d.table))
            .execute(&pool)
            .await?;
        }
        for (_, c) in idents.conns.drain() {
            if let Some(c) = c {
                use sqlx::Connection;
                c.close().await.ok();
            }
        }
        sqlx::query(
            "INSERT INTO return_dbs (db, base, fingerprint) VALUES (?1, ?2, ?3)
             ON CONFLICT(db) DO UPDATE SET base = excluded.base, fingerprint = excluded.fingerprint",
        )
        .bind(db)
        .bind(kind)
        .bind(fingerprint(&current))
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
    if let Ok(pool) = crate::db::open_read_only(&ws.join(super::store::DB_PATH)).await {
        let n: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM change_records WHERE tbl = 'outbound_queue' AND json_extract(record, '$.after.status') = 'in_flight'")
            .fetch_one(&pool)
            .await
            .unwrap_or(0);
        c.unknown_sends = n.max(0) as u64;
        pool.close().await;
    }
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
    /// Fix round of S10, H4: the content hashes of the files `primary` took
    /// over with, signed by it (`wire::TakeOver`).
    async fn take_over(&self, primary: &str) -> Result<swarm_proto::wire::Signed>;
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
    async fn take_over(&self, primary: &str) -> Result<swarm_proto::wire::Signed> {
        let c = self.clients.iter().find(|c| c.node() == primary).with_context(|| format!("{primary} is not in [nodes] peers"))?;
        c.swarm_take_over().await
    }
}

/// What one step did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Stepped {
    /// Not returning.
    Idle,
    /// No other node is named: nothing is sent.
    Holding,
    /// Fix round of S10, H3: this node was named while returning; its open
    /// records were closed as superseded and its return ended (its database
    /// is the copy that serves now).
    Superseded { closed: u64 },
    /// Records sent this step and how many are left.
    Sent { sent: u64, left: swarm_proto::wire::ReconcileCounts },
    /// Every record closed: the return ended.
    Ended,
}

/// One step of the return: compare, send at most `max` records at the
/// configured rate, end the return when nothing is left.
pub async fn step(ws: &Path, local: &Local, sender: &dyn Sender, max: usize) -> Result<Stepped> {
    let Ok(Some(returning)) = super::state::returning(ws) else {
        // The journal of a last step that ended after its locked step.
        let _ = std::fs::remove_file(ws.join(END_JOURNAL));
        return Ok(Stepped::Idle);
    };
    let stored = super::role::load(ws).ok().flatten().context("no stored answer")?;
    let a = super::role::verified(local, &stored).map_err(|e| anyhow::anyhow!(e.why))?;
    let _ = returning;
    // M4: a last step that a crash interrupted is completed first.
    if ws.join(END_JOURNAL).exists() {
        finish(ws, local).await?;
        return Ok(Stepped::Ended);
    }
    if a.primary.as_deref() == Some(local.node.as_str()) {
        let closed = supersede(ws, local).await?;
        return Ok(Stepped::Superseded { closed });
    }
    let Some(primary) = a.primary.clone() else { return Ok(Stepped::Holding) };
    // Once per return (M3): the bases by the primary's take-over hashes (H4).
    if needs_compute(ws).await? {
        let signed = sender.take_over(&primary).await.context("the primary's take-over hashes")?;
        let key = a.nodes.iter().find(|n| n.name == primary).map(|n| n.public_key.clone()).with_context(|| format!("{primary} is not in the decider's list"))?;
        let t: swarm_proto::wire::TakeOver = swarm_proto::wire::open(&key, local.instance, &signed).map_err(|e| anyhow::anyhow!("the take-over hashes: {e}"))?;
        if t.node != primary || t.to != local.node {
            anyhow::bail!("the take-over hashes are for another node");
        }
        compute(ws, &local.node, &t.hashes).await?;
    }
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

/// Whether a shared database still has no comparison in this return.
async fn needs_compute(ws: &Path) -> Result<bool> {
    let pool = super::store::open(ws).await?;
    let done: Vec<(String, String)> = sqlx::query_as("SELECT db, base FROM return_dbs").fetch_all(&pool).await?;
    pool.close().await;
    Ok(super::shared::shared_names().any(|db| ws.join("memory").join(db).exists() && !done.iter().any(|(d, b)| d == db && b != "none")))
}

/// Fix round of S10, H3: this node is named while it is returning. A change
/// record is a statement about the past, never applied from a stale
/// snapshot: its open records are closed as superseded (its own database
/// already contains those changes and is now the copy that serves), and the
/// return ends without moving a file. The differences travel the other way
/// when the node that was primary in between returns (its base by the
/// take-over hash rule); the rows it had applied from this node's records
/// carry their origin, so they never come back here as new rows.
async fn supersede(ws: &Path, local: &Local) -> Result<u64> {
    let pool = super::store::open(ws).await?;
    let n = sqlx::query("UPDATE change_records SET state = 'closed', reason = 'superseded: this node was named and serves' WHERE state IN ('open', 'waiting')")
        .execute(&pool)
        .await?
        .rows_affected();
    sqlx::query("DELETE FROM change_records").execute(&pool).await?;
    sqlx::query("DELETE FROM return_dbs").execute(&pool).await?;
    pool.close().await;
    let _lock = super::state::role_lock(ws)?;
    let _ = std::fs::remove_dir_all(ws.join(RETURN_BASE_DIR));
    let _ = std::fs::remove_dir_all(ws.join(COMPARE_DIR));
    let _ = std::fs::remove_dir_all(ws.join(NEED_COPY_DIR));
    super::state::end_return_locked(ws, local)?;
    tracing::info!(closed = n, "swarm return: named while returning; open records superseded, the return ended");
    Ok(n)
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
    // Fix round of S10, M4: the last step is journalled. Before the first
    // rename, under the role lock, the journal names the folder and every
    // database to move, and the awaiting list gets them (merged, never
    // overwritten). A crash anywhere after it is completed by the next run
    // from the journal; "may be primary" waits for every listed database's
    // verified clone.
    #[derive(Serialize, Deserialize)]
    struct Journal {
        stamp: String,
        dbs: Vec<String>,
    }
    let _lock = super::state::role_lock(ws)?;
    let jpath = ws.join(END_JOURNAL);
    let j: Journal = match std::fs::read(&jpath).ok().and_then(|b| serde_json::from_slice(&b).ok()) {
        Some(j) => j,
        None => {
            let j = Journal {
                stamp: chrono::Utc::now().format("%Y%m%dT%H%M%SZ").to_string(),
                dbs: super::shared::shared_names().filter(|db| ws.join("memory").join(db).exists()).map(String::from).collect(),
            };
            super::role::write_private(&jpath, &serde_json::to_vec(&j)?)?;
            j
        }
    };
    let mut waiting = awaiting(ws);
    for db in &j.dbs {
        if !waiting.contains(db) {
            waiting.push(db.clone());
        }
    }
    super::role::write_private(&ws.join(AWAITING_FILE), &serde_json::to_vec(&waiting)?)?;
    // The files are replaced: this node's keys of the old files name other
    // rows from now on (once per journal).
    bump_generation(ws, &j.stamp)?;
    let dir = ws.join(RETURNED_DIR).join(&j.stamp);
    std::fs::create_dir_all(&dir)?;
    let pool = super::store::open(ws).await?;
    if !dir.join("records.json").exists() {
        let all: Vec<(String, String, Option<String>, Option<String>)> =
            sqlx::query_as("SELECT record, state, reason, answer FROM change_records ORDER BY at_wall").fetch_all(&pool).await?;
        std::fs::write(dir.join("records.json"), serde_json::to_vec_pretty(&all)?)?;
    }
    for db in &j.dbs {
        let file = ws.join("memory").join(db);
        for suffix in ["", "-wal", "-shm", "-journal"] {
            let p = PathBuf::from(format!("{}{suffix}", file.display()));
            if p.exists() {
                std::fs::rename(&p, dir.join(format!("{db}{suffix}")))?;
            }
        }
    }
    sqlx::query("DELETE FROM change_records").execute(&pool).await?;
    sqlx::query("DELETE FROM return_dbs").execute(&pool).await?;
    pool.close().await;
    let _ = std::fs::remove_dir_all(ws.join(COMPARE_DIR));
    let _ = std::fs::remove_dir_all(ws.join(RETURN_BASE_DIR));
    let _ = std::fs::remove_dir_all(ws.join(NEED_COPY_DIR));
    super::state::end_return_locked(ws, local)?;
    std::fs::remove_file(&jpath)?;
    prune_returned(ws, local);
    Ok(())
}

/// This node's file generation (machine-local, `GENERATION_FILE`): it
/// increases each time a return replaces this node's shared files, so a key
/// of a row of the old files is never read as a key of the new ones.
pub const GENERATION_FILE: &str = "memory/swarm/generation.json";

#[derive(Serialize, Deserialize, Default)]
struct Generation {
    gen: u64,
    stamp: String,
}

fn generation_of(ws: &Path) -> Generation {
    std::fs::read(ws.join(GENERATION_FILE)).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default()
}

fn bump_generation(ws: &Path, stamp: &str) -> Result<()> {
    let g = generation_of(ws);
    if g.stamp != stamp {
        if let Some(d) = ws.join(GENERATION_FILE).parent() {
            std::fs::create_dir_all(d)?;
        }
        super::role::write_private(&ws.join(GENERATION_FILE), &serde_json::to_vec(&Generation { gen: g.gen + 1, stamp: stamp.into() })?)?;
    }
    Ok(())
}

/// The identity of node `name` in a row origin: its name and the
/// generation of its files.
pub fn identity(ws: &Path, name: &str) -> String {
    format!("{name}@{}", generation_of(ws).gen)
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
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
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
    let mut rec = rec.clone();
    if rec.here.is_none() {
        rec.here = Local::load(ws).ok().map(|l| identity(ws, &l.node));
    }
    apply_record(ws, &rec, Rule::Exact).await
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

/// The primary's signed take-over hashes for node `to` (the route's answer;
/// an empty list when this node never took over: then no base is certain).
pub fn take_over_answer(ws: &Path, to: &str) -> std::result::Result<swarm_proto::wire::Signed, (u16, String)> {
    let local = Local::load(ws).map_err(|e| (403, format!("the [swarm] settings cannot be read: {e:#}")))?;
    if !local.cfg.enabled {
        return Err((403, "swarm-off: [swarm] enabled = false on this node".into()));
    }
    #[derive(Deserialize, Default)]
    struct File {
        term: u64,
        hashes: std::collections::BTreeMap<String, String>,
    }
    let f: File = std::fs::read(ws.join(TAKE_OVER_FILE)).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default();
    let key = swarm_proto::keys::SigningKey::load(&crate::config::expand_home(&local.cfg.key_file)).map_err(|e| (500, format!("the reporter key: {e}")))?;
    let t = swarm_proto::wire::TakeOver { node: local.node.clone(), to: to.to_string(), instance_kind: local.instance, term: f.term, hashes: f.hashes };
    Ok(swarm_proto::wire::seal(&key, &t))
}

/// Records accepted per sending node in the current minute (L5).
fn route_allows(from: &str, per_minute: u32) -> bool {
    static SEEN: std::sync::Mutex<Vec<(String, i64, u32)>> = std::sync::Mutex::new(Vec::new());
    let minute = chrono::Utc::now().timestamp() / 60;
    let mut seen = SEEN.lock().unwrap_or_else(|e| e.into_inner());
    match seen.iter_mut().find(|(n, _, _)| n == from) {
        Some(e) if e.1 == minute => {
            e.2 += 1;
            e.2 <= per_minute
        }
        Some(e) => {
            *e = (from.to_string(), minute, 1);
            true
        }
        None => {
            seen.push((from.to_string(), minute, 1));
            true
        }
    }
}

/// The primary's answer to one record, or the route's refusal (status and
/// text). Accepted only while this node holds a permit, from a node of the
/// decider's list, for a table whose rule sends and a database this node's
/// owning modules apply.
pub async fn serve(ws: &Path, from: &str, mut rec: ChangeRecord) -> std::result::Result<swarm_proto::wire::Signed, (u16, String)> {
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
    // Fix round of S10, L5: the route's own limit per sending node.
    if !route_allows(from, local.cfg.reconcile_rate.max(1) * 120) {
        return Err((429, "too many change records from this node in the last minute".into()));
    }
    // Fix round of S10, H5: the row's origin is the sender when the record
    // names none; the applying node's name for its own rows' identity.
    rec.here = Some(identity(ws, &local.node));
    if rec.origin.is_none() {
        rec.origin = Some(Origin { node: format!("{from}@0"), key: rec.key.clone() });
    }
    let (outcome, reason, new_id) = if rec.for_agent || rule == Rule::Agent {
        // Package S11: held until the agent or the operator decided it and
        // the decision was applied.
        match super::agent::hold(ws, from, &rec).await {
            Ok(super::agent::Held::Waiting) => (HELD, None, None),
            Ok(super::agent::Held::Applied { new_id }) => ("applied", None, new_id),
            Ok(super::agent::Held::KeptPrimary) => ("already", None, None),
            Err(e) => return Err((500, format!("the record could not be held: {e:#}"))),
        }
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
    // Fix round of S10, M2: a machine-local column is never applied here.
    let local_cols = rules::machine_local(&rec.db, &rec.table);
    let mut rec_owned = rec.clone();
    if let Some(a) = rec_owned.after.as_mut() {
        for c in local_cols {
            a.remove(*c);
        }
    }
    // Fix round of S10, H1, H5, H6: the references resolved to this node's
    // rows, and the row's identity from its origin.
    let mem_dir = pool.connect_options().get_filename().parent().map(Path::to_path_buf);
    ensure_origins(&mut conn).await.map_err(err)?;
    let identity = prepare(&mut conn, mem_dir.as_deref(), &mut rec_owned, pk.first().map(|p| p.0.as_str())).await?;
    let rec = &rec_owned;
    if let Some(after) = &rec.after {
        validate(after)?;
    }
    sqlx::query("BEGIN IMMEDIATE").execute(&mut *conn).await.map_err(err)?;
    // Fix round of S10, H2 and L6: a record applied before is answered from
    // its stored outcome (with its id mapping), read inside this
    // transaction; a new outcome is stored in it.
    if let Some(done) = stored_outcome(&mut conn, &rec.id).await.map_err(err)? {
        let _ = sqlx::query("ROLLBACK").execute(&mut *conn).await;
        return Ok(done);
    }
    let r: std::result::Result<Applied, String> = async {
        // The existing row, by the record's key (or by every column when the
        // key is the rowid, which differs between nodes).
        let by: Map<String, Value> = if rec.key.contains_key("rowid") { rec.after.clone().or(rec.before.clone()).unwrap_or_default() } else { rec.key.clone() };
        let by: Vec<(String, Value)> = by.into_iter().filter(|(k, _)| names.contains(&k.as_str())).collect();
        let existing = select_row(&mut conn, &rec.table, &by).await.map_err(err)?;
        let after = rec.after.clone().unwrap_or_default();
        // A row whose origin is this node, or one applied here before from
        // the same origin, is that row (H5): never a new row; the rule
        // decides an update. A row removed here since is not brought back.
        if identity {
            return match (rule, existing) {
                (_, None) => Ok(Applied::Already),
                (Rule::LaterState(Order::Status { column, states }), Some(row)) => {
                    if rules::rank(states, after.get(column).and_then(|v| v.as_str())) > rules::rank(states, row.get(column).and_then(|v| v.as_str())) {
                        update_row(&mut conn, &rec.table, &after, &names, &by).await.map_err(err)?;
                        Ok(Applied::Applied)
                    } else {
                        Ok(Applied::Already)
                    }
                }
                (Rule::LaterState(Order::Settled { column, open }), Some(row)) => {
                    let is_open = |m: &Map<String, Value>| m.get(column).and_then(|v| v.as_str()).is_some_and(|v| open.contains(&v));
                    if is_open(&row) && !is_open(&after) && rec.op != Op::Delete {
                        update_row(&mut conn, &rec.table, &after, &names, &by).await.map_err(err)?;
                        Ok(Applied::Applied)
                    } else {
                        Ok(Applied::Already)
                    }
                }
                (Rule::ReturningWins | Rule::Exact, Some(_)) if rec.op != Op::Delete => {
                    update_row(&mut conn, &rec.table, &after, &names, &by).await.map_err(err)?;
                    Ok(Applied::Applied)
                }
                _ => Ok(Applied::Already),
            };
        }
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
                let rank = |m: &Map<String, Value>| rules::rank(states, m.get(column).and_then(|v| v.as_str()));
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
        Ok(a) => {
            // The row's origin, beside it (H5): where a row this record added
            // or changed came from, kept as long as the database.
            if !identity {
                let local = match (a, pk.first()) {
                    (Applied::NewId { new, .. }, Some(p)) => {
                        let mut m = Map::new();
                        m.insert(p.0.clone(), new.parse::<i64>().map(Value::from).unwrap_or_else(|_| Value::from(new.clone())));
                        Some(m)
                    }
                    (Applied::Applied, _) if !rec.key.contains_key("rowid") => Some(rec.key.clone()),
                    _ => None,
                };
                if let (Some(local), Some(o)) = (local, rec.origin.as_ref()) {
                    if rec.here.as_deref() != Some(o.node.as_str()) {
                        record_origin(&mut conn, &rec.table, &local, o, &rec.id).await.map_err(err)?;
                    }
                }
            }
            store_outcome(&mut conn, &rec.id, a).await.map_err(err)?;
            sqlx::query("COMMIT").execute(&mut *conn).await.map_err(err)?;
        }
        Err(_) => {
            let _ = sqlx::query("ROLLBACK").execute(&mut *conn).await;
        }
    }
    r
}

/// The row-origins table of a shared database (fix round of S10, H5).
pub async fn ensure_origins(conn: &mut sqlx::SqliteConnection) -> sqlx::Result<()> {
    sqlx::query(&format!(
        "CREATE TABLE IF NOT EXISTS {t} (tbl TEXT NOT NULL, key TEXT NOT NULL, origin_node TEXT NOT NULL, origin_key TEXT NOT NULL,
           record TEXT NOT NULL, at_wall INTEGER NOT NULL, PRIMARY KEY (tbl, key))",
        t = rules::ORIGINS_TABLE
    ))
    .execute(&mut *conn)
    .await?;
    sqlx::query(&format!("CREATE INDEX IF NOT EXISTS {t}_by_origin ON {t} (tbl, origin_node, origin_key)", t = rules::ORIGINS_TABLE)).execute(&mut *conn).await?;
    Ok(())
}

/// Record that `table`'s row `key` here came from `origin` (in the caller's
/// transaction).
pub async fn record_origin(conn: &mut sqlx::SqliteConnection, table: &str, key: &Map<String, Value>, origin: &Origin, record: &str) -> sqlx::Result<()> {
    sqlx::query(&format!(
        "INSERT INTO {} (tbl, key, origin_node, origin_key, record, at_wall) VALUES (?1, ?2, ?3, ?4, ?5, ?6)
         ON CONFLICT(tbl, key) DO UPDATE SET origin_node = excluded.origin_node, origin_key = excluded.origin_key, record = excluded.record",
        rules::ORIGINS_TABLE
    ))
    .bind(table)
    .bind(serde_json::to_string(key).unwrap_or_default())
    .bind(&origin.node)
    .bind(serde_json::to_string(&origin.key).unwrap_or_default())
    .bind(record)
    .bind(chrono::Utc::now().timestamp_millis())
    .execute(&mut *conn)
    .await?;
    Ok(())
}

/// This node's key of the row that came from `origin`, if one did.
async fn mapped(conn: &mut sqlx::SqliteConnection, table: &str, origin: &Origin) -> sqlx::Result<Option<Map<String, Value>>> {
    let k: Option<String> = sqlx::query_scalar(&format!("SELECT key FROM {} WHERE tbl = ?1 AND origin_node = ?2 AND origin_key = ?3", rules::ORIGINS_TABLE))
        .bind(table)
        .bind(&origin.node)
        .bind(serde_json::to_string(&origin.key).unwrap_or_default())
        .fetch_optional(&mut *conn)
        .await
        .or_else(|e| if e.to_string().contains("no such table") { Ok(None) } else { Err(e) })?;
    Ok(k.and_then(|t| serde_json::from_str(&t).ok()))
}

/// Fix round of S10, H1, H5, H6, before the apply: each reference of `rec`
/// resolved to this node's row (a base row keeps its key; a row of this
/// node is its own key; another node's row is found through this node's row
/// origins, in the target's own database), written into `after`; and the
/// record's own row identity: `true` when its origin is this node or a row
/// applied here before from the same origin, with the key set to this
/// node's key. A reference to a row that has not arrived refuses the record
/// for now (it is sent again; rows are sent before the rows that name them).
pub async fn prepare(conn: &mut sqlx::SqliteConnection, mem_dir: Option<&Path>, rec: &mut ChangeRecord, pk: Option<&str>) -> std::result::Result<bool, String> {
    let here = rec.here.clone();
    for r in rec.refs.clone() {
        let mut resolved = Vec::new();
        for id in &r.idents {
            let v = match id {
                Ident::Base { key } => key.clone(),
                Ident::Node { node, key } if Some(node.as_str()) == here.as_deref() => key.clone(),
                Ident::Node { node, key } => {
                    let target = mem_dir.map(|d| d.join(&r.target_db)).filter(|p| p.exists()).ok_or_else(|| format!("{} is not on this node", r.target_db))?;
                    let tpk = target_pk(&target, &r.target_table).await.ok_or_else(|| format!("{}:{} has no single key", r.target_db, r.target_table))?;
                    let mut k = Map::new();
                    k.insert(tpk.clone(), key.clone());
                    let o = Origin { node: node.clone(), key: k };
                    let found = if r.target_db == rec.db {
                        mapped(conn, &r.target_table, &o).await.map_err(|e| e.to_string())?
                    } else {
                        let mut c = compare::open_ro(&target).await.map_err(|e| format!("{e:#}"))?;
                        let m = mapped(&mut c, &r.target_table, &o).await.map_err(|e| e.to_string())?;
                        use sqlx::Connection;
                        c.close().await.ok();
                        m
                    };
                    match found.and_then(|m| m.get(&tpk).cloned()) {
                        Some(v) => v,
                        None => return Err(format!("waits for the row it names ({}:{} of {node})", r.target_db, r.target_table)),
                    }
                }
            };
            resolved.push(v);
        }
        let Some(after) = rec.after.as_mut() else { continue };
        let form = rules::refs_of(&rec.db, &rec.table).find(|x| x.column == r.column && x.target_table == r.target_table).map(|x| x.form).unwrap_or(rules::RefForm::Id);
        let text = |v: &Value| match v {
            Value::String(s) => s.clone(),
            o => o.to_string(),
        };
        let value = match form {
            rules::RefForm::Id => resolved.first().cloned().unwrap_or(Value::Null),
            rules::RefForm::IdList => Value::from(serde_json::to_string(&resolved).unwrap_or_default()),
            rules::RefForm::Prefixed(p) => Value::from(format!("{p}{}", resolved.first().map(text).unwrap_or_default())),
            rules::RefForm::NumericText => Value::from(resolved.first().map(text).unwrap_or_default()),
        };
        after.insert(r.column.clone(), value.clone());
        // A reference that is part of the row's key (`reminder_channels`).
        if rec.key.contains_key(&r.column) {
            rec.key.insert(r.column.clone(), value);
        }
    }
    // The record's own row.
    let Some(o) = rec.origin.clone() else { return Ok(false) };
    let local = if here.as_deref() == Some(o.node.as_str()) { Some(o.key.clone()) } else { mapped(conn, &rec.table, &o).await.map_err(|e| e.to_string())? };
    let Some(local) = local else { return Ok(false) };
    if let (Some(after), Some(pk)) = (rec.after.as_mut(), pk) {
        if let Some(v) = local.get(pk) {
            after.insert(pk.to_string(), v.clone());
        }
    }
    rec.key = local;
    Ok(true)
}

async fn target_pk(path: &Path, table: &str) -> Option<String> {
    let mut c = compare::open_ro(path).await.ok()?;
    let pk: Vec<String> = sqlx::query_scalar(&format!("SELECT name FROM pragma_table_info('{table}') WHERE pk > 0")).fetch_all(&mut c).await.ok()?;
    use sqlx::Connection;
    c.close().await.ok();
    (pk.len() == 1).then(|| pk[0].clone())
}

/// The prefix of a change record's outcome in the request table (a
/// forwarded command's outcome is a `forward::Outcome`).
const OUTCOME_PREFIX: &str = "swarm-change:";

/// The stored outcome of record `id`, inside the caller's transaction.
pub async fn stored_outcome(conn: &mut sqlx::SqliteConnection, id: &str) -> sqlx::Result<Option<Applied>> {
    let o: Option<Option<String>> = sqlx::query_scalar(&format!("SELECT outcome FROM {} WHERE id = ?1", super::forward::REQUEST_TABLE))
        .bind(id)
        .fetch_optional(&mut *conn)
        .await
        .or_else(|e| if e.to_string().contains("no such table") { Ok(None) } else { Err(e) })?;
    Ok(o.flatten().and_then(|t| t.strip_prefix(OUTCOME_PREFIX).and_then(|j| serde_json::from_str(j).ok())))
}

/// Store record `id`'s outcome (with its id mapping), inside the caller's
/// transaction, beside the effect.
pub async fn store_outcome(conn: &mut sqlx::SqliteConnection, id: &str, a: &Applied) -> sqlx::Result<()> {
    let text = format!("{OUTCOME_PREFIX}{}", serde_json::to_string(a).unwrap_or_default());
    sqlx::query(&format!(
        "INSERT INTO {t} (id, command, at_wall, outcome) VALUES (?1, 'swarm-change', ?2, ?3)
         ON CONFLICT(id) DO UPDATE SET outcome = excluded.outcome",
        t = super::forward::REQUEST_TABLE
    ))
    .bind(id)
    .bind(chrono::Utc::now().timestamp_millis())
    .bind(text)
    .execute(&mut *conn)
    .await?;
    Ok(())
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
