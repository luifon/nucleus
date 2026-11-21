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
use super::suggestions::{self, NewEvidence, NewSuggestion};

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
}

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
        apply_one(self.pool, self.ws, self.roots, self.profiles, self.knowledge_max_chars, &w).await
    }
    async fn end_window(&self, _key: &str) -> Result<()> {
        Ok(())
    }
    fn forwards(&self) -> bool {
        false
    }
}

async fn apply_one(
    pool: &SqlitePool,
    ws: &Path,
    roots: &crate::skills::LibraryRoots,
    profiles: &[crate::agents::profiles::Profile],
    max_chars: usize,
    w: &Write,
) -> Result<Ret> {
    Ok(match w {
        Write::LedgerAdvance { session_id, source, agent, position, file_size, head_hash, text_turns, outcome, signals } => {
            let mark = ledger::Mark { position: *position, file_size: *file_size, head_hash: head_hash.as_deref(), text_turns: *text_turns };
            ledger::advance(pool, session_id, *source, agent.as_deref(), &mark, *outcome, signals.as_deref()).await?;
            Ret::None
        }
        Write::LedgerFailure { session_id, source, agent, position } => Ret::Count(ledger::record_failure(pool, session_id, *source, agent.as_deref(), *position).await?),
        Write::LedgerSize { session_id, position, file_size } => {
            ledger::record_size(pool, session_id, *position, *file_size).await?;
            Ret::None
        }
        Write::MarkOwn { session_id } => {
            ledger::mark_own(pool, session_id).await?;
            Ret::None
        }
        Write::RunStart { pass, session_id, source, from_pos, to_pos, candidate_id } => Ret::Id(
            ledger::start_run(
                pool,
                &ledger::RunStart { pass, session_id: session_id.as_deref(), source: *source, from_pos: *from_pos, to_pos: *to_pos, candidate_id: *candidate_id },
            )
            .await?,
        ),
        Write::RunFinish { run, outcome, review_session_id, created, evidence_added, detail } => {
            ledger::finish_run(pool, *run, outcome, review_session_id.as_deref(), *created, *evidence_added, detail.as_deref()).await?;
            Ret::None
        }
        Write::SuggestionCreate { s } => Ret::Id(suggestions::create(pool, ws, roots, s).await?),
        Write::SuggestionEvidence { id, ev } => {
            suggestions::add_evidence(pool, *id, ev).await?;
            Ret::None
        }
        Write::SuggestionRevise { id, s } => Ret::Id(suggestions::revise(pool, ws, roots, *id, s).await?),
        Write::CandidateRecord { name, description, skill, ev } => Ret::Recorded(candidates::record(pool, name, description, skill.as_deref(), ev).await?),
        Write::CandidateEvidence { id, ev } => Ret::Recorded(candidates::add_evidence(pool, *id, ev).await?),
        Write::SessionMark { session_id, profile, lines, size, outcome } => {
            crate::agents::knowledge_review::set_session_mark(pool, session_id, profile, *lines as usize, *size as u64, outcome).await?;
            Ret::None
        }
        Write::Corrections { profile, session_id, quotes } => Ret::Count(crate::agents::knowledge_review::record_corrections(pool, profile, session_id, quotes).await? as i64),
        Write::KnowledgeStart { profile, pass } => Ret::Id(knowledge::start_review(pool, profile, pass).await?),
        Write::KnowledgeCreate { profile, s } => {
            let p = profiles.iter().find(|p| &p.name == profile).with_context(|| format!("no profile `{profile}` on this node"))?;
            Ret::Id(knowledge::create(pool, ws, max_chars, p, s).await?)
        }
        Write::KnowledgeFinish { run, outcome, suggestion, cursor, detail } => {
            knowledge::finish_review(pool, *run, outcome, *suggestion, cursor.as_deref(), detail.as_deref()).await?;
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

/// The watermark keys of a worker's own positions.
fn pos_key(session: &str) -> String {
    format!("learner.pos.{session}")
}
fn attempt_key(window: &str) -> String {
    use sha2::{Digest, Sha256};
    format!("learner.attempt.{}", Sha256::digest(window.as_bytes()).iter().take(8).map(|b| format!("{b:02x}")).collect::<String>())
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
        let attempt: i64 = crate::chore_state::watermark(self.ws, &attempt_key(key)).await?.and_then(|v| v.parse().ok()).unwrap_or(0);
        let id = filing_id(self.node, key, attempt);
        let filing = Filing { key: key.to_string(), writes };
        let a = self.sender.send(&id, &filing).await?;
        // A request that ran on the primary but whose outcome was not kept
        // (it stopped in the middle) is filed again under a new attempt at
        // the next run; the position stays.
        if a.repeated && a.outcome.stderr.contains("ran this request earlier") {
            crate::chore_state::set_watermark(self.ws, &attempt_key(key), &(attempt + 1).to_string()).await?;
            bail!("the primary ran filing {id} earlier but kept no outcome; the window is filed again at the next run");
        }
        if a.outcome.code != 0 {
            bail!("the primary refused filing {id}: {}", a.outcome.stderr.trim());
        }
        // This machine's own copy of the positions the primary now has.
        for w in &filing.writes {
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

    fn forwards(&self) -> bool {
        true
    }

    async fn own_position(&self, session_id: &str) -> Option<(i64, Option<i64>)> {
        let v = crate::chore_state::watermark(self.ws, &pos_key(session_id)).await.ok().flatten()?;
        match serde_json::from_str::<Write>(&v).ok()? {
            Write::LedgerAdvance { position, file_size, .. } => Some((position, file_size)),
            _ => None,
        }
    }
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

/// Replay `filing` on this node (the primary) in order: each placeholder id
/// becomes the id its write got here; a write that names a placeholder
/// whose write failed is skipped; a suggestion records `from_machine`.
pub async fn apply_filing(
    pool: &SqlitePool,
    ws: &Path,
    roots: &crate::skills::LibraryRoots,
    profiles: &[crate::agents::profiles::Profile],
    max_chars: usize,
    filing: &Filing,
    from_machine: &str,
) -> Result<Replayed> {
    let mut map: std::collections::HashMap<i64, i64> = std::collections::HashMap::new();
    let mut failed_ph: std::collections::HashSet<i64> = std::collections::HashSet::new();
    let mut ph = -1i64;
    let mut out = Replayed::default();
    for w in &filing.writes {
        crate::swarm::gate::control_unit(ws).map_err(|refusal| crate::swarm::gate::Waits { kind: crate::swarm::gate::ActionKind::ControlTick, refusal })?;
        // The placeholder this write would have got on the worker.
        let own = matches!(w, Write::RunStart { .. } | Write::SuggestionCreate { .. } | Write::SuggestionRevise { .. } | Write::KnowledgeStart { .. } | Write::KnowledgeCreate { .. } | Write::CandidateRecord { .. })
            .then(|| {
                let v = ph;
                ph -= 1;
                v
            });
        let mut w = w.clone();
        let mut named_failed = false;
        {
            let fix = |id: &mut i64, failed: &mut bool| {
                if *id < 0 {
                    match map.get(id) {
                        Some(real) => *id = *real,
                        None => *failed = true,
                    }
                }
            };
            match &mut w {
                Write::RunFinish { run, .. } => fix(run, &mut named_failed),
                Write::SuggestionEvidence { id, .. } | Write::SuggestionRevise { id, .. } | Write::CandidateEvidence { id, .. } => fix(id, &mut named_failed),
                Write::KnowledgeFinish { run, suggestion, .. } => {
                    fix(run, &mut named_failed);
                    if let Some(s) = suggestion.as_mut() {
                        if *s < 0 {
                            *suggestion = map.get(s).copied();
                        }
                    }
                }
                _ => {}
            }
        }
        if named_failed {
            if let Some(p) = own {
                failed_ph.insert(p);
            }
            out.failed.push(format!("{}: names a write that failed", kind(&w)));
            continue;
        }
        match apply_one(pool, ws, roots, profiles, max_chars, &w).await {
            Ok(r) => {
                out.applied += 1;
                if let Some(p) = own {
                    map.insert(p, r.id());
                }
                match (&w, &r) {
                    (Write::SuggestionCreate { .. } | Write::SuggestionRevise { .. }, Ret::Id(id)) => {
                        sqlx::query("UPDATE suggestions SET from_machine = ?2 WHERE id = ?1").bind(id).bind(from_machine).execute(pool).await?;
                    }
                    (Write::KnowledgeCreate { .. }, Ret::Id(id)) => {
                        sqlx::query("UPDATE knowledge_suggestions SET from_machine = ?2 WHERE id = ?1").bind(id).bind(from_machine).execute(pool).await?;
                    }
                    _ => {}
                }
            }
            Err(e) => {
                if let Some(p) = own {
                    failed_ph.insert(p);
                }
                out.failed.push(format!("{}: {e:#}", kind(&w)));
            }
        }
    }
    let _ = failed_ph;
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
            let pos: i64 = sqlx::query_scalar("SELECT position FROM reviewed_sessions WHERE session_id = 'sess-w'").fetch_one(&ppool).await.unwrap();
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
            assert_eq!(filing_id("node-w", "live:s2:0..7", 1), sent[3].0);
        })
        .await
        .expect("time limit");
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
