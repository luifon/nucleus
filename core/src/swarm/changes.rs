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

pub const COMPLETE_ROUTE: &str = "/v1/swarm/return-complete";

const COMPLETION_MISMATCH: &str = "return-completion-mismatch";
const COMPLETION_REBASE_LIMIT: u32 = 3;
pub(super) const COMPLETION_RETRY_FILE: &str = "memory/swarm/return-completion-retry.json";

#[derive(Default, Serialize, Deserialize)]
struct CompletionRetry {
    return_term: u64,
    primary_term: u64,
    rounds: u32,
    reported: bool,
}

pub fn retry_completion(ws: &Path) -> Result<()> {
    let _lock = super::state::role_lock(ws)?;
    anyhow::ensure!(super::state::returning(ws)?.is_some(), "this node is not returning");
    std::fs::remove_file(ws.join(COMPLETION_RETRY_FILE)).context("there is no recorded completion problem")?;
    Ok(())
}

fn completion_mismatch(error: &anyhow::Error) -> bool {
    crate::node::client::node_answer(error).is_some_and(|answer| {
        answer.status == 409 && answer.message.starts_with(COMPLETION_MISMATCH)
    })
}

/// The sending node and its return term identify the return. Each database
/// contributes the digest of its sorted closed record IDs.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Completion {
    pub return_term: u64,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub generation: u32,
    pub databases: std::collections::BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub retries_exhausted: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Discard {
    pub return_id: i64,
    pub return_term: u64,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub generation: u32,
}

#[derive(Deserialize)]
#[serde(untagged)]
pub enum CompletionRequest {
    Complete(Completion),
    Discard(Discard),
}

pub(super) const DISCARDS: &str = "memory/swarm/return-discards";
pub(super) const DISCARDED: &str = "discarded by returning test node";

fn is_zero(generation: &u32) -> bool { *generation == 0 }

/// Legacy returns use the nonnegative election term. Repeated test returns
/// use the negative half of the existing journal key space, preserving
/// the actual election term on the wire and across cloned databases.
pub(super) fn return_scope(term: u64, generation: u32) -> Result<i64> {
    if generation == 0 {
        return Ok(i64::try_from(term)?);
    }
    anyhow::ensure!(term <= i32::MAX as u64, "return term exceeds the scoped journal range");
    Ok(((term << 32) | u64::from(generation) | (1 << 63)) as i64)
}

pub(super) fn scope_term(scope: i64) -> u64 {
    if scope < 0 { ((scope as u64) >> 32) & 0x7fff_ffff } else { scope as u64 }
}

impl Discard {
    pub(super) fn new(node: &str, return_term: u64) -> Result<Self> {
        Self::for_generation(node, return_term, 0)
    }

    pub(super) fn for_generation(node: &str, return_term: u64, generation: u32) -> Result<Self> {
        let scope = return_scope(return_term, generation)?;
        Ok(Self { return_id: super::agent::stable_return_id(node, scope), return_term, generation })
    }

    fn validate(&self, node: &str) -> Result<()> {
        anyhow::ensure!(self == &Self::for_generation(node, self.return_term, self.generation)?, "the recorded discard names a different return");
        Ok(())
    }

    // Bind the acknowledgement to a discard, even when a normal
    // completion of the same return would have an empty receipt digest.
    fn acknowledgement(&self) -> std::collections::BTreeMap<String, String> {
        [("discard".into(), self.return_id.to_string())].into()
    }
}

#[derive(Default)]
pub(super) struct DiscardRetry {
    failed: std::collections::BTreeMap<PathBuf, (u32, tokio::time::Instant)>,
}

impl DiscardRetry {
    pub(super) async fn step(&mut self, ws: &Path, local: &Local, clients: &[crate::node::client::NodeClient]) -> Result<()> {
        if local.instance != swarm_proto::wire::InstanceKind::Test || !ws.join(DISCARDS).is_dir() {
            return Ok(());
        }
        let stored = super::role::load(ws).map_err(anyhow::Error::msg)?.context("no stored answer")?;
        let answer = super::role::verified(local, &stored).map_err(|error| anyhow::anyhow!(error.why))?;
        let Some(primary) = answer.primary.as_ref().filter(|primary| *primary != &local.node) else { return Ok(()) };
        let paths = std::fs::read_dir(ws.join(DISCARDS))?
            .filter_map(|entry| entry.ok().map(|entry| entry.path()))
            .filter(|path| path.extension().is_some_and(|extension| extension == "json"))
            .collect::<std::collections::BTreeSet<_>>();
        self.failed.retain(|path, _| paths.contains(path));
        let now = tokio::time::Instant::now();
        for path in paths.into_iter().filter(|path| self.failed.get(path).is_none_or(|(_, at)| *at <= now))
            .take(4).collect::<Vec<_>>() {
            let result = async {
                let discard: Discard = serde_json::from_slice(&std::fs::read(&path)?)?;
                discard.validate(&local.node)?;
                super::state::resume_discard_locked(ws, local, &discard)?;
                let client = clients.iter().find(|client| client.node() == primary).context("the primary is not in [nodes] peers")?;
                let peer = answer.nodes.iter().find(|peer| &peer.name == primary).context("the primary has no signing key")?;
                let signed = tokio::time::timeout(local.cfg.timing()?.request_timeout, client.swarm_return_discard(&discard))
                    .await.context("the return discard request timed out")??;
                let ack: swarm_proto::wire::ReturnAck = swarm_proto::wire::open(&peer.public_key, local.instance, &signed)
                    .map_err(|error| anyhow::anyhow!("the discard acknowledgement does not verify: {error}"))?;
                anyhow::ensure!(
                    ack.primary_term == answer.term && &ack.node == primary && ack.to == local.node
                        && ack.return_term == discard.return_term && ack.completion == discard.acknowledgement(),
                    "the acknowledgement names a different discard"
                );
                std::fs::remove_file(&path)?;
                Ok::<_, anyhow::Error>(())
            }.await;
            match result {
                Ok(()) => { self.failed.remove(&path); }
                Err(error) => {
                    let attempts = self.failed.get(&path).map_or(1, |(attempts, _)| attempts.saturating_add(1));
                    if attempts == 3 {
                        tracing::warn!(%error, "swarm report: a test return discard is stuck; retries continue");
                    }
                    self.failed.insert(path, (attempts, tokio::time::Instant::now() + Duration::from_secs(1 << attempts.min(8))));
                }
            }
        }
        Ok(())
    }
}

pub(super) const RECEIPTS: &str = "swarm_return_receipts";

pub(super) fn completion_digests(rows: impl IntoIterator<Item = (String, String)>) -> std::collections::BTreeMap<String, String> {
    use sha2::{Digest, Sha256};
    let mut grouped = std::collections::BTreeMap::<String, Vec<String>>::new();
    for (db, id) in rows {
        grouped.entry(db).or_default().push(id);
    }
    grouped.into_iter().map(|(db, mut ids)| {
        ids.sort_unstable();
        (db, format!("{:x}", Sha256::digest(ids.join("\n"))))
    }).collect()
}

async fn receipt(ws: &Path, from: &str, rec: &ChangeRecord, primary_term: u64) -> Result<()> {
    let Some(term) = rec.return_scope()? else { return Ok(()) };
    let pool = crate::db::open(&ws.join("memory").join(&rec.db)).await?;
    sqlx::query(&format!("CREATE TABLE IF NOT EXISTS {RECEIPTS} (
         node TEXT NOT NULL, term INTEGER NOT NULL, record TEXT NOT NULL,
         PRIMARY KEY (node, term, record))")).execute(&pool).await?;
    sqlx::query(&format!("INSERT OR IGNORE INTO {RECEIPTS} VALUES (?1, ?2, ?3)"))
        .bind(from).bind(term).bind(format!("{primary_term}:{}", rec.id)).execute(&pool).await?;
    Ok(())
}

pub async fn serve_completion(ws: &Path, from: &str, completion: Completion) -> std::result::Result<swarm_proto::wire::Signed, (u16, String)> {
    let (local, permit) = authorize_completion(ws, from)?;
    if completion.generation != 0 && (local.instance != swarm_proto::wire::InstanceKind::Test || completion.return_term > permit.term()) {
        return Err((403, "invalid return generation".into()));
    }
    tokio::time::timeout(permit.max(), verify_and_finish_completion(ws, from, completion, local, permit.term()))
        .await.map_err(|_| (503, "the return completion exceeded its time limit".into()))?
}

fn authorize_completion(ws: &Path, from: &str) -> std::result::Result<(Local, super::gate::Permit), (u16, String)> {
    let local = Local::load(ws).map_err(|e| (403, e.to_string()))?;
    if !local.cfg.enabled {
        return Err((403, "swarm-off".into()));
    }
    let stored = super::role::load(ws).ok().flatten().ok_or((409, "no stored answer".into()))?;
    let a = super::role::verified(&local, &stored).map_err(|e| (409, e.why))?;
    if !a.nodes.iter().any(|n| n.name == from) {
        return Err((403, "unknown returning node".into()));
    }
    let max = local.cfg.timing().map(|t| t.act_max).unwrap_or(Duration::from_secs(40));
    let permit = {
        #[cfg(test)]
        let permit = super::gate::permit_with(ws, &local, &swarm_proto::clock::SystemClock, &super::gate::Action { kind: super::gate::ActionKind::ForwardedCommand, max });
        #[cfg(not(test))]
        let permit = super::gate::permit_for(&super::gate::Action { kind: super::gate::ActionKind::ForwardedCommand, max });
        permit
    }
        .map_err(|r| (409, format!("not-primary: {}", r.text())))?;
    if permit.term() != a.term {
        return Err((409, "the primary term changed while authorizing completion".into()));
    }
    Ok((local, permit))
}

// On test instances the discard and records of the same return cannot
// change the primary concurrently. The descriptor also covers other daemon
// processes and releases on timeout or process death.
fn test_return_lock(ws: &Path, node: &str, term: i64) -> std::result::Result<std::fs::File, (u16, String)> {
    use rustix::fs::{flock, FlockOperation};
    let id = super::agent::stable_return_id(node, term);
    let dir = ws.join("memory/swarm/return-locks");
    let internal = |error: std::io::Error| (500, error.to_string());
    std::fs::create_dir_all(&dir).map_err(internal)?;
    let file = std::fs::OpenOptions::new().write(true).create(true).truncate(false)
        .open(dir.join(id.to_string())).map_err(internal)?;
    flock(&file, FlockOperation::NonBlockingLockExclusive)
        .map_err(|error| (503, format!("the return is busy: {error}")))?;
    Ok(file)
}

pub async fn serve_discard(ws: &Path, from: &str, discard: Discard) -> std::result::Result<swarm_proto::wire::Signed, (u16, String)> {
    let local = Local::load(ws).map_err(|error| (403, error.to_string()))?;
    if local.instance != swarm_proto::wire::InstanceKind::Test {
        return Err((403, "return discards are for test instances only".into()));
    }
    let (local, permit) = authorize_completion(ws, from)?;
    if discard.return_term > permit.term() || discard.validate(from).is_err() {
        return Err((403, "the authenticated node does not own this return id and term".into()));
    }
    let term = return_scope(discard.return_term, discard.generation).map_err(|_| (400, "invalid return term".into()))?;
    let _lock = test_return_lock(ws, from, term)?;
    let journal = super::store::open(ws).await.map_err(|error| (500, error.to_string()))?;
    tokio::time::timeout(permit.max(), async {
        super::agent::refresh_returns(ws, &journal).await?;
        super::agent::stale::discard(ws, &journal, from, discard.return_id, term).await
    }).await.map_err(|_| (503, "the return discard exceeded its time limit".into()))?
        .map_err(|error| (409, error.to_string()))?;
    let key = swarm_proto::keys::SigningKey::load(&crate::config::expand_home(&local.cfg.key_file))
        .map_err(|error| (500, error.to_string()))?;
    Ok(swarm_proto::wire::seal(&key, &swarm_proto::wire::ReturnAck {
        primary_term: permit.term(),
        to: from.to_owned(),
        instance_kind: local.instance,
        return_term: discard.return_term,
        completion: discard.acknowledgement(),
        node: local.node,
    }))
}

fn completion_ack(completion: &Completion) -> std::collections::BTreeMap<String, String> {
    let mut result = completion.databases.clone();
    if completion.generation != 0 {
        result.insert("generation".into(), completion.generation.to_string());
    }
    result
}

async fn verify_and_finish_completion(
    ws: &Path,
    from: &str,
    completion: Completion,
    local: Local,
    primary_term: u64,
) -> std::result::Result<swarm_proto::wire::Signed, (u16, String)> {
    let term = return_scope(completion.return_term, completion.generation).map_err(|_| (400, "invalid return term".into()))?;
    for db in completion.databases.keys() {
        if super::shared::shared_name(db).is_none() {
            return Err((400, "unknown shared database".into()));
        }
    }
    let internal = |e: anyhow::Error| (500, e.to_string());
    let mut records = Vec::new();
    for db in super::shared::shared_names() {
        let path = ws.join("memory").join(db);
        if !path.exists() {
            continue;
        }
        let pool = crate::db::open_read_only(&path).await.map_err(internal)?;
        let exists: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE name = ?1)")
            .bind(RECEIPTS).fetch_one(&pool).await.map_err(|e| internal(e.into()))?;
        if exists {
            let prefix = format!("{primary_term}:");
            let ids: Vec<String> = sqlx::query_scalar(&format!(
                "SELECT substr(record, length(?3) + 1) FROM {RECEIPTS}
                 WHERE node = ?1 AND term = ?2 AND substr(record, 1, length(?3)) = ?3"
            )).bind(from).bind(term).bind(&prefix).fetch_all(&pool).await.map_err(|e| internal(e.into()))?;
            records.extend(ids.into_iter().map(|id| (db.to_string(), id)));
        }
    }
    if completion_digests(records) != completion.databases {
        if completion.retries_exhausted {
            super::agent::record_completion_problem(ws, from, term).await.map_err(internal)?;
        }
        return Err((409, format!("{COMPLETION_MISMATCH}: this primary does not hold the same applied records")));
    }
    let journal = super::store::open(ws).await.map_err(internal)?;
    super::agent::refresh_returns(ws, &journal).await.map_err(internal)?;
    finish_completion(ws, &journal, from, term).await.map_err(internal)?;
    let key = swarm_proto::keys::SigningKey::load(&crate::config::expand_home(&local.cfg.key_file))
        .map_err(|e| (500, format!("the reporter key: {e}")))?;
    Ok(swarm_proto::wire::seal(&key, &swarm_proto::wire::ReturnAck {
        primary_term,
        node: local.node,
        to: from.to_string(),
        instance_kind: local.instance,
        return_term: completion.return_term,
        completion: completion_ack(&completion),
    }))
}

/// The journal of the last step of a return (fix round of S10, M4).
pub const END_JOURNAL: &str = "memory/swarm/return-end.json";
/// The marker of a database with no certain base: its next clone is
/// received into [`COMPARE_DIR`] (the primary's copy), not over the file.
pub const NEED_COPY_DIR: &str = "memory/swarm/need-copy";
pub const UNCERTAIN_FILE: &str = "memory/swarm/uncertain.json";
/// Rule B: this return already sent, held or had refused a record before a
/// new comparison (a primary change) deleted its records: the return is in
/// progress and keeps today's handling. Names the return (its start term
/// and time), so a file left by an earlier return never counts.
pub const RETURN_SENT_FILE: &str = "memory/swarm/return-sent.json";

/// The manifest commits a completed generation before role admission.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TakeOverManifest {
    pub term: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub generation: Option<uuid::Uuid>,
    #[serde(default)]
    pub finalized: bool,
    pub hashes: std::collections::BTreeMap<String,String>,
    #[serde(default)]
    pub databases: std::collections::BTreeMap<String,swarm_proto::wire::TakeOverDatabase>,
}

pub fn promotion_manifest(ws: &Path, term:u64, copied:&[&str]) -> TakeOverManifest {
    promotion_manifest_at(ws, term, copied, None)
}

pub(super) fn promotion_manifest_at(ws: &Path, term: u64, copied: &[&str], generation: Option<uuid::Uuid>) -> TakeOverManifest {
    use swarm_proto::wire::TakeOverDatabase as D;
    let dir = ws.join(super::clone::BASE_DIR);
    let dir = generation.map_or(dir.clone(), |id| dir.join(id.to_string()));
    let mut databases=std::collections::BTreeMap::new();
    let mut hashes=std::collections::BTreeMap::new();
    for db in super::shared::shared_names() {
        let state = if copied.contains(&db) {
            match super::receive::content_sha256(&dir.join(db)) {
                Ok(sha256)=>{hashes.insert(db.to_string(),sha256.clone());D::Hash{sha256}},Err(_)=>D::Unknown,
            }
        } else if matches!(ws.join("memory").join(db).try_exists(), Ok(false)) {
            D::Absent
        } else {
            D::Unknown
        };
        databases.insert(db.to_string(),state);
    }
    TakeOverManifest { term, hashes, databases, generation, finalized: true }
}

pub(super) fn promotion_base(ws: &Path) -> PathBuf {
    let dir = ws.join(super::clone::BASE_DIR);
    std::fs::read(ws.join(TAKE_OVER_FILE)).ok()
        .and_then(|raw| serde_json::from_slice::<TakeOverManifest>(&raw).ok())
        .and_then(|manifest| manifest.generation)
        .map_or(dir.clone(), |id| dir.join(id.to_string()))
}

pub fn save_promotion(ws:&Path, manifest:&TakeOverManifest)->Result<()> {
    super::role::write_private(&ws.join(TAKE_OVER_FILE),&serde_json::to_vec(manifest)?)
}

/// Evidence recorded by this primary for its current promotion. An
/// unavailable or older manifest does not establish a database's absence.
pub(super) fn new_intake_at_promotion(ws: &Path, local: &Local, record: &ChangeRecord) -> bool {
    if record.db != "intake.db" || !matches!(record.table.as_str(), "arrivals" | "assignments")
        || record.op != Op::Insert || !record.dependencies.is_empty()
    {
        return false;
    }
    let Some(answer) = super::role::load(ws).ok().flatten()
        .and_then(|stored| super::role::verified(local, &stored).ok())
    else { return false };
    if answer.primary.as_deref() != Some(local.node.as_str()) {
        return false;
    }
    let manifest = std::fs::read(ws.join(TAKE_OVER_FILE)).ok()
        .and_then(|bytes| serde_json::from_slice::<TakeOverManifest>(&bytes).ok());
    manifest.is_some_and(|manifest| manifest.term == answer.term
        && matches!(manifest.databases.get(&record.db), Some(swarm_proto::wire::TakeOverDatabase::Absent)))
}

pub const TRANSFER_PENDING: &str = "return transfer in progress";
pub(super) const TRANSFERS: &str = "swarm_object_transfers";

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Transfer {
    pub node: String,
    pub term: u64,
}

async fn finish_completion(ws: &Path, journal: &sqlx::SqlitePool, node: &str, term: i64) -> Result<()> {
    let pending: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM held_records h
        JOIN returns r ON r.id = h.return_id WHERE r.node = ?1 AND r.term = ?2 AND r.active_here = 1 AND h.state <> 'applied')")
        .bind(node).bind(term).fetch_one(journal).await?;
    anyhow::ensure!(!pending, "return-still-held: records are waiting for a decision");
    sqlx::query("INSERT OR IGNORE INTO return_completions (node, term) VALUES (?1, ?2)")
        .bind(node).bind(term).execute(journal).await?;
    finalize_transfers_inner(ws, node, term, false).await?;
    super::agent::complete_return(ws, node, term).await?;
    sqlx::query("DELETE FROM return_completions WHERE node = ?1 AND term = ?2")
        .bind(node).bind(term).execute(journal).await?;
    Ok(())
}

pub(super) fn clear_discarded_comparison(ws: &Path) -> Result<()> {
    for folder in [RETURN_BASE_DIR, COMPARE_DIR, NEED_COPY_DIR] {
        match std::fs::remove_dir_all(ws.join(folder)) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }
    }
    if ws.join(super::store::DB_PATH).try_exists()? {
        let mut connection = super::switch::synchronous_store(ws)?;
        let transaction = connection.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        transaction.execute("DELETE FROM change_records", [])?;
        transaction.execute("DELETE FROM return_dbs", [])?;
        transaction.commit()?;
    }
    Ok(())
}

pub(super) async fn resume_completions(ws: &Path, local: &Local, journal: &sqlx::SqlitePool) -> Result<()> {
    let returns: Vec<(String, i64)> = sqlx::query_as("SELECT node, term FROM return_completions").fetch_all(journal).await?;
    let max = local.cfg.timing().map(|t| t.act_max).unwrap_or(Duration::from_secs(40));
    let action = super::gate::Action { kind: super::gate::ActionKind::ForwardedCommand, max };
    for (node, term) in returns {
        #[cfg(test)]
        let permit = super::gate::permit_with(ws, local, &swarm_proto::clock::SystemClock, &action);
        #[cfg(not(test))]
        let permit = super::gate::permit_for(&action);
        let Ok(permit) = permit else {
            break;
        };
        match tokio::time::timeout(permit.max(), finish_completion(ws, journal, &node, term)).await {
            Ok(Ok(())) => {}
            Ok(Err(err)) => tracing::warn!(%node, term, %err, "could not finish the return"),
            Err(_) => tracing::warn!(%node, term, "return completion exceeded its time limit"),
        }
    }
    Ok(())
}

pub(super) const TRANSFER_ISSUES: &str = "swarm_return_transfer_issues";

#[cfg(test)]
pub(super) async fn finalize_transfers(ws: &Path, node: &str, term: i64) -> Result<()> {
    finalize_transfers_inner(ws, node, term, true).await
}

async fn finalize_transfers_inner(ws: &Path, node: &str, term: i64, strict: bool) -> Result<()> {
    use sqlx::Connection;
    for (db, table, reason) in [
        ("tasks.db", "tasks", ""),
        ("work.db", "runs", "error"),
        ("intake.db", "arrivals", "note"),
        ("skill_learner.db", "auto_edits", ""),
        ("documents.db", "documents", ""),
    ] {
        let path = ws.join("memory").join(db);
        if !path.exists() {
            continue;
        }
        let pool = crate::db::open(&path).await?;
        let mut conn = pool.acquire().await?;
        let mut tx = conn.begin_with("BEGIN IMMEDIATE").await?;
        let exists: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE name = ?1)")
            .bind(TRANSFERS).fetch_one(&mut *tx).await?;
        if exists {
            let mut issues = Vec::new();
            if table == "documents" {
                issues = finish_document_transfers(&mut tx, node, term).await?;
            } else if table == "auto_edits" {
                sqlx::query(&format!("UPDATE auto_edits AS edit SET review_id = (
                    SELECT CASE WHEN COUNT(*) = 1 THEN MIN(review.id) END FROM auto_reviews AS review
                    WHERE review.edit_id = edit.id AND review.suggestion_id = edit.suggestion_id
                      AND review.target_kind = edit.target_kind AND review.reviewer = edit.reviewer AND review.outcome = 'accepted'
                ) WHERE id IN (SELECT head FROM {TRANSFERS} WHERE node = ?1 AND term = ?2 AND completed_at IS NULL)"))
                    .bind(node).bind(term).execute(&mut *tx).await?;
                let incomplete: Vec<i64> = sqlx::query_scalar(&format!(
                    "SELECT e.id FROM {TRANSFERS} t JOIN auto_edits e ON e.id = t.head
                      WHERE t.node = ?1 AND t.term = ?2 AND t.completed_at IS NULL AND e.review_id IS NULL"
                )).bind(node).bind(term).fetch_all(&mut *tx).await?;
                issues.extend(incomplete.into_iter().map(|id| (id.to_string(), "automatic edit is missing its approving review")));
            } else if !reason.is_empty() {
                if table == "runs" {
                    keep_returned_task_links(ws, &mut tx, node, term).await?;
                }
                if table == "runs" {
                    let terminal = crate::work::run_state::RunState::terminal_sql();
                    sqlx::query(&format!("UPDATE runs SET stage = failed_stage, failed_stage = NULL, error = NULL
                      WHERE failed_stage IN {terminal} AND id IN
                        (SELECT head FROM {TRANSFERS} WHERE node = ?1 AND term = ?2 AND completed_at IS NULL)"))
                        .bind(node).bind(term).execute(&mut *tx).await?;
                }
                sqlx::query(&format!("UPDATE {table} SET {reason} = ?3 WHERE {reason} = ?4 AND id IN
                    (SELECT head FROM {TRANSFERS} WHERE node = ?1 AND term = ?2 AND completed_at IS NULL)"))
                    .bind(node).bind(term).bind(super::agent::RETURNED_REASON).bind(TRANSFER_PENDING)
                    .execute(&mut *tx).await?;
            }
            if strict {
                if let Some((_, why)) = issues.first() {
                    anyhow::bail!("{why}");
                }
            }
            if matches!(table, "documents" | "auto_edits") {
                sqlx::query(&format!("CREATE TABLE IF NOT EXISTS {TRANSFER_ISSUES} (
                    node TEXT NOT NULL, term INTEGER NOT NULL, object_id TEXT NOT NULL, reason TEXT NOT NULL, seen_at INTEGER,
                    PRIMARY KEY (node, term, object_id)
                )")).execute(&mut *tx).await?;
                for (object, why) in issues {
                    sqlx::query(&format!("INSERT OR IGNORE INTO {TRANSFER_ISSUES} (node, term, object_id, reason)
                        VALUES (?1, ?2, ?3, ?4)"))
                        .bind(node).bind(term).bind(object).bind(why).execute(&mut *tx).await?;
                }
                sqlx::query(&format!("UPDATE {TRANSFERS} SET completed_at = ?3 WHERE node = ?1 AND term = ?2
                    AND completed_at IS NULL AND NOT EXISTS (SELECT 1 FROM {TRANSFER_ISSUES} i
                      WHERE i.node = ?1 AND i.term = ?2 AND i.object_id = CAST({TRANSFERS}.head AS TEXT))"))
                    .bind(node).bind(term).bind(chrono::Utc::now().timestamp_millis()).execute(&mut *tx).await?;
            } else {
                sqlx::query(&format!("UPDATE {TRANSFERS} SET completed_at = ?3 WHERE node = ?1 AND term = ?2 AND completed_at IS NULL"))
                    .bind(node).bind(term).bind(chrono::Utc::now().timestamp_millis()).execute(&mut *tx).await?;
            }
        }
        tx.commit().await?;
    }
    Ok(())
}

async fn keep_returned_task_links(ws: &Path, conn: &mut sqlx::SqliteConnection, node: &str, term: i64) -> Result<()> {
    let runs: Vec<(i64, String)> = sqlx::query_as(&format!(
        "SELECT r.id, r.last_task_id FROM runs r JOIN {TRANSFERS} t ON t.head = r.id
          WHERE t.node = ?1 AND t.term = ?2 AND t.completed_at IS NULL AND r.last_task_id IS NOT NULL"
    )).bind(node).bind(term).fetch_all(&mut *conn).await?;
    if runs.is_empty() {
        return Ok(());
    }
    let path = ws.join(crate::tasks::TASKS_DB_PATH);
    let tasks = if path.exists() { Some(crate::tasks::open_read_only(ws).await?) } else { None };
    for (run, task) in runs {
        let linked = match &tasks {
            Some(pool) => sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM tasks WHERE id = ?1 AND origin = 'pipeline' AND origin_ref = ?2)")
                .bind(task).bind(format!("work:{run}")).fetch_one(pool).await?,
            None => false,
        };
        if !linked {
            sqlx::query("UPDATE runs SET last_task_id = NULL WHERE id = ?1").bind(run).execute(&mut *conn).await?;
        }
    }
    Ok(())
}

async fn finish_document_transfers(conn: &mut sqlx::SqliteConnection, node: &str, term: i64) -> Result<Vec<(String, &'static str)>> {
    use futures::TryStreamExt;
    let documents: Vec<(String, i64, String)> = sqlx::query_as(&format!(
        "SELECT d.id, d.bytes, d.sha256 FROM documents d JOIN {TRANSFERS} t ON t.head = d.id
          WHERE t.node = ?1 AND t.term = ?2 AND t.completed_at IS NULL AND d.status = ?3"
    )).bind(node).bind(term).bind(TRANSFER_PENDING).fetch_all(&mut *conn).await?;
    let has_parts: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE name = 'document_parts')")
        .fetch_one(&mut *conn).await?;
    let mut issues = Vec::new();
    for (id, size, sha) in documents {
        let mut digest = Sha256::new();
        let mut bytes = 0i64;
        let mut invalid_part = false;
        if size > 0 && has_parts {
            let mut rows = sqlx::query_as::<_, (i64, Vec<u8>)>("SELECT part, data FROM document_parts WHERE doc_id = ?1 ORDER BY part")
                .bind(&id).fetch(&mut *conn);
            let mut position = 0;
            while let Some((part, data)) = rows.try_next().await? {
                if part != position || data.is_empty() || data.len() > crate::whatsapp_queue::DOCUMENT_PART_BYTES {
                    invalid_part = true;
                    break;
                }
                digest.update(&data);
                bytes += data.len() as i64;
                position += 1;
            }
        }
        if invalid_part || bytes != size || format!("{:x}", digest.finalize()) != sha {
            issues.push((id, "document is missing one or more valid payload parts"));
            continue;
        }
        sqlx::query("UPDATE documents SET status = 'active' WHERE id = ?1").bind(id).execute(&mut *conn).await?;
    }
    Ok(issues)
}

/// One change of the returning node, as it travels to the primary.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ChangeRecord {
    /// 32 hex: a hash of the change (the same change has the same id).
    pub id: String,
    // Set only on the primary's internal head insertion.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub transfer: Option<Transfer>,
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
    /// No rule or model may decide this group without the operator.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub operator_only: bool,
    /// Parents whose primary-wins rule deliberately sends no row. They are
    /// shown and decided with this record, in dependency order.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub dependencies: Vec<ChangeRecord>,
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
    /// Fix round of S11, M3: the term the returning node's return began in
    /// (its returning state's `since_term`), set by that node when it sends;
    /// the primary keys one return by the node and this term for the
    /// return's whole life.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub return_term: Option<u64>,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub return_generation: u32,
    /// Fix round of S11: the record was made with no certain base (H4 of
    /// S10): no rule, object rule or agent adds it by itself; it waits for
    /// the operator when it is an object's row.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub no_base: bool,
    /// The returning task belongs to a run, or the audit belongs to a
    /// transferred document. An ordinary row in either table keeps its
    /// independent reconciliation rules.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub object_member: bool,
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
    pub(super) fn return_scope(&self) -> Result<Option<i64>> {
        self.return_term.map(|term| return_scope(term, self.return_generation)).transpose()
    }

    fn from_diff(db: &str, d: &compare::Diff) -> ChangeRecord {
        let text = serde_json::to_string(&(db, &d.table, d.op, &d.key, &d.after)).unwrap_or_default();
        let id: String = Sha256::digest(text.as_bytes()).iter().take(16).map(|b| format!("{b:02x}")).collect();
        ChangeRecord {
            id,
            transfer: None,
            db: db.to_string(),
            table: d.table.clone(),
            op: d.op,
            key: d.key.clone(),
            before: d.before.clone(),
            after: d.after.clone(),
            for_agent: false,
            operator_only: false,
            dependencies: Vec::new(),
            origin: None,
            refs: Vec::new(),
            here: None,
            return_term: None,
            return_generation: 0,
            no_base: false,
            object_member: false,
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
    let promo = promotion_base(ws).join(db);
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

/// The receiving node's bookkeeping after a verified receive of `db` from
/// `sender` (`nucleus swarm receive`). Only an installed clone is recorded
/// in `swarm.db clones`: the primary's copy received into [`COMPARE_DIR`]
/// for a return's comparison is not a clone with the primary, and a
/// `received` row for it would read as evidence of a shared base (rule B's
/// "no base at all") and as a received clone (rule A's copy check).
pub async fn after_receive(ws: &Path, sender: &str, db: &str, term: u64, sha256: &str, into_compare: bool) -> Result<()> {
    if into_compare {
        return Ok(());
    }
    // Package S10: a database moved aside at the end of a return has its
    // clone.
    clone_installed(ws, db);
    super::store::record(ws, sender, db, "received", term, Some(sha256)).await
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
        let mut files: Vec<PathBuf> = vec![promotion_base(ws).join(db)];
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

fn reference_ids(form: rules::RefForm, raw: &Value) -> Vec<Value> {
    match form {
        rules::RefForm::Id => vec![raw.clone()],
        rules::RefForm::IdList => raw.as_str().and_then(|text| serde_json::from_str::<Vec<Value>>(text).ok())
            .or_else(|| raw.as_array().cloned()).unwrap_or_default(),
        rules::RefForm::Prefixed(prefix) => raw.as_str().and_then(|text| text.strip_prefix(prefix))
            .map(|key| vec![key.parse::<i64>().map(Value::from).unwrap_or_else(|_| Value::from(key))])
            .unwrap_or_default(),
        rules::RefForm::NumericText => raw.as_str().and_then(|text| text.parse::<i64>().ok())
            .or_else(|| raw.as_i64()).map(|key| vec![Value::from(key)]).unwrap_or_default(),
    }
}

/// The identities a record carries (fix round of S10, H1, H5, H6), read
/// from this node's files: the row origins in the current file and the rows
/// of the frozen base.
struct Idents<'a> {
    ws: &'a Path,
    me: &'a str,
    conns: std::collections::HashMap<PathBuf, Option<sqlx::SqliteConnection>>,
    visiting: std::collections::HashSet<String>,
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
        let c = self.conn(super::base_schema::current(self.ws,db)).await?;
        let pk: Vec<String> = sqlx::query_scalar(&format!("SELECT name FROM pragma_table_info('{table}') WHERE pk > 0")).fetch_all(&mut *c).await.ok()?;
        (pk.len() == 1).then(|| pk[0].clone())
    }

    /// The origin of `table`'s row `key` in `db`'s current file.
    async fn origin(&mut self, db: &str, table: &str, key: &Map<String, Value>) -> Option<Origin> {
        let c = self.conn(super::base_schema::current(self.ws,db)).await?;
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
        if let Some(c) = self.conn(super::base_schema::current(self.ws,db)).await {
            let mut q = sqlx::query(&sql);
            q = compare::bind_value(q, &v);
            if !q.fetch_optional(&mut *c).await.ok().flatten().is_some() {
                return Ident::Base { key: v };
            }
        }
        // No certain base for `db`: a row that is the same on the primary's
        // owner-normalised copy is the same row; any other row
        // is identified by this node (its record goes to the operator,
        // whose decision records where it went).
        if let Some(copy) = super::base_schema::primary_copy(self.ws,db) {
            let mine = match self.conn(super::base_schema::current(self.ws,db)).await {
                Some(c) => compare::row_by(c, table, &pk, &v).await,
                None => None,
            };
            let theirs = match self.conn(copy).await {
                Some(c) => compare::row_by(c, table, &pk, &v).await,
                None => None,
            };
            if let (Some(a), Some(b)) = (mine, theirs) {
                let local = rules::machine_local(db, table);
                let shared=|row:Map<String,Value>|row.into_iter().filter(|(c,_)|!local.contains(&c.as_str())).collect::<Map<String,Value>>();
                if shared(a)==shared(b) {
                    return Ident::Base { key: v };
                }
            }
        }
        if let Some(base) = super::base_schema::base(self.ws,db) {
          if let Some(c) = self.conn(base).await {
            let sql = format!("SELECT 1 FROM \"{table}\" WHERE \"{pk}\" = ?1");
            let mut q = sqlx::query(&sql);
            q = compare::bind_value(q, &v);
            if q.fetch_optional(&mut *c).await.ok().flatten().is_some() {
                return Ident::Base { key: v };
            }
          }
        }
        Ident::Node { node: self.me.into(), key: v }
    }

    /// The record's origin and references.
    async fn annotate(&mut self, rec: &mut ChangeRecord) {
        if !self.visiting.insert(rec.id.clone()) {return;}
        if !rec.key.contains_key("rowid") {
            rec.origin = Some(match self.origin(&rec.db, &rec.table, &rec.key).await {
                Some(o) => o,
                None => Origin { node: self.me.to_string(), key: rec.key.clone() },
            });
        }
        let Some(after) = rec.after.clone() else {self.visiting.remove(&rec.id);return};
        for r in rules::refs_of(&rec.db, &rec.table) {
            if let Some((col, val)) = r.when {
                if after.get(col).and_then(|v| v.as_str()) != Some(val) {
                    continue;
                }
            }
            let Some(raw) = after.get(r.column).filter(|v| !v.is_null()) else { continue };
            let ids = reference_ids(r.form, raw);
            let mut idents = Vec::new();
            for v in ids {
                let mut v = v;
                if r.target_db == "attention.db" && r.target_table == "categories" {
                    if let Some(conn) = self.conn(super::base_schema::current(self.ws, r.target_db)).await {
                        if let Some(row) = compare::row_by(conn, r.target_table, "name", &v).await {
                            if let Some(canonical) = row.get("name") {
                                v = canonical.clone();
                            }
                        }
                    }
                }
                let ident=self.ident(r.target_db,r.target_table,v.clone()).await;
                if matches!(&ident,Ident::Node{..}) && rules::rule_of(r.target_db,r.target_table).is_some_and(|t|!t.rule.sends()) {
                    if let Some(pk)=self.pk(r.target_db,r.target_table).await {
                        let row=match self.conn(super::base_schema::current(self.ws,r.target_db)).await {Some(c)=>compare::row_by(c,r.target_table,&pk,&v).await,None=>None};
                        if let Some(row)=row {
                            let mut key=Map::new();key.insert(pk,v);
                            let diff=compare::Diff{table:r.target_table.into(),op:Op::Insert,key,before:None,after:Some(row)};
                            let mut parent=ChangeRecord::from_diff(r.target_db,&diff);
                            if !self.visiting.contains(&parent.id) {
                                Box::pin(self.annotate(&mut parent)).await;
                                parent.for_agent=true;parent.operator_only=true;
                                rec.dependencies.push(parent);
                            }
                            rec.for_agent=true;rec.operator_only=true;
                        }
                    }
                }
                idents.push(ident);
            }
            rec.refs.push(RefVal { column: r.column.into(), target_db: r.target_db.into(), target_table: r.target_table.into(), idents });
        }
        self.visiting.remove(&rec.id);
    }
}

fn document_payload(ws: &Path, row: &Map<String, Value>) -> Result<Vec<compare::Diff>> {
    use std::io::Read;
    use crate::whatsapp_queue::{DOCUMENT_PART_BYTES, document_filename, documents_dir};
    let id = row.get("id").and_then(Value::as_str).context("missing document id")?;
    let ext = row.get("ext").and_then(Value::as_str).context("missing document extension")?;
    let name = document_filename(id, ext).context("invalid stored document name")?;
    let bytes = row.get("bytes").and_then(Value::as_u64).context("missing document length")?;
    let sha = row.get("sha256").and_then(Value::as_str).context("missing document digest")?;
    let mut file = std::fs::File::open(documents_dir(ws).join(name))?;
    anyhow::ensure!(file.metadata()?.is_file() && file.metadata()?.len() == bytes, "document payload length changed");
    let mut result = Vec::new();
    let mut digest = Sha256::new();
    let mut remaining = bytes;
    while remaining != 0 {
        let mut data = vec![0; remaining.min(DOCUMENT_PART_BYTES as u64) as usize];
        file.read_exact(&mut data)?;
        digest.update(&data);
        remaining -= data.len() as u64;
        let key = Map::from_iter([("doc_id".into(), Value::from(id)), ("part".into(), Value::from(result.len()))]);
        let mut after = key.clone();
        after.insert("data".into(), serde_json::json!({ "$blob": data.iter().map(|byte| format!("{byte:02x}")).collect::<String>() }));
        result.push(compare::Diff { table: "document_parts".into(), op: Op::Insert, key, before: None, after: Some(after) });
    }
    anyhow::ensure!(format!("{:x}", digest.finalize()) == sha, "document payload digest changed");
    Ok(result)
}

// A clone can capture a review before its edit. When the base uses the
// older schema, comparing common columns alone may omit the review link.
async fn include_edit_reviews(current: &Path, base: &Path, diffs: &mut Vec<compare::Diff>) -> Result<()> {
    let reviews: std::collections::HashSet<_> = diffs.iter().filter(|d| d.table == "auto_reviews")
        .filter_map(|d| d.key.get("id").and_then(Value::as_i64)).collect();
    let missing: Vec<_> = diffs.iter_mut().filter(|d| d.table == "auto_edits" && d.op == Op::Insert)
        .filter_map(|d| d.after.as_mut())
        .filter_map(|row| {
            let edit = row.get("id").and_then(Value::as_i64)?;
            let review = row.get("review_id").and_then(Value::as_i64)?;
            (!reviews.contains(&review)).then_some((edit, review, row))
        }).collect();
    if missing.is_empty() {
        return Ok(());
    }
    let mut now = compare::open_ro(current).await?;
    let mut old = compare::open_ro(base).await?;
    let mut associated = Vec::new();
    for (edit, review, row) in missing {
        let by = [("id".to_owned(), Value::from(review))];
        let after = select_row(&mut now, "auto_reviews", &by).await?;
        let Some(after) = after.filter(|review| review.get("edit_id").and_then(Value::as_i64) == Some(edit)) else {
            row.insert("review_id".into(), Value::Null);
            continue;
        };
        let before = select_row(&mut old, "auto_reviews", &by).await.unwrap_or_default();
        associated.push(compare::Diff {
            table: "auto_reviews".into(),
            op: if before.is_some() { Op::Update } else { Op::Insert },
            key: Map::from_iter(by),
            before,
            after: Some(after),
        });
    }
    diffs.extend(associated);
    Ok(())
}

async fn task_belongs_to_run(db: &Path, diff: &compare::Diff) -> Result<bool> {
    let Some(row) = diff.after.as_ref().or(diff.before.as_ref()) else { return Ok(false) };
    if diff.table == "tasks" {
        return Ok(row.get("origin").and_then(Value::as_str) == Some("pipeline")
            && row.get("origin_ref").and_then(Value::as_str).is_some_and(|r| r.starts_with("work:")));
    }
    let Some(task_id) = row.get("task_id").and_then(Value::as_str) else { return Ok(false) };
    let pool = crate::db::open_read_only(db).await?;
    Ok(sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM tasks
        WHERE id = ?1 AND origin = 'pipeline' AND origin_ref LIKE 'work:%')")
        .bind(task_id).fetch_one(&pool).await?)
}

/// Compare every shared database with its base and store the records:
/// once per return (fix round of S10, M3): the node does not write its
/// shared databases while it is returning, and a node that is named while
/// returning ends its return (H3). `take_over`: the hashes of the files the
/// current primary took over with (H4). `me`: this node's name.
pub async fn compute(ws: &Path, me: &str, take_over: &std::collections::BTreeMap<String, String>) -> Result<()> {
    let generation = super::state::returning(ws)?.map_or(0, |state| state.generation);
    let me_id = identity(ws, me);
    let me = me_id.as_str();
    let pool = super::store::open(ws).await?;
    // The hash-selected input is never migrated. Both sides are normalised
    // only in private snapshots through their actual owning migrations.
    let limit=Local::load(ws).ok().and_then(|l|l.cfg.timing().ok()).map(|t|t.base_migrate_timeout).unwrap_or(Duration::from_secs(60));
    let mut uncertain=ws.join(UNCERTAIN_FILE).exists();
    let mut prepared=std::collections::BTreeMap::new();
    for db in super::shared::shared_names() {
        let source=ws.join("memory").join(db);
        if !source.exists() || computed(&pool,db).await.is_some_and(|(kind,_)|kind!="none"){continue;}
        let selected=base_by_hash(ws,db,take_over.get(db).map(String::as_str))?;
        let snapshot=super::base_schema::prepare(ws,db,&source,selected,limit).await?;
        if snapshot.evolved || !matches!(snapshot.base,Base::Kept(_)|Base::Promotion(_)){uncertain=true;}
        prepared.insert(db,snapshot);
    }
    if uncertain {super::role::write_private(&ws.join(UNCERTAIN_FILE),b"true")?;}
    for db in super::shared::shared_names() {
        let current = ws.join("memory").join(db);
        if !current.exists() {
            continue;
        }
        let stored = computed(&pool, db).await;
        if stored.as_ref().is_some_and(|(k, _)| k != "none") {
            continue;
        }
        let snapshot=prepared.remove(db).context("a returning database had no prepared snapshot")?;
        let base=snapshot.base;
        let comparison_current=snapshot.current;
        let kind = match &base {
            Base::Kept(_) | Base::Promotion(_) => "hash",
            Base::PrimaryCopy(_) => "primary-copy",
            Base::None => "none",
        };
        if stored.as_ref().is_some_and(|(k, _)| k == "none") && kind == "none" {
            continue;
        }
        let (mut diffs, certain) = match &base {
            Base::Kept(p) | Base::Promotion(p) => (compare::compare(p, &comparison_current).await?, true),
            Base::PrimaryCopy(p) => (compare::compare(p, &comparison_current).await?, false),
            Base::None => {
                std::fs::create_dir_all(ws.join(NEED_COPY_DIR))?;
                std::fs::write(ws.join(NEED_COPY_DIR).join(db), b"")?;
                (Vec::new(), false)
            }
        };
        if !matches!(base, Base::None) {
            let _ = std::fs::remove_file(ws.join(NEED_COPY_DIR).join(db));
        }
        if db == "skill_learner.db" {
            if let Base::Kept(base) | Base::Promotion(base) = &base {
                include_edit_reviews(&comparison_current, base, &mut diffs).await?;
            }
        }
        let mut missing_documents = std::collections::HashSet::new();
        let returning_documents: std::collections::HashSet<String> = diffs.iter()
            .filter(|d| db == "documents.db" && d.table == "documents" && d.op == Op::Insert)
            .filter_map(|d| d.key.get("id").and_then(Value::as_str).map(String::from))
            .collect();
        if certain && db == "documents.db" {
            let existing_parts: std::collections::HashSet<_> = diffs.iter().filter(|d| d.table == "document_parts")
                .filter_map(|d| d.key.get("doc_id").and_then(Value::as_str).map(String::from)).collect();
            let mut parts = Vec::new();
            for row in diffs.iter().filter(|d| d.table == "documents" && d.op == Op::Insert).filter_map(|d| d.after.as_ref()) {
                let id = row.get("id").and_then(Value::as_str).context("missing document id")?;
                if row.get("status").and_then(Value::as_str) == Some("deleted") || existing_parts.contains(id) {
                    continue;
                }
                match document_payload(ws, row) {
                    Ok(rows) => parts.extend(rows),
                    Err(_) => { missing_documents.insert(id.to_owned()); }
                }
            }
            diffs.extend(parts);
        }
        let mut journal = pool.begin().await?;
        let mut idents = Idents { ws, me, conns: Default::default(), visiting:Default::default() };
        for d in &diffs {
            let mut rec = ChangeRecord::from_diff(db, d);
            let table_rule = rules::rule_of(db, &d.table).map(|r| r.rule).unwrap_or(Rule::Agent);
            // Package S11: with no certain base every difference is two
            // versions of one row, for the agent; a table whose rule sends
            // nothing (the schema ledger, counters) sends nothing in either
            // case (found by the fix round's property test); the request
            // table needs no base either (a request id names one request on
            // every node).
            let task_object = db == "tasks.db" && task_belongs_to_run(&current, d).await?;
            let document_audit = db == "documents.db" && d.table == "doc_audit"
                && d.after.as_ref().and_then(|row| row.get("doc_id")).and_then(Value::as_str)
                    .is_some_and(|id| returning_documents.contains(id));
            rec.object_member = task_object || document_audit;
            let mut rule = if (certain && task_object) || document_audit { Rule::Agent } else if (certain && !uncertain) || !table_rule.sends() || d.table == super::forward::REQUEST_TABLE { table_rule.for_op(d.op) } else { Rule::Agent };
            rec.for_agent = rule == Rule::Agent;
            rec.operator_only = uncertain && table_rule.sends() && d.table != super::forward::REQUEST_TABLE;
            rec.no_base = !certain && rule == Rule::Agent;
            if db == "documents.db" && d.table == "documents" && d.key.get("id").and_then(Value::as_str).is_some_and(|id| missing_documents.contains(id)) {
                // Treat a document without its verified payload as an
                // uncertain object and retain it for this return's operator.
                rec.no_base = true;
            }
            let (state, reason) = match rule {
                Rule::PrimaryWins => (CLOSED, Some("primary wins: not sent".to_string())),
                Rule::BothKept | Rule::KeptBy(_) if d.op != Op::Insert => (CLOSED, Some("kept from both: an update or delete is not sent".to_string())),
                _ => (OPEN, None),
            };
            if state == OPEN {
                idents.annotate(&mut rec).await;
                if rec.operator_only { rule=Rule::Agent; }
            }
            if generation != 0 {
                rec.id = Sha256::digest(format!("{}:{generation}", rec.id))
                    .iter().take(16).map(|byte| format!("{byte:02x}")).collect();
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
            .execute(&mut *journal)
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
        .execute(&mut *journal)
        .await?;
        journal.commit().await?;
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
    async fn complete(&self, primary: &str, completion: &Completion) -> Result<swarm_proto::wire::Signed>;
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
    async fn complete(&self, primary: &str, completion: &Completion) -> Result<swarm_proto::wire::Signed> {
        let c = self.clients.iter().find(|c| c.node() == primary).with_context(|| format!("{primary} is not in [nodes] peers"))?;
        c.swarm_return_complete(completion).await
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
    step_with_end_stops(ws,local,sender,max,&|_|Ok(())).await
}

#[derive(Debug,Clone,Copy,PartialEq,Eq)]
pub(crate) enum EndStep { Journal, ArchivedDb, Cleared }

#[derive(Serialize, Deserialize)]
struct ReturnEndJournal {
    stamp: String,
    dbs: Vec<String>,
    #[serde(default)]
    primary: Option<(String, u64)>,
}

pub(crate) async fn step_with_end_stops(ws: &Path, local: &Local, sender: &dyn Sender, max: usize, stop:&(dyn Fn(EndStep)->Result<()>+Send+Sync)) -> Result<Stepped> {
    let Ok(Some(returning)) = super::state::returning(ws) else {
        // The journal of a last step that ended after its locked step.
        let _ = std::fs::remove_file(ws.join(END_JOURNAL));
        return Ok(Stepped::Idle);
    };
    let stored = super::role::load(ws).ok().flatten().context("no stored answer")?;
    let a = super::role::verified(local, &stored).map_err(|e| anyhow::anyhow!(e.why))?;
    // A role change takes precedence over a partial return-end journal.
    if a.primary.as_deref() == Some(local.node.as_str()) {
        let closed = supersede(ws, local).await?;
        return Ok(Stepped::Superseded { closed });
    }
    let Some(primary) = a.primary.clone() else { return Ok(Stepped::Holding) };
    if ws.join(END_JOURNAL).exists() {
        let outdated = {
            let _lock = super::state::role_lock(ws)?;
            let journal: ReturnEndJournal = serde_json::from_slice(&std::fs::read(ws.join(END_JOURNAL))?)?;
            let outdated = journal.primary.as_ref().is_some_and(|(node, term)| node != &primary || *term != a.term);
            if outdated { abandon_end_for_promotion_locked(ws)?; }
            outdated
        };
        if !outdated {
            return Ok(if finish(ws,local,stop,None,&returning).await? {Stepped::Ended} else {Stepped::Superseded{closed:0}});
        }
    }
    let context = ws.join("memory/swarm/return-context-v2.json");
    let wanted = (primary.clone(), a.term);
    let previous = std::fs::read(&context).ok().and_then(|b| serde_json::from_slice::<(String, u64)>(&b).ok());
    if previous.as_ref() != Some(&wanted) {
        // Existing legacy comparisons have no bound receipt epoch. Rebase
        // them once, and rebase again on every subsequent primary change.
        let legacy = ws.join("memory/swarm/return-context.json");
        let changed = previous.is_some() || legacy.exists() || returning.primary.as_deref() != Some(primary.as_str());
        if !reset_comparison(ws, local, &wanted, &context, changed).await? {
            return Ok(Stepped::Holding);
        }
    }
    let retry_path = ws.join(COMPLETION_RETRY_FILE);
    let mut retry = match std::fs::read(&retry_path) {
        Ok(data) => serde_json::from_slice::<CompletionRetry>(&data)?,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => CompletionRetry::default(),
        Err(error) => return Err(error.into()),
    };
    if retry.primary_term != a.term || retry.return_term != returning.since_term {
        retry = CompletionRetry { return_term: returning.since_term, primary_term: a.term, ..Default::default() };
    }
    if retry.reported {
        return Ok(Stepped::Holding);
    }
    // Compare against this election's snapshot. Replayed records are
    // recognized through the receiving stores' durable origin mappings.
    if needs_compute(ws).await? {
        let signed = sender.take_over(&primary).await.context("the primary's take-over hashes")?;
        let key = a.nodes.iter().find(|n| n.name == primary).map(|n| n.public_key.clone()).with_context(|| format!("{primary} is not in the decider's list"))?;
        let t: swarm_proto::wire::TakeOver = swarm_proto::wire::open(&key, local.instance, &signed).map_err(|e| anyhow::anyhow!("the take-over hashes: {e}"))?;
        if t.node != primary || t.to != local.node {
            anyhow::bail!("the take-over hashes are for another node");
        }
        let fresh=super::role::load(ws).ok().flatten().and_then(|s|super::role::verified(local,&s).ok());
        if !fresh.is_some_and(|current|current.term==a.term && current.primary==Some(primary.clone())) {return Ok(Stepped::Holding);}
        // A signed but stale promotion is no evidence for this election.
        let evidence = if t.term == a.term { t } else {
            let m=promotion_manifest(ws,a.term,&[]);
            swarm_proto::wire::TakeOver { node:primary.clone(),to:local.node.clone(),instance_kind:local.instance,term:a.term,hashes:Default::default(),databases:m.databases.into_iter().map(|(db,_)|(db,swarm_proto::wire::TakeOverDatabase::Unknown)).collect() }
        };
        for (db,state) in &evidence.databases {
            if super::shared::shared_name(db).is_none(){continue;}
            if matches!(state,swarm_proto::wire::TakeOverDatabase::Absent) && ws.join("memory").join(db).exists() {
                let target=ws.join(COMPARE_DIR).join(db);
                if !target.exists() { compare::empty_like(&ws.join("memory").join(db),&target).await?; }
            }
        }
        compute(ws, &local.node, &evidence.hashes).await?;
    }
    // The rare cases, rule B (operator decision of 2026-11-23): a return
    // with no base at all is closed by code before anything is sent: the
    // primary's rows stay, this node's differing rows are kept in one dated
    // file, and one notice is owed. Every other return goes on as before.
    // The decision waits until every database has the primary's copy: a
    // record sent before would make the return one in progress.
    match no_base(ws, &primary).await? {
        NoBase::Yes => {
            let closed = super::agent::superseded::close_no_base(ws, &local.node, &primary, &returning).await?;
            tracing::info!(kept = closed.kept, file = ?closed.file, "swarm return: no base at all; the primary's copy stays, this node's differing rows are kept");
        }
        NoBase::Waiting => return Ok(Stepped::Sent { sent: 0, left: counts(ws).await }),
        NoBase::No => {}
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
        let mut rec: ChangeRecord = serde_json::from_str(&text)?;
        rec.return_term = Some(returning.since_term);
        rec.return_generation = returning.generation;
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
                if let Some((old, new)) = &ans.new_id {
                    rewrite_references(ws, &pool, &rec, old, new).await?;
                }
                sqlx::query("UPDATE change_records SET state = 'closed', answer = ?2, reason = ?3 WHERE id = ?1")
                    .bind(&rec.id)
                    .bind(serde_json::to_string(&signed)?)
                    .bind(ans.reason.as_deref())
                    .execute(&pool)
                    .await?;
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
                sqlx::query("UPDATE change_records SET refusals=refusals+1 WHERE id=?1").bind(&rec.id).execute(&pool).await?;
                let refusals:i64=sqlx::query_scalar("SELECT refusals FROM change_records WHERE id=?1").bind(&rec.id).fetch_one(&pool).await?;
                if refusals >= local.cfg.reconcile_refusals.max(1) as i64 || ans.reason.as_deref().is_some_and(|why|why.starts_with("unsupported-column:")) {
                    let mut rec=rec.clone();rec.for_agent=true;rec.operator_only=true;
                    sqlx::query("UPDATE change_records SET record=?2, rule='agent', reason='the primary refused this record; the operator decides', attempted_at=NULL WHERE id=?1")
                        .bind(&rec.id).bind(serde_json::to_string(&rec)?).execute(&pool).await?;
                    continue;
                }
                sqlx::query("UPDATE change_records SET reason = ?2, attempted_at = ?3 WHERE id = ?1")
                    .bind(&rec.id)
                    .bind(ans.reason.unwrap_or_else(|| "refused".into()))
                    .bind(chrono::Utc::now().timestamp_millis())
                    .execute(&pool)
                    .await?;
            }
        }
    }
    let left = counts(ws).await;
    if left.open == 0 && left.waiting == 0 {
        let records: Vec<(String, String)> = sqlx::query_as(
            "SELECT db, id FROM change_records WHERE state = 'closed' AND answer IS NOT NULL"
        ).fetch_all(&pool).await?;
        pool.close().await;
        let completion = Completion {
            return_term: returning.since_term,
            generation: returning.generation,
            databases: completion_digests(records),
            retries_exhausted: retry.rounds >= COMPLETION_REBASE_LIMIT,
        };
        let signed = match sender.complete(&primary, &completion).await {
            Ok(signed) => signed,
            Err(error) if completion_mismatch(&error) => {
                if completion.retries_exhausted {
                    retry.reported = true;
                } else {
                    if !reset_comparison(ws, local, &wanted, &context, true).await? {
                        return Ok(Stepped::Holding);
                    }
                    retry.rounds += 1;
                }
                super::role::write_private(&retry_path, &serde_json::to_vec(&retry)?)?;
                return Ok(Stepped::Holding);
            }
            Err(error) => return Err(error.context("the return completion was not acknowledged")),
        };
        let key = a.nodes.iter().find(|n| n.name == primary).map(|n| n.public_key.clone()).unwrap_or_default();
        let ack: swarm_proto::wire::ReturnAck = swarm_proto::wire::open(&key, local.instance, &signed)
            .map_err(|e| anyhow::anyhow!("the return acknowledgement does not verify: {e}"))?;
        if ack.primary_term != a.term || ack.node != primary || ack.to != local.node || ack.return_term != completion.return_term || ack.completion != completion_ack(&completion) {
            anyhow::bail!("the acknowledgement names a different return");
        }
        return Ok(if finish(ws,local,stop,Some((&primary,a.term)),&returning).await? {Stepped::Ended} else {Stepped::Superseded{closed:0}});
    }
    pool.close().await;
    Ok(Stepped::Sent { sent, left })
}

async fn reset_comparison(ws: &Path, local: &Local, wanted: &(String, u64), context: &Path, changed: bool) -> Result<bool> {
    // Migrations can await. The role lock is acquired only for the local
    // transition that resets both the cached files and the work ledger.
    super::store::open(ws).await?.close().await;
    let _lock = super::state::role_lock(ws)?;
    let current = super::role::load(ws).ok().flatten().and_then(|stored| super::role::verified(local, &stored).ok());
    if !current.is_some_and(|answer| answer.term == wanted.1 && answer.primary.as_deref() == Some(wanted.0.as_str())) {
        return Ok(false);
    }
    if changed {
        for folder in [RETURN_BASE_DIR, COMPARE_DIR, NEED_COPY_DIR] {
            match std::fs::remove_dir_all(ws.join(folder)) {
                Ok(()) => {}
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => return Err(e.into()),
            }
        }
        match std::fs::remove_file(ws.join(UNCERTAIN_FILE)) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e.into()),
        }
        let mut connection = super::switch::synchronous_store(ws)?;
        let transaction = connection.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        // Rule B: the records about to be deleted show whether this return
        // is already in progress; that stays known for the next comparison.
        let started: i64 = transaction.query_row(STARTED_RECORDS, [], |r| r.get(0))?;
        if started > 0 {
            if let Some(r) = super::state::returning(ws)? {
                super::role::write_private(&ws.join(RETURN_SENT_FILE), &serde_json::to_vec(&(r.since_term, r.at_wall))?)?;
            }
        }
        transaction.execute("DELETE FROM change_records", [])?;
        transaction.execute("DELETE FROM return_dbs", [])?;
        transaction.commit()?;
    }
    super::role::write_private(context, &serde_json::to_vec(wanted)?)?;
    Ok(true)
}

/// Rule B (operator decision of 2026-11-23): whether this return has no
/// base at all with `primary`, decided at its first comparison only (no
/// record of it sent, held or refused yet):
/// - no compared database has a hash base (no frozen `return-base/<db>`,
///   which `base_by_hash` writes on any match; every one was compared with
///   the primary's copy);
/// - `swarm.db clones` has no row with `primary` in either direction (a
///   `sent` row is written only after the signed receipt, a `received` row
///   only after the verified install of a clone, never for the primary's
///   copy received for the comparison, [`after_receive`]).
/// Partial evidence (one database with a hash base, or any clone record)
/// keeps today's handling (F8: uncertain, every record for the operator).
pub async fn no_base_at_all(ws: &Path, primary: &str) -> Result<bool> {
    Ok(no_base(ws, primary).await? == NoBase::Yes)
}

/// The records that show a return in progress: sent (answered or
/// attempted), refused, or held on the primary.
const STARTED_RECORDS: &str =
    "SELECT COUNT(*) FROM change_records WHERE answer IS NOT NULL OR attempted_at IS NOT NULL OR refusals > 0 OR state = 'waiting'";

/// Rule B's decision for this return (see [`no_base_at_all`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NoBase {
    /// No base at all, every database compared with the primary's copy:
    /// closed by code.
    Yes,
    /// No evidence of a base so far, and a database still waits for the
    /// primary's copy: nothing is sent until it arrives.
    Waiting,
    /// Evidence of a base, or a return already in progress: today's
    /// handling.
    No,
}

/// Rule B: whether this return has no base at all with `primary`, or may
/// have once the primary's copies have arrived.
pub async fn no_base(ws: &Path, primary: &str) -> Result<NoBase> {
    // Cheap checks first: a frozen hash base or the in-progress mark decide
    // without the store.
    if super::shared::shared_names().any(|db| ws.join(RETURN_BASE_DIR).join(db).is_file()) {
        return Ok(NoBase::No);
    }
    // A return that sent records before a primary change is in progress.
    let sent_before = std::fs::read(ws.join(RETURN_SENT_FILE)).ok().and_then(|b| serde_json::from_slice::<(u64, i64)>(&b).ok());
    if sent_before.is_some() && sent_before == super::state::returning(ws)?.map(|r| (r.since_term, r.at_wall)) {
        return Ok(NoBase::No);
    }
    let pool = super::store::open(ws).await?;
    let r = async {
        let done: Vec<(String, String)> = sqlx::query_as("SELECT db, base FROM return_dbs").fetch_all(&pool).await?;
        if done.is_empty() || done.iter().any(|(_, b)| b != "primary-copy" && b != "none") {
            return anyhow::Ok(NoBase::No);
        }
        let started: i64 = sqlx::query_scalar(STARTED_RECORDS).fetch_one(&pool).await?;
        if started > 0 {
            return Ok(NoBase::No);
        }
        let clones: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM clones WHERE peer = ?1").bind(primary).fetch_one(&pool).await?;
        if clones > 0 {
            return Ok(NoBase::No);
        }
        // As `needs_compute`, from the rows already read.
        let waiting = super::shared::shared_names().any(|db| ws.join("memory").join(db).exists() && !done.iter().any(|(d, b)| d == db && b != "none"));
        Ok(if waiting { NoBase::Waiting } else { NoBase::Yes })
    }
    .await;
    pool.close().await;
    r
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
    pool.close().await;
    let _lock = super::state::role_lock(ws)?;
    anyhow::ensure!(super::role::load(ws).ok().flatten().and_then(|s|super::role::verified(local,&s).ok()).is_some_and(|a|a.primary.as_deref()==Some(local.node.as_str())),"the role changed before superseding the return");
    abandon_end_for_promotion_locked(ws)?;
    let mut connection = super::switch::synchronous_store(ws)?;
    let transaction = connection.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    let n = transaction.execute(
        "UPDATE change_records SET state = 'closed', reason = 'superseded: this node was named and serves' WHERE state IN ('open', 'waiting')",
        [],
    )?;
    transaction.execute("DELETE FROM change_records", [])?;
    transaction.execute("DELETE FROM return_dbs", [])?;
    transaction.commit()?;
    drop(connection);
    let _ = std::fs::remove_dir_all(ws.join(RETURN_BASE_DIR));
    let _ = std::fs::remove_dir_all(ws.join(COMPARE_DIR));
    let _ = std::fs::remove_dir_all(ws.join(NEED_COPY_DIR));
    super::state::end_return_locked(ws, local)?;
    let _=std::fs::remove_file(ws.join(UNCERTAIN_FILE));
    let _=std::fs::remove_file(ws.join(RETURN_SENT_FILE));
    let _=std::fs::remove_file(ws.join("memory/swarm/return-context.json"));
    let _=std::fs::remove_file(ws.join("memory/swarm/return-context-v2.json"));
    tracing::info!(closed = n, "swarm return: named while returning; open records superseded, the return ended");
    Ok(n as u64)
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

/// The end of the return, under the role lock: old files snapshotted,
/// the returning state and the marks cleared, the moved databases listed as
/// waiting for their next clone.
async fn finish(ws: &Path, local: &Local, stop: &(dyn Fn(EndStep) -> Result<()> + Send + Sync), acknowledged: Option<(&str,u64)>, returning: &super::state::Returning) -> Result<bool> {
    let pool = super::store::open(ws).await?;
    pool.close().await;
    finish_locked(ws, local, stop, acknowledged, returning)
}

fn finish_locked(ws: &Path, local: &Local, stop: &dyn Fn(EndStep) -> Result<()>, acknowledged: Option<(&str,u64)>, returning: &super::state::Returning) -> Result<bool> {
    // Fix round of S10, M4: the last step is journalled. Before the first
    // rename, under the role lock, the journal names the folder and every
    // database to move, and the awaiting list gets them (merged, never
    // overwritten). A crash anywhere after it is completed by the next run
    // from the journal; "may be primary" waits for every listed database's
    // verified clone.
    let _lock = super::state::role_lock(ws)?;
    if super::state::returning(ws)?.as_ref() != Some(returning) {
        return Ok(false);
    }
    if super::role::load(ws).ok().flatten().and_then(|s|super::role::verified(local,&s).ok()).is_some_and(|a|a.primary.as_deref()==Some(local.node.as_str())) {
        abandon_end_for_promotion_locked(ws)?;
        return Ok(false);
    }
    let jpath = ws.join(END_JOURNAL);
    let j: ReturnEndJournal = match std::fs::read(&jpath).ok().and_then(|b| serde_json::from_slice::<ReturnEndJournal>(&b).ok()) {
        Some(j) => {
            if let Some((primary, term)) = &j.primary {
                let stored = super::role::load(ws).map_err(anyhow::Error::msg)?.context("missing current role answer")?;
                let answer = super::role::verified(local, &stored).map_err(|e| anyhow::anyhow!(e.why))?;
                anyhow::ensure!(answer.term == *term && answer.primary.as_deref() == Some(primary.as_str()), "the return journal's primary changed");
            }
            j
        }
        None => {
            let (primary, term) = acknowledged.context("missing return acknowledgement")?;
            let stored = super::role::load(ws).map_err(anyhow::Error::msg)?.context("missing current role answer")?;
            let answer = super::role::verified(local, &stored).map_err(|e| anyhow::anyhow!(e.why))?;
            if answer.term != term || answer.primary.as_deref() != Some(primary) {
                anyhow::bail!("the primary changed before the return could finish");
            }
            let j = ReturnEndJournal {
                stamp: format!("{}-{}",chrono::Utc::now().format("%Y%m%dT%H%M%SZ"),uuid::Uuid::new_v4().simple()),
                dbs: super::shared::shared_names().filter(|db| ws.join("memory").join(db).exists()).map(String::from).collect(),
                primary: Some((primary.to_owned(), term)),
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
    stop(EndStep::Journal)?;
    // The files are replaced: this node's keys of the old files name other
    // rows from now on (once per journal).
    let generation=generation_of(ws);
    let old_generation=if generation.stamp==j.stamp {generation.gen.saturating_sub(1)} else {generation.gen};
    let archived_identity=format!("{}@{old_generation}",local.node);
    let dir = ws.join(RETURNED_DIR).join(&j.stamp);
    std::fs::create_dir_all(&dir)?;
    let mut connection = super::switch::synchronous_store(ws)?;
    if !dir.join("records.json").exists() {
        let mut query = connection.prepare("SELECT record, state, reason, answer FROM change_records ORDER BY at_wall")?;
        let all = query.query_map([], |row| Ok((
            row.get::<_, String>(0)?, row.get::<_, String>(1)?,
            row.get::<_, Option<String>>(2)?, row.get::<_, Option<String>>(3)?,
        )))?.collect::<rusqlite::Result<Vec<_>>>()?;
        std::fs::write(dir.join("records.json"), serde_json::to_vec_pretty(&all)?)?;
    }
    for db in &j.dbs {
        let file = ws.join("memory").join(db);
        let archived = dir.join(db);
        if !file.exists() && archived.exists() {
            // A legacy unfinished journal may already have moved this
            // file. Restore a consistent serving snapshot before resuming.
            let restore = ws.join("memory").join(format!(".{db}.return-restore"));
            if restore.exists() { std::fs::remove_file(&restore)?; }
            let reader = rusqlite::Connection::open_with_flags(&archived, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)?;
            reader.execute("VACUUM INTO ?1", [restore.to_str().context("non-UTF-8 return restore path")?])?;
            std::fs::rename(restore, &file)?;
            crate::memory_files::log_apply_db(&file);
        }
        if file.exists() {
            // Keep the serving file until a verified clone atomically
            // replaces it. Stamp its existing identities before this
            // machine advances to the next identity generation.
            stamp_origins_sync(&file, &archived_identity)?;
            if !archived.exists() {
                let snapshot = dir.join(format!(".{db}.snapshot"));
                match std::fs::remove_file(&snapshot) {
                    Ok(()) => {}
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                    Err(e) => return Err(e.into()),
                }
                let reader = rusqlite::Connection::open_with_flags(&file, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)?;
                reader.execute("VACUUM INTO ?1", [snapshot.to_str().context("non-UTF-8 return snapshot path")?])?;
                std::fs::rename(snapshot, archived)?;
            }
        }
        stop(EndStep::ArchivedDb)?;
    }
    bump_generation(ws,&j.stamp)?;
    let transaction = connection.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    transaction.execute("DELETE FROM change_records", [])?;
    transaction.execute("DELETE FROM return_dbs", [])?;
    transaction.commit()?;
    drop(connection);
    let _ = std::fs::remove_dir_all(ws.join(COMPARE_DIR));
    let _ = std::fs::remove_dir_all(ws.join(RETURN_BASE_DIR));
    let _ = std::fs::remove_dir_all(ws.join(NEED_COPY_DIR));
    super::state::end_return_locked(ws, local)?;
    stop(EndStep::Cleared)?;
    std::fs::remove_file(&jpath)?;
    prune_returned(ws, local);
    let _=std::fs::remove_file(ws.join(UNCERTAIN_FILE));
    let _=std::fs::remove_file(ws.join(RETURN_SENT_FILE));
    let _=std::fs::remove_file(ws.join("memory/swarm/return-context.json"));
    let _=std::fs::remove_file(ws.join("memory/swarm/return-context-v2.json"));
    Ok(true)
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
    /// The owning store's final-state predicate, also used when offering
    /// reconciliation decisions. A final row cannot be deleted or reopened.
    fn final_state(&self, _table: &str, _row: &Map<String, Value>) -> bool { false }
    fn floor(&self,table:&str,before:Option<&Map<String,Value>>,after:Option<&Map<String,Value>>)->std::result::Result<(),String> {
        terminal_floor(self.db(),table,before,after,&|r|self.final_state(table,r))
    }
    /// Apply `rec` under `rule` in one transaction; `Err` is the owning
    /// module's refusal (the record stays open with it).
    async fn apply(&self, ws: &Path, rec: &ChangeRecord, rule: Rule) -> std::result::Result<Applied, String>;
}

/// Terminal-state floor for decisions and undo. The actual write checks
/// this again after BEGIN IMMEDIATE, against the current row.
pub fn check_floor(db: &str, table: &str, before: Option<&Map<String, Value>>, after: Option<&Map<String, Value>>) -> std::result::Result<(), String> {
    let owner=registry().lock().unwrap_or_else(|e|e.into_inner()).iter().find(|a|a.db()==db).cloned();
    if let Some(owner)=owner {return owner.floor(table,before,after);}
    let final_state = |row: &Map<String, Value>| {
        match db {
            "tasks.db" => crate::tasks::swarm_final_state(table,row),
            "work.db" => crate::work::store::swarm_final_state(table,row),
            "whatsapp.db" | "jobs.db" => crate::whatsapp_queue::swarm_final_state(db,table,row),
            _ => false,
        }
    };
    terminal_floor(db,table,before,after,&final_state)
}

/// The owning store defines finality; the same declared later-state order
/// also prevents moving between final states in the wrong direction (for
/// example sent -> failed, or done -> interrupted).
pub fn terminal_floor(db:&str,table:&str,before:Option<&Map<String,Value>>,after:Option<&Map<String,Value>>,final_state:&dyn Fn(&Map<String,Value>)->bool)->std::result::Result<(),String> {
    if !before.is_some_and(final_state){return Ok(());}
    let backwards=match rules::rule_of(db,table).map(|r|r.rule) {
        Some(Rule::LaterState(Order::Status{column,states}))=>{
            let rank=|row:Option<&Map<String,Value>>|rules::rank(states,row.and_then(|r|r.get(column)).and_then(|v|v.as_str()));
            rank(after)<rank(before)
        },_=>false,
    };
    if !after.is_some_and(final_state) || backwards {Err(format!("terminal-state floor: {db}:{table} cannot be deleted or moved from a final state to an earlier state"))}else{Ok(())}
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
        "attention.db" => crate::attention::apply_change(ws, rec, rule).await,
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
    let _lock=super::state::role_lock(ws).map_err(|e|(500,e.to_string()))?;
    let permit=super::gate::permit(ws,&super::gate::Action::read()).map_err(|r|(409,format!("not-primary: {}",r.text())))?;
    let stored=super::role::load(ws).ok().flatten().ok_or((409,"no stored answer".into()))?;
    let answer=super::role::verified(&local,&stored).map_err(|e|(409,e.why))?;
    if answer.primary.as_deref()!=Some(local.node.as_str()) || permit.term()!=answer.term {return Err((409,"this node has not stored its promotion".into()));}
    let mut unknown = promotion_manifest(ws, answer.term, &[]);
    for state in unknown.databases.values_mut() {
        *state = swarm_proto::wire::TakeOverDatabase::Unknown;
    }
    let manifest=std::fs::read(ws.join(TAKE_OVER_FILE)).ok().and_then(|b|serde_json::from_slice::<TakeOverManifest>(&b).ok()).filter(|m|m.term==answer.term).unwrap_or(unknown);
    let key = swarm_proto::keys::SigningKey::load(&crate::config::expand_home(&local.cfg.key_file)).map_err(|e| (500, format!("the reporter key: {e}")))?;
    let t = swarm_proto::wire::TakeOver { node:local.node.clone(),to:to.into(),instance_kind:local.instance,term:manifest.term,hashes:manifest.hashes,databases:manifest.databases };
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

async fn possible_delayed_reply_duplicate(ws: &Path, record: &ChangeRecord) -> bool {
    if record.db != "whatsapp.db" || record.table != "outbound_queue" || record.op != Op::Insert {
        return false;
    }
    let Some(row) = record.after.as_ref() else { return false };
    let text = |field: &str| row.get(field).and_then(Value::as_str);
    if text("source") != Some("chat-reply") || text("status") != Some("pending") { return false; }
    let Some(quote) = text("quoted_json").and_then(|value| serde_json::from_str::<Value>(value).ok()) else { return false };
    let (Some(chat), Some(message), Some(body)) = (
        quote.pointer("/key/remoteJid").and_then(Value::as_str),
        quote.pointer("/key/id").and_then(Value::as_str),
        text("body"),
    ) else { return false };
    let path = ws.join("memory/whatsapp.db");
    if !path.exists() { return false; }
    let Ok(pool) = crate::db::open_read_only(&path).await else { return false };
    let found = sqlx::query_scalar::<_, bool>(
        "SELECT EXISTS(SELECT 1 FROM outbound_queue
         WHERE source='chat-reply' AND status='sent' AND body<>?3
         AND json_extract(CASE WHEN json_valid(quoted_json) THEN quoted_json END, '$.key.remoteJid')=?1
         AND json_extract(CASE WHEN json_valid(quoted_json) THEN quoted_json END, '$.key.id')=?2)"
    ).bind(chat).bind(message).bind(body).fetch_one(&pool).await.unwrap_or(false);
    pool.close().await;
    found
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
    if let Err(r) = {
        #[cfg(test)]
        let permit = super::gate::permit_with(ws, &local, &swarm_proto::clock::SystemClock, &super::gate::Action { kind: super::gate::ActionKind::ForwardedCommand, max });
        #[cfg(not(test))]
        let permit = super::gate::permit_for(&super::gate::Action { kind: super::gate::ActionKind::ForwardedCommand, max });
        permit
    } {
        return Err((409, format!("not-primary: this node has no permit: {}", r.text())));
    }
    if rec.transfer.is_some() || !super::forward::valid_id(&rec.id) || super::shared::shared_name(&rec.db).is_none() {
        return Err((403, "not a change record of a shared database".into()));
    }
    let Some(table_rule) = rules::rule_of(&rec.db, &rec.table).map(|r| r.rule).filter(|r| r.sends()) else {
        return Err((403, format!("{}:{} takes no records (its rule does not send)", rec.db, rec.table)));
    };
    if rec.return_generation != 0
        && (local.instance != swarm_proto::wire::InstanceKind::Test || rec.return_term.is_none_or(|term| term > a.term))
    {
        return Err((403, "invalid return generation".into()));
    }
    let _return_lock = if local.instance == swarm_proto::wire::InstanceKind::Test {
        if let Some(term) = rec.return_scope().map_err(|error| (400, error.to_string()))? {
            let lock = test_return_lock(ws, from, term)?;
            let pool = super::store::open(ws).await.map_err(|error| (500, error.to_string()))?;
            let discarded: bool = sqlx::query_scalar(
                "SELECT EXISTS(SELECT 1 FROM returns WHERE node = ?1 AND term = ?2 AND closed_reason = ?3)",
            ).bind(from).bind(term).bind(DISCARDED).fetch_one(&pool).await.map_err(|error| (500, error.to_string()))?;
            if discarded {
                return Err((409, "the returning node discarded this return".into()));
            }
            Some(lock)
        } else {
            None
        }
    } else {
        None
    };
    let rule = table_rule.for_op(rec.op);
    validate_group(&rec,0,&mut 0).map_err(|why|(403,why))?;
    if !rec.dependencies.is_empty(){rec.for_agent=true;rec.operator_only=true;}
    if rec.operator_only && new_intake_at_promotion(ws, &local, &rec) {
        // Only the local current promotion can qualify this record for the
        // intake object rule. Preserve the sender's classification there.
        rec.operator_only = false;
    }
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
    // Review of the takeover fixes (F-O): a row whose de-duplication key the
    // primary already holds is the same row (the same message, the same
    // event): decided by code, the primary's row kept, no record for the
    // agent or the operator.
    let dedup = dedup_taken(ws, &rec).await.map_err(|e| (500, format!("reading the de-duplication key: {e:#}")))?;
    let (outcome, reason, new_id) = if dedup {
        ("already", None, None)
    } else if rec.for_agent || rule == Rule::Agent {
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
    if matches!(outcome, "applied" | "already") {
        receipt(ws, from, &rec, a.term).await.map_err(|e| (500, format!("could not record the return receipt: {e:#}")))?;
    }
    let reason = if matches!(outcome, "applied" | "already") && possible_delayed_reply_duplicate(ws, &rec).await {
        Some("possible-delayed-reply-duplicate".to_owned())
    } else {
        reason
    };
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

/// The de-duplication keys of the shared tables: a row with the same values
/// is the same row, whatever its id (a closed list; the stores deduplicate
/// by these keys).
pub const DEDUP_KEYS: &[(&str, &str, &[&str])] = &[
    ("whatsapp.db", "outbound_queue", &["dedup_key"]),
    ("work.db", "events", &["source", "external_id"]),
];

/// Whether `rec` inserts a row whose de-duplication key ([`DEDUP_KEYS`],
/// every part set) a row of this node's database already holds.
pub async fn dedup_taken(ws: &Path, rec: &ChangeRecord) -> Result<bool> {
    let Some(cols) = DEDUP_KEYS.iter().find(|(d, t, _)| *d == rec.db && *t == rec.table).map(|(_, _, c)| *c) else { return Ok(false) };
    let (Op::Insert, Some(after)) = (rec.op, rec.after.as_ref()) else { return Ok(false) };
    let by: Vec<(String, Value)> = cols.iter().map(|c| (c.to_string(), after.get(*c).cloned().unwrap_or(Value::Null))).collect();
    if by.iter().any(|(_, v)| v.is_null()) {
        return Ok(false);
    }
    let path = ws.join("memory").join(&rec.db);
    if !path.exists() {
        return Ok(false);
    }
    let pool = crate::db::open_read_only(&path).await?;
    let r = async {
        let mut c = pool.acquire().await?;
        anyhow::Ok(select_row(&mut c, &rec.table, &by).await?.is_some())
    }
    .await;
    pool.close().await;
    r
}

fn validate_group(rec:&ChangeRecord,depth:usize,count:&mut usize)->std::result::Result<(),String> {
    *count+=1;
    if depth>12 || *count>64{return Err("a dependency group exceeds its bounded size".into());}
    for parent in &rec.dependencies {
        if !super::forward::valid_id(&parent.id) || super::shared::shared_name(&parent.db).is_none() || parent.op!=Op::Insert || !rules::rule_of(&parent.db,&parent.table).is_some_and(|r|r.rule==Rule::PrimaryWins) {
            return Err("a dependency parent must be a snapshot of a listed, deliberately unsent table".into());
        }
        let declared=rules::refs_of(&rec.db,&rec.table).any(|r|r.target_db==parent.db && r.target_table==parent.table && rec.refs.iter().any(|value|value.column==r.column && value.target_db==parent.db && value.target_table==parent.table));
        if !declared{return Err("a dependency parent is not named by a declared reference of its child".into());}
        validate_group(parent,depth+1,count)?;
    }
    Ok(())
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
    apply_with_floor(pool,rec,rule,validate,&|before,after|check_floor(&rec.db,&rec.table,before,after)).await
}

pub async fn apply_with_floor(
    pool: &sqlx::SqlitePool,
    rec: &ChangeRecord,
    rule: Rule,
    validate: &(dyn Fn(&Map<String, Value>) -> std::result::Result<(), String> + Send + Sync),
    floor: &(dyn Fn(Option<&Map<String, Value>>,Option<&Map<String, Value>>) -> std::result::Result<(), String> + Send + Sync),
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
    check_columns(&rec_owned,&names)?;
    // Fix round of S10, H1, H5, H6: the references resolved to this node's
    // rows, and the row's identity from its origin.
    let mem_dir = pool.connect_options().get_filename().parent().map(Path::to_path_buf);
    ensure_origins(&mut conn).await.map_err(err)?;
    use sqlx::Connection;
    let mut conn = conn.begin_with("BEGIN IMMEDIATE").await.map_err(err)?;
    // Fix round of S10, H2 and L6: a record applied before is answered from
    // its stored outcome (with its id mapping), read inside this
    // transaction; a new outcome is stored in it.
    if let Some(done) = stored_outcome(&mut conn, &rec_owned.id).await.map_err(err)? {
        conn.rollback().await.map_err(err)?;
        return Ok(done);
    }
    let identity = prepare(&mut conn, mem_dir.as_deref(), &mut rec_owned, pk.first().map(|p| p.0.as_str())).await?;
    let rec = &rec_owned;
    if let Some(after) = &rec.after {
        validate(after)?;
    }
    let settled_advances = |row: &Map<String, Value>, after: &Map<String, Value>, column: &str, open: &[&str]| {
        let was = row.get(column).and_then(Value::as_str);
        let next = after.get(column).and_then(Value::as_str);
        next.is_some_and(|v| !open.contains(&v))
            && (was.is_some_and(|v| open.contains(&v))
                || (rec.db == "whatsapp.db" && rec.table == "pending_plans"
                    && was == Some("expired") && matches!(next, Some("applied" | "partial"))))
    };
    let mut matched_key = None;
    let mut r: std::result::Result<Applied, String> = async {
        // The existing row, by the record's key (or by every column when the
        // key is the rowid, which differs between nodes).
        let by: Map<String, Value> = if rec.key.contains_key("rowid") { rec.after.clone().or(rec.before.clone()).unwrap_or_default() } else { rec.key.clone() };
        let by: Vec<(String, Value)> = by.into_iter().filter(|(k, _)| names.contains(&k.as_str())).collect();
        let existing = select_row(&mut conn, &rec.table, &by).await.map_err(err)?;
        if let (Some(row),Some(here))=(&existing,&rec.here) {
            let key=pk.iter().filter_map(|c|row.get(&c.0).cloned().map(|v|(c.0.clone(),v))).collect();
            native_origin(&mut conn,&rec.table,&key,here).await.map_err(err)?;
        }
        let after = rec.after.clone().unwrap_or_default();
        if rule == Rule::Exact {
            let effective=rec.after.as_ref().map(|after| {let mut row=existing.clone().unwrap_or_default();row.extend(after.clone());row});
            floor(existing.as_ref(),effective.as_ref())?;
        }
        if let Rule::Versioned(columns) = rule {
            let version = after.get("version").and_then(Value::as_i64)
                .filter(|version| *version > 0).ok_or("invalid item version")?;
            let natural: Option<Vec<_>> = columns.iter().map(|column| {
                let value = after.get(*column).filter(|value| !value.is_null())?;
                Some((column.to_string(), value.clone()))
            }).collect();
            let natural_match = match natural {
                Some(key) => select_row(&mut conn, &rec.table, &key).await.map_err(err)?,
                None => None,
            };
            if let Some(row) = natural_match.or(existing) {
                if columns.iter().any(|column| row.get(*column) != after.get(*column)) {
                    return Err("the item's source identity changed".into());
                }
                let key: Map<_, _> = pk.iter().filter_map(|column| {
                    row.get(&column.0).cloned().map(|value| (column.0.clone(), value))
                }).collect();
                matched_key = Some(key.clone());
                if rec.table == "attention_items" && rec.op == Op::Update {
                    let before = rec.before.as_ref().ok_or("an attention edit needs its before-image")?;
                    let (merged, replaced) = crate::attention::merge_edit(before, &row, &after, version);
                    if merged != row {
                        validate(&merged)?;
                        update_row(&mut conn, &rec.table, &merged, &names, &key.clone().into_iter().collect::<Vec<_>>())
                            .await.map_err(err)?;
                    }
                    if !replaced.is_empty() {
                        sqlx::query("INSERT INTO attention_events VALUES (?, ?, 'replaced_by_return', ?, ?)")
                            .bind(format!("return:{}", rec.id))
                            .bind(key.get("id").and_then(Value::as_str))
                            .bind(chrono::Utc::now().to_rfc3339())
                            .bind(Value::Object(replaced).to_string())
                            .execute(&mut *conn).await.map_err(err)?;
                    }
                    return Ok(if merged == row { Applied::Already } else { Applied::Applied });
                }
                if row.get("version").and_then(Value::as_i64).is_some_and(|current| version > current) {
                    update_row(&mut conn, &rec.table, &after, &names, &key.into_iter().collect::<Vec<_>>())
                        .await.map_err(err)?;
                    return Ok(Applied::Applied);
                }
                return Ok(Applied::Already);
            }
            if identity || rec.op != Op::Insert {
                return Ok(Applied::Already);
            }
            insert_row(&mut conn, &rec.table, &after, &names, None).await.map_err(err)?;
            return Ok(Applied::Applied);
        }
        // A row whose origin is this node, or one applied here before from
        // the same origin, is that row (H5): never a new row; the rule
        // decides an update. A row removed here since is not brought back.
        if identity && rule != Rule::Exact {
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
                    if rec.op != Op::Delete && settled_advances(&row, &after, column, open) {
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
            if let Some(row)=select_row(&mut conn, &rec.table, &natural).await.map_err(err)? {
                if let Some(here)=&rec.here {
                    let key=pk.iter().filter_map(|c|row.get(&c.0).cloned().map(|v|(c.0.clone(),v))).collect();
                    native_origin(&mut conn,&rec.table,&key,here).await.map_err(err)?;
                }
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
            return match (rec.op, existing) {
                (Op::Delete, _) => Ok(Applied::Already),
                (_, None) => {
                    insert_row(&mut conn, &rec.table, &after, &names, None).await.map_err(err)?;
                    Ok(Applied::Applied)
                }
                (_, Some(row)) if settled_advances(&row, &after, column, open) => {
                    update_row(&mut conn, &rec.table, &after, &names, &by).await.map_err(err)?;
                    Ok(Applied::Applied)
                }
                (_, Some(_)) => Ok(Applied::Already),
            };
        }
        if rule == Rule::Exact {
            // Fix round of S11, H3: a record with a before-image (an undo)
            // applies only while the row is exactly that image (the row the
            // decision wrote), checked in this transaction.
            if let Some(b) = &rec.before {
                match &existing {
                    Some(row) if row == b => {}
                    Some(_) => return Err(ROW_CHANGED.into()),
                    None => return Err(ROW_GONE.into()),
                }
            }
            if existing.as_ref().is_some_and(|row| {
                rules::reopens_final(&rec.db, &rec.table, row, (rec.op != Op::Delete).then_some(&after))
            }) {
                return Err("a final state cannot be moved back".into());
            }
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
    // Natural-key matches also return the actual integer key and retain an
    // alias for the incoming origin, in this same transaction (F4).
    if r.is_ok() {
        if let Rule::KeptBy(columns) = rule {
            let after = rec.after.as_ref().cloned().unwrap_or_default();
            let natural: Vec<_> = columns.iter().map(|c| (c.to_string(), after.get(*c).cloned().unwrap_or(Value::Null))).collect();
            if let Some(row) = select_row(&mut conn, &rec.table, &natural).await.map_err(err)? {
                let key: Map<_,_> = pk.iter().filter_map(|c| row.get(&c.0).cloned().map(|v| (c.0.clone(),v))).collect();
                matched_key = Some(key);
            }
        }
    }
    if let (Ok(_), Some(key), [column]) = (&r, &matched_key, pk.as_slice()) {
        let name = &column.0;
        let old = rec.origin.as_ref().and_then(|origin| origin.key.get(name)).or_else(|| rec.key.get(name));
        if let (Some(old), Some(new)) = (old, key.get(name)) {
            if old != new {
                r = Ok(Applied::NewId { old: value_text(old), new: value_text(new) });
            }
        }
    }
    match &r {
        Ok(a) => {
            // The row's origin, beside it (H5): where a row this record added
            // or changed came from, kept as long as the database.
            if !identity {
                let local = matched_key.clone().or_else(|| match (a, pk.first()) {
                    (Applied::NewId { new, .. }, Some(p)) => {
                        let mut m = Map::new();
                        m.insert(p.0.clone(), new.parse::<i64>().map(Value::from).unwrap_or_else(|_| Value::from(new.clone())));
                        Some(m)
                    }
                    (Applied::Applied | Applied::Already, _) if !rec.key.contains_key("rowid") => Some(rec.key.clone()),
                    _ => None,
                });
                if let (Some(local), Some(o)) = (local, rec.origin.as_ref()) {
                    if rec.here.as_deref() != Some(o.node.as_str()) {
                        record_origin(&mut conn, &rec.table, &local, o, &rec.id).await.map_err(err)?;
                    }
                }
            }
            if rule == Rule::Exact && *a == Applied::Applied && rec.op != Op::Delete {
                let table = super::agent::DECISIONS_TABLE;
                let exists: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE name = ?1)")
                    .bind(table).fetch_one(&mut *conn).await.map_err(err)?;
                if exists {
                    let by: Vec<_> = rec.key.clone().into_iter().collect();
                    let image = select_row(&mut conn, &rec.table, &by).await.map_err(err)?
                        .ok_or_else(|| "the applied row has no after-image".to_string())?;
                    sqlx::query(&format!("UPDATE {table} SET inverse = json_set(inverse, '$.before', json(?2), '$.key', json(?3))
                                          WHERE json_extract(forward, '$.id') = ?1 AND inverse IS NOT NULL"))
                        .bind(&rec.id)
                        .bind(serde_json::to_string(&image).map_err(|e| e.to_string())?)
                        .bind(serde_json::to_string(&rec.key).map_err(|e| e.to_string())?)
                        .execute(&mut *conn).await.map_err(err)?;
                }
            }
            if let Some(transfer) = &rec.transfer {
                if rule != Rule::Exact || rec.op != Op::Insert || *a != Applied::Applied
                    || !matches!((rec.db.as_str(), rec.table.as_str()), ("work.db", "runs") | ("intake.db", "arrivals") | ("skill_learner.db", "auto_edits") | ("tasks.db", "tasks") | ("documents.db", "documents"))
                {
                    return Err("invalid object transfer head".into());
                }
                let id = rec.key.get("id").ok_or("missing transfer head id")?;
                let term = return_scope(transfer.term, rec.return_generation).map_err(|e| e.to_string())?;
                sqlx::query(&format!("CREATE TABLE IF NOT EXISTS {TRANSFERS} (
                    head {} PRIMARY KEY, node TEXT NOT NULL, term INTEGER NOT NULL,
                    record TEXT NOT NULL UNIQUE, completed_at INTEGER)",
                    if id.is_string() { "TEXT" } else { "INTEGER" }))
                    .execute(&mut *conn).await.map_err(err)?;
                let statement = format!("INSERT INTO {TRANSFERS} (head, node, term, record) VALUES (?1, ?2, ?3, ?4)");
                compare::bind_value(sqlx::query(&statement), id)
                    .bind(&transfer.node).bind(term).bind(&rec.id)
                    .execute(&mut *conn).await.map_err(err)?;
            }
            store_outcome(&mut conn, &rec.id, a).await.map_err(err)?;
            conn.commit().await.map_err(err)?;
        }
        Err(_) => {
            conn.rollback().await.map_err(err)?;
        }
    }
    r
}

fn origins_schema() -> [String; 3] {
    let t = rules::ORIGINS_TABLE;
    [
        format!("CREATE TABLE IF NOT EXISTS {t} (tbl TEXT NOT NULL, key TEXT NOT NULL, origin_node TEXT NOT NULL,
            origin_key TEXT NOT NULL, record TEXT NOT NULL, at_wall INTEGER NOT NULL, PRIMARY KEY (tbl, key))"),
        format!("CREATE INDEX IF NOT EXISTS {t}_by_origin ON {t} (tbl, origin_node, origin_key)"),
        format!("CREATE TABLE IF NOT EXISTS {} (tbl TEXT NOT NULL, origin_node TEXT NOT NULL, origin_key TEXT NOT NULL,
            key TEXT NOT NULL, PRIMARY KEY(tbl,origin_node,origin_key))", rules::ALIASES_TABLE),
    ]
}

/// The row-origins table of a shared database (fix round of S10, H5).
pub async fn ensure_origins(conn: &mut sqlx::SqliteConnection) -> sqlx::Result<()> {
    for ddl in origins_schema() {
        sqlx::query(&ddl).execute(&mut *conn).await?;
    }
    Ok(())
}

fn insert_origin_sql() -> String {
    format!("INSERT INTO {} (tbl, key, origin_node, origin_key, record, at_wall) VALUES (?1, ?2, ?3, ?4, ?5, ?6)
             ON CONFLICT(tbl, key) DO NOTHING", rules::ORIGINS_TABLE)
}

/// Record that `table`'s row `key` here came from `origin` (in the caller's
/// transaction).
pub async fn record_origin(conn: &mut sqlx::SqliteConnection, table: &str, key: &Map<String, Value>, origin: &Origin, record: &str) -> sqlx::Result<()> {
    sqlx::query(&insert_origin_sql())
    .bind(table)
    .bind(serde_json::to_string(key).unwrap_or_default())
    .bind(&origin.node)
    .bind(serde_json::to_string(&origin.key).unwrap_or_default())
    .bind(record)
    .bind(chrono::Utc::now().timestamp_millis())
    .execute(&mut *conn)
    .await?;
    sqlx::query(&format!("INSERT INTO {} (tbl,origin_node,origin_key,key) VALUES(?1,?2,?3,?4) ON CONFLICT(tbl,origin_node,origin_key) DO UPDATE SET key=excluded.key", rules::ALIASES_TABLE))
        .bind(table).bind(&origin.node).bind(serde_json::to_string(&origin.key).unwrap_or_default()).bind(serde_json::to_string(key).unwrap_or_default()).execute(&mut *conn).await?;
    Ok(())
}

async fn native_origin(conn:&mut sqlx::SqliteConnection,table:&str,key:&Map<String,Value>,here:&str)->sqlx::Result<()> {
    if key.is_empty(){return Ok(());}
    let exists:Option<i64>=sqlx::query_scalar(&format!("SELECT 1 FROM {} WHERE tbl=?1 AND key=?2",rules::ORIGINS_TABLE)).bind(table).bind(serde_json::to_string(key).unwrap()).fetch_optional(&mut *conn).await?;
    if exists.is_none(){record_origin(conn,table,key,&Origin{node:here.into(),key:key.clone()},"native").await?;}
    Ok(())
}

/// This node's key of the row that came from `origin`, if one did.
async fn mapped(conn: &mut sqlx::SqliteConnection, table: &str, origin: &Origin) -> sqlx::Result<Option<Map<String, Value>>> {
    let alias: Option<String> = sqlx::query_scalar(&format!("SELECT key FROM {} WHERE tbl=?1 AND origin_node=?2 AND origin_key=?3",rules::ALIASES_TABLE))
        .bind(table).bind(&origin.node).bind(serde_json::to_string(&origin.key).unwrap_or_default()).fetch_optional(&mut *conn).await.or_else(|e|if e.to_string().contains("no such table"){Ok(None)}else{Err(e)})?;
    if let Some(k)=alias { return Ok(serde_json::from_str(&k).ok()); }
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
            // Aliases retain tombstones. A mapping is not evidence that its
            // target row still exists, especially across databases without
            // SQLite foreign keys. Refuse rather than install a dangling key.
            let target=mem_dir.map(|d|d.join(&r.target_db)).filter(|p|p.exists()).ok_or_else(||format!("reference target database {} is absent",r.target_db))?;
            let target_pk=target_pk(&target,&r.target_table).await.ok_or_else(||format!("{}:{} has no single reference key",r.target_db,r.target_table))?;
            let exists=if r.target_db==rec.db {compare::row_by(conn,&r.target_table,&target_pk,&v).await.is_some()}else{
                let mut target_conn=compare::open_ro(&target).await.map_err(|e|format!("{e:#}"))?;
                let exists=compare::row_by(&mut target_conn,&r.target_table,&target_pk,&v).await.is_some();
                use sqlx::Connection;target_conn.close().await.ok();exists
            };
            if !exists{return Err(format!("reference target no longer exists ({}:{})",r.target_db,r.target_table));}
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

/// Fix round of S11, H1: this node's key value of `db`:`table`'s row whose
/// origin is `node`'s key `key` (the node itself names its own rows).
pub async fn local_key_of(ws: &Path, db: &str, table: &str, node: &str, key: &Value) -> Option<Value> {
    let path = ws.join("memory").join(db);
    let pk = target_pk(&path, table).await?;
    if Local::load(ws).ok().map(|l| identity(ws, &l.node)).as_deref() == Some(node) {
        return Some(key.clone());
    }
    let mut k = Map::new();
    k.insert(pk.clone(), key.clone());
    let mut c = compare::open_ro(&path).await.ok()?;
    let m = mapped(&mut c, table, &Origin { node: node.to_string(), key: k }).await.ok().flatten();
    use sqlx::Connection;
    c.close().await.ok();
    m.and_then(|m| m.get(&pk).cloned())
}

async fn target_pk(path: &Path, table: &str) -> Option<String> {
    let mut c = compare::open_ro(path).await.ok()?;
    let pk: Vec<String> = sqlx::query_scalar(&format!("SELECT name FROM pragma_table_info('{table}') WHERE pk > 0")).fetch_all(&mut c).await.ok()?;
    use sqlx::Connection;
    c.close().await.ok();
    (pk.len() == 1).then(|| pk[0].clone())
}

/// Fix round of S11, H3: why an undo is refused.
pub const ROW_CHANGED: &str = "the row changed since the decision";
pub const ROW_GONE: &str = "the row the decision wrote is gone";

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

/// No unknown field is silently filtered out by an owning applier.
pub fn check_columns(rec:&ChangeRecord,names:&[&str])->std::result::Result<(),String> {
    let unknown:std::collections::BTreeSet<_>=rec.after.iter().flat_map(|row|row.keys()).chain(rec.key.keys()).filter(|name|!names.contains(&name.as_str()) && !(name.as_str()=="rowid" && rec.key.contains_key("rowid"))).cloned().collect();
    if unknown.is_empty(){Ok(())}else{Err(format!("unsupported-column: {}:{} does not know {}",rec.db,rec.table,unknown.into_iter().collect::<Vec<_>>().join(", ")))}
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

/// Stamp new native rows in the serving file before making candidates.
pub async fn stamp_serving_origins(ws: &Path, db: &'static str) -> Result<()> {
    let ws = ws.to_path_buf();
    tokio::task::spawn_blocking(move || {
        let local = super::role::Local::load(&ws)?;
        let _role = super::state::role_lock(&ws)?;
        let _permit = super::gate::permit(&ws, &super::gate::Action::read())
            .map_err(|why| anyhow::anyhow!("{}", why.text()))?;
        stamp_origins_sync(&ws.join("memory").join(db), &identity(&ws, &local.node))
    }).await?
}

fn stamp_origins_sync(path: &Path, node: &str) -> Result<()> {
    anyhow::ensure!(path.is_file(), "the origin snapshot is missing");
    crate::restore_gate::admit_db(path)?;
    let mut conn = rusqlite::Connection::open_with_flags(path, rusqlite::OpenFlags::SQLITE_OPEN_READ_WRITE)?;
    conn.busy_timeout(Duration::from_secs(5))?;
    let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    for ddl in origins_schema() {
        tx.execute(&ddl, [])?;
    }
    {
        let mut tables = tx.prepare(
            "SELECT name FROM sqlite_master WHERE type = 'table' AND (sql IS NULL OR sql NOT LIKE 'CREATE VIRTUAL%') ORDER BY name",
        )?;
        for name in tables.query_map([], |row| row.get::<_, String>(0))? {
            let name = name?;
            if super::rules::ignored(&name)
                || super::rules::rule_of(path.file_name().and_then(|s| s.to_str()).unwrap_or(""), &name).is_some_and(|t| !t.rule.sends())
                || !name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
            {
                continue;
            }
            let mut key_columns = tx.prepare("SELECT name FROM pragma_table_info(?1) WHERE pk > 0 ORDER BY name")?;
            let keys = key_columns.query_map([&name], |row| row.get::<_, String>(0))?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            if keys.is_empty() {
                continue;
            }
            let arguments = keys.iter().map(|key| {
                let literal = key.replace('\'', "''");
                let col = format!("\"{}\"", key.replace('"', "\"\""));
                format!("'{literal}', CASE WHEN typeof({col})='blob' THEN json_object('$blob',lower(hex({col}))) ELSE {col} END")
            }).collect::<Vec<_>>().join(", ");
            let origins = rules::ORIGINS_TABLE;
            tx.execute(&format!(
                "INSERT INTO {origins}(tbl,key,origin_node,origin_key,record,at_wall)
                 SELECT ?1, key, ?2, key, 'native', 0
                 FROM (SELECT json_object({arguments}) AS key FROM \"{name}\") AS native
                 WHERE NOT EXISTS (SELECT 1 FROM {origins} o WHERE o.tbl=?1 AND o.key=native.key)
                 ON CONFLICT(tbl,key) DO NOTHING"
            ), rusqlite::params![name, node])?;
        }
    }
    tx.commit()?;
    Ok(())
}

/// Abandon a partial return-end before admitting a promotion. Missing
/// serving files are restored from the journal's archive; a serving file
/// that already exists is never overwritten. Archives and decision evidence
/// remain available under the normal returned-file retention policy.
/// Caller holds the role lock; no network or child process is involved.
pub fn abandon_end_for_promotion_locked(ws:&Path)->Result<()> {
    let path=ws.join(END_JOURNAL);
    let Some(bytes) = std::fs::read(&path).ok() else {
        // Upgrade an instance that finished a legacy move-before-clone.
        // The generation records the exact last archive.
        let waiting = awaiting(ws);
        if waiting.is_empty() { return Ok(()) }
        let archive = ws.join(RETURNED_DIR).join(generation_of(ws).stamp);
        for db in &waiting {
            anyhow::ensure!(super::shared::shared_name(db).is_some(), "unknown database awaiting a clone");
            let serving = ws.join("memory").join(db);
            if !serving.exists() {
                std::fs::rename(archive.join(db), &serving)
                    .with_context(|| format!("restoring the prior serving database {db} from the recorded return"))?;
                crate::memory_files::log_apply_db(&serving);
            }
        }
        super::role::write_private(&ws.join(AWAITING_FILE), b"[]")?;
        return Ok(());
    };
    #[derive(Deserialize)] struct End {stamp:String,dbs:Vec<String>}
    let end:End=serde_json::from_slice(&bytes)?;
    anyhow::ensure!(!end.stamp.is_empty() && end.stamp.chars().all(|c|c.is_ascii_alphanumeric()||c=='-'),"invalid return journal folder");
    let archive=ws.join(RETURNED_DIR).join(&end.stamp);
    for db in &end.dbs {
        anyhow::ensure!(super::shared::shared_name(db).is_some(),"unknown return journal database");
        // Main file and sidecars belong together. Never bring an old log
        // beside a newer serving main file.
        if !ws.join("memory").join(db).exists() {
            for suffix in ["","-wal","-shm","-journal"] {
                let from=archive.join(format!("{db}{suffix}"));
                if from.exists(){std::fs::rename(from,ws.join("memory").join(format!("{db}{suffix}")))?;}
            }
            crate::memory_files::log_apply_db(&ws.join("memory").join(db));
        }
    }
    let waiting:Vec<_>=awaiting(ws).into_iter().filter(|db|!end.dbs.contains(db)).collect();
    super::role::write_private(&ws.join(AWAITING_FILE),&serde_json::to_vec(&waiting)?)?;
    super::role::write_private(&ws.join("memory/swarm/abandoned-return-end.json"),&bytes)?;
    std::fs::remove_file(path)?;
    Ok(())
}

/// A known origin is a row already held here, including its tombstone.
pub async fn resolve_origin_key(ws:&Path,rec:&ChangeRecord)->Result<Option<Map<String,Value>>> {
    let Some(origin)=&rec.origin else {return Ok(None)};
    if Local::load(ws).ok().is_some_and(|l|identity(ws,&l.node)==origin.node){return Ok(Some(origin.key.clone()));}
    let path=ws.join("memory").join(&rec.db);
    if !path.exists(){return Ok(None);}
    let mut c=compare::open_ro(&path).await?;
    let key=mapped(&mut c,&rec.table,origin).await?;
    use sqlx::Connection;c.close().await?;
    Ok(key)
}

/// An inverse must leave no later dependent row dangling. Include references
/// in other databases and references whose keys are encoded in text.
pub async fn check_group_inverse(ws: &Path, root: &ChangeRecord) -> Result<()> {
    use sqlx::Connection;
    if root.dependencies.is_empty() {
        return Ok(());
    }
    fn members<'a>(record: &'a ChangeRecord, list: &mut Vec<&'a ChangeRecord>) {
        list.push(record);
        for dependency in &record.dependencies {
            members(dependency, list);
        }
    }
    let mut group = Vec::new();
    members(root, &mut group);
    for removed in group.iter().filter(|r| r.op == Op::Delete) {
        let Some(target) = removed.key.values().next().filter(|_| removed.key.len() == 1) else { continue };
        for reference in rules::REFS.iter().filter(|r| r.target_db == removed.db && r.target_table == removed.table) {
            let path = ws.join("memory").join(reference.db);
            if !path.exists() { continue; }
            let mut conn = compare::open_ro(&path).await?;
            let cols: Vec<String> = sqlx::query_scalar("SELECT name FROM pragma_table_info(?1)")
                .bind(reference.table).fetch_all(&mut conn).await?;
            if !cols.iter().any(|column| column == reference.column) { continue; }
            let key: Vec<String> = sqlx::query_scalar("SELECT name FROM pragma_table_info(?1) WHERE pk > 0 ORDER BY pk")
                .bind(reference.table).fetch_all(&mut conn).await?;
            let key = if key.is_empty() { vec!["rowid".to_owned()] } else { key };
            let rows = compare::rows(&mut conn, reference.table, &key, key == ["rowid"]).await?;
            conn.close().await?;
            for (_, (key, mut row)) in rows {
                if let Some(inverse) = group.iter().find(|r| r.db == reference.db && r.table == reference.table && r.key == key) {
                    if inverse.op == Op::Delete { continue; }
                    if let Some(after) = &inverse.after { row.extend(after.clone()); }
                }
                if reference.when.is_some_and(|(column, value)| row.get(column).and_then(Value::as_str) != Some(value)) { continue; }
                let Some(raw) = row.get(reference.column).filter(|value| !value.is_null()) else { continue };
                let hit = reference_ids(reference.form, raw).contains(target);
                anyhow::ensure!(!hit, "{}:{} still refers to {}:{}", reference.db, reference.table, removed.db, removed.table);
            }
        }
    }
    Ok(())
}

/// A dependency group's plan is stored by the operator journal before its
/// first effect. Forward application is parent first; undo is child first.
/// Every member still uses its owning module and transaction's outcome id.
pub fn apply_record_group<'a>(ws:&'a Path,rec:&'a ChangeRecord,inverse:bool)->std::pin::Pin<Box<dyn std::future::Future<Output=std::result::Result<Applied,String>>+Send+'a>> {
    Box::pin(async move {
        if inverse {
            let result=apply_record_exact(ws,rec).await?;
            for parent in rec.dependencies.iter().rev(){apply_record_group(ws,parent,true).await?;}
            Ok(result)
        } else {
            for parent in &rec.dependencies {apply_record_group(ws,parent,false).await?;}
            apply_record_exact(ws,rec).await
        }
    })
}
