//! Learned changes applied without the operator's accept (ADR-049 §4.4
//! "Learning", package C10, with the coordinator's rulings of 2026-11-19).
//!
//! A learned change is text that later sessions load as instructions. The
//! C10 review showed that the source of a change cannot be proven (the
//! records of provenance are files sessions can write, and every source
//! kind can read text from outside the operator), so the fix round's
//! rulings decide by who loads the text:
//!
//! | change | applies by itself when | where it goes | else |
//! |---|---|---|---|
//! | knowledge of a profile, from its work log | the code checks pass | the profile's automatic knowledge, loaded only by its own pipeline sessions | waits |
//! | knowledge of a profile, from the operator's own sessions | `[agents] auto_apply_operator_session_knowledge` is on, the code checks pass and the second review accepts | the same | waits |
//! | knowledge: a first file, the size review, a session's or the operator's filing, a draft that changes accepted text | never | — | waits |
//! | private skill, patch | `[agents] auto_apply_private_skills` is on (default off), the source rule ([`super::provenance::allows_auto`]), the code checks and the second review | the skill | waits |
//! | private skill, create; consolidation | never | — | waits |
//!
//! The code checks ([`super::auto_edit::code_checks`], the stores' accept
//! checks and [`super::line_check`]): the SKILL.md contract with `# Failure
//! modes` or the knowledge size limit, `tools/check-secrets.sh`, the
//! diff-size limit (for a change of an existing file), no heading removed,
//! no frontmatter change and no added command or import line. At most
//! `[agents] auto_daily_limit` automatic changes per target per day: over
//! it, the suggestion is tried again on the next run. The stored
//! provenance is shown with each suggestion as information, labelled not
//! verified.
//!
//! A change to a target that had a change reverted (by the operator or by
//! a failure) never applies by itself again when its text equals a
//! reverted text, nor within [`REVERT_HOLD_DAYS`] of the last revert: it
//! waits ([`WaitReason::Reverted`]).
//!
//! Every suggestion this pass decides is either applied (one commit in
//! `.nucleus/`, one `auto_edits` row with the replaced text and the
//! provenance) or marked with a [`WaitReason`] and left pending for the
//! operator, who decides it as before. A suggestion is decided once: a
//! revision is a new suggestion.
//!
//! [`revert_on_failure`]: when a pipeline item fails, the learned changes
//! applied in the 14 days before it that the failure is linked to are
//! reverted (rule D10.3).

use super::auto_edit::{self, Reviewers, Verdict};
use super::auto::{self, TargetKind};
use super::knowledge::{self, KnowledgeKind, KnowledgeOrigin};
use super::provenance::{self, SourceRecord};
use super::suggestions::{self, SuggestionKind, SuggestionOrigin, SuggestionStatus};
use crate::agents::{private_git, profiles::{self, Profile}};
use crate::config::AgentsConfig;
use crate::skills::LibraryRoots;
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use sqlx::SqlitePool;
use std::path::Path;
use std::time::Duration;

/// A change to a target reverted less than this many days ago waits.
pub const REVERT_HOLD_DAYS: i64 = 30;
/// A failure reverts changes applied at most this many days before it.
pub const FAILURE_WINDOW_DAYS: i64 = 14;
/// The second review is given up after this long: the change waits.
pub const REVIEW_LIMIT: Duration = Duration::from_secs(15 * 60);

/// Why a learned change waits for the operator (code-owned, closed list).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ts_rs::TS)]
#[serde(rename_all = "kebab-case")]
#[ts(export)]
pub enum WaitReason {
    /// A code check failed (format, secrets, size, headings, evidence, the
    /// private repository, the commit).
    Check,
    /// The second review refused, gave no valid answer, failed or timed out.
    Review,
    /// A source session is a pipeline session, of unknown kind, or read an
    /// agent message (rule 3).
    Source,
    /// `nucleus skills suggest` from a pipeline worker or a turn that read
    /// an agent message (rule 4).
    Caller,
    /// The target had a change reverted.
    Reverted,
    /// Knowledge from the operator's own sessions while
    /// `auto_apply_operator_session_knowledge` is off (rule 5).
    OperatorSessions,
    /// A kind of change that always waits: a first knowledge file, a size
    /// review, a filing by a session or the operator, a consolidation.
    Always,
    /// Filed before learned changes applied by themselves (C10 migration).
    Earlier,
    /// `[agents] auto_apply_private_skills` is off (the default): every
    /// learned skill change waits (C10 fix round).
    Setting,
    /// ADR-049 fix round of S11, H4: filed from another node through the
    /// forwarded family; its claims (provenance, session kinds) are not
    /// verified here, so it never applies by itself.
    Forwarded,
}

impl WaitReason {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Check => "check",
            Self::Review => "review",
            Self::Source => "source",
            Self::Caller => "caller",
            Self::Reverted => "reverted",
            Self::OperatorSessions => "operator-sessions",
            Self::Always => "always",
            Self::Earlier => "earlier",
            Self::Setting => "setting",
            Self::Forwarded => "forwarded",
        }
    }
    pub fn parse(s: &str) -> Option<Self> {
        Some(match s {
            "check" => Self::Check,
            "review" => Self::Review,
            "source" => Self::Source,
            "caller" => Self::Caller,
            "reverted" => Self::Reverted,
            "operator-sessions" => Self::OperatorSessions,
            "always" => Self::Always,
            "earlier" => Self::Earlier,
            "setting" => Self::Setting,
            "forwarded" => Self::Forwarded,
            _ => return None,
        })
    }
    /// The code-owned words of the needs-you line.
    pub fn text(self) -> &'static str {
        match self {
            Self::Check => "a check failed",
            Self::Review => "the second review did not accept it",
            Self::Source => "it comes from a pipeline or agent-message session",
            Self::Caller => "a pipeline or agent-message session filed it",
            Self::Reverted => "a change of the same target was reverted",
            Self::OperatorSessions => "it was learned from your own sessions",
            Self::Always => "this kind of change always waits",
            Self::Earlier => "filed before automatic application",
            Self::Setting => "learned skill changes wait for you (auto_apply_private_skills is off)",
            Self::Forwarded => "it was filed from another node; its claims are not verified",
        }
    }
}

/// What one decision did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Decision {
    /// Applied: the `auto_edits` id.
    Applied(i64),
    /// Marked to wait for the operator.
    Waits(WaitReason, String),
    /// Not decided now (the daily limit, no trusted reviewer, a lock):
    /// tried again on the next run.
    Later(String),
}

enum Table {
    Skill,
    Knowledge,
}

impl Table {
    fn name(&self) -> &'static str {
        match self {
            Table::Skill => "suggestions",
            Table::Knowledge => "knowledge_suggestions",
        }
    }
}

async fn wait(pool: &SqlitePool, t: Table, id: i64, why: WaitReason, detail: &str) -> Result<Decision> {
    sqlx::query(&format!(
        "UPDATE {} SET wait_reason = ?2, wait_detail = ?3, updated_at = ?4 WHERE id = ?1 AND status = 'pending' AND wait_reason IS NULL",
        t.name()
    ))
    .bind(id)
    .bind(why.as_str())
    .bind(detail.chars().take(2000).collect::<String>())
    .bind(crate::timestamp::now())
    .execute(pool)
    .await?;
    Ok(Decision::Waits(why, detail.to_string()))
}

/// The node a forwarded filing came from (ADR-049 fix round of S11, H4).
async fn filed_from(pool: &SqlitePool, t: Table, id: i64) -> Result<Option<String>> {
    Ok(sqlx::query_scalar::<_, Option<String>>(&format!("SELECT from_machine FROM {} WHERE id = ?1", t.name())).bind(id).fetch_optional(pool).await?.flatten())
}

async fn undecided(pool: &SqlitePool, t: Table, id: i64) -> Result<bool> {
    let row: Option<(String, Option<String>)> = sqlx::query_as(&format!("SELECT status, wait_reason FROM {} WHERE id = ?1", t.name()))
        .bind(id)
        .fetch_optional(pool)
        .await?;
    Ok(matches!(row, Some((s, None)) if s == "pending"))
}

/// The stored sources of a skill suggestion.
pub async fn skill_sources(pool: &SqlitePool, id: i64) -> Result<Vec<SourceRecord>> {
    let rows: Vec<(Option<String>, Option<String>, Option<i64>)> =
        sqlx::query_as("SELECT session_id, session_kind, agent_message FROM suggestion_evidence WHERE suggestion_id = ?1 ORDER BY id")
            .bind(id)
            .fetch_all(pool)
            .await?;
    Ok(rows
        .into_iter()
        .map(|(session_id, kind, am)| SourceRecord {
            session_id,
            kind: kind.as_deref().map(provenance::SourceKind::parse).unwrap_or(provenance::SourceKind::Unknown),
            agent_message: am.map(|v| v != 0),
        })
        .collect())
}

/// Whether a target had a change reverted that this text repeats, or any
/// revert in the last [`REVERT_HOLD_DAYS`] days.
pub async fn held_by_revert(pool: &SqlitePool, kind: TargetKind, name: &str, draft: &str) -> Result<bool> {
    let since = (chrono::Utc::now() - chrono::Duration::days(REVERT_HOLD_DAYS)).to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
    let n: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM auto_edits WHERE NOT EXISTS (SELECT 1 FROM swarm_object_transfers t WHERE t.head = auto_edits.id AND t.completed_at IS NULL) AND target_kind = ?1 AND name = ?2 AND reverted_at IS NOT NULL
           AND (new_text = ?3 OR reverted_at >= ?4)",
    )
    .bind(kind.as_str())
    .bind(name)
    .bind(draft)
    .bind(since)
    .fetch_one(pool)
    .await?;
    Ok(n > 0)
}

/// The private repository and the committed check script (and, for
/// knowledge, the registry) are what code recorded: `Some(reason)` when not.
async fn inputs_ready(ws: &Path, pool: &SqlitePool, kind: TargetKind) -> Option<String> {
    let private = crate::skills::private_dir(ws);
    if !private_git::is_repo(&private) {
        return Some(format!("{} is not a git repository; an automatic change must be a commit there", private.display()));
    }
    if let Err(e) = crate::agents::trust::check_secrets_script_committed(ws).await {
        return Some(format!("{e:#}"));
    }
    if kind == TargetKind::Knowledge {
        if let Err(e) = crate::agents::trust::check_registry(pool, ws).await {
            return Some(format!("{e:#}"));
        }
    }
    None
}

/// The second review, bounded by [`REVIEW_LIMIT`]: `Ok` with the reviewer
/// and the raw answer when it accepted, else the wait reason's detail.
async fn reviewed(
    pool: &SqlitePool,
    kind: TargetKind,
    id: i64,
    draft_hash: &str,
    reviewers: &Reviewers<'_>,
    prompt: &str,
) -> Result<std::result::Result<(String, String, i64), String>> {
    let run = auto_edit::second_review(reviewers.primary, reviewers.fallback, prompt);
    let (who, answer, raw) = match tokio::time::timeout(REVIEW_LIMIT, run).await {
        Ok(Ok(r)) => r,
        // Package S3: the review's session waited at the send gate: nothing
        // is recorded, the suggestion stays undecided.
        Ok(Err(w)) => return Err(anyhow::Error::new(w)),
        Err(_) => ("-".to_string(), None, "the second review timed out".to_string()),
    };
    let verdict = answer.as_ref().map(|a| a.verdict);
    let outcome = if verdict == Some(Verdict::Accept) { "accepted" } else { "waits" };
    let review_id = auto_edit::record_review(pool, kind, id, &who, &format!("{verdict:?}"), outcome, &raw, draft_hash).await?;
    Ok(match answer {
        Some(a) if a.verdict == Verdict::Accept => Ok((who, serde_json::to_string(&a)?, review_id)),
        Some(a) => Err(format!("the second review ({who}) refused: {}", a.reason.map(|r| r.as_str()).unwrap_or("no reason"))),
        None => Err(format!("the second review ({who}) gave no valid answer")),
    })
}

/// Decide skill suggestion `id`. `reviewers`: `None` when no trusted
/// reviewer exists this run (a change that reaches the review is tried
/// again later).
pub async fn decide_skill(
    ws: &Path,
    pool: &SqlitePool,
    cfg: &AgentsConfig,
    roots: &LibraryRoots,
    id: i64,
    reviewers: Option<&Reviewers<'_>>,
) -> Result<Decision> {
    let k = TargetKind::Skill;
    let Some(s) = suggestions::get(pool, id).await? else { anyhow::bail!("there is no suggestion #{id}") };
    if s.status != SuggestionStatus::Pending || !undecided(pool, Table::Skill, id).await? {
        return Ok(Decision::Later("not an undecided pending suggestion".into()));
    }
    if let Some(n) = filed_from(pool, Table::Skill, id).await? {
        return wait(pool, Table::Skill, id, WaitReason::Forwarded, &format!("filed from node {n}; its claims are not verified")).await;
    }
    if !s.retires.is_empty() {
        return wait(pool, Table::Skill, id, WaitReason::Always, "a consolidation retires skills").await;
    }
    // C10 fix round (ruling C10-3): a new skill file never applies by itself.
    if s.kind == SuggestionKind::Create {
        return wait(pool, Table::Skill, id, WaitReason::Always, "a new skill always waits").await;
    }
    // Ruling C10-1/C10-2: the automatic skill path runs only when the
    // operator turned it on.
    if !cfg.auto_apply_private_skills {
        return wait(pool, Table::Skill, id, WaitReason::Setting, "[agents] auto_apply_private_skills is off").await;
    }
    let sources = skill_sources(pool, id).await?;
    if !provenance::allows_auto(&sources) {
        let why = if s.origin == SuggestionOrigin::Manual { WaitReason::Caller } else { WaitReason::Source };
        let kinds: Vec<String> = sources
            .iter()
            .map(|r| format!("{}{}", r.kind.as_str(), match r.agent_message { Some(true) => " (agent message)", Some(false) => "", None => " (not checked)" }))
            .collect();
        return wait(pool, Table::Skill, id, why, &format!("sources: {}", if kinds.is_empty() { "none".into() } else { kinds.join(", ") })).await;
    }
    if held_by_revert(pool, k, &s.name, &s.draft).await? {
        return wait(pool, Table::Skill, id, WaitReason::Reverted, "a change of this skill was reverted").await;
    }
    if auto_edit::edits_today(pool, k, &s.name).await? >= cfg.auto_daily_limit as i64 {
        return Ok(Decision::Later(format!("the daily limit of {} automatic changes is reached", cfg.auto_daily_limit)));
    }
    if let Some(why) = inputs_ready(ws, pool, k).await {
        return wait(pool, Table::Skill, id, WaitReason::Check, &why).await;
    }
    let review = suggestions::review(pool, ws, roots, id).await?.context("vanished")?;
    let current = review.live.as_ref().and_then(|l| l.text.clone()).unwrap_or_default();
    let mut issues = review.accept_blockers.clone();
    issues.extend(auto_edit::code_checks(ws, cfg, &current, &s.draft, s.kind == SuggestionKind::Patch).await);
    // The stored draft carries the code-set keys already (`prepare_draft`
    // at filing); those keys are not counted as a change.
    issues.extend(super::line_check::check_skill(&current, &s.draft).into_iter().map(|r| r.text()));
    if !issues.is_empty() {
        return wait(pool, Table::Skill, id, WaitReason::Check, &issues.join("; ")).await;
    }
    let Some(reviewers) = reviewers else { return Ok(Decision::Later("no trusted second reviewer".into())) };
    let evidence = match crate::agents::evidence::resolve_skill(ws, &s, reviewers.transcript_override.as_deref()).await {
        Ok(e) => e,
        Err(why) => return wait(pool, Table::Skill, id, WaitReason::Check, &format!("the evidence cannot be verified by code: {why}")).await,
    };
    let rendered: Vec<String> = evidence.iter().map(|e| e.render()).collect();
    let prompt = auto_edit::review_prompt(k, &s.name, &current, &s.draft, &s.rationale, &rendered);
    let (who, answer, review_id) = match reviewed(pool, k, id, &review.draft_hash, reviewers, &prompt).await? {
        Ok(x) => x,
        Err(why) => return wait(pool, Table::Skill, id, WaitReason::Review, &why).await,
    };
    let _lock = auto::lock(ws).await?;
    if !undecided(pool, Table::Skill, id).await? {
        return Ok(Decision::Later("decided while the review ran".into()));
    }
    if auto_edit::edits_today(pool, k, &s.name).await? >= cfg.auto_daily_limit as i64 {
        return Ok(Decision::Later("the daily limit was reached while the review ran".into()));
    }
    let library = super::library_lock(ws, Duration::from_secs(10)).await?;
    let out = match suggestions::accept_locked_auto(pool, ws, roots, id, &review.draft_hash, &library).await {
        Ok(o) => o,
        Err(e) => return wait(pool, Table::Skill, id, WaitReason::Check, &format!("{e:#}")).await,
    };
    let rel = format!(".claude/skills/{}", s.name);
    let committed = private_git::commit_paths(&crate::skills::private_dir(ws), &[&rel], &format!("skills: learned change of {} (suggestion #{id})", s.name));
    let commit = match committed {
        Ok(private_git::Committed::Sha(sha)) => sha,
        other => {
            // No commit, no change: the file and the suggestion go back. Only
            // a patch gets here (a create always waits).
            let _ = profiles::write_atomic(Path::new(&out.path), &current);
            // The index entry the failed commit staged goes too, and the
            // suggestions this accept marked superseded are pending again
            // (review C10-8).
            let _ = private_git::unstage(&crate::skills::private_dir(ws), &[&rel]);
            let now = crate::timestamp::now();
            sqlx::query("UPDATE suggestions SET status = 'pending', decided_at = NULL, updated_at = ?2 WHERE id = ?1")
                .bind(id)
                .bind(&now)
                .execute(pool)
                .await?;
            for sid in &out.superseded {
                sqlx::query(
                    "UPDATE suggestions SET status = 'pending', superseded_by = NULL, decided_at = NULL, updated_at = ?3
                      WHERE id = ?1 AND status = 'superseded' AND superseded_by = ?2",
                )
                .bind(sid)
                .bind(id)
                .bind(&now)
                .execute(pool)
                .await?;
            }
            drop(library);
            let why = match other {
                Err(e) => format!("{e:#}"),
                Ok(c) => format!("{c:?}"),
            };
            return wait(pool, Table::Skill, id, WaitReason::Check, &format!("the change was not committed in .nucleus ({why}); restored")).await;
        }
    };
    drop(library);
    let edit = auto_edit::insert_edit(
        pool,
        &auto_edit::NewEdit {
            kind: k,
            name: &s.name,
            suggestion: id,
            review_id,
            path: Path::new(&out.path),
            previous: Some(&current),
            new_text: &s.draft,
            commit: Some(&commit),
            reviewer: &who,
            review_json: &answer,
            provenance: &serde_json::to_string(&sources)?,
            repository: None,
        },
    )
    .await?;
    Ok(Decision::Applied(edit))
}

/// Decide the knowledge suggestion `id` of `profile`.
pub async fn decide_knowledge(
    ws: &Path,
    pool: &SqlitePool,
    cfg: &AgentsConfig,
    profile: &Profile,
    id: i64,
    reviewers: Option<&Reviewers<'_>>,
) -> Result<Decision> {
    let k = TargetKind::Knowledge;
    let Some(s) = knowledge::get(pool, id).await? else { anyhow::bail!("there is no knowledge suggestion #{id}") };
    if s.status != SuggestionStatus::Pending || s.profile != profile.name || !undecided(pool, Table::Knowledge, id).await? {
        return Ok(Decision::Later("not an undecided pending suggestion of this profile".into()));
    }
    if let Some(n) = filed_from(pool, Table::Knowledge, id).await? {
        return wait(pool, Table::Knowledge, id, WaitReason::Forwarded, &format!("filed from node {n}; its claims are not verified")).await;
    }
    let needs_review = match (s.kind, s.origin) {
        (KnowledgeKind::First, _) => return wait(pool, Table::Knowledge, id, WaitReason::Always, "a first knowledge file").await,
        (_, KnowledgeOrigin::Worklog) => false,
        (_, KnowledgeOrigin::Learner) if cfg.auto_apply_operator_session_knowledge => true,
        (_, KnowledgeOrigin::Learner) => {
            return wait(pool, Table::Knowledge, id, WaitReason::OperatorSessions, "[agents] auto_apply_operator_session_knowledge is off").await;
        }
        (_, o) => return wait(pool, Table::Knowledge, id, WaitReason::Always, &format!("origin {}", o.as_str())).await,
    };
    if auto_edit::edits_today(pool, k, &profile.name).await? >= cfg.auto_daily_limit as i64 {
        return Ok(Decision::Later(format!("the daily limit of {} automatic changes is reached", cfg.auto_daily_limit)));
    }
    if let Some(why) = inputs_ready(ws, pool, k).await {
        return wait(pool, Table::Knowledge, id, WaitReason::Check, &why).await;
    }
    let (live, old_auto) = match crate::agents::trust::pipeline_knowledge(ws, Some(pool), profile).await {
        Ok(k) => (k.accepted.text.clone(), k.automatic),
        Err(e) => return wait(pool, Table::Knowledge, id, WaitReason::Check, &format!("{e:#}")).await,
    };
    // Ruling C10-4: an automatic change writes only the automatic file and
    // never changes accepted text; its new lines are appended there.
    let Some(part) = knowledge::auto_part(&live, &s.draft) else {
        return wait(pool, Table::Knowledge, id, WaitReason::Check, "the change changes or removes knowledge you accepted").await;
    };
    let new_auto = knowledge::merge_auto(&old_auto, &part);
    if held_by_revert(pool, k, &profile.name, &new_auto).await? {
        return wait(pool, Table::Knowledge, id, WaitReason::Reverted, "a change of this knowledge was reverted").await;
    }
    let review = knowledge::review(pool, ws, cfg.knowledge_max_chars, Some(profile), id).await?.context("vanished")?;
    let mut issues = review.accept_blockers.clone();
    issues.extend(auto_edit::code_checks(ws, cfg, &live, &s.draft, true).await);
    issues.extend(super::line_check::check_knowledge(&live, &s.draft).into_iter().map(|r| r.text()));
    issues.extend(super::line_check::check_knowledge(&old_auto, &new_auto).into_iter().map(|r| r.text()));
    if !issues.is_empty() {
        return wait(pool, Table::Knowledge, id, WaitReason::Check, &issues.join("; ")).await;
    }
    // The evidence is resolved by code for every path (a work-log entry
    // the store does not have is a failed check).
    let evidence = match crate::agents::evidence::resolve_knowledge(ws, pool, &s, reviewers.and_then(|r| r.transcript_override.as_deref())).await {
        Ok(e) => e,
        Err(why) => return wait(pool, Table::Knowledge, id, WaitReason::Check, &format!("the evidence cannot be verified by code: {why}")).await,
    };
    let (who, answer, review_id) = if needs_review {
        let Some(reviewers) = reviewers else { return Ok(Decision::Later("no trusted second reviewer".into())) };
        let rendered: Vec<String> = evidence.iter().map(|e| e.render()).collect();
        let prompt = auto_edit::review_prompt(k, &profile.name, &live, &s.draft, &s.rationale, &rendered);
        match reviewed(pool, k, id, &review.draft_hash, reviewers, &prompt).await? {
            Ok(x) => x,
            Err(why) => return wait(pool, Table::Knowledge, id, WaitReason::Review, &why).await,
        }
    } else {
        let review_id = auto_edit::record_review(pool, k, id, "code", "Accept", "accepted", "{}", &review.draft_hash).await?;
        ("code".to_string(), "{}".to_string(), review_id)
    };
    let _lock = auto::lock(ws).await?;
    if !undecided(pool, Table::Knowledge, id).await? {
        return Ok(Decision::Later("decided while the checks ran".into()));
    }
    let a = match knowledge::accept(pool, ws, cfg.knowledge_max_chars, profile, id, &review.draft_hash, knowledge::DecidedBy::Auto).await {
        Ok(a) => a,
        Err(e) => return wait(pool, Table::Knowledge, id, WaitReason::Check, &format!("{e:#}")).await,
    };
    let Some(commit) = a.commit.clone() else {
        anyhow::bail!("knowledge suggestion #{id} was written without a commit");
    };
    let sources = serde_json::json!({ "origin": s.origin.as_str(), "evidence": knowledge::evidence_sources(pool, id).await? });
    let edit = auto_edit::insert_edit(
        pool,
        &auto_edit::NewEdit {
            kind: k,
            name: &profile.name,
            suggestion: id,
            review_id,
            path: &profile.auto_knowledge_path(ws),
            previous: Some(&a.previous),
            new_text: &new_auto,
            commit: Some(&commit),
            reviewer: &who,
            review_json: &answer,
            provenance: &sources.to_string(),
            repository: profile.engineer.as_ref().and_then(|e| e.github.as_deref()).map(str::to_ascii_lowercase).as_deref(),
        },
    )
    .await?;
    Ok(Decision::Applied(edit))
}

/// The nightly pass (and `nucleus agents auto run`): decide every
/// undecided pending suggestion. One line per decision.
pub async fn run(
    ws: &Path,
    pool: &SqlitePool,
    cfg: &AgentsConfig,
    profiles: &[Profile],
    roots: &LibraryRoots,
    reviewers: Option<&Reviewers<'_>>,
) -> Vec<String> {
    let mut lines = Vec::new();
    let line = |what: String, id: i64, d: Result<Decision>| match d {
        Ok(Decision::Applied(e)) => Some(format!("{what} #{id}: applied (change {e})")),
        Ok(Decision::Waits(w, _)) => Some(format!("{what} #{id}: waits for the operator ({})", w.text())),
        Ok(Decision::Later(why)) => Some(format!("{what} #{id}: not decided this run ({why})")),
        Err(e) if crate::swarm::gate::waits(&e).is_some() => Some(format!("{what} #{id}: not decided this run ({e:#})")),
        Err(e) => Some(format!("{what} #{id}: failed: {e:#}")),
    };
    let skills: Vec<i64> = sqlx::query_scalar("SELECT id FROM suggestions WHERE status = 'pending' AND wait_reason IS NULL ORDER BY id")
        .fetch_all(pool)
        .await
        .unwrap_or_default();
    for id in skills {
        lines.extend(line("skill suggestion".into(), id, decide_skill(ws, pool, cfg, roots, id, reviewers).await));
    }
    for p in profiles {
        let pending: Option<i64> = sqlx::query_scalar(
            "SELECT id FROM knowledge_suggestions WHERE profile = ?1 AND status = 'pending' AND wait_reason IS NULL",
        )
        .bind(&p.name)
        .fetch_optional(pool)
        .await
        .ok()
        .flatten();
        if let Some(id) = pending {
            lines.extend(line(format!("knowledge of {}", p.name), id, decide_knowledge(ws, pool, cfg, p, id, reviewers).await));
        }
    }
    lines
}

// ─── revert on failure (rule D10.3) ─────────────────────────────────────────

/// A failed pipeline item, as the revert rule reads it.
#[derive(Debug, Clone)]
pub struct FailedItem<'a> {
    /// `owner/name` of the run's repository.
    pub repo: &'a str,
    pub run_id: i64,
    pub item_seq: i64,
}

/// The builder tasks of a failed item: (task id, session id).
async fn builder_sessions(tasks: &SqlitePool, f: &FailedItem<'_>) -> Result<Vec<(String, Option<String>)>> {
    Ok(sqlx::query_as(
        "SELECT t.id, t.session_id FROM tasks t JOIN task_links l ON l.task_id = t.id
          WHERE t.kind = 'work-build' AND t.origin = 'pipeline' AND t.origin_ref = ?1
            AND l.rel = 'item' AND l.target = ?2",
    )
    .bind(format!("work:{}", f.run_id))
    .bind(f.item_seq.to_string())
    .fetch_all(tasks)
    .await?)
}

/// The learned changes a failed item reverts: (edit id, the reason
/// reference). A skill change applied within [`FAILURE_WINDOW_DAYS`]
/// before now and used (C8 record, at least one distinct builder session or
/// task of the item, after the change applied); a knowledge change of a
/// profile of the item's repository applied within the window.
pub async fn linked_changes(pool: &SqlitePool, builders: &[(String, Option<String>)], repo: &str) -> Result<Vec<i64>> {
    let since = (chrono::Utc::now() - chrono::Duration::days(FAILURE_WINDOW_DAYS)).to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
    let mut out = Vec::new();
    let skills: Vec<(i64, String, String)> = sqlx::query_as(
        "SELECT id, name, applied_at FROM auto_edits WHERE review_id IS NOT NULL AND target_kind = 'skill' AND reverted_at IS NULL AND accepted_at IS NULL
           AND applied_at >= ?1 ORDER BY id",
    )
    .bind(&since)
    .fetch_all(pool)
    .await?;
    for (id, name, applied_at) in skills {
        let mut sessions = std::collections::HashSet::new();
        for (task, session) in builders {
            let n: i64 = sqlx::query_scalar(
                "SELECT COUNT(*) FROM skill_uses WHERE tree = 'personal' AND skill = ?1 AND source = 'hook' AND used_at >= ?2
                   AND (task_id = ?3 OR (?4 IS NOT NULL AND session_id = ?4))",
            )
            .bind(&name)
            .bind(&applied_at)
            .bind(task)
            .bind(session.as_deref())
            .fetch_one(pool)
            .await?;
            if n > 0 {
                sessions.insert(session.clone().unwrap_or_else(|| task.clone()));
            }
        }
        if !sessions.is_empty() {
            out.push(id);
        }
    }
    let knowledge: Vec<i64> = sqlx::query_scalar(
        "SELECT id FROM auto_edits WHERE review_id IS NOT NULL AND target_kind = 'knowledge' AND reverted_at IS NULL AND accepted_at IS NULL
           AND applied_at >= ?1 AND repository = ?2 ORDER BY id",
    )
    .bind(&since)
    .bind(repo.to_ascii_lowercase())
    .fetch_all(pool)
    .await?;
    out.extend(knowledge);
    Ok(out)
}

/// Revert the learned changes a failed item is linked to (rule D10.3),
/// each through [`auto_edit::revert_as`] (restore, one commit in
/// `.nucleus/`). Each change is reverted, and so reported, once: a later
/// failure finds it reverted. A revert that cannot be done (the file
/// changed by hand) is recorded on the row and reported once too.
/// Returns one line per change.
pub async fn revert_on_failure(ws: &Path, tasks: &SqlitePool, f: FailedItem<'_>) -> Result<Vec<String>> {
    let path = ws.join(super::DB_PATH);
    if !path.exists() {
        return Ok(Vec::new());
    }
    let pool = super::open(ws).await?;
    let builders = builder_sessions(tasks, &f).await?;
    let reference = format!("run {} item {}", f.run_id, f.item_seq);
    let mut lines = Vec::new();
    // Newest first (review C10-6): each revert then finds its own text.
    let mut ids = linked_changes(&pool, &builders, f.repo).await?;
    ids.sort_unstable_by(|a, b| b.cmp(a));
    for id in ids {
        match auto_edit::revert_as(ws, &pool, id, auto_edit::RevertBy::Failure(reference.clone())).await {
            Ok(_) => lines.push(format!("learned change {id} reverted after a failed item ({reference})")),
            Err(e) => {
                sqlx::query("UPDATE auto_edits SET revert_error = ?2, revert_ref = ?3 WHERE id = ?1 AND reverted_at IS NULL AND revert_error IS NULL")
                    .bind(id)
                    .bind(format!("{e:#}").chars().take(500).collect::<String>())
                    .bind(&reference)
                    .execute(&pool)
                    .await?;
                lines.push(format!("learned change {id} linked to a failed item could not be reverted: {e:#}"));
            }
        }
    }
    pool.close().await;
    Ok(lines)
}

#[cfg(test)]
#[path = "apply_tests.rs"]
mod tests;
