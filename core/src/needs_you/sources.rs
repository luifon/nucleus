//! Read-only sources for the operator's Blocked list.

use super::{AutoEditTarget, Entry, Pending, Source};
use anyhow::Result;
use std::path::PathBuf;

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
    use crate::needs_you::collect;
    use crate::secret_filter::CredentialRules;
    use crate::skill_learner::{
        self,
        suggestions::{self, EvidenceSource, NewEvidence, NewSuggestion, SuggestionKind, SuggestionOrigin},
    };
    use crate::skills::LibraryRoots;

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
        assert!(SkillSuggestions { workspace_root: ws.clone() }.pending().await.unwrap().is_empty());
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

}

/// Recommendations from the model comparison store.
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
