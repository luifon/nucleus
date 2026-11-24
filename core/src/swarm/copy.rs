//! The rare cases, rule A (operator decision of 2026-11-23): a node that has
//! never received a confirmed copy of the primary's data is never named
//! primary; the first node of an installation gets its starting state from
//! one explicit operator command (`nucleus swarm genesis`).
//!
//! The record is `memory/swarm/copy.json` (mode 0600, this node's name). It
//! is written only by:
//! - the copy check ([`check`]), after a stored answer that names another
//!   node P: every shared database that P holds was received from P (the
//!   `received` rows of `swarm.db clones`, written after the verified
//!   install). Which databases P holds comes from P's signed take-over
//!   manifest (`absent` ones are not required), fetched only when not every
//!   shared database has such a row;
//! - [`genesis`], from the operator's terminal;
//! - the one-time upgrade [`migrate`], from the node's role history.
//!
//! No code removes it. A node without a valid record reports
//! `working = false` with `copy = missing` ([`apply`]); the decider names
//! only working nodes. `memory/swarm/` is denied to every session kind.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use swarm_proto::wire::{self, Answer, CopyState, NodeState, TakeOverDatabase};

use super::role::{self, Local};

pub const COPY_FILE: &str = "memory/swarm/copy.json";
/// The result of the one-time upgrade migration (written once).
pub const MIGRATION_FILE: &str = "memory/swarm/copy-migration.json";
const FORMAT: u32 = 1;

/// How the record came to be.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Kind {
    /// Every shared database the primary holds was received from it.
    Clone,
    /// The operator declared this node's data the installation's origin.
    Genesis,
    /// The upgrade from a build before rule A, from the role history.
    Migration,
}

impl Kind {
    pub fn word(self) -> &'static str {
        match self {
            Kind::Clone => "clone",
            Kind::Genesis => "genesis",
            Kind::Migration => "migration",
        }
    }
}

/// The record.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CopyRecord {
    pub format: u32,
    /// This node (`[nodes] name`); a record of another name is not valid.
    pub node: String,
    pub kind: Kind,
    /// The primary the clone came from.
    pub from: Option<String>,
    /// That primary's term.
    pub term: Option<u64>,
    pub at_wall: i64,
    /// The shared databases the record covers.
    pub dbs: Vec<String>,
    /// For a migration: the role history it was made from.
    pub evidence: Option<String>,
}

/// This node's state.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum State {
    Confirmed(CopyRecord),
    Missing,
    /// A file exists but is not a valid record (the cause).
    Unreadable(String),
}

impl State {
    pub fn eligible(&self) -> bool {
        matches!(self, State::Confirmed(_))
    }
    pub fn wire(&self) -> CopyState {
        if self.eligible() {
            CopyState::Confirmed
        } else {
            CopyState::Missing
        }
    }
}

/// The fix, in one code-owned sentence.
pub const FIX: &str = "it gets one from the primary's clones by itself; on the first node of an installation, run 'nucleus swarm genesis' on the machine whose data is the origin";

/// This node's record, checked: a regular file (no link), mode 0600, owned
/// by this process's user, well formed, of this node.
pub fn state(ws: &Path, node: &str) -> State {
    use std::os::unix::fs::MetadataExt;
    let path = ws.join(COPY_FILE);
    let meta = match std::fs::symlink_metadata(&path) {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return State::Missing,
        Err(e) => return State::Unreadable(format!("it cannot be read: {e}")),
    };
    if !meta.file_type().is_file() {
        return State::Unreadable("it is not a regular file".into());
    }
    if meta.mode() & 0o7777 != 0o600 {
        return State::Unreadable(format!("its mode is {:o}, not 600", meta.mode() & 0o7777));
    }
    if meta.uid() != unsafe { libc::geteuid() } {
        return State::Unreadable("it is owned by another user".into());
    }
    let rec: CopyRecord = match std::fs::read(&path).map_err(|e| e.to_string()).and_then(|b| serde_json::from_slice(&b).map_err(|e| e.to_string())) {
        Ok(r) => r,
        Err(e) => return State::Unreadable(format!("it is not a record: {e}")),
    };
    if rec.format != FORMAT {
        return State::Unreadable(format!("its format {} is not {FORMAT}", rec.format));
    }
    if rec.node != node {
        return State::Unreadable(format!("it names node {}, not this node {node}", rec.node));
    }
    State::Confirmed(rec)
}

/// The report: a node without a valid record is not working (so never
/// named) and says why in `copy`.
pub fn apply(state: &mut NodeState, copy: &State) {
    state.copy = Some(copy.wire());
    if !copy.eligible() {
        state.working = false;
    }
}

/// Write the record under the role lock, only while there is none.
fn write_new(ws: &Path, rec: &CopyRecord) -> Result<()> {
    let _lock = super::state::role_lock(ws)?;
    if std::fs::symlink_metadata(ws.join(COPY_FILE)).is_ok() {
        bail!("{COPY_FILE} exists already");
    }
    role::write_private(&ws.join(COPY_FILE), &serde_json::to_vec_pretty(rec)?)
}

/// The shared databases this node holds.
fn local_dbs(ws: &Path) -> Vec<String> {
    super::shared::shared_names().filter(|db| ws.join("memory").join(db).exists()).map(String::from).collect()
}

/// The shared databases received from `primary` (any term; an unchanged
/// database is not sent again).
pub fn received_from(ws: &Path, primary: &str) -> Result<BTreeSet<String>> {
    let path = ws.join(super::store::DB_PATH);
    if !path.exists() {
        return Ok(BTreeSet::new());
    }
    let conn = super::store::read_local(&path)?;
    conn.busy_timeout(std::time::Duration::from_secs(5))?;
    let has: bool = conn.query_row("SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE name = 'clones')", [], |r| r.get(0))?;
    if !has {
        return Ok(BTreeSet::new());
    }
    let mut q = conn.prepare("SELECT db FROM clones WHERE peer = ?1 AND direction = 'received'")?;
    let rows = q.query_map([primary], |r| r.get::<_, String>(0))?.collect::<rusqlite::Result<BTreeSet<_>>>()?;
    Ok(rows.into_iter().filter(|db| super::shared::shared_name(db).is_some()).collect())
}

/// Whether `received` covers the primary's set: every shared database, or,
/// with its manifest, every one it does not name `absent`.
pub fn complete(received: &BTreeSet<String>, manifest: Option<&BTreeMap<String, TakeOverDatabase>>) -> bool {
    if received.is_empty() {
        return false;
    }
    super::shared::shared_names().all(|db| {
        received.contains(db) || manifest.is_some_and(|m| matches!(m.get(db), Some(TakeOverDatabase::Absent)))
    })
}

/// Where the primary's signed take-over manifest comes from (production:
/// the node daemon route through [`super::changes::NodeSender`]).
#[async_trait::async_trait]
pub trait ManifestSource: Send + Sync {
    async fn take_over(&self, primary: &str) -> Result<wire::Signed>;
}

#[async_trait::async_trait]
impl ManifestSource for super::changes::NodeSender<'_> {
    async fn take_over(&self, primary: &str) -> Result<wire::Signed> {
        super::changes::Sender::take_over(self, primary).await
    }
}

/// Whether the copy check may ask the primary's manifest at `now`: at most
/// once a minute (`last`: the last ask, updated when it may).
pub fn may_fetch(last: &mut Option<std::time::Instant>, now: std::time::Instant) -> bool {
    let may = last.is_none_or(|t| now.saturating_duration_since(t) >= std::time::Duration::from_secs(60));
    if may {
        *last = Some(now);
    }
    may
}

/// What one copy check did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Checked {
    /// The node has a record (before or now).
    Confirmed { written: bool },
    /// Not yet: the primary and the databases still missing.
    Incomplete { primary: String, missing: Vec<String> },
    /// No other node is named primary.
    NoPrimary,
}

/// The copy check after a stored answer. `fetch`: whether the manifest may
/// be fetched now (the caller limits how often).
pub async fn check(ws: &Path, local: &Local, source: &dyn ManifestSource, fetch: bool) -> Result<Checked> {
    if state(ws, &local.node) != State::Missing {
        return Ok(Checked::Confirmed { written: false });
    }
    let Some(stored) = role::load(ws).map_err(anyhow::Error::msg)? else { return Ok(Checked::NoPrimary) };
    let a = role::verified(local, &stored).map_err(|e| anyhow::anyhow!(e.why))?;
    let Some(primary) = a.primary.clone().filter(|p| *p != local.node) else { return Ok(Checked::NoPrimary) };
    let received = received_from(ws, &primary)?;
    let mut manifest = None;
    if !complete(&received, None) && !received.is_empty() && fetch {
        let signed = source.take_over(&primary).await.context("the primary's take-over manifest")?;
        let key = a.nodes.iter().find(|n| n.name == primary).map(|n| n.public_key.clone()).with_context(|| format!("{primary} is not in the decider's list"))?;
        let t: wire::TakeOver = wire::open(&key, local.instance, &signed).map_err(|e| anyhow::anyhow!("the take-over manifest: {e}"))?;
        if t.node != primary || t.to != local.node || t.term != a.term {
            bail!("the take-over manifest is not {primary}'s for this node in term {}", a.term);
        }
        manifest = Some(t.databases);
    }
    if !complete(&received, manifest.as_ref()) {
        let missing = super::shared::shared_names()
            .filter(|db| !received.contains(*db) && !manifest.as_ref().is_some_and(|m| matches!(m.get(*db), Some(TakeOverDatabase::Absent))))
            .map(String::from)
            .collect();
        return Ok(Checked::Incomplete { primary, missing });
    }
    let rec = CopyRecord {
        format: FORMAT,
        node: local.node.clone(),
        kind: Kind::Clone,
        from: Some(primary),
        term: Some(a.term),
        at_wall: chrono::Utc::now().timestamp_millis(),
        dbs: received.into_iter().collect(),
        evidence: None,
    };
    write_new(ws, &rec)?;
    Ok(Checked::Confirmed { written: true })
}

/// The role history that makes a node of an older build the holder of a
/// copy: it was named primary, promoted, or wrote as primary. None: no
/// evidence.
pub fn role_evidence(ws: &Path, local: &Local) -> Option<String> {
    if let Some(stored) = role::load(ws).ok().flatten() {
        if let Ok(a) = role::verified(local, &stored) {
            if a.primary.as_deref() == Some(local.node.as_str()) {
                return Some(format!("named primary in term {} (the stored answer)", a.term));
            }
        }
        if let Some(t) = stored.named_term {
            return Some(format!("named primary in term {t} (the stored answer)"));
        }
    }
    if let Some(m) = std::fs::read(ws.join(super::changes::TAKE_OVER_FILE)).ok().and_then(|b| serde_json::from_slice::<super::changes::TakeOverManifest>(&b).ok()) {
        return Some(format!("promoted in term {} (take-over.json)", m.term));
    }
    let db = ws.join(super::store::DB_PATH);
    if db.exists() {
        let promoted = super::store::read_local(&db).ok().and_then(|c| {
            c.query_row("SELECT MAX(term) FROM switch_history WHERE kind = 'promote'", [], |r| r.get::<_, Option<i64>>(0)).ok().flatten()
        });
        if let Some(t) = promoted {
            return Some(format!("promoted in term {t} (switch history)"));
        }
    }
    match super::state::wrote(ws) {
        Ok(w) if !w.terms.is_empty() => Some(format!("wrote as primary in term(s) {:?}", w.terms)),
        _ => None,
    }
}

/// The one-time migration of an upgrade from a build before rule A (the
/// reporter's start). The line to log, if any.
pub fn migrate(ws: &Path, local: &Local) -> Result<Option<String>> {
    if ws.join(MIGRATION_FILE).exists() {
        return Ok(None);
    }
    let now = chrono::Utc::now().timestamp_millis();
    let (result, line) = match state(ws, &local.node) {
        State::Confirmed(_) => ("a record was present".to_string(), None),
        State::Unreadable(why) => (format!("an unreadable record: {why}"), None),
        State::Missing => match role_evidence(ws, local) {
            Some(evidence) => {
                let rec = CopyRecord {
                    format: FORMAT,
                    node: local.node.clone(),
                    kind: Kind::Migration,
                    from: None,
                    term: None,
                    at_wall: now,
                    dbs: local_dbs(ws),
                    evidence: Some(evidence.clone()),
                };
                write_new(ws, &rec)?;
                (format!("record written: {evidence}"), Some(format!("this node's confirmed copy is recorded from its role history ({evidence})")))
            }
            None => (
                "no role history: no record".to_string(),
                Some(format!("this node has no confirmed copy and no role history to migrate from, so it may not be named primary until it has one: {FIX}")),
            ),
        },
    };
    role::write_private(&ws.join(MIGRATION_FILE), &serde_json::to_vec(&serde_json::json!({"at_wall": now, "result": result}))?)?;
    Ok(line)
}

/// Keep the deadline across reporter restarts while the copy is absent.
pub(super) fn problem(ws: &Path, local: &Local, primary: Option<&str>, now: i64) -> Option<wire::CopyProblem> {
    let path = ws.join("memory/swarm/copy-problem.json");
    let damaged = match state(ws, &local.node) {
        State::Confirmed(_) => {
            let _ = std::fs::remove_file(path);
            return None;
        }
        State::Unreadable(_) => true,
        State::Missing => false,
    };
    let old = std::fs::read(&path).ok().and_then(|bytes| serde_json::from_slice::<wire::CopyProblem>(&bytes).ok());
    let since_wall = old.as_ref().filter(|p| p.damaged == damaged).map_or(now, |p| p.since_wall);
    let received = primary.and_then(|p| received_from(ws, p).ok()).unwrap_or_default();
    let missing = super::shared::shared_names()
        .filter(|db| !received.contains(*db))
        .map(str::to_string)
        .collect();
    let problem = wire::CopyProblem { since_wall, damaged, missing };
    if old.as_ref() != Some(&problem) {
        if let Ok(bytes) = serde_json::to_vec(&problem) {
            if let Err(error) = role::write_private(&path, &bytes) {
                tracing::warn!(%error, "could not persist copy problem deadline");
            }
        }
    }
    Some(problem)
}

/// Whether the other nodes' reports in `a` make one of them known to have
/// a copy: it reports `confirmed`, or it reports without the field (an
/// older build, which the decider treats as eligible). The decider's
/// placeholder for a node that never reported (`seq` 0) does not count.
pub fn known_holders(a: &Answer, me: &str, working_only: bool) -> Vec<String> {
    a.nodes
        .iter()
        .filter(|n| n.name != me)
        .filter(|n| {
            a.observations.iter().any(|o| {
                o.report.node == n.name && o.report.seq > 0 && !o.report.state.copy_missing() && (!working_only || o.report.state.working)
            })
        })
        .map(|n| n.name.clone())
        .collect()
}

fn genesis_answer(ws: &Path, local: &Local, clock: &dyn swarm_proto::clock::Clock) -> Result<Answer> {
    let retry = "Wait for fresh reports from every listed peer, then retry 'nucleus swarm genesis' on the node that holds the original data.";
    let stored = role::load(ws).ok().flatten()
        .ok_or_else(|| anyhow::anyhow!("genesis refused: no usable answer from the decider. {retry}"))?;
    let (answer, until) = super::gate::evaluate(&stored, local, clock)
        .map_err(|why| anyhow::anyhow!("genesis refused: {}. {retry}", why.text()))?;
    if clock.now() >= until {
        bail!("genesis refused: the decider's answer expired. {retry}");
    }
    let holders = known_holders(&answer, &local.node, false);
    if !holders.is_empty() {
        bail!("genesis refused: {} has a copy of the data. Bring that node back if it is down.", holders.join(", "));
    }
    for peer in answer.nodes.iter().filter(|n| n.name != local.node) {
        if !answer.observations.iter().any(|o| {
            o.report.node == peer.name && o.report.seq > 0 && o.report.state.copy_missing()
                && !o.report.operator.copy_problem.as_ref().is_some_and(|p| p.damaged)
                && u64::try_from(answer.as_of_wall.saturating_sub(o.received_wall)).is_ok_and(|age| age < answer.validity_ms)
        }) {
            bail!("genesis refused: no report confirms that {} lacks a copy. {retry}", peer.name);
        }
    }
    Ok(answer)
}

pub const BEFORE_GENESIS: &str = "swarm enabled before genesis: run 'nucleus swarm genesis' on this node";

pub(crate) fn bootstrap_until(ws: &Path, local: &Local, clock: &dyn swarm_proto::clock::Clock) -> Option<std::time::Duration> {
    if !local.cfg.enabled {
        return None;
    }
    match state(ws, &local.node) {
        State::Missing | State::Confirmed(CopyRecord { kind: Kind::Genesis, .. }) => {}
        _ => return None,
    }
    let stored = role::load(ws).ok().flatten()?;
    let (answer, until) = super::gate::evaluate(&stored, local, clock).ok()?;
    if until <= clock.now() || answer.term != 0 || answer.primary.is_some()
        || answer.nodes.first().is_none_or(|origin| origin.name != local.node)
        || !known_holders(&answer, &local.node, false).is_empty() || stored.named_term.is_some()
    {
        return None;
    }
    let holds_data = local_dbs(ws).iter().any(|db| {
        let path = ws.join("memory").join(db);
        let Ok(conn) = rusqlite::Connection::open_with_flags(path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY) else {
            return false;
        };
        let Ok(mut tables) = conn.prepare("SELECT name FROM sqlite_schema WHERE type = 'table' AND name NOT LIKE 'sqlite_%' AND name NOT LIKE 'swarm_%'") else {
            return false;
        };
        let Ok(names) = tables.query_map([], |row| row.get::<_, String>(0)) else {
            return false;
        };
        let mut names = names.filter_map(Result::ok);
        names.any(|name| {
            let name = name.replace('"', "\"\"");
            conn.query_row(&format!("SELECT EXISTS(SELECT 1 FROM \"{name}\" LIMIT 1)"), [], |row| row.get::<_, bool>(0)).unwrap_or(false)
        })
    });
    holds_data.then_some(until)
}

pub(crate) fn before_genesis(ws: &Path, local: &Local, clock: &dyn swarm_proto::clock::Clock) -> bool {
    state(ws, &local.node) == State::Missing && bootstrap_until(ws, local, clock).is_some()
}

/// `nucleus swarm genesis`: declare this node's data the installation's
/// origin (the caller checked that it is the operator's terminal).
pub fn genesis(ws: &Path, local: &Local) -> Result<CopyRecord> {
    match state(ws, &local.node) {
        State::Confirmed(r) => bail!(
            "this node already has a confirmed copy ({} from {}, recorded {}); genesis is refused",
            r.kind.word(),
            r.from.as_deref().unwrap_or("this node"),
            chrono::DateTime::from_timestamp_millis(r.at_wall).map(|d| d.to_rfc3339()).unwrap_or_default()
        ),
        State::Unreadable(why) => bail!("{COPY_FILE} exists but is not a valid record ({why}); genesis is refused. Remove that file yourself first"),
        State::Missing => {}
    }
    let dbs = local_dbs(ws);
    if dbs.is_empty() {
        bail!("this node holds no shared database under memory/: it has no data to be the origin; genesis is refused");
    }
    if local.cfg.enabled {
        genesis_answer(ws, local, &swarm_proto::clock::SystemClock)?;
    }
    let rec = CopyRecord {
        format: FORMAT,
        node: local.node.clone(),
        kind: Kind::Genesis,
        from: None,
        term: None,
        at_wall: chrono::Utc::now().timestamp_millis(),
        dbs,
        evidence: None,
    };
    write_new(ws, &rec)?;
    Ok(rec)
}

/// The generation install's guard: the refusal's text when this install
/// itself would leave no node that may be named primary. That is only when
/// this node counts as eligible now (its own last report in the stored
/// answer says working, without the copy field: a build before rule A),
/// would not be after the install (no valid record, no migration evidence,
/// not every shared database received from the current primary), and no
/// other node of the answer is known to have a copy and work. A joining
/// node (no answer yet, or no report of its own, or one that already says
/// `missing`) is never refused for its own missing record: it must install
/// and start to receive its first clone. None when the swarm is off.
pub fn install_guard(ws: &Path) -> Option<String> {
    let local = Local::load(ws).ok()?;
    if !local.cfg.enabled {
        return None;
    }
    let a = role::load(ws).ok().flatten().and_then(|s| role::verified(&local, &s).ok())?;
    let eligible_now = a.observations.iter().any(|o| o.report.node == local.node && o.report.seq > 0 && o.report.state.working && o.report.state.copy.is_none());
    if !eligible_now {
        return None;
    }
    let after = match state(ws, &local.node) {
        State::Confirmed(_) => true,
        State::Unreadable(_) => false,
        State::Missing => {
            (!ws.join(MIGRATION_FILE).exists() && role_evidence(ws, &local).is_some())
                || a.primary.clone().filter(|p| *p != local.node).is_some_and(|p| received_from(ws, &p).is_ok_and(|r| complete(&r, None)))
        }
    };
    if after || !known_holders(&a, &local.node, true).is_empty() {
        return None;
    }
    Some(format!(
        "after this install no node of the swarm could be named primary: this node ({}) works on a build before rule A but has no confirmed copy of the data and no role history to migrate from, and the decider's last answer shows no other working node with one. The service would stop. Nothing was installed. If this machine holds the installation's data, run 'nucleus swarm genesis' here first, then install again",
        local.node
    ))
}

/// The state "Swarm confirmed copy" of `nucleus instance check`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CopyRow {
    /// This node has a valid record (shown "ok"; otherwise "waiting").
    pub eligible: bool,
    pub detail: String,
    /// A warning that names the fix, when the node has no copy.
    pub warning: Option<String>,
}

/// The state "Swarm confirmed copy" of `nucleus instance check` (the swarm
/// on). It never refuses a start: a node without a copy waits for the
/// primary's clones, which only a started node can receive. Its warning
/// names the fix, and says when no node is known to be able to serve.
pub fn instance_row(ws: &Path) -> CopyRow {
    let Ok(local) = Local::load(ws) else {
        return CopyRow { eligible: false, detail: "the swarm settings cannot be read".into(), warning: None };
    };
    let mine = state(ws, &local.node);
    if mine.eligible() {
        return CopyRow { eligible: true, detail: status_line(&mine), warning: None };
    }
    let answer = role::load(ws).ok().flatten().and_then(|s| role::verified(&local, &s).ok());
    let others = answer.as_ref().map(|a| known_holders(a, &local.node, true)).unwrap_or_default();
    let line = status_line(&mine);
    let (detail, warning) = match (&answer, others.is_empty()) {
        (None, _) => (format!("waiting: {line}; no answer from the decider yet"), line.clone()),
        (Some(_), true) => (
            format!("waiting: {line}"),
            format!("{line}; no other node is known to have a copy and work, so no node may serve until one does"),
        ),
        (Some(_), false) => (format!("waiting: {line} (serving with a copy: {})", others.join(", ")), line.clone()),
    };
    CopyRow { eligible: false, detail, warning: Some(warning) }
}

/// The status line of this node's copy.
pub fn status_line(s: &State) -> String {
    match s {
        State::Confirmed(r) => format!(
            "copy: confirmed ({}{}{}, {})",
            r.kind.word(),
            r.from.as_ref().map(|f| format!(" from {f}")).unwrap_or_default(),
            r.term.map(|t| format!(", term {t}")).unwrap_or_default(),
            chrono::DateTime::from_timestamp_millis(r.at_wall).map(|d| d.to_rfc3339_opts(chrono::SecondsFormat::Secs, true)).unwrap_or_default()
        ),
        State::Missing => format!("copy: none: this node may not be named primary, it has never received a confirmed copy of the primary's data; {FIX}"),
        State::Unreadable(why) => format!("copy: {COPY_FILE} is not a valid record ({why}): this node may not be named primary; remove the file, then {FIX}"),
    }
}

/// The line when nothing may serve: the answer names nobody, no node of it
/// is known to have a copy and work, and a report says `missing`.
pub fn nobody_line(a: &Answer, me: &str, mine: &State) -> Option<String> {
    if a.primary.is_some() || mine.eligible() && a.observations.iter().any(|o| o.report.node == me && o.report.state.working) {
        return None;
    }
    let any_missing = !mine.eligible() || a.observations.iter().any(|o| o.report.state.copy_missing());
    if !any_missing || !known_holders(a, me, true).is_empty() {
        return None;
    }
    let holders = known_holders(a, me, false);
    if !holders.is_empty() {
        return Some(format!("no node may serve. Check the nodes with confirmed copies: {}", holders.join(", ")));
    }
    let all_report_missing = a.nodes.iter().all(|n| n.name == me || a.observations.iter().any(|o| {
        o.report.node == n.name && o.report.seq > 0 && o.report.state.copy_missing()
    }));
    let explanation = if !mine.eligible() && all_report_missing {
        "if the installation was never started or the copy records were lost, run 'nucleus swarm genesis' on the node that holds the original data"
    } else {
        "wait for the other listed nodes to report their copy status"
    };
    Some(format!("no node may serve. {explanation}"))
}

#[cfg(test)]
mod tests;
