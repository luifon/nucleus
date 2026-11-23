//! The "what needs you" sources whose stores core owns (ADR-046): work
//! runs and their lead questions (ADR-036, ADR-049), skill suggestions
//! (ADR-038), approval requests (ADR-040, ADR-041), and knowledge
//! suggestions, monthly agent reviews and automatic edits (ADR-042). Each
//! opens its store read-only and treats a store that does not exist yet as
//! empty.

use super::{AutoEditTarget, Entry, Pending, ReviewVerdict, Source, WorkStop};
use crate::work::{hidden, run_state::RunState, store};
use anyhow::Result;
use std::path::PathBuf;

/// ADR-036 work runs that wait for the operator: a plan to approve, a hold
/// to release, a failed or blocked step to retry or cancel, and the lead's
/// question (reported as a session question). A run whose agent is running,
/// that waits for the lead's next turn, or that is in a state Nucleus
/// advances on its own, waits for nobody.
pub struct WorkRuns {
    pub workspace_root: PathBuf,
}

/// What `run` waits for from the operator, if anything. `waits_for_operator`
/// is [`store::lead_waits_for_operator`] of the run's thread; it is read
/// only in planning.
pub fn work_pending(run: &store::Run, waits_for_operator: bool) -> Option<Pending> {
    let n = run.id;
    match run.run_state()? {
        RunState::Planning if run.current_task_id.is_some() || !waits_for_operator => None,
        RunState::Planning if run.plan_version > 0 && run.plan_draft.is_some() => Some(Pending::WorkPlan { item: n, version: run.plan_version }),
        RunState::Planning => Some(Pending::WorkQuestion { item: n }),
        RunState::Held => {
            let findings = run
                .hold_json
                .as_deref()
                .and_then(|j| serde_json::from_str::<hidden::Hold>(j).ok())
                .map(|h| h.findings.len())
                .unwrap_or(0);
            Some(Pending::WorkHeld { item: n, findings })
        }
        RunState::Failed => Some(Pending::WorkStopped { item: n, stop: WorkStop::Failed }),
        RunState::Blocked => Some(Pending::WorkStopped { item: n, stop: WorkStop::Blocked }),
        _ => None,
    }
}

#[async_trait::async_trait]
impl Source for WorkRuns {
    fn name(&self) -> &'static str {
        "work items"
    }

    async fn pending(&self) -> Result<Vec<Entry>> {
        // Opened without the legacy rename: a reader never moves files.
        let Some(pool) = store::open_existing_read_only(&self.workspace_root).await? else {
            return Ok(Vec::new());
        };
        if !store::schema_ready(&pool).await {
            pool.close().await;
            return Ok(Vec::new());
        }
        let result = async {
            let mut out = Vec::new();
            for it in store::runs_in_operator_stages(&pool).await? {
                let waits = it.stage == "planning"
                    && it.current_task_id.is_none()
                    && store::lead_waits_for_operator(&store::messages(&pool, it.id).await?);
                if let Some(p) = work_pending(&it, waits) {
                    out.push(Entry::new(p).since(it.updated_at.clone()));
                }
            }
            // ADR-049 C2 fix round: sessions with no model left, and models
            // outside the allowed lists (both tables exist from work.db 28).
            for w in store::choice_waits(&pool).await? {
                let level = crate::models::LEVELS.into_iter().find(|l| *l == w.level).unwrap_or("hard");
                out.push(Entry::new(Pending::WorkModelWait { item: w.run_id, level }).since(w.since));
            }
            // ADR-049 C5: runs waiting for the usage guard, one line each.
            for u in store::usage_waits(&pool).await? {
                let cause = u.cause.as_deref().and_then(crate::usage::guard::ProbeCause::parse);
                out.push(Entry::new(Pending::WorkUsageWait { item: u.run_id, cause }).since(u.since));
            }
            for m in store::unlisted_models(&pool).await? {
                out.push(Entry::new(Pending::UnlistedModel { id: m.id }).since(m.seen_at));
            }
            // ADR-049 C11 fix round: arrivals that failed for good.
            if self.workspace_root.join(crate::intake::store::INTAKE_DB_PATH).exists() {
                if let Ok(db) = crate::db::open_read_only(&self.workspace_root.join(crate::intake::store::INTAKE_DB_PATH)).await {
                    for a in crate::intake::store::failed_arrivals(&db).await.unwrap_or_default() {
                        out.push(Entry::new(Pending::IntakeFailed { id: a.id }).since(a.received_at));
                    }
                    db.close().await;
                }
            }
            anyhow::Ok(out)
        }
        .await;
        pool.close().await;
        result
    }
}

/// `skill_learner.db` opened read-only, and how far it is behind this
/// build's schema: `Some((applied, known))` when its highest applied
/// migration is older than the newest this build knows. `None` store when
/// the file does not exist. The reader never migrates it: the store is
/// migrated by the commands that write it (`skill_learner::open`).
async fn skill_learner_store(ws: &std::path::Path) -> Result<Option<(sqlx::SqlitePool, Option<(i64, i64)>)>> {
    let Some(pool) = crate::skill_learner::open_read_only(ws).await? else {
        return Ok(None);
    };
    let known = crate::skill_learner::SCHEMA.migrations.iter().map(|m| m.version).max().unwrap_or(0);
    let applied: Option<i64> =
        sqlx::query_scalar("SELECT MAX(version) FROM schema_migrations").fetch_one(&pool).await.unwrap_or(None);
    let applied = applied.unwrap_or(0);
    Ok(Some((pool, (applied < known).then_some((applied, known)))))
}

/// The key under which the once-per-version note is recorded.
pub const NOT_MIGRATED_KEY: &str = "needs-you:not-migrated:skill_learner.db";

/// A read of a `skill_learner.db` that this build has not migrated yet: a
/// table or column a newer migration adds does not exist, and nothing was
/// written to it (every writer migrates first), so the source has nothing
/// waiting. That case reads as empty, and is logged as a warning once per
/// pair of versions (recorded in chore_state), then quietly. Any other error,
/// or the same error in a current store, stays an error.
async fn behind_is_empty<T>(
    ws: &std::path::Path,
    behind: Option<(i64, i64)>,
    read: Result<Vec<T>>,
) -> Result<Vec<T>> {
    let e = match read {
        Ok(v) => return Ok(v),
        Err(e) => e,
    };
    let text = format!("{e:#}");
    let Some((applied, known)) = behind else { return Err(e) };
    if !(text.contains("no such table") || text.contains("no such column")) {
        return Err(e);
    }
    let value = format!("{applied}/{known}");
    let seen = crate::chore_state::watermark(ws, NOT_MIGRATED_KEY).await.ok().flatten();
    if seen.as_deref() == Some(value.as_str()) {
        tracing::debug!(applied, known, "needs-you: skill_learner.db not migrated yet; its newer stores read as empty");
    } else {
        tracing::warn!(
            applied,
            known,
            "needs-you: skill_learner.db is not migrated yet (a writer of it migrates it); its newer stores read as empty until then"
        );
        let _ = crate::chore_state::set_watermark(ws, NOT_MIGRATED_KEY, &value).await;
    }
    Ok(Vec::new())
}

/// ADR-038 skill suggestions that wait for the operator (ADR-049 C10: a
/// failed check, a refused review, a pipeline or agent-message source or
/// caller, a reverted target, a kind that always waits, or filed before),
/// with their rationale as source text (dashboard only). A suggestion the
/// learner has not decided yet is not listed: it may apply by itself.
pub struct SkillSuggestions {
    pub workspace_root: PathBuf,
}

#[async_trait::async_trait]
impl Source for SkillSuggestions {
    fn name(&self) -> &'static str {
        "skill suggestions"
    }

    async fn pending(&self) -> Result<Vec<Entry>> {
        use crate::skill_learner::suggestions::{self, SuggestionKind, SuggestionStatus};
        let Some((pool, behind)) = skill_learner_store(&self.workspace_root).await? else {
            return Ok(Vec::new());
        };
        let list = suggestions::list(&pool, &[SuggestionStatus::Pending]).await;
        let waits = wait_reasons(&pool, "suggestions").await;
        pool.close().await;
        // One line for all of them (C10 fix round, ruling C10 (c)), dated by
        // the oldest; the page lists each with its reason.
        let read = list.and_then(|l| {
            let waits = waits?;
            let waiting: Vec<_> = l.into_iter().filter(|s| waits.contains_key(&s.id)).collect();
            let Some(oldest) = waiting.iter().map(|s| s.created_at.clone()).min() else { return Ok(Vec::new()) };
            let patches = waiting.iter().filter(|s| s.kind == SuggestionKind::Patch).count() as i64;
            Ok(vec![Entry::new(Pending::SkillSuggestion { waiting: waiting.len() as i64, patches }).since(oldest)])
        });
        behind_is_empty(&self.workspace_root, behind, read).await
    }
}

/// ADR-040 approval requests waiting for the operator now: the current
/// epoch, not past their expiry, MAC-verified rows only
/// (`approvals::store::open_requests`). A delete escalation of the ADR-041
/// guard is marked as such. No marker or no store: nothing waits (a read
/// never creates either).
pub struct ApprovalRequests {
    pub workspace_root: PathBuf,
}

#[async_trait::async_trait]
impl Source for ApprovalRequests {
    fn name(&self) -> &'static str {
        "approval requests"
    }

    async fn pending(&self) -> Result<Vec<Entry>> {
        use crate::approvals::{self, ActionKind};
        let Some(pool) = approvals::store::open_read_only(&self.workspace_root).await? else {
            return Ok(Vec::new());
        };
        let path = self.workspace_root.join(approvals::epoch::EPOCH_PATH);
        let result = async {
            let epoch = match approvals::epoch::existing(&self.workspace_root) {
                Some(e) => e,
                // Requests exist but no marker: none was made in the current
                // epoch. A marker that does not verify fails closed: the
                // list may be missing requests, so the source is unreadable.
                None if !path.exists() => return anyhow::Ok(Vec::new()),
                None => anyhow::bail!("{} does not verify", path.display()),
            };
            Ok(approvals::store::open_requests(&pool, &epoch.token)
                .await?
                .into_iter()
                .map(|r| {
                    let delete = r.kind() == Some(ActionKind::Delete);
                    Entry::new(Pending::Approval { request: r.id, delete }).since(r.created_at)
                })
                .collect())
        }
        .await;
        pool.close().await;
        result
    }
}

/// ADR-047 §5 vault sync conflicts the resolver reported and could not
/// merge (`vault_sync.db` `conflicts`, state `open`). The line carries the
/// row id only; the note's path and the reason stay in
/// `nucleus vault-sync conflicts`.
pub struct VaultConflicts {
    pub workspace_root: PathBuf,
}

#[async_trait::async_trait]
impl Source for VaultConflicts {
    fn name(&self) -> &'static str {
        "vault conflicts"
    }

    async fn pending(&self) -> Result<Vec<Entry>> {
        use crate::vault::sync::conflict;
        let path = self.workspace_root.join(conflict::DB_PATH);
        if !path.exists() {
            return Ok(Vec::new());
        }
        let pool = crate::db::open_read_only(&path).await?;
        let rows = conflict::list_open(&pool).await;
        pool.close().await;
        Ok(rows?.into_iter().map(|c| Entry::new(Pending::VaultConflict { id: c.id }).since(c.detected_at)).collect())
    }
}

/// ADR-039 amendment: the off-site copy's open items
/// ([`crate::backup_offsite::open_items`], `memory/backup_offsite.db`),
/// numbered by their row. `nucleus backup offsite report` keeps that store
/// current from the homelab job's status file and queues the alerts.
pub struct OffsiteBackup {
    pub workspace_root: PathBuf,
}

#[async_trait::async_trait]
impl Source for OffsiteBackup {
    fn name(&self) -> &'static str {
        "off-site backup"
    }

    async fn pending(&self) -> Result<Vec<Entry>> {
        Ok(crate::backup_offsite::open_items(&self.workspace_root)
            .await?
            .into_iter()
            .map(|i| Entry::new(Pending::OffsiteBackup { id: i.id, problem: i.problem }).since(i.since))
            .collect())
    }
}

/// ADR-045 logins that need the operator:
///
/// - each open locked period with waiting consumers, from the locked-broker
///   store ([`crate::broker::alert::open_waits`], `memory/broker_waits.db`),
///   numbered by its row; the reminders minute tick keeps that store current
///   from the broker's `status` and sends one WhatsApp alert per period;
/// - a login that stopped at a step only the operator can do, recorded by
///   `nucleus broker login` (chore state
///   [`crate::cmd::broker::OPERATOR_STEP_KEY`]) until a login succeeds.
pub struct BrokerLogins {
    pub workspace_root: PathBuf,
}

#[async_trait::async_trait]
impl Source for BrokerLogins {
    fn name(&self) -> &'static str {
        "login steps"
    }

    async fn pending(&self) -> Result<Vec<Entry>> {
        use crate::needs_you::LoginNeed;
        let mut out: Vec<Entry> = crate::broker::alert::open_waits(&self.workspace_root)
            .await?
            .into_iter()
            .map(|w| Entry::new(Pending::Login { need: LoginNeed::BrokerLocked { wait: w.id, waiting: w.waiting, failed: w.failed } }).since(w.since))
            .collect();
        let step = crate::chore_state::watermark_read_only(&self.workspace_root, crate::cmd::broker::OPERATOR_STEP_KEY).await?;
        if let Some(at) = step.filter(|v| !v.is_empty()) {
            out.push(Entry::new(Pending::Login { need: LoginNeed::OperatorStep }).since(at));
        }
        Ok(out)
    }
}

/// ADR-042 pending knowledge suggestions, with their rationale as source
/// text (dashboard only).
pub struct KnowledgeSuggestions {
    pub workspace_root: PathBuf,
}

#[async_trait::async_trait]
impl Source for KnowledgeSuggestions {
    fn name(&self) -> &'static str {
        "knowledge suggestions"
    }

    async fn pending(&self) -> Result<Vec<Entry>> {
        use crate::skill_learner::{knowledge, suggestions::SuggestionStatus};
        let Some((pool, behind)) = skill_learner_store(&self.workspace_root).await? else {
            return Ok(Vec::new());
        };
        let list = knowledge::list(&pool, &[SuggestionStatus::Pending]).await;
        let waits = wait_reasons(&pool, "knowledge_suggestions").await;
        pool.close().await;
        let read = list.map_err(anyhow::Error::from).and_then(|l| {
            let waits = waits?;
            let waiting: Vec<_> = l.into_iter().filter(|k| waits.contains_key(&k.id)).collect();
            let Some(oldest) = waiting.iter().map(|k| k.created_at.clone()).min() else { return Ok(Vec::new()) };
            Ok(vec![Entry::new(Pending::KnowledgeSuggestion { waiting: waiting.len() as i64 }).since(oldest)])
        });
        behind_is_empty(&self.workspace_root, behind, read).await
    }
}

/// ADR-042 §8 monthly review items waiting for the operator's decision,
/// with code's reasons as source text (dashboard only).
pub struct AgentReviews {
    pub workspace_root: PathBuf,
}

#[async_trait::async_trait]
impl Source for AgentReviews {
    fn name(&self) -> &'static str {
        "agent reviews"
    }

    async fn pending(&self) -> Result<Vec<Entry>> {
        use crate::agents::track_record::{self, Recommendation};
        let Some((pool, behind)) = skill_learner_store(&self.workspace_root).await? else {
            return Ok(Vec::new());
        };
        let items = track_record::items(&pool, true).await;
        pool.close().await;
        Ok(behind_is_empty(&self.workspace_root, behind, items.map_err(Into::into)).await?
            .into_iter()
            .map(|i| {
                let verdict = match i.recommendation {
                    Recommendation::Keep => ReviewVerdict::Keep,
                    Recommendation::Split => ReviewVerdict::Split,
                    Recommendation::Merge => ReviewVerdict::Merge,
                    Recommendation::Retire => ReviewVerdict::Retire,
                };
                Entry::new(Pending::AgentReview { id: i.id, verdict }).with_source_text(i.reasons.join("; ")).since(i.created_at)
            })
            .collect())
    }
}

/// How long a learned change reverted after a failed item stays on the
/// list (it is reported once, as one line on these days).
pub const AUTO_EDIT_HOURS: i64 = 72;

/// The wait reason of every pending suggestion that waits, by id
/// (ADR-049 C10). A store without the column (before migration 14) has
/// none: its suggestions all wait, as `earlier`.
async fn wait_reasons(pool: &sqlx::SqlitePool, table: &str) -> Result<std::collections::HashMap<i64, crate::skill_learner::apply::WaitReason>> {
    use crate::skill_learner::apply::WaitReason;
    if crate::skill_learner::suggestions::has_column(pool, table, "wait_reason").await {
        let rows: Vec<(i64, Option<String>)> =
            sqlx::query_as(&format!("SELECT id, wait_reason FROM {table} WHERE status = 'pending' AND wait_reason IS NOT NULL")).fetch_all(pool).await?;
        Ok(rows.into_iter().filter_map(|(id, w)| Some((id, WaitReason::parse(w.as_deref()?)?))).collect())
    } else {
        let ids: Vec<i64> = sqlx::query_scalar(&format!("SELECT id FROM {table} WHERE status = 'pending'")).fetch_all(pool).await?;
        Ok(ids.into_iter().map(|id| (id, WaitReason::Earlier)).collect())
    }
}

/// ADR-049 C10 (rule D10.3): learned changes reverted after a failed item
/// in the last [`AUTO_EDIT_HOURS`] hours, and changes a failure is linked
/// to that could not be reverted. One line per change.
pub struct AutoEdits {
    pub workspace_root: PathBuf,
}

#[async_trait::async_trait]
impl Source for AutoEdits {
    fn name(&self) -> &'static str {
        "learned changes"
    }

    async fn pending(&self) -> Result<Vec<Entry>> {
        let Some((pool, behind)) = skill_learner_store(&self.workspace_root).await? else {
            return Ok(Vec::new());
        };
        let since = (chrono::Utc::now() - chrono::Duration::hours(AUTO_EDIT_HOURS))
            .to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
        let rows: std::result::Result<Vec<(i64, String, Option<String>, bool)>, _> = sqlx::query_as(
            "SELECT id, target_kind, COALESCE(reverted_at, applied_at), reverted_at IS NOT NULL FROM auto_edits
              WHERE ((revert_reason = 'failure' AND reverted_at >= ?1) OR (reverted_at IS NULL AND revert_error IS NOT NULL))
                AND NOT EXISTS (SELECT 1 FROM swarm_object_transfers t WHERE t.head = auto_edits.id AND t.completed_at IS NULL)
              ORDER BY id",
        )
        .bind(since)
        .fetch_all(&pool)
        .await;
        pool.close().await;
        Ok(behind_is_empty(&self.workspace_root, behind, rows.map_err(Into::into)).await?
            .into_iter()
            .filter_map(|(id, kind, at, reverted)| {
                let target = match kind.as_str() {
                    "skill" => AutoEditTarget::Skill,
                    "knowledge" => AutoEditTarget::Knowledge,
                    _ => return None,
                };
                let e = Entry::new(Pending::AutoEdit { id, target, reverted });
                Some(match at {
                    Some(at) => e.since(at),
                    None => e,
                })
            })
            .collect())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::needs_you::{collect, Kind};
    use crate::secret_filter::CredentialRules;
    use crate::skill_learner::{
        self,
        suggestions::{self, EvidenceSource, NewEvidence, NewSuggestion, SuggestionKind, SuggestionOrigin},
    };
    use crate::skills::LibraryRoots;
    use crate::work::store::tests::{issue, new_run};
    use sqlx::SqlitePool;

    const DRAFT: &str = "---\nname: x\ndescription: \"Deploy a service\"\n---\n\n# When to invoke\nWhen deploying.\n\n# Steps\n1. Build.\n\n# Failure modes\n- The push fails: retry once.\n";

    fn suggestion(name: &str, kind: SuggestionKind) -> NewSuggestion {
        NewSuggestion {
            kind,
            name: name.into(),
            draft: DRAFT.into(),
            rationale: "MODEL-RATIONALE-TEXT".into(),
            origin: SuggestionOrigin::Live,
            expected_base: None,
            overrides_rejected: None,
            why_new: None,
            evidence: vec![NewEvidence {
                session_id: Some("sess-1".into()),
                source: EvidenceSource::Transcript,
                agent: None,
                note: "MODEL-NOTE".into(),
                quotes: vec!["USER: QUOTED".into()],
                session_kind: crate::skill_learner::provenance::SourceKind::Operator,
                agent_message: Some(false),
            }],
            retires: vec![],
        }
    }

    #[tokio::test]
    async fn missing_stores_report_nothing() {
        let tmp = tempfile::tempdir().unwrap();
        let ws = tmp.path().to_path_buf();
        assert!(WorkRuns { workspace_root: ws.clone() }.pending().await.unwrap().is_empty());
        assert!(SkillSuggestions { workspace_root: ws.clone() }.pending().await.unwrap().is_empty());
        assert!(!ws.join(crate::work::WORK_DB_PATH).exists(), "a read never creates the store");
    }

    async fn say(pool: &SqlitePool, id: i64, author: &'static str, pending_agent: bool) {
        let m = store::NewMessage { author, via: "pipeline", body: "THREAD-TEXT", external_ref: None, pending_agent, notice: None };
        store::add_message(pool, id, m).await.unwrap();
    }

    #[tokio::test]
    async fn work_items_waiting_for_a_decision_give_one_line_each_without_issue_text() {
        let tmp = tempfile::tempdir().unwrap();
        let ws = tmp.path().to_path_buf();
        let pool = store::open(&ws).await.unwrap();
        let mut ids = Vec::new();
        for n in 1..=12u32 {
            let mut ev = issue(n, &["nucleus"], "open");
            ev.title = format!("ISSUE-TITLE-{n}");
            ev.body = format!("ISSUE-BODY-{n}");
            let (e, _, _) = store::upsert_event(&pool, &ev).await.unwrap();
            ids.push(new_run(&pool, &e, &format!("labeled:{n}")).await.unwrap().id);
        }
        // Fixture stages, written directly into the temporary store.
        let set = |id: i64, sql: &'static str| {
            let pool = pool.clone();
            async move {
                sqlx::query(sql).bind(id).execute(&pool).await.unwrap();
            }
        };
        set(ids[0], "UPDATE runs SET stage='planning', plan_version=2, plan_draft='PLAN-TEXT' WHERE id=?1").await;
        say(&pool, ids[0], "agent", false).await;
        set(ids[1], "UPDATE runs SET stage='planning', current_task_id='t-1' WHERE id=?1").await;
        say(&pool, ids[1], "agent", false).await;
        set(ids[2], "UPDATE runs SET stage='planning' WHERE id=?1").await;
        say(&pool, ids[2], "agent", false).await;
        set(ids[3], "UPDATE runs SET stage='held', hold_json='{\"findings\":[],\"sources\":[]}' WHERE id=?1").await;
        set(ids[4], "UPDATE runs SET stage='failed', error='MODEL-ERROR-TEXT' WHERE id=?1").await;
        set(ids[5], "UPDATE runs SET stage='building' WHERE id=?1").await;
        set(ids[6], "UPDATE runs SET stage='cancelled' WHERE id=?1").await;
        set(ids[7], "UPDATE runs SET stage='blocked', error='MODEL-ERROR-TEXT' WHERE id=?1").await;
        // The agent asked, and the operator has answered; the turn that reads
        // the answer has not started yet (review M1, scenario A).
        set(ids[8], "UPDATE runs SET stage='planning' WHERE id=?1").await;
        say(&pool, ids[8], "agent", false).await;
        say(&pool, ids[8], "operator", true).await;
        // Refinement opened, before the first turn: the agent asked nothing
        // (scenario B).
        set(ids[9], "UPDATE runs SET stage='planning' WHERE id=?1").await;
        // A Nucleus note asks the agent to shorten a refused plan (scenario B).
        set(ids[10], "UPDATE runs SET stage='planning', plan_version=1, plan_draft='PLAN-TEXT' WHERE id=?1").await;
        say(&pool, ids[10], "agent", false).await;
        say(&pool, ids[10], "nucleus", true).await;
        // A plan to approve, but the operator wrote after it: the agent's turn
        // comes first, so the plan line waits too.
        set(ids[11], "UPDATE runs SET stage='planning', plan_version=1, plan_draft='PLAN-TEXT' WHERE id=?1").await;
        say(&pool, ids[11], "agent", false).await;
        say(&pool, ids[11], "operator", true).await;
        pool.close().await;

        let sources: Vec<Box<dyn Source>> = vec![Box::new(WorkRuns { workspace_root: ws })];
        let list = collect(&sources, &CredentialRules::default()).await;
        let got: Vec<(Kind, i64)> = list.lines.iter().map(|l| (l.kind, l.number)).collect();
        assert_eq!(
            got,
            vec![
                (Kind::WorkItem, ids[0]),
                (Kind::WorkItem, ids[3]),
                (Kind::WorkItem, ids[4]),
                (Kind::WorkItem, ids[7]),
                (Kind::SessionQuestion, ids[2])
            ]
        );
        assert!(list.lines[0].text.contains("plan v2 ready"));
        assert!(list.lines[1].text.contains("held for 0 hidden-content findings"));
        assert!(list.lines[2].text.contains("failed") && list.lines[2].text.contains("retry or cancel"));
        assert!(list.lines[3].text.contains("blocked") && list.lines[3].text.contains("retry or cancel"), "{}", list.lines[3].text);
        for l in &list.lines {
            assert_eq!(l.route, format!("/work?item={}", l.number));
            for outside in ["ISSUE-TITLE", "ISSUE-BODY", "PLAN-TEXT", "MODEL-ERROR-TEXT", "THREAD-TEXT"] {
                assert!(!l.text.contains(outside), "{outside} in {}", l.text);
            }
            assert!(l.source_text.is_none());
        }
    }

    #[tokio::test]
    async fn a_legacy_work_db_is_read_without_renaming_it() {
        let tmp = tempfile::tempdir().unwrap();
        let ws = tmp.path().to_path_buf();
        let pool = store::open(&ws).await.unwrap();
        let (e, _, _) = store::upsert_event(&pool, &issue(1, &["nucleus"], "open")).await.unwrap();
        let id = new_run(&pool, &e, "labeled:1").await.unwrap().id;
        sqlx::query("UPDATE runs SET stage='failed' WHERE id=?1").bind(id).execute(&pool).await.unwrap();
        sqlx::query("PRAGMA wal_checkpoint(TRUNCATE)").execute(&pool).await.unwrap();
        pool.close().await;
        let work = ws.join(crate::work::WORK_DB_PATH);
        let legacy = ws.join(store::LEGACY_DB_PATH);
        for suffix in ["-wal", "-shm"] {
            let _ = std::fs::remove_file(format!("{}{suffix}", work.display()));
        }
        std::fs::rename(&work, &legacy).unwrap();

        let got = WorkRuns { workspace_root: ws.clone() }.pending().await.unwrap();
        assert_eq!(got.len(), 1, "the legacy store is read");
        assert!(legacy.exists() && !work.exists(), "a read renames nothing");
    }

    #[tokio::test]
    async fn pending_skill_suggestions_are_listed_with_their_rationale_labelled() {
        let tmp = tempfile::tempdir().unwrap();
        let ws = tmp.path().join("ws");
        std::fs::create_dir_all(&ws).unwrap();
        let roots = LibraryRoots::new(&ws, Some(&tmp.path().join("home")));
        let pool = skill_learner::open(&ws).await.unwrap();
        let a = suggestions::create(&pool, &ws, &roots, &suggestion("model-named-skill", SuggestionKind::Create)).await.unwrap();
        let b = suggestions::create(&pool, &ws, &roots, &suggestion("rejected-skill", SuggestionKind::Create)).await.unwrap();
        suggestions::reject(&pool, b, None).await.unwrap();
        // ADR-049 C10: only a change that waits is listed; one the learner
        // has not decided yet may apply by itself.
        let c = suggestions::create(&pool, &ws, &roots, &suggestion("undecided-skill", SuggestionKind::Create)).await.unwrap();
        sqlx::query("UPDATE suggestions SET wait_reason = 'source' WHERE id = ?1").bind(a).execute(&pool).await.unwrap();
        pool.close().await;

        let sources: Vec<Box<dyn Source>> = vec![Box::new(SkillSuggestions { workspace_root: ws })];
        let list = collect(&sources, &CredentialRules::default()).await;
        assert_eq!(list.lines.len(), 1, "not #{c}");
        let l = &list.lines[0];
        // C10 fix round: one line with the number, no rationale on it.
        assert_eq!(l.text, "skill suggestion · 1 learned skill change waits for you (0 patches, 1 new skill) → accept or reject them on the skills page");
        assert_eq!(l.route, "/skills");
        assert_eq!(l.source_text, None);
        // A second waiting suggestion adds no line.
        let pool = skill_learner::open(&tmp.path().join("ws")).await.unwrap();
        sqlx::query("UPDATE suggestions SET wait_reason = 'setting' WHERE id = ?1").bind(c).execute(&pool).await.unwrap();
        pool.close().await;
        let list = collect(&vec![Box::new(SkillSuggestions { workspace_root: tmp.path().join("ws") }) as Box<dyn Source>], &CredentialRules::default()).await;
        assert_eq!(list.lines.len(), 1);
        assert!(list.lines[0].text.starts_with("skill suggestion · 2 learned skill changes wait for you"), "{}", list.lines[0].text);
        assert!(!l.text.contains("model-named-skill") && !l.text.contains("MODEL"));
    }
}

/// The sources connected at the integration of ADR-040, ADR-042 and ADR-046.
#[cfg(test)]
mod connected_tests {
    use super::*;
    use crate::needs_you::{collect, Kind};
    use crate::secret_filter::CredentialRules;

    fn ws() -> tempfile::TempDir {
        let d = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(d.path().join("memory")).unwrap();
        d
    }

    #[tokio::test]
    async fn open_approval_requests_are_listed_until_decided_or_a_new_epoch() {
        use crate::approvals::{hook::CallerContext, ActionIdentity, ActionKind, Delivery, DeleteRequest, Route};
        let d = ws();
        let src = ApprovalRequests { workspace_root: d.path().to_path_buf() };
        assert!(src.pending().await.unwrap().is_empty(), "no store: nothing");
        assert!(!d.path().join(crate::approvals::APPROVALS_DB_PATH).exists(), "a read creates no store");
        let cfg = crate::config::ApprovalsConfig::default();
        let ctx = CallerContext {
            route: Route::Background,
            agent: "tasks".into(),
            delivery: Delivery::None,
            operator: false,
            automation: None,
            tree_session: None,
            terminal: false,
        };
        let push = ActionIdentity {
            kind: ActionKind::GitPush,
            tool: "Bash".into(),
            input: serde_json::json!({ "command": "git push" }),
            destinations: vec!["url https://secret-host.example.invalid/x.git".into()],
            payload: vec![],
            cwd: "/w".into(),
            session_id: "s".into(),
            agent: "tasks".into(),
            site: None,
            fields_hash: None,
            notes: vec![],
            automation: None,
        };
        crate::approvals::hook::submit(d.path(), &cfg, &push, None, None, &ctx).await.unwrap();
        let del = DeleteRequest {
            command: "rm -r big".into(),
            cwd: "/w".into(),
            session_id: Some("s".into()),
            manifest: vec!["file /w/big/a".into()],
            request: None,
            reasons: vec!["more than 20 items".into()],
        };
        crate::approvals::request_delete(d.path(), &cfg, &del, &ctx).await.unwrap();
        let list = collect(&crate::needs_you::core_sources(d.path()), &CredentialRules::default()).await;
        let texts: Vec<&str> = list.lines.iter().map(|l| l.text.as_str()).collect();
        assert_eq!(
            texts,
            ["approval #1 · request waits → approve or deny #1", "approval #2 · delete escalation waits → approve or deny #2"],
            "{:?}",
            list.unreadable
        );
        assert!(list.lines.iter().all(|l| l.kind == Kind::ApprovalRequest && l.since.is_some()));
        assert!(!serde_json::to_string(&list).unwrap().contains("secret-host"), "no destination reaches a line");

        // Denied: no longer waits.
        let pool = crate::approvals::store::open(d.path()).await.unwrap();
        let ep = crate::approvals::epoch::current(d.path()).unwrap();
        let dec = crate::approvals::store::Decision { allow: false, expected_hash: None, via: "terminal", cause: "t", notify: false, chat_session: None };
        crate::approvals::store::decide(&pool, &ep.token, &cfg, 1, &dec).await.unwrap().unwrap();
        let left = src.pending().await.unwrap();
        assert_eq!(left.len(), 1);
        assert_eq!(left[0].pending, Pending::Approval { request: 2, delete: true });
        // A restore's new epoch: nothing from before waits.
        crate::authz_epoch::bump(d.path(), "restore").unwrap();
        assert!(src.pending().await.unwrap().is_empty());
        // A marker that does not verify: the source is unreadable, not empty.
        std::fs::write(d.path().join(crate::approvals::epoch::EPOCH_PATH), "{\"epoch\":9}").unwrap();
        assert!(src.pending().await.is_err());
    }

    /// ADR-047 §5: open conflicts are listed by id, closed ones are not,
    /// and no path reaches a line.
    #[tokio::test]
    async fn open_vault_conflicts_are_listed_without_their_paths() {
        let d = ws();
        let src = VaultConflicts { workspace_root: d.path().to_path_buf() };
        assert!(src.pending().await.unwrap().is_empty());
        assert!(!d.path().join(crate::vault::sync::conflict::DB_PATH).exists(), "a read creates no store");
        let pool = crate::vault::sync::conflict::open(d.path()).await.unwrap();
        for (path, state) in [("NOTE-PATH-A.sync-conflict-x.md", "open"), ("NOTE-PATH-B.sync-conflict-y.md", "closed")] {
            sqlx::query(
                "INSERT INTO conflicts (conflict_path, note_path, device, stamp, reason, state, detected_at)
                 VALUES (?1, 'NOTE-PATH.md', 'DEV', '20261111-100000', 'REASON-TEXT', ?2, '2026-11-11T10:00:00.000Z')",
            )
            .bind(path)
            .bind(state)
            .execute(&pool)
            .await
            .unwrap();
        }
        pool.close().await;
        let list = collect(&[Box::new(src) as Box<dyn Source>], &CredentialRules::default()).await;
        assert_eq!(list.lines.len(), 1);
        assert_eq!(list.lines[0].kind, Kind::VaultConflict);
        assert_eq!(
            list.lines[0].text,
            "vault conflict #1 · a sync conflict the resolver could not merge → merge it by hand; `nucleus vault-sync conflicts` shows #1"
        );
        let json = serde_json::to_string(&list).unwrap();
        assert!(!json.contains("NOTE-PATH") && !json.contains("REASON-TEXT") && !json.contains("DEV"), "{json}");
    }

    fn locked(episode: &str, waiting: u64) -> crate::broker::protocol::BrokerState {
        crate::broker::protocol::BrokerState {
            unlocked: false,
            store_reachable: true,
            refused_while_locked: waiting,
            failed_unlocks: 0,
            unlock_blocked_secs: 0,
            locked_episode: Some(episode.into()),
            waiting,
            ..Default::default()
        }
    }

    /// ADR-045 §4 and ADR-046: a locked period with a waiting consumer,
    /// recorded by the locked-broker check (`broker::alert::observe`), is
    /// one numbered line until the broker is unlocked; a login that stopped
    /// at the operator's step is listed until a login succeeds. No store, no
    /// record: nothing, and a read creates no store.
    #[tokio::test]
    async fn logins_that_need_the_operator_are_listed() {
        use crate::broker::alert;
        use crate::needs_you::LoginNeed;
        let d = ws();
        let src = || BrokerLogins { workspace_root: d.path().to_path_buf() };
        assert!(src().pending().await.unwrap().is_empty());
        assert!(!d.path().join(alert::DB_PATH).exists(), "a read creates no store");
        assert!(!d.path().join(crate::chore_state::DB_PATH).exists(), "a read creates no store");

        // The check sees a locked period nobody waits for: still nothing.
        let pool = alert::open(d.path()).await.unwrap();
        alert::observe(&pool, None, &locked("e1", 0), None).await.unwrap();
        assert!(src().pending().await.unwrap().is_empty(), "locked, nobody waiting");

        // A consumer waits, then two more: one line, the row's number.
        let opened = alert::observe(&pool, None, &locked("e1", 1), None).await.unwrap().opened.unwrap();
        alert::observe(&pool, None, &locked("e1", 3), None).await.unwrap();
        let since: String = sqlx::query_scalar("SELECT opened_at FROM broker_waits WHERE id = ?1").bind(opened).fetch_one(&pool).await.unwrap();
        let p = src().pending().await.unwrap();
        assert_eq!(p.len(), 1);
        assert_eq!(p[0].pending, Pending::Login { need: LoginNeed::BrokerLocked { wait: opened, waiting: 3, failed: 0 } });
        assert_eq!(p[0].since.as_deref(), Some(since.as_str()));

        // The login client's record of an operator step.
        let key = crate::cmd::broker::OPERATOR_STEP_KEY;
        crate::chore_state::set_watermark(d.path(), key, "2026-11-11T10:00:00.000Z").await.unwrap();
        let list = collect(&[Box::new(src()) as Box<dyn Source>], &CredentialRules::default()).await;
        let texts: Vec<&str> = list.lines.iter().map(|l| l.text.as_str()).collect();
        assert_eq!(
            texts,
            [
                format!("login #{opened} · the login broker is locked and refused 3 requests since it was locked → unlock it with `nucleus broker unlock` in a terminal of your account on this machine").as_str(),
                "login · a login stopped at a step only you can do → finish it in the live login view, or log in with tools/playwright-auth and run the waiting task again",
            ]
        );
        assert!(list.lines.iter().all(|l| l.kind == Kind::LoginStep));
        assert_eq!(list.lines[1].since.as_deref(), Some("2026-11-11T10:00:00.000Z"));

        // The unlock closes the period; a login success clears the step.
        let unlocked = crate::broker::protocol::BrokerState { unlocked: true, locked_episode: None, waiting: 0, ..locked("x", 0) };
        alert::observe(&pool, None, &unlocked, None).await.unwrap();
        crate::chore_state::set_watermark(d.path(), key, "").await.unwrap();
        assert!(src().pending().await.unwrap().is_empty());
        pool.close().await;
    }

    fn area(name: &str) -> crate::agents::profiles::Profile {
        crate::agents::profiles::Profile {
            allowed: vec![],
            services: vec![],
            name: name.into(),
            kind: crate::agents::profiles::ProfileKind::Area,
            source: crate::agents::profiles::ProfileSource::Registry,
            agent_label: format!("area-{name}"),
            description: None,
            skills: vec![],
            permission: None,
            workdir: None,
            engineer: None,
        }
    }

    /// Found by the first install of the test instance: a copied
    /// skill_learner.db at an older version made every tick warn and hold
    /// the daily message. It now reads as empty and warns once.
    #[tokio::test]
    async fn a_skill_learner_store_not_migrated_yet_reads_as_empty_and_is_noted_once() {
        let d = ws();
        let path = d.path().join(crate::skill_learner::DB_PATH);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let pool = crate::db::open(&path).await.unwrap();
        let old = &crate::skill_learner::SCHEMA.migrations[..5];
        crate::migrate::migrate_steps(&pool, old).await.unwrap();
        pool.close().await;
        let sources = crate::needs_you::core_sources(d.path());
        let list = collect(&sources, &CredentialRules::default()).await;
        assert!(list.unreadable.is_empty(), "{:?}", list.unreadable);
        let known = crate::skill_learner::SCHEMA.migrations.iter().map(|m| m.version).max().unwrap();
        let noted = crate::chore_state::watermark(d.path(), NOT_MIGRATED_KEY).await.unwrap();
        assert_eq!(noted, Some(format!("5/{known}")));
        // A second tick: still readable, nothing new recorded.
        assert!(collect(&sources, &CredentialRules::default()).await.unreadable.is_empty());
        // The reader did not migrate the store.
        let ro = crate::db::open_read_only(&path).await.unwrap();
        let applied: i64 = sqlx::query_scalar("SELECT MAX(version) FROM schema_migrations").fetch_one(&ro).await.unwrap();
        assert_eq!(applied, 5);
        // A missing table in a current store is still an error.
        let r: Result<Vec<i64>> = Err(anyhow::anyhow!("no such table: x"));
        assert!(behind_is_empty(d.path(), None, r).await.is_err());
    }

    #[tokio::test]
    async fn waiting_knowledge_reviews_and_reverted_learned_changes_are_listed() {
        use crate::skill_learner::knowledge::{self, KnowledgeKind, KnowledgeOrigin, NewKnowledgeSuggestion};
        let d = ws();
        let sources = crate::needs_you::core_sources(d.path());
        assert!(collect(&sources, &CredentialRules::default()).await.is_empty(), "no skill_learner.db: nothing");
        let pool = crate::skill_learner::open(d.path()).await.unwrap();
        let cfg = crate::config::AgentsConfig::default();
        let p = area("errands");
        let k = knowledge::create(
            &pool,
            d.path(),
            cfg.knowledge_max_chars,
            &p,
            &NewKnowledgeSuggestion {
                profile: p.name.clone(),
                kind: KnowledgeKind::First,
                draft: "Use the shared calendar.\n".into(),
                rationale: "KNOWLEDGE-RATIONALE".into(),
                origin: KnowledgeOrigin::Manual,
                expected_base: None,
                evidence: vec![],
            },
        )
        .await
        .unwrap();
        sqlx::query("UPDATE knowledge_suggestions SET wait_reason = 'always' WHERE id = ?1").bind(k).execute(&pool).await.unwrap();
        let reviews =
            crate::agents::track_record::monthly_review(d.path(), &pool, &cfg, std::slice::from_ref(&p), "2026-11").await.unwrap();
        assert_eq!(reviews.len(), 1);
        // ADR-049 C10: a change applied today (not listed), one reverted by
        // the operator (not listed), one reverted after a failed item
        // (listed), one a failure could not revert (listed), and one
        // reverted after a failure four days ago (no longer listed).
        let now = crate::timestamp::now();
        let old = (chrono::Utc::now() - chrono::Duration::days(4)).to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
        for (kind, reverted, reason, error) in [
            ("knowledge", None, None, None),
            ("skill", Some(now.as_str()), Some("operator"), None),
            ("knowledge", Some(now.as_str()), Some("failure"), None),
            ("skill", None, None, Some("changed by hand")),
            ("skill", Some(old.as_str()), Some("failure"), None),
        ] {
            sqlx::query(
                "INSERT INTO auto_edits (target_kind, name, suggestion_id, path, new_text, reviewer, review_json, local_day, applied_at, reverted_at, revert_reason, revert_error)
                 VALUES (?1, 'TARGET-NAME', 1, 'p', 'NEW-TEXT', 'codex', '{}', '2026-11-11', ?2, ?3, ?4, ?5)",
            )
            .bind(kind)
            .bind(&now)
            .bind(reverted)
            .bind(reason)
            .bind(error)
            .execute(&pool)
            .await
            .unwrap();
        }
        pool.close().await;

        let list = collect(&sources, &CredentialRules::default()).await;
        assert!(list.unreadable.is_empty(), "{:?}", list.unreadable);
        let by = |kind: Kind| list.lines.iter().filter(|l| l.kind == kind).collect::<Vec<_>>();
        let ks = by(Kind::KnowledgeSuggestion);
        assert_eq!(ks.len(), 1);
        let _ = k;
        assert_eq!(ks[0].number, 1, "the number of waiting knowledge changes");
        assert_eq!(ks[0].source_text, None);
        let rs = by(Kind::AgentReview);
        assert_eq!(rs.len(), 1);
        assert_eq!(rs[0].number, reviews[0]);
        assert!(rs[0].text.starts_with(&format!("agent review #{} · monthly review recommends ", reviews[0])), "{}", rs[0].text);
        let ae = by(Kind::AutoEdit);
        assert_eq!(ae.len(), 2, "{ae:?}");
        assert_eq!(
            ae[0].text,
            "learned change #3 · a learned knowledge change was reverted after a failed item → nothing to do; a new change of it will wait for you"
        );
        assert_eq!(
            ae[1].text,
            "learned change #4 · a learned skill change linked to a failed item could not be reverted → check the file, then undo it with `nucleus skills revert 4`"
        );
        assert!(ae[0].source_text.is_none());
        let all = serde_json::to_string(&list).unwrap();
        assert!(!all.contains("TARGET-NAME") && !all.contains("NEW-TEXT"), "no target name or edit text reaches a line");
        // The daily message carries the code-written lines, never source text.
        let msg = list.lines.iter().map(|l| l.text.clone()).collect::<Vec<_>>().join("\n");
        assert!(!msg.contains("KNOWLEDGE-RATIONALE"));
    }
}

/// ADR-049 C6: the table's upkeep. One line per pin whose review date has
/// come (from the workspace's `[models]`), one per level on its fallback
/// for more than 7 days (work.db `level_choices`, read only), and the
/// monthly comparison's open recommendation with its text as source text
/// (models.db, read only). Each line goes when its condition ends.
pub struct ModelTable {
    pub workspace_root: PathBuf,
}

#[async_trait::async_trait]
impl Source for ModelTable {
    fn name(&self) -> &'static str {
        "model table"
    }

    async fn pending(&self) -> Result<Vec<Entry>> {
        use crate::models::check;
        let mut out = Vec::new();
        let now = chrono::Utc::now();
        let today = now.with_timezone(&crate::claude_session::nucleus_tz()).date_naive();
        let table = crate::models::table_at(&self.workspace_root)?;
        for p in check::pins_due(&table, today) {
            out.push(Entry::new(Pending::ModelPin { level: p.level, position: p.position, days_over: p.days_over }));
        }
        if let Some(pool) = store::open_existing_read_only(&self.workspace_root).await? {
            if store::schema_ready(&pool).await {
                let r = check::levels_on_fallback(&pool, now).await;
                pool.close().await;
                for (level, days) in r? {
                    out.push(Entry::new(Pending::ModelFallback { level, days }));
                }
            } else {
                pool.close().await;
            }
        }
        if let Some(pool) = check::open_read_only(&self.workspace_root).await? {
            let r = check::open_recommendation(&pool).await;
            pool.close().await;
            if let Some((id, text, filed_at)) = r? {
                out.push(Entry::new(Pending::ModelRecommendation { id }).with_source_text(text).since(filed_at));
            }
        }
        Ok(out)
    }
}

/// ADR-049 S11: the records of a node's return held on this node (the
/// primary) that wait for the operator: one entry per return, whatever the
/// number of records or of agent runs.
pub struct SwarmReturns {
    pub workspace_root: PathBuf,
}

#[async_trait::async_trait]
impl Source for SwarmReturns {
    fn name(&self) -> &'static str {
        "node returns"
    }

    async fn pending(&self) -> Result<Vec<Entry>> {
        let mut out = Vec::new();
        for (id, node, opened_at, records, kept, problems) in crate::swarm::agent::waiting_returns(&self.workspace_root).await? {
            let since = chrono::DateTime::<chrono::Utc>::from_timestamp_millis(opened_at).map(|t| t.to_rfc3339()).unwrap_or_default();
            out.push(Entry::new(Pending::SwarmReturn { id, records, kept, problems }).with_source_text(node).since(since));
        }
        Ok(out)
    }
}

/// ADR-049 fix round of S11, M7: the learner windows of other nodes this node
/// refused three times and recorded as skipped (one line).
pub struct LearnerSkipped {
    pub workspace_root: PathBuf,
}

#[async_trait::async_trait]
impl Source for LearnerSkipped {
    fn name(&self) -> &'static str {
        "skipped learner windows"
    }

    async fn pending(&self) -> Result<Vec<Entry>> {
        let path = self.workspace_root.join(crate::skill_learner::DB_PATH);
        if !path.exists() {
            return Ok(Vec::new());
        }
        let pool = crate::db::open_read_only(&path).await?;
        let since = (chrono::Utc::now() - chrono::Duration::days(7)).to_rfc3339();
        let n: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM learner_skipped_windows WHERE skipped_at >= ?1")
            .bind(since)
            .fetch_one(&pool)
            .await
            .unwrap_or(0);
        pool.close().await;
        Ok(if n > 0 { vec![Entry::new(Pending::LearnerSkipped { windows: n })] } else { Vec::new() })
    }
}

/// One daily needs-you entry for transcripts whose origin could not be established.
pub struct UnownedTranscripts {
    pub workspace_root: PathBuf,
}

#[async_trait::async_trait]
impl Source for UnownedTranscripts {
    fn name(&self) -> &'static str {
        "unowned session transcripts"
    }

    async fn pending(&self) -> Result<Vec<Entry>> {
        let count = crate::session_index::unowned_transcripts(&self.workspace_root).await?;
        Ok((count > 0).then(|| Entry::new(Pending::UnownedTranscripts { count })).into_iter().collect())
    }
}

/// Review of the first real run, M5: one line per standing session start
/// problem (`runner::start_problems`), until a start passes.
pub struct StartProblems {
    pub workspace_root: PathBuf,
}

#[async_trait::async_trait]
impl Source for StartProblems {
    fn name(&self) -> &'static str {
        "session start problems"
    }

    async fn pending(&self) -> Result<Vec<Entry>> {
        Ok(crate::runner::start_problems::list(&self.workspace_root)?
            .into_iter()
            .filter_map(|p| {
                let cause = crate::runner::start_problems::cause_of(&p.cause)?;
                Some(Entry::new(Pending::StartProblem { cause, count: p.count }).since(p.first_at))
            })
            .collect())
    }
}

/// Review M3: one line while this node's return has failed for at least
/// the bound on a schema tool that cannot run.
pub struct ReturnTool {
    pub workspace_root: PathBuf,
}

#[async_trait::async_trait]
impl Source for ReturnTool {
    fn name(&self) -> &'static str {
        "return tool"
    }

    async fn pending(&self) -> Result<Vec<Entry>> {
        let now = chrono::Utc::now().timestamp_millis();
        Ok(crate::swarm::base_schema::stuck_past_bound(&self.workspace_root, now)
            .map(|(s, age)| {
                let since = chrono::DateTime::from_timestamp_millis(s.since_wall).map(|t| t.to_rfc3339()).unwrap_or_default();
                Entry::new(Pending::ReturnTool { cause: s.cause, minutes: (age.as_secs() / 60) as i64 }).since(since)
            })
            .into_iter()
            .collect())
    }
}

/// S13: one line per problem, including one private-network key expiry item.
pub struct SwarmProblems { pub workspace_root: PathBuf }
#[async_trait::async_trait]
impl Source for SwarmProblems {
    fn name(&self)->&'static str { "swarm" }
    async fn pending(&self)->Result<Vec<Entry>> {
        let notices = crate::swarm::notices::pending(&self.workspace_root).await?;
        let detailed_returns = if notices.iter().any(|notice| notice.kind == "blocked") {
            crate::swarm::agent::waiting_returns(&self.workspace_root).await?
                .into_iter().map(|item| item.0).collect()
        } else {
            std::collections::HashSet::new()
        };
        Ok(notices.into_iter().filter(|notice| !return_already_listed(notice, &detailed_returns))
            .map(|notice| Entry::new(Pending::Swarm { state: notice.text }).with_source_text(notice.node))
            .collect())
    }
}

fn return_already_listed(
    notice: &crate::swarm::notices::Pending,
    detailed: &std::collections::HashSet<i64>,
) -> bool {
    if notice.kind != "blocked" {
        return false;
    }
    notice.key.strip_prefix(&format!("swarm:blocked:{}:", notice.node))
        .and_then(|key| key.split_once('-'))
        .and_then(|(term, _)| term.parse().ok())
        .is_some_and(|term| detailed.contains(&crate::swarm::agent::stable_return_id(&notice.node, term)))
}

#[cfg(test)]
#[test]
fn a_detailed_return_replaces_only_the_notice_for_the_same_return() {
    let detailed = [crate::swarm::agent::stable_return_id("node-a", 5)].into_iter().collect();
    let mut notice = crate::swarm::notices::Pending {
        key: "swarm:blocked:node-a:5-100".into(),
        kind: "blocked",
        node: "node-a".into(),
        text: "return is blocked".into(),
        line_only: false,
    };
    assert!(return_already_listed(&notice, &detailed));
    notice.key = "swarm:blocked:node-a:6-101".into();
    assert!(!return_already_listed(&notice, &detailed));
    notice.key = "swarm:blocked:node-a:5-100".into();
    notice.kind = "action";
    assert!(!return_already_listed(&notice, &detailed));
}
