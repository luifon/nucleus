//! The learner's writes as typed requests (ADR-049, fix round of S6 item
//! N3 b): the transcript sweep and the review of knowledge from the
//! operator's own sessions run on every node, and their results belong in
//! the shared `skill_learner.db` on the primary.
//!
//! Every write the sweep and the session review make is one [`Write`],
//! mirroring one store call. A [`Filer`] takes them:
//!
//! - [`Direct`] (the primary, and every node with `[swarm]` off) makes the
//!   store call at once, in the same order as before: the learner behaves
//!   exactly as it did.
//! - [`Forward`] (a worker) answers with placeholder ids (negative numbers),
//!   collects the writes of one reviewed window, and at the window's end
//!   sends them as one filing to the primary through the forwarded family
//!   `nucleus skill-gap-learner file` (S4b's rules: the caller's kind is the
//!   job's, the request id beside each write, an ordinary act's maximum,
//!   nothing queued). The primary replays the writes in order with
//!   [`apply_filing`], mapping each placeholder to the id it got there, and
//!   records the machine a suggestion came from.
//!
//! The position per machine: the ledger rows of a worker's own sessions are
//! the primary's (they come back with the clone). Until then, and whenever
//! the clone is late, the worker's own copy of each position it filed is in
//! its per-machine `memory/machine_state.db` (watermark `learner.pos.<id>`,
//! `learner.kmark.<id>`), written only after the primary's complete answer;
//! the sweep reads the later of the two. A primary that cannot be reached
//! stops the pass: the position stays and the window is reviewed again at
//! the next run.

use std::path::Path;
use std::sync::Mutex;

use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use sqlx::SqlitePool;

use super::candidates::{self, CandidateEvidence, Recorded};
use super::knowledge::{self, NewKnowledgeSuggestion};
use super::ledger::{self, Outcome, Source};
use super::suggestions::{self, EvidenceSource, NewEvidence, NewSuggestion, SuggestionOrigin};

/// One write of the learner (one store call).
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "write", rename_all = "kebab-case", deny_unknown_fields)]
pub enum Write {
    LedgerAdvance {
        session_id: String,
        source: Source,
        agent: Option<String>,
        position: i64,
        file_size: Option<i64>,
        head_hash: Option<String>,
        text_turns: Option<i64>,
        outcome: Outcome,
        signals: Option<String>,
    },
    LedgerFailure { session_id: String, source: Source, agent: Option<String>, position: i64 },
    LedgerSize { session_id: String, position: i64, file_size: i64 },
    MarkOwn { session_id: String },
    RunStart {
        pass: String,
        session_id: Option<String>,
        source: Option<Source>,
        from_pos: Option<i64>,
        to_pos: Option<i64>,
        candidate_id: Option<i64>,
    },
    RunFinish {
        run: i64,
        outcome: String,
        review_session_id: Option<String>,
        created: i64,
        evidence_added: i64,
        detail: Option<String>,
    },
    SuggestionCreate { s: NewSuggestion },
    SuggestionEvidence { id: i64, ev: NewEvidence },
    SuggestionRevise { id: i64, s: NewSuggestion },
    CandidateRecord { name: String, description: String, skill: Option<String>, ev: CandidateEvidence },
    CandidateEvidence { id: i64, ev: CandidateEvidence },
    SessionMark { session_id: String, profile: String, lines: i64, size: i64, outcome: String },
    Corrections { profile: String, session_id: String, quotes: Vec<String> },
    KnowledgeStart { profile: String, pass: String },
    KnowledgeCreate { profile: String, s: NewKnowledgeSuggestion },
    KnowledgeFinish { run: i64, outcome: String, suggestion: Option<i64>, cursor: Option<String>, detail: Option<String> },
    /// ADR-049 fix round of S11, M7: a window the primary refused
    /// [`MAX_TRIES`] times is skipped. The primary records it for needs-you.
    WindowSkipped { key: String, tries: i64, why: String },
}

/// Fix round of S11, M7: a window's filing is split into parts of at most
/// this many bytes (under the forward's 160 KiB standard-input bound).
pub const PART_MAX_BYTES: usize = 120 * 1024;
/// A window the primary refused this many times is skipped.
pub const MAX_TRIES: i64 = 3;

/// What a write gave back.
#[derive(Debug, Clone, PartialEq)]
pub enum Ret {
    None,
    /// A new row's id (a placeholder below 0 on a worker).
    Id(i64),
    /// `ledger::record_failure`'s count.
    Count(i64),
    Recorded(Recorded),
}

impl Ret {
    pub fn id(&self) -> i64 {
        match self {
            Ret::Id(i) | Ret::Count(i) => *i,
            Ret::Recorded(Recorded::Opened(i) | Recorded::Evidence(i)) => *i,
            _ => 0,
        }
    }
}

/// Takes the learner's writes.
#[async_trait::async_trait]
pub trait Filer: Send + Sync {
    async fn file(&self, w: Write) -> Result<Ret>;
    /// The end of one reviewed window (`key`: the session and the part).
    /// A forwarding filer sends the window's writes now; `Err`: the primary
    /// did not take them, and the pass stops.
    async fn end_window(&self, key: &str) -> Result<()>;
    /// Whether the writes go to another node.
    fn forwards(&self) -> bool;
    fn node(&self) -> Option<&str> {
        None
    }
    /// Fix round of S11, M6/M7: send again the windows this machine kept
    /// because the primary did not take them (forwarding filers; the pass
    /// stops when one is still not taken).
    async fn resend_pending(&self) -> Result<()> {
        Ok(())
    }
    /// This machine's own copy of a ledger position it filed (forwarding
    /// filers; the later of it and the replica's row is used).
    async fn own_position(&self, _session_id: &str) -> Option<(i64, Option<i64>)> {
        None
    }
}

/// The store calls, at once.
pub struct Direct<'a> {
    pub pool: &'a SqlitePool,
    pub ws: &'a Path,
    pub roots: &'a crate::skills::LibraryRoots,
    pub profiles: &'a [crate::agents::profiles::Profile],
    pub knowledge_max_chars: usize,
}

#[async_trait::async_trait]
impl Filer for Direct<'_> {
    async fn file(&self, w: Write) -> Result<Ret> {
        let mut tx = self.pool.begin_with("BEGIN IMMEDIATE").await?;
        let result = apply_one(&mut tx, self.ws, self.roots, self.profiles, self.knowledge_max_chars, &w, None).await?;
        tx.commit().await?;
        Ok(result)
    }
    async fn end_window(&self, _key: &str) -> Result<()> {
        Ok(())
    }
    fn forwards(&self) -> bool {
        false
    }
}

async fn apply_one(
    conn: &mut sqlx::SqliteConnection,
    ws: &Path,
    roots: &crate::skills::LibraryRoots,
    profiles: &[crate::agents::profiles::Profile],
    max_chars: usize,
    w: &Write,
    filed_from: Option<&str>,
) -> Result<Ret> {
    Ok(match w {
        Write::LedgerAdvance { session_id, source, agent, position, file_size, head_hash, text_turns, outcome, signals } => {
            let mark = ledger::Mark { position: *position, file_size: *file_size, head_hash: head_hash.as_deref(), text_turns: *text_turns };
            ledger::advance_in(conn, session_id, *source, agent.as_deref(), &mark, *outcome, signals.as_deref()).await?;
            Ret::None
        }
        Write::LedgerFailure { session_id, source, agent, position } => Ret::Count(ledger::record_failure_in(conn, session_id, *source, agent.as_deref(), *position).await?),
        Write::LedgerSize { session_id, position, file_size } => {
            ledger::record_size_in(conn, session_id, *position, *file_size).await?;
            Ret::None
        }
        Write::MarkOwn { session_id } => {
            ledger::mark_own_in(conn, session_id).await?;
            Ret::None
        }
        Write::RunStart { pass, session_id, source, from_pos, to_pos, candidate_id } => Ret::Id(
            ledger::start_run_in(conn,
                &ledger::RunStart { pass, session_id: session_id.as_deref(), source: *source, from_pos: *from_pos, to_pos: *to_pos, candidate_id: *candidate_id },
            )
            .await?,
        ),
        Write::RunFinish { run, outcome, review_session_id, created, evidence_added, detail } => {
            ledger::finish_run_in(conn, *run, outcome, review_session_id.as_deref(), *created, *evidence_added, detail.as_deref()).await?;
            Ret::None
        }
        Write::SuggestionCreate { s } => Ret::Id(suggestions::create_in(conn, ws, roots, s).await?),
        Write::SuggestionEvidence { id, ev } => {
            suggestions::add_evidence_in(conn, *id, ev).await?;
            Ret::None
        }
        Write::SuggestionRevise { id, s } => Ret::Id(suggestions::revise_in(conn, ws, roots, *id, s).await?),
        Write::CandidateRecord { name, description, skill, ev } => Ret::Recorded(candidates::record_in(conn, name, description, skill.as_deref(), ev).await?),
        Write::CandidateEvidence { id, ev } => Ret::Recorded(candidates::add_evidence_in(conn, *id, ev).await?),
        Write::SessionMark { session_id, profile, lines, size, outcome } => {
            crate::agents::knowledge_review::set_session_mark_in(conn, session_id, profile, *lines as usize, *size as u64, outcome).await?;
            Ret::None
        }
        Write::Corrections { profile, session_id, quotes } => Ret::Count(crate::agents::knowledge_review::record_corrections_in(conn, profile, session_id, quotes).await? as i64),
        Write::KnowledgeStart { profile, pass } => Ret::Id(knowledge::start_review_in(conn, profile, pass).await?),
        Write::KnowledgeCreate { profile, s } => {
            let p = profiles.iter().find(|p| &p.name == profile).with_context(|| format!("no profile `{profile}` on this node"))?;
            Ret::Id(knowledge::create_in(conn, ws, max_chars, p, s).await?)
        }
        Write::KnowledgeFinish { run, outcome, suggestion, cursor, detail } => {
            knowledge::finish_review_in(conn, *run, outcome, *suggestion, cursor.as_deref(), detail.as_deref()).await?;
            Ret::None
        }
        Write::WindowSkipped { key, tries, why } => {
            let machine = filed_from.context("only a forwarded filing can record a skipped window")?;
            sqlx::query("INSERT OR IGNORE INTO learner_skipped_windows (machine, window, tries, reason, skipped_at) VALUES (?1, ?2, ?3, ?4, ?5)")
                .bind(machine).bind(key).bind(tries).bind(why.chars().take(300).collect::<String>()).bind(crate::timestamp::now())
                .execute(&mut *conn).await?;
            Ret::None
        }
    })
}

// ── a worker: one filing per window ─────────────────────────────────────

/// One window's writes, as the forwarded request carries them.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Filing {
    /// The window (`<pass>:<session>:<from>..<to>`), for the logs.
    pub key: String,
    pub writes: Vec<Write>,
    /// Fix round of S11, M7: this part's number and the window's number of
    /// parts; the index of its first write in the window and the
    /// placeholder its first id-returning write had (the parts of one window
    /// share one placeholder map on the primary).
    #[serde(default)]
    pub part: u32,
    #[serde(default = "one")]
    pub parts: u32,
    #[serde(default)]
    pub first_index: usize,
    #[serde(default = "minus_one")]
    pub first_ph: i64,
}

fn one() -> u32 {
    1
}
fn minus_one() -> i64 {
    -1
}

/// Whether a write gets a placeholder id on the worker.
fn takes_placeholder(w: &Write) -> bool {
    matches!(w, Write::RunStart { .. } | Write::SuggestionCreate { .. } | Write::SuggestionRevise { .. } | Write::KnowledgeStart { .. } | Write::KnowledgeCreate { .. } | Write::CandidateRecord { .. })
}

/// Fix round of S11, M7: a window's writes as parts of at most
/// [`PART_MAX_BYTES`] each (a single larger write is a part of its own).
pub fn split(key: &str, writes: Vec<Write>) -> Vec<Filing> {
    let mut parts: Vec<Filing> = Vec::new();
    let mut cur: Vec<Write> = Vec::new();
    let (mut first_index, mut first_ph, mut idx, mut ph) = (0usize, -1i64, 0usize, -1i64);
    let mut size = 0usize;
    for w in writes {
        let n = serde_json::to_string(&w).map(|t| t.len()).unwrap_or(0);
        if !cur.is_empty() && size + n > PART_MAX_BYTES {
            parts.push(Filing { key: key.into(), writes: std::mem::take(&mut cur), part: 0, parts: 0, first_index, first_ph });
            first_index = idx;
            first_ph = ph;
            size = 0;
        }
        if takes_placeholder(&w) {
            ph -= 1;
        }
        size += n;
        idx += 1;
        cur.push(w);
    }
    if !cur.is_empty() {
        parts.push(Filing { key: key.into(), writes: cur, part: 0, parts: 0, first_index, first_ph });
    }
    let total = parts.len() as u32;
    for (i, p) in parts.iter_mut().enumerate() {
        p.part = i as u32;
        p.parts = total;
    }
    parts
}

/// Sends a filing; production: [`send_filing`] (S4b's `forward::send`).
#[async_trait::async_trait]
pub trait Send_: Send + Sync {
    async fn send(&self, id: &str, filing: &Filing) -> Result<crate::swarm::forward::Answer>;
}

/// The forwarding filer of a worker.
pub struct Forward<'a> {
    pub ws: &'a Path,
    /// This node's name (the request id's input).
    pub node: &'a str,
    pub sender: &'a dyn Send_,
    /// The replica's ledger failure counts (for `ledger::record_failure`'s
    /// answer).
    pub failures: std::collections::HashMap<String, i64>,
    buffer: Mutex<Vec<Write>>,
    next: Mutex<i64>,
}

impl<'a> Forward<'a> {
    pub fn new(ws: &'a Path, node: &'a str, sender: &'a dyn Send_, failures: std::collections::HashMap<String, i64>) -> Self {
        Forward { ws, node, sender, failures, buffer: Mutex::new(Vec::new()), next: Mutex::new(-1) }
    }

    fn placeholder(&self) -> i64 {
        let mut n = self.next.lock().unwrap_or_else(|e| e.into_inner());
        let v = *n;
        *n -= 1;
        v
    }
}

/// A window's parts kept until the primary took all of them.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Pending {
    key: String,
    parts: Vec<Filing>,
    /// How many times the primary refused the window.
    tries: i64,
    #[serde(default)]
    skip_reason: Option<String>,
}

fn pending_key(window: &str) -> String {
    use sha2::{Digest, Sha256};
    format!("learner.filing.{}", Sha256::digest(window.as_bytes()).iter().take(8).map(|b| format!("{b:02x}")).collect::<String>())
}

impl Forward<'_> {
    /// Send a kept window's parts in order. A primary that does not answer
    /// stops the pass (the window stays kept); a refusal counts a try, and
    /// after [`MAX_TRIES`] the window is skipped: the primary records it,
    /// this machine moves its position past it.
    async fn send_pending(&self, mut p: Pending) -> Result<()> {
        if p.skip_reason.is_none() {
            for part in &p.parts {
                let id = filing_id(self.node, &format!("{}#{}", p.key, part.part), p.tries);
                let refused = if serde_json::to_vec(part)?.len() > crate::swarm::forward::MAX_STDIN_BYTES {
                    Some("a single write exceeds the forwarding size limit".to_string())
                } else {
                    let a = self.sender.send(&id, part).await?;
                    if a.repeated && a.outcome.stderr.contains("ran this request earlier") {
                        Some("the primary ran an earlier send of this part but kept no outcome".to_string())
                    } else if a.outcome.code != 0 {
                        Some(a.outcome.stderr.trim().chars().take(300).collect())
                    } else {
                        None
                    }
                };
                let Some(why) = refused else { continue };
                p.tries += 1;
                if p.tries >= MAX_TRIES {
                    p.skip_reason = Some(why.clone());
                }
                crate::chore_state::set_watermark(self.ws, &pending_key(&p.key), &serde_json::to_string(&p)?).await?;
                if p.skip_reason.is_none() {
                    bail!("the primary refused window {} ({why}); it is sent again at the next run (try {} of {MAX_TRIES})", p.key, p.tries);
                }
                break;
            }
        }
        if let Some(why) = &p.skip_reason {
            let key = format!("{}#skipped", p.key);
            let skip = Filing {
                key: key.clone(),
                writes: vec![Write::WindowSkipped { key: p.key.clone(), tries: p.tries, why: why.clone() }],
                part: 0, parts: 1, first_index: 0, first_ph: -1,
            };
            let id = filing_id(self.node, &key, 0);
            let a = self.sender.send(&id, &skip).await?;
            if a.outcome.code != 0 {
                bail!("the primary refused the record of skipped window {}: {}", p.key, a.outcome.stderr.trim());
            }
        }
        self.keep_positions(&p).await?;
        crate::chore_state::delete_watermark(self.ws, &pending_key(&p.key)).await?;
        Ok(())
    }

    /// This machine's own copy of the positions a window's writes carry.
    async fn keep_positions(&self, p: &Pending) -> Result<()> {
        for w in p.parts.iter().flat_map(|f| f.writes.iter()) {
            match w {
                Write::LedgerAdvance { session_id, .. } => {
                    crate::chore_state::set_watermark(self.ws, &pos_key(session_id), &serde_json::to_string(w)?).await?;
                }
                Write::SessionMark { session_id, lines, size, .. } => {
                    crate::chore_state::set_watermark(self.ws, &format!("learner.kmark.{session_id}"), &serde_json::to_string(&(lines, size))?).await?;
                }
                _ => {}
            }
        }
        Ok(())
    }
}

/// The watermark keys of a worker's own positions.
fn pos_key(session: &str) -> String {
    format!("learner.pos.{session}")
}

/// The request id of a window's filing: the same window and attempt give
/// the same id (a resend after a lost answer is answered from the stored
/// outcome); a new attempt (after an incomplete outcome) a new one.
pub fn filing_id(node: &str, key: &str, attempt: i64) -> String {
    use sha2::{Digest, Sha256};
    Sha256::digest(format!("learner-filing|{node}|{key}|{attempt}").as_bytes()).iter().take(16).map(|b| format!("{b:02x}")).collect()
}

#[async_trait::async_trait]
impl Filer for Forward<'_> {
    async fn file(&self, w: Write) -> Result<Ret> {
        let ret = match &w {
            Write::RunStart { .. } | Write::SuggestionCreate { .. } | Write::SuggestionRevise { .. } | Write::KnowledgeStart { .. } | Write::KnowledgeCreate { .. } => Ret::Id(self.placeholder()),
            Write::CandidateRecord { .. } => Ret::Recorded(Recorded::Opened(self.placeholder())),
            Write::CandidateEvidence { id, .. } => Ret::Recorded(Recorded::Evidence(*id)),
            Write::LedgerFailure { session_id, .. } => Ret::Count(self.failures.get(session_id).copied().unwrap_or(0) + 1),
            Write::Corrections { quotes, .. } => Ret::Count(quotes.len() as i64),
            _ => Ret::None,
        };
        self.buffer.lock().unwrap_or_else(|e| e.into_inner()).push(w);
        Ok(ret)
    }

    async fn end_window(&self, key: &str) -> Result<()> {
        let writes = std::mem::take(&mut *self.buffer.lock().unwrap_or_else(|e| e.into_inner()));
        *self.next.lock().unwrap_or_else(|e| e.into_inner()) = -1;
        if writes.is_empty() {
            return Ok(());
        }
        // M6, M7: the window's parts are kept on this machine until the
        // primary took all of them; a later run sends the same parts again
        // (the primary resumes from its journal), never a new review.
        let tries = match crate::chore_state::watermark(self.ws, &pending_key(key)).await? {
            Some(v) => serde_json::from_str::<Pending>(&v).map(|p| p.tries).unwrap_or(0),
            None => 0,
        };
        let pending = Pending { key: key.to_string(), parts: split(key, writes), tries, skip_reason: None };
        crate::chore_state::set_watermark(self.ws, &pending_key(key), &serde_json::to_string(&pending)?).await?;
        self.send_pending(pending).await
    }

    async fn resend_pending(&self) -> Result<()> {
        let path = self.ws.join(crate::chore_state::MACHINE_DB_PATH);
        if !path.exists() {
            return Ok(());
        }
        let pool = crate::db::open_read_only(&path).await?;
        let rows: Vec<String> = sqlx::query_scalar("SELECT value FROM watermarks WHERE key LIKE 'learner.filing.%' ORDER BY key").fetch_all(&pool).await.unwrap_or_default();
        pool.close().await;
        for v in rows {
            let Ok(p) = serde_json::from_str::<Pending>(&v) else { continue };
            self.send_pending(p).await?;
        }
        Ok(())
    }

    fn forwards(&self) -> bool {
        true
    }

    fn node(&self) -> Option<&str> {
        Some(self.node)
    }

    async fn own_position(&self, session_id: &str) -> Option<(i64, Option<i64>)> {
        let v = crate::chore_state::watermark(self.ws, &pos_key(session_id)).await.ok().flatten()?;
        match serde_json::from_str::<Write>(&v).ok()? {
            Write::LedgerAdvance { position, file_size, .. } => Some((position, file_size)),
            _ => None,
        }
    }
}

/// Separate a worker's ledger and review marks from local session IDs.
pub fn worker_session_id(node: &str, session: &str) -> String {
    format!("swarm:{}:{node}:{session}", node.len())
}

pub fn worker_ledger(node: &str, rows: &mut std::collections::HashMap<String, ledger::LedgerRow>) {
    let prefix = worker_session_id(node, "");
    let mut scoped = Vec::new();
    rows.retain(|id, row| {
        if let Some(session) = id.strip_prefix(&prefix) {
            row.session_id = session.to_owned();
            scoped.push((session.to_owned(), row.clone()));
        }
        !id.starts_with("swarm:")
    });
    rows.extend(scoped);
}

/// A worker's ledger: the replica's rows with this machine's own copy of
/// each position it filed laid over them (the later one wins), so a late
/// clone never makes the sweep read a window again.
pub async fn overlay_ledger(ws: &Path, rows: &mut std::collections::HashMap<String, ledger::LedgerRow>) -> Result<()> {
    let path = ws.join(crate::chore_state::MACHINE_DB_PATH);
    if !path.exists() {
        return Ok(());
    }
    let pool = crate::db::open_read_only(&path).await?;
    let own: Vec<String> = sqlx::query_scalar("SELECT value FROM watermarks WHERE key LIKE 'learner.pos.%'").fetch_all(&pool).await.unwrap_or_default();
    pool.close().await;
    for v in own {
        let Ok(Write::LedgerAdvance { session_id, source, agent, position, file_size, head_hash, text_turns, outcome, .. }) = serde_json::from_str::<Write>(&v) else { continue };
        let later = rows.get(&session_id).is_none_or(|r| r.position < position || (r.position == position && r.file_size < file_size));
        if later {
            let (reviews, failures) = rows.get(&session_id).map(|r| (r.reviews, r.failures)).unwrap_or((0, 0));
            rows.insert(
                session_id.clone(),
                ledger::LedgerRow { session_id, source, agent, position, file_size, outcome: outcome.as_str().into(), reviews, failures, head_hash, text_turns },
            );
        }
    }
    Ok(())
}

/// A worker's own copy of a session-review mark it filed (lines, size).
pub async fn own_session_mark(ws: &Path, session_id: &str) -> Option<(i64, i64)> {
    let v = crate::chore_state::watermark(ws, &format!("learner.kmark.{session_id}")).await.ok().flatten()?;
    serde_json::from_str(&v).ok()
}

/// The production sender: S4b's forwarded family, under the stated caller
/// of this process (the job's kind).
pub struct ForwardSender {
    pub ws: std::path::PathBuf,
}

#[async_trait::async_trait]
impl Send_ for ForwardSender {
    async fn send(&self, id: &str, filing: &Filing) -> Result<crate::swarm::forward::Answer> {
        crate::swarm::forward::send_typed(&self.ws, id, crate::swarm::forward::Command::LearnerFile, &["--filing".into(), "-".into()], Some(serde_json::to_string(filing)?))
            .await
            .map_err(|e| anyhow::anyhow!("{e}"))
    }
}

// ── the primary: replay ─────────────────────────────────────────────────

/// What a replayed filing did, written as the command's output.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Replayed {
    pub applied: usize,
    /// Writes that failed (as the direct path reports a failed store call
    /// and goes on), and writes skipped because they named a failed one.
    pub failed: Vec<String>,
}

/// Fix round of S11, H4 and L6: a write a worker's passes cannot produce is
/// refused, and the claims a worker makes about its sessions are stored as
/// not verified. `None`: the write as it is stored.
fn checked(w: &Write) -> std::result::Result<Write, String> {
    let mut w = w.clone();
    let unverified = |ev: &mut NewEvidence| {
        ev.session_kind = super::provenance::SourceKind::Unknown;
        ev.agent_message = None;
    };
    match &mut w {
        Write::SuggestionCreate { s } | Write::SuggestionRevise { s, .. } => {
            if !matches!(s.origin, SuggestionOrigin::Live | SuggestionOrigin::Backfill | SuggestionOrigin::Candidate) {
                return Err("a worker's pass files skills only from the sweep or candidate workflow".into());
            }
            if s.evidence.iter().any(|e| !matches!(e.source, EvidenceSource::Transcript | EvidenceSource::Index)) {
                return Err("a worker's pass files skill evidence only from transcripts".into());
            }
            s.evidence.iter_mut().for_each(unverified);
        }
        Write::SuggestionEvidence { ev, .. } => {
            if !matches!(ev.source, EvidenceSource::Transcript | EvidenceSource::Index) {
                return Err("a worker's pass files skill evidence only from transcripts".into());
            }
            unverified(ev);
        }
        Write::KnowledgeCreate { s, .. } => {
            if s.origin != super::knowledge::KnowledgeOrigin::Learner {
                return Err(format!("a worker's pass files knowledge only with origin learner, not {}", s.origin.as_str()));
            }
            if s.evidence.iter().any(|e| e.source != super::knowledge::KnowledgeSource::Transcript) {
                return Err("a worker's pass files knowledge evidence only from transcripts".into());
            }
        }
        // L6: a run a filing finishes is one it started (a placeholder).
        Write::RunFinish { run, .. } | Write::KnowledgeFinish { run, .. } if *run >= 0 => {
            return Err("the write names a review run the filing did not start".into());
        }
        _ => {}
    }
    Ok(w)
}

/// Stage the part, then publish the whole window once all parts arrive.
/// The writes, their provenance and the replay journal commit together.
pub async fn apply_filing(
    pool: &SqlitePool,
    ws: &Path,
    roots: &crate::skills::LibraryRoots,
    profiles: &[crate::agents::profiles::Profile],
    max_chars: usize,
    filing: &Filing,
    from_machine: &str,
) -> Result<Replayed> {
    use sqlx::Acquire;

    if filing.parts == 0 || filing.part >= filing.parts {
        bail!("invalid filing part number");
    }
    if filing.writes.iter().any(|w| matches!(w, Write::WindowSkipped { .. })) {
        match filing.writes.as_slice() {
            [Write::WindowSkipped { key, tries, .. }] if *tries == MAX_TRIES
                && filing.parts == 1 && filing.key == format!("{key}#skipped") => {}
            _ => bail!("a skipped window must be its own filing"),
        }
    }
    let mut tx = pool.begin_with("BEGIN IMMEDIATE").await?;
    let skipped: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM learner_skipped_windows WHERE machine = ?1 AND window = ?2)")
        .bind(from_machine).bind(&filing.key).fetch_one(&mut *tx).await?;
    if skipped {
        tx.rollback().await?;
        return Ok(Replayed::default());
    }
    let payload = serde_json::to_string(filing)?;
    sqlx::query("INSERT OR IGNORE INTO learner_filing_parts (machine, window, part, payload) VALUES (?1, ?2, ?3, ?4)")
        .bind(from_machine).bind(&filing.key).bind(filing.part).bind(&payload)
        .execute(&mut *tx).await?;
    let staged: String = sqlx::query_scalar("SELECT payload FROM learner_filing_parts WHERE machine = ?1 AND window = ?2 AND part = ?3")
        .bind(from_machine).bind(&filing.key).bind(filing.part).fetch_one(&mut *tx).await?;
    if staged != payload {
        bail!("filing disagrees with the staged part");
    }
    let parts: Vec<String> = sqlx::query_scalar("SELECT payload FROM learner_filing_parts WHERE machine = ?1 AND window = ?2 ORDER BY part")
        .bind(from_machine).bind(&filing.key).fetch_all(&mut *tx).await?;
    if parts.iter().any(|part| serde_json::from_str::<Filing>(part).map_or(true, |p| p.parts != filing.parts))
    {
        bail!("filing disagrees with the staged parts");
    }
    if parts.len() < filing.parts as usize {
        tx.commit().await?;
        return Ok(Replayed::default());
    }
    let mut writes = Vec::new();
    let mut next_ph = -1;
    for (i, payload) in parts.iter().enumerate() {
        let part: Filing = serde_json::from_str(payload)?;
        if part.part as usize != i || part.first_index != writes.len() || part.first_ph != next_ph {
            bail!("filing parts do not form one window");
        }
        next_ph -= part.writes.iter().filter(|w| takes_placeholder(w)).count() as i64;
        writes.extend(part.writes);
    }
    let mut map: std::collections::HashMap<i64, (usize, i64)> = std::collections::HashMap::new();
    let journal: Vec<(i64, Option<i64>, Option<i64>, i64)> = sqlx::query_as("SELECT idx, ph, ret, ok FROM learner_filings WHERE machine = ?1 AND window = ?2")
        .bind(from_machine)
        .bind(&filing.key)
        .fetch_all(&mut *tx)
        .await?;
    for (idx, ph, ret, ok) in &journal {
        if let (Some(p), Some(r), 1) = (ph, ret, ok) {
            map.insert(*p, (*idx as usize, *r));
        }
    }
    let mut ph = -1;
    let mut out = Replayed::default();
    for (i, w) in writes.iter().enumerate() {
        let idx = i as i64;
        crate::swarm::gate::control_unit(ws).map_err(|refusal| crate::swarm::gate::Waits { kind: crate::swarm::gate::ActionKind::ControlTick, refusal })?;
        // The placeholder this write would have got on the worker.
        let own = takes_placeholder(w).then(|| {
            let v = ph;
            ph -= 1;
            v
        });
        if let Some((_, _, _, ok)) = journal.iter().find(|(x, ..)| *x == idx) {
            if *ok == 1 {
                out.applied += 1;
            } else {
                out.failed.push(format!("{}: failed at an earlier send", kind(w)));
            }
            continue;
        }
        let note = |ok: bool, ret: Option<i64>| {
            sqlx::query("INSERT OR IGNORE INTO learner_filings (machine, window, idx, ph, ret, ok, at) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)")
                .bind(from_machine)
                .bind(&filing.key)
                .bind(idx)
                .bind(own)
                .bind(ret)
                .bind(ok as i64)
                .bind(crate::timestamp::now())
        };
        let mut w = match checked(w) {
            Ok(w) => w,
            Err(why) => {
                note(false, None).execute(&mut *tx).await?;
                out.failed.push(format!("{}: {why}", kind(w)));
                continue;
            }
        };
        match &mut w {
            Write::LedgerAdvance { session_id, .. }
            | Write::LedgerFailure { session_id, .. }
            | Write::LedgerSize { session_id, .. }
            | Write::MarkOwn { session_id }
            | Write::SessionMark { session_id, .. } => *session_id = worker_session_id(from_machine, session_id),
            _ => {}
        }
        let mut named_failed = false;
        {
            let fix = |id: &mut i64, failed: &mut bool, accepts: fn(&Write) -> bool| {
                if *id < 0 {
                    match map.get(id) {
                        Some((index, real)) if writes.get(*index).is_some_and(accepts) => *id = *real,
                        _ => *failed = true,
                    }
                }
            };
            match &mut w {
                Write::RunFinish { run, .. } => fix(run, &mut named_failed, |w| matches!(w, Write::RunStart { .. })),
                Write::SuggestionEvidence { id, .. } | Write::SuggestionRevise { id, .. } => {
                    fix(id, &mut named_failed, |w| matches!(w, Write::SuggestionCreate { .. } | Write::SuggestionRevise { .. }));
                }
                Write::CandidateEvidence { id, .. } => fix(id, &mut named_failed, |w| matches!(w, Write::CandidateRecord { .. })),
                Write::KnowledgeFinish { run, suggestion, .. } => {
                    fix(run, &mut named_failed, |w| matches!(w, Write::KnowledgeStart { .. }));
                    if let Some(s) = suggestion.as_mut() {
                        if *s < 0 {
                            fix(s, &mut named_failed, |w| matches!(w, Write::KnowledgeCreate { .. }));
                        }
                    }
                }
                _ => {}
            }
        }
        if named_failed {
            note(false, None).execute(&mut *tx).await?;
            out.failed.push(format!("{}: names a write that failed", kind(&w)));
            continue;
        }
        let mut write = tx.begin().await?;
        match apply_one(&mut write, ws, roots, profiles, max_chars, &w, Some(from_machine)).await {
            Ok(r) => {
                out.applied += 1;
                if let Some(p) = own {
                    map.insert(p, (i, r.id()));
                }
                match (&w, &r) {
                    (Write::SuggestionCreate { .. } | Write::SuggestionRevise { .. }, Ret::Id(id)) => {
                        sqlx::query("UPDATE suggestions SET from_machine = ?2 WHERE id = ?1").bind(id).bind(from_machine).execute(&mut *write).await?;
                    }
                    (Write::KnowledgeCreate { .. }, Ret::Id(id)) => {
                        sqlx::query("UPDATE knowledge_suggestions SET from_machine = ?2 WHERE id = ?1").bind(id).bind(from_machine).execute(&mut *write).await?;
                    }
                    _ => {}
                }
                write.commit().await?;
                note(true, own.map(|_| r.id())).execute(&mut *tx).await?;
            }
            Err(e) => {
                write.rollback().await?;
                note(false, None).execute(&mut *tx).await?;
                out.failed.push(format!("{}: {e:#}", kind(&w)));
            }
        }
    }
    tx.commit().await?;
    Ok(out)
}

fn kind(w: &Write) -> String {
    serde_json::to_value(w).ok().and_then(|v| v.get("write").and_then(|k| k.as_str()).map(String::from)).unwrap_or_default()
}

// ── the call sites' wrapper ─────────────────────────────────────────────

/// The learner's write calls: with no filer the store functions themselves
/// (the primary, and `[swarm]` off: unchanged), with one the typed writes.
#[derive(Clone, Copy)]
pub struct Writer<'a> {
    pub pool: &'a SqlitePool,
    pub filer: Option<&'a dyn Filer>,
}

impl<'a> Writer<'a> {
    pub fn direct(pool: &'a SqlitePool) -> Self {
        Writer { pool, filer: None }
    }

    pub async fn advance(&self, session_id: &str, source: Source, agent: Option<&str>, mark: &ledger::Mark<'_>, outcome: Outcome, signals: Option<&str>) -> Result<()> {
        match self.filer {
            None => ledger::advance(self.pool, session_id, source, agent, mark, outcome, signals).await,
            Some(f) => f
                .file(Write::LedgerAdvance {
                    session_id: session_id.into(),
                    source,
                    agent: agent.map(String::from),
                    position: mark.position,
                    file_size: mark.file_size,
                    head_hash: mark.head_hash.map(String::from),
                    text_turns: mark.text_turns,
                    outcome,
                    signals: signals.map(String::from),
                })
                .await
                .map(|_| ()),
        }
    }

    pub async fn record_failure(&self, session_id: &str, source: Source, agent: Option<&str>, position: i64) -> Result<i64> {
        match self.filer {
            None => ledger::record_failure(self.pool, session_id, source, agent, position).await,
            Some(f) => Ok(f.file(Write::LedgerFailure { session_id: session_id.into(), source, agent: agent.map(String::from), position }).await?.id()),
        }
    }

    pub async fn record_size(&self, session_id: &str, position: i64, file_size: i64) -> Result<()> {
        match self.filer {
            None => ledger::record_size(self.pool, session_id, position, file_size).await,
            Some(f) => f.file(Write::LedgerSize { session_id: session_id.into(), position, file_size }).await.map(|_| ()),
        }
    }

    pub async fn mark_own(&self, session_id: &str) -> Result<()> {
        match self.filer {
            None => ledger::mark_own(self.pool, session_id).await,
            Some(f) => f.file(Write::MarkOwn { session_id: session_id.into() }).await.map(|_| ()),
        }
    }

    pub async fn start_run(&self, r: &ledger::RunStart<'_>) -> Result<i64> {
        match self.filer {
            None => ledger::start_run(self.pool, r).await,
            Some(f) => Ok(f
                .file(Write::RunStart {
                    pass: r.pass.into(),
                    session_id: r.session_id.map(String::from),
                    source: r.source,
                    from_pos: r.from_pos,
                    to_pos: r.to_pos,
                    candidate_id: r.candidate_id,
                })
                .await?
                .id()),
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn finish_run(&self, run: i64, outcome: &str, review_session_id: Option<&str>, created: i64, evidence_added: i64, detail: Option<&str>) -> Result<()> {
        match self.filer {
            None => ledger::finish_run(self.pool, run, outcome, review_session_id, created, evidence_added, detail).await,
            Some(f) => f
                .file(Write::RunFinish {
                    run,
                    outcome: outcome.into(),
                    review_session_id: review_session_id.map(String::from),
                    created,
                    evidence_added,
                    detail: detail.map(String::from),
                })
                .await
                .map(|_| ()),
        }
    }

    pub async fn create_suggestion(&self, ws: &Path, roots: &crate::skills::LibraryRoots, s: &NewSuggestion) -> Result<i64> {
        match self.filer {
            None => suggestions::create(self.pool, ws, roots, s).await,
            Some(f) => Ok(f.file(Write::SuggestionCreate { s: s.clone() }).await?.id()),
        }
    }

    pub async fn add_evidence(&self, id: i64, ev: &NewEvidence) -> Result<()> {
        match self.filer {
            None => suggestions::add_evidence(self.pool, id, ev).await,
            Some(f) => f.file(Write::SuggestionEvidence { id, ev: ev.clone() }).await.map(|_| ()),
        }
    }

    pub async fn revise(&self, ws: &Path, roots: &crate::skills::LibraryRoots, id: i64, s: &NewSuggestion) -> Result<i64> {
        match self.filer {
            None => suggestions::revise(self.pool, ws, roots, id, s).await,
            Some(f) => Ok(f.file(Write::SuggestionRevise { id, s: s.clone() }).await?.id()),
        }
    }

    pub async fn record_candidate(&self, name: &str, description: &str, skill: Option<&str>, ev: &CandidateEvidence) -> Result<Recorded> {
        match self.filer {
            None => candidates::record(self.pool, name, description, skill, ev).await,
            Some(f) => match f.file(Write::CandidateRecord { name: name.into(), description: description.into(), skill: skill.map(String::from), ev: ev.clone() }).await? {
                Ret::Recorded(r) => Ok(r),
                other => Ok(Recorded::Opened(other.id())),
            },
        }
    }

    pub async fn candidate_evidence(&self, id: i64, ev: &CandidateEvidence) -> Result<Recorded> {
        match self.filer {
            None => candidates::add_evidence(self.pool, id, ev).await,
            Some(f) => match f.file(Write::CandidateEvidence { id, ev: ev.clone() }).await? {
                Ret::Recorded(r) => Ok(r),
                other => Ok(Recorded::Evidence(other.id())),
            },
        }
    }

    pub async fn session_mark(&self, session_id: &str, profile: &str, lines: usize, size: u64, outcome: &str) -> Result<()> {
        match self.filer {
            None => crate::agents::knowledge_review::set_session_mark(self.pool, session_id, profile, lines, size, outcome).await,
            Some(f) => f
                .file(Write::SessionMark { session_id: session_id.into(), profile: profile.into(), lines: lines as i64, size: size as i64, outcome: outcome.into() })
                .await
                .map(|_| ()),
        }
    }

    pub async fn corrections(&self, profile: &str, session_id: &str, quotes: &[String]) -> Result<usize> {
        match self.filer {
            None => crate::agents::knowledge_review::record_corrections(self.pool, profile, session_id, quotes).await,
            Some(f) => Ok(f.file(Write::Corrections { profile: profile.into(), session_id: session_id.into(), quotes: quotes.to_vec() }).await?.id() as usize),
        }
    }

    pub async fn start_review(&self, profile: &str, pass: &str) -> Result<i64> {
        match self.filer {
            None => knowledge::start_review(self.pool, profile, pass).await,
            Some(f) => Ok(f.file(Write::KnowledgeStart { profile: profile.into(), pass: pass.into() }).await?.id()),
        }
    }

    pub async fn create_knowledge(&self, ws: &Path, max_chars: usize, profile: &crate::agents::profiles::Profile, s: &NewKnowledgeSuggestion) -> Result<i64> {
        match self.filer {
            None => knowledge::create(self.pool, ws, max_chars, profile, s).await,
            Some(f) => Ok(f.file(Write::KnowledgeCreate { profile: profile.name.clone(), s: s.clone() }).await?.id()),
        }
    }

    pub async fn finish_review(&self, run: i64, outcome: &str, suggestion: Option<i64>, cursor: Option<&str>, detail: Option<&str>) -> Result<()> {
        match self.filer {
            None => knowledge::finish_review(self.pool, run, outcome, suggestion, cursor, detail).await,
            Some(f) => f
                .file(Write::KnowledgeFinish { run, outcome: outcome.into(), suggestion, cursor: cursor.map(String::from), detail: detail.map(String::from) })
                .await
                .map(|_| ()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::skill_learner::suggestions::{EvidenceSource, SuggestionKind, SuggestionOrigin};
    use std::time::Duration;

    const DRAFT: &str = "---\nname: ignored\ndescription: \"Deploy a service: build, push, verify\"\nflavor: recipe\ncreated_by: someone\n---\n\n# When to invoke\nWhen deploying.\n\n# Steps\n1. Build.\n\n# Failure modes\n- The push fails: retry once.\n";

    fn ev(session: &str) -> NewEvidence {
        NewEvidence {
            session_id: Some(session.into()),
            source: EvidenceSource::Transcript,
            agent: None,
            note: "the operator corrected the deploy order".into(),
            quotes: vec!["USER: build before you push".into()],
            session_kind: crate::skill_learner::provenance::SourceKind::Operator,
            agent_message: Some(false),
        }
    }

    fn sugg(name: &str) -> NewSuggestion {
        NewSuggestion {
            kind: SuggestionKind::Create,
            name: name.into(),
            draft: DRAFT.into(),
            rationale: "recurring deploy steps".into(),
            origin: SuggestionOrigin::Live,
            expected_base: None,
            overrides_rejected: None,
            why_new: None,
            evidence: vec![ev("sess-w")],
            retires: vec![],
        }
    }

    /// Records each filing; answers as the primary would, or fails.
    struct Fake {
        primary: Option<(std::path::PathBuf, SqlitePool, crate::skills::LibraryRoots)>,
        sent: Mutex<Vec<(String, Filing)>>,
        fail: Mutex<bool>,
        partial: Mutex<bool>,
    }

    #[async_trait::async_trait]
    impl Send_ for Fake {
        async fn send(&self, id: &str, f: &Filing) -> Result<crate::swarm::forward::Answer> {
            self.sent.lock().unwrap().push((id.to_string(), f.clone()));
            if *self.fail.lock().unwrap() {
                bail!("forward-unreachable: the primary cannot be reached; the command did not run and nothing was queued");
            }
            let outcome = |code, stderr: &str| crate::swarm::forward::Outcome { code, stdout: String::new(), stderr: stderr.into(), cut: false };
            if *self.partial.lock().unwrap() {
                return Ok(crate::swarm::forward::Answer { outcome: outcome(0, "the primary ran this request earlier; its output was not kept"), repeated: true, primary: "p".into() });
            }
            if let Some((ws, pool, roots)) = &self.primary {
                let r = apply_filing(pool, ws, roots, &[], 8_000, f, "node-w").await?;
                assert!(r.failed.is_empty(), "{:?}", r.failed);
            }
            Ok(crate::swarm::forward::Answer { outcome: outcome(0, ""), repeated: false, primary: "p".into() })
        }
    }

    async fn store() -> (tempfile::TempDir, std::path::PathBuf, SqlitePool, crate::skills::LibraryRoots) {
        let tmp = tempfile::tempdir().unwrap();
        let ws = tmp.path().join("ws");
        std::fs::create_dir_all(ws.join("memory")).unwrap();
        let roots = crate::skills::LibraryRoots::new(&ws, Some(&tmp.path().join("home")));
        let pool = super::super::open(&ws).await.unwrap();
        (tmp, ws, pool, roots)
    }

    /// A worker's window: a run, a new suggestion, evidence for it (named by
    /// its placeholder), the run's end and the ledger position, filed as one
    /// request; the primary replays it in order with the real ids and
    /// records the machine; the worker keeps its own copy of the position
    /// only after the primary's answer.
    #[tokio::test]
    async fn a_window_is_filed_and_replayed_with_its_ids() {
        tokio::time::timeout(Duration::from_secs(60), async {
            let (_tp, pws, ppool, proots) = store().await;
            let wtmp = tempfile::tempdir().unwrap();
            let wws = wtmp.path();
            std::fs::create_dir_all(wws.join("memory")).unwrap();
            let fake = Fake { primary: Some((pws.clone(), ppool.clone(), proots)), sent: Mutex::new(vec![]), fail: Mutex::new(false), partial: Mutex::new(false) };
            let f = Forward::new(wws, "node-w", &fake, Default::default());
            let w = Writer { pool: &ppool, filer: Some(&f) };
            let run = w.start_run(&ledger::RunStart { pass: "live", session_id: Some("sess-w"), source: Some(Source::Transcript), from_pos: Some(0), to_pos: Some(10), candidate_id: None }).await.unwrap();
            assert!(run < 0, "a placeholder");
            let id = w.create_suggestion(wws, &crate::skills::LibraryRoots::new(wws, None), &sugg("service-deploy")).await.unwrap();
            w.add_evidence(id, &ev("sess-w2")).await.unwrap();
            w.finish_run(run, "ok", None, 1, 1, Some("filed")).await.unwrap();
            w.advance("sess-w", Source::Transcript, None, &ledger::Mark { position: 10, file_size: Some(500), head_hash: None, text_turns: Some(3) }, Outcome::Reviewed, None).await.unwrap();
            assert!(f.own_position("sess-w").await.is_none(), "nothing before the primary's answer");
            f.end_window("live:sess-w:0..10").await.unwrap();
            assert_eq!(fake.sent.lock().unwrap().len(), 1, "one request per window");
            // The primary's rows.
            let (n, machine): (i64, Option<String>) = sqlx::query_as("SELECT COUNT(*), MAX(from_machine) FROM suggestions").fetch_one(&ppool).await.unwrap();
            assert_eq!((n, machine.as_deref()), (1, Some("node-w")));
            let evs: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM suggestion_evidence").fetch_one(&ppool).await.unwrap();
            assert_eq!(evs, 2, "the evidence went to the real id");
            let runs: Vec<(String, String)> = sqlx::query_as("SELECT session_id, outcome FROM review_runs").fetch_all(&ppool).await.unwrap();
            assert_eq!(runs, vec![("sess-w".to_string(), "ok".to_string())], "the run's end found its start");
            let pos: i64 = sqlx::query_scalar("SELECT position FROM reviewed_sessions WHERE session_id = ?1").bind(worker_session_id("node-w", "sess-w")).fetch_one(&ppool).await.unwrap();
            assert_eq!(pos, 10);
            assert_eq!(f.own_position("sess-w").await, Some((10, Some(500))), "the worker's own copy");
            // The overlay: a replica without the row still gives the position.
            let mut rows = std::collections::HashMap::new();
            overlay_ledger(wws, &mut rows).await.unwrap();
            assert_eq!(rows["sess-w"].position, 10);
        })
        .await
        .expect("time limit");
    }

    /// The primary cannot be reached: the pass stops, nothing is queued and
    /// the position stays; the same window and attempt have the same request
    /// id (a resend after a lost answer gets the stored outcome); an outcome
    /// that was not kept makes the next run file the window under a new id.
    #[tokio::test]
    async fn an_unreachable_primary_keeps_the_position() {
        tokio::time::timeout(Duration::from_secs(60), async {
            let wtmp = tempfile::tempdir().unwrap();
            let wws = wtmp.path();
            std::fs::create_dir_all(wws.join("memory")).unwrap();
            let (_tp, _pws, ppool, _r) = store().await;
            let fake = Fake { primary: None, sent: Mutex::new(vec![]), fail: Mutex::new(true), partial: Mutex::new(false) };
            let f = Forward::new(wws, "node-w", &fake, Default::default());
            let w = Writer { pool: &ppool, filer: Some(&f) };
            let mark = ledger::Mark { position: 7, file_size: None, head_hash: None, text_turns: None };
            w.advance("s1", Source::Transcript, None, &mark, Outcome::Filtered, None).await.unwrap();
            assert!(f.end_window("live:s1:0..7").await.is_err());
            assert!(f.own_position("s1").await.is_none(), "the position stays");
            *fake.fail.lock().unwrap() = false;
            w.advance("s1", Source::Transcript, None, &mark, Outcome::Filtered, None).await.unwrap();
            f.end_window("live:s1:0..7").await.unwrap();
            let ids: Vec<String> = fake.sent.lock().unwrap().iter().map(|(i, _)| i.clone()).collect();
            assert_eq!(ids[0], ids[1], "the same window and attempt: the same request id");
            *fake.partial.lock().unwrap() = true;
            w.advance("s2", Source::Transcript, None, &mark, Outcome::Filtered, None).await.unwrap();
            assert!(f.end_window("live:s2:0..7").await.is_err(), "an outcome that was not kept is not a filing");
            *fake.partial.lock().unwrap() = false;
            w.advance("s2", Source::Transcript, None, &mark, Outcome::Filtered, None).await.unwrap();
            f.end_window("live:s2:0..7").await.unwrap();
            let sent = fake.sent.lock().unwrap();
            assert_ne!(sent[2].0, sent[3].0, "filed again under a new attempt");
            assert_eq!(filing_id("node-w", "live:s2:0..7#0", 1), sent[3].0);
        })
        .await
        .expect("time limit");
    }

    #[tokio::test]
    async fn a_filing_publishes_only_after_the_last_part_and_replays_once() {
        let (_tmp, ws, pool, roots) = store().await;
        let first = Filing {
            key: "live:session:0..10".into(),
            writes: vec![Write::SuggestionCreate { s: sugg("service-deploy") }],
            part: 0, parts: 2, first_index: 0, first_ph: -1,
        };
        let last = Filing {
            writes: vec![Write::SuggestionEvidence { id: -1, ev: ev("later") }],
            part: 1, first_index: 1, first_ph: -2,
            ..first.clone()
        };
        async fn counts(pool: &SqlitePool) -> (i64, i64) {
            sqlx::query_as("SELECT (SELECT COUNT(*) FROM suggestions), (SELECT COUNT(*) FROM suggestion_evidence)")
                .fetch_one(pool).await.unwrap()
        }
        apply_filing(&pool, &ws, &roots, &[], 8_000, &first, "node-w").await.unwrap();
        assert_eq!(counts(&pool).await, (0, 0));
        pool.close().await;
        let pool = super::super::open(&ws).await.unwrap();
        sqlx::query("CREATE TRIGGER stop_filing BEFORE INSERT ON learner_filings WHEN NEW.idx = 1
                     BEGIN SELECT RAISE(ABORT, 'stop filing'); END")
            .execute(&pool).await.unwrap();
        assert!(apply_filing(&pool, &ws, &roots, &[], 8_000, &last, "node-w").await.is_err());
        assert_eq!(counts(&pool).await, (0, 0));
        sqlx::query("DROP TRIGGER stop_filing").execute(&pool).await.unwrap();
        for part in [&last, &first, &last] {
            let replay = apply_filing(&pool, &ws, &roots, &[], 8_000, part, "node-w").await.unwrap();
            assert_eq!(replay.applied, 2);
            assert!(replay.failed.is_empty());
            assert_eq!(counts(&pool).await, (1, 2));
        }
    }

    #[test]
    fn a_large_window_is_split_with_contiguous_indexes_and_placeholder_ids() {
        let mut s = sugg("service-deploy");
        s.draft = "x".repeat(PART_MAX_BYTES * 2 / 3);
        let writes = vec![Write::SuggestionCreate { s: s.clone() }, Write::SuggestionCreate { s }];
        let parts = split("live:s:0..10", writes);
        assert_eq!(parts.len(), 2);
        for (i, part) in parts.iter().enumerate() {
            assert_eq!((part.part, part.parts, part.first_index, part.first_ph), (i as u32, 2, i, -1 - i as i64));
            assert!(serde_json::to_vec(part).unwrap().len() <= crate::swarm::forward::MAX_STDIN_BYTES);
        }
    }

    #[tokio::test]
    async fn an_oversized_write_is_skipped_once_after_three_tries() {
        let (_tmp, ws, pool, roots) = store().await;
        let tmp = tempfile::tempdir().unwrap();
        let fake = Fake { primary: Some((ws.clone(), pool.clone(), roots)), sent: Mutex::new(vec![]), fail: Mutex::new(false), partial: Mutex::new(false) };
        let f = Forward::new(tmp.path(), "node-w", &fake, Default::default());
        let writer = Writer { pool: &pool, filer: Some(&f) };
        let oversized = Write::Corrections { profile: "p".into(), session_id: "s".into(), quotes: vec!["x".repeat(crate::swarm::forward::MAX_STDIN_BYTES)] };
        let mark = ledger::Mark { position: 10, file_size: None, head_hash: None, text_turns: None };
        f.file(oversized).await.unwrap();
        writer.advance("s", Source::Transcript, None, &mark, Outcome::Reviewed, None).await.unwrap();
        assert!(f.end_window("live:s:0..10").await.is_err());
        assert!(f.resend_pending().await.is_err());
        assert_eq!(f.own_position("s").await, None);
        f.resend_pending().await.unwrap();
        f.resend_pending().await.unwrap();
        assert_eq!(f.own_position("s").await, Some((10, None)));
        assert_eq!(fake.sent.lock().unwrap().len(), 1);
        let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM learner_skipped_windows")
            .fetch_one(&pool).await.unwrap();
        assert_eq!(count, 1);
        use crate::needs_you::Source as _;
        let skipped = crate::needs_you::sources::LearnerSkipped { workspace_root: ws };
        assert_eq!(skipped.pending().await.unwrap().len(), 1);
    }

    #[tokio::test]
    async fn a_forwarded_filing_stamps_the_sender_and_clears_evidence_claims() {
        let (_tmp, ws, pool, roots) = store().await;
        let part = split("live:s:0..10", vec![Write::SuggestionCreate { s: sugg("service-deploy") }]).pop().unwrap();
        let replay = apply_filing(&pool, &ws, &roots, &[], 8_000, &part, "node-w").await.unwrap();
        assert_eq!(replay.applied, 1);
        let forged = Write::KnowledgeCreate {
            profile: "project".into(),
            s: NewKnowledgeSuggestion {
                profile: "project".into(),
                kind: knowledge::KnowledgeKind::Change,
                draft: "draft".into(),
                rationale: "purported work log".into(),
                origin: knowledge::KnowledgeOrigin::Worklog,
                expected_base: None,
                evidence: vec![],
            },
        };
        let part = split("sessions:s:10", vec![forged]).pop().unwrap();
        let replay = apply_filing(&pool, &ws, &roots, &[], 8_000, &part, "node-w").await.unwrap();
        assert_eq!(replay.applied, 0);
        assert!(replay.failed[0].contains("only with origin learner"));
        let stamp: (String, String, Option<i64>) = sqlx::query_as(
            "SELECT s.from_machine, e.session_kind, e.agent_message FROM suggestions s JOIN suggestion_evidence e ON e.suggestion_id = s.id"
        ).fetch_one(&pool).await.unwrap();
        assert_eq!(stamp, ("node-w".into(), "unknown".into(), None));
        let decision = super::super::apply::decide_skill(&ws, &pool, &Default::default(), &roots, 1, None).await.unwrap();
        assert!(matches!(decision, super::super::apply::Decision::Waits(super::super::apply::WaitReason::Forwarded, reason)
            if reason.contains("filed from node node-w")));
    }

    /// The filing's wire form is closed: an unknown write or field is refused.
    #[test]
    fn the_filing_is_closed() {
        assert!(serde_json::from_str::<Filing>(r#"{"key":"k","writes":[{"write":"mark-own","session_id":"s"}]}"#).is_ok());
        assert!(serde_json::from_str::<Filing>(r#"{"key":"k","writes":[{"write":"drop-table","name":"x"}]}"#).is_err());
        assert!(serde_json::from_str::<Filing>(r#"{"key":"k","writes":[{"write":"mark-own","session_id":"s","x":1}]}"#).is_err());
        assert!(serde_json::from_str::<Filing>(r#"{"key":"k","writes":[],"extra":1}"#).is_err());
    }
}
