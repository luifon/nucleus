//! The "what needs you" sources whose stores core owns (ADR-046): work
//! items and their refinement questions (ADR-036), and skill suggestions
//! (ADR-038). Each opens its store read-only and treats a store that does
//! not exist yet as empty.

use super::{Entry, Pending, Source, WorkStop};
use crate::work::{hidden, stage::Stage, store};
use anyhow::Result;
use std::path::PathBuf;

/// ADR-036 work items that wait for the operator: a plan to approve, a hold
/// to release, a failed or blocked step to retry or cancel, and the
/// refinement agent's question (reported as a session question). An item
/// whose agent is running, that waits for the agent's next turn, or that is
/// in a stage Nucleus advances on its own, waits for nobody.
pub struct WorkItems {
    pub workspace_root: PathBuf,
}

/// What `item` waits for from the operator, if anything. `waits_for_operator`
/// is [`store::refinement_waits_for_operator`] of the item's thread; it is
/// read only in refinement.
pub fn work_pending(item: &store::Item, waits_for_operator: bool) -> Option<Pending> {
    let n = item.id;
    match item.stage() {
        Stage::Refinement if item.current_task_id.is_some() || !waits_for_operator => None,
        Stage::Refinement if item.plan_version > 0 && item.plan_draft.is_some() => {
            Some(Pending::WorkPlan { item: n, version: item.plan_version })
        }
        Stage::Refinement => Some(Pending::WorkQuestion { item: n }),
        Stage::Held => {
            let findings = item
                .hold_json
                .as_deref()
                .and_then(|j| serde_json::from_str::<hidden::Hold>(j).ok())
                .map(|h| h.findings.len())
                .unwrap_or(0);
            Some(Pending::WorkHeld { item: n, findings })
        }
        Stage::Failed => Some(Pending::WorkStopped { item: n, stop: WorkStop::Failed }),
        Stage::Blocked => Some(Pending::WorkStopped { item: n, stop: WorkStop::Blocked }),
        _ => None,
    }
}

#[async_trait::async_trait]
impl Source for WorkItems {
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
            for it in store::items_in_operator_stages(&pool).await? {
                let waits = it.stage() == Stage::Refinement
                    && it.current_task_id.is_none()
                    && store::refinement_waits_for_operator(&store::messages(&pool, it.id).await?);
                if let Some(p) = work_pending(&it, waits) {
                    out.push(Entry::new(p).since(it.updated_at.clone()));
                }
            }
            anyhow::Ok(out)
        }
        .await;
        pool.close().await;
        result
    }
}

/// ADR-038 pending skill suggestions, with their rationale as source text
/// (dashboard only).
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
        let Some(pool) = crate::skill_learner::open_read_only(&self.workspace_root).await? else {
            return Ok(Vec::new());
        };
        let list = suggestions::list(&pool, &[SuggestionStatus::Pending]).await?;
        pool.close().await;
        Ok(list
            .into_iter()
            .map(|s| {
                Entry::new(Pending::SkillSuggestion { id: s.id, patch: s.kind == SuggestionKind::Patch })
                    .with_source_text(s.rationale)
                    .since(s.created_at)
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
    use crate::work::store::tests::{issue, new_item};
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
            }],
            retires: vec![],
        }
    }

    #[tokio::test]
    async fn missing_stores_report_nothing() {
        let tmp = tempfile::tempdir().unwrap();
        let ws = tmp.path().to_path_buf();
        assert!(WorkItems { workspace_root: ws.clone() }.pending().await.unwrap().is_empty());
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
            ids.push(new_item(&pool, &e, &format!("labeled:{n}")).await.unwrap().id);
        }
        // Fixture stages, written directly into the temporary store.
        let set = |id: i64, sql: &'static str| {
            let pool = pool.clone();
            async move {
                sqlx::query(sql).bind(id).execute(&pool).await.unwrap();
            }
        };
        set(ids[0], "UPDATE items SET stage='refinement', plan_version=2, plan_draft='PLAN-TEXT' WHERE id=?1").await;
        say(&pool, ids[0], "agent", false).await;
        set(ids[1], "UPDATE items SET stage='refinement', current_task_id='t-1' WHERE id=?1").await;
        say(&pool, ids[1], "agent", false).await;
        set(ids[2], "UPDATE items SET stage='refinement' WHERE id=?1").await;
        say(&pool, ids[2], "agent", false).await;
        set(ids[3], "UPDATE items SET stage='held', hold_json='{\"findings\":[],\"sources\":[]}' WHERE id=?1").await;
        set(ids[4], "UPDATE items SET stage='failed', error='MODEL-ERROR-TEXT' WHERE id=?1").await;
        set(ids[5], "UPDATE items SET stage='implementation' WHERE id=?1").await;
        set(ids[6], "UPDATE items SET stage='cancelled' WHERE id=?1").await;
        set(ids[7], "UPDATE items SET stage='blocked', error='MODEL-ERROR-TEXT' WHERE id=?1").await;
        // The agent asked, and the operator has answered; the turn that reads
        // the answer has not started yet (review M1, scenario A).
        set(ids[8], "UPDATE items SET stage='refinement' WHERE id=?1").await;
        say(&pool, ids[8], "agent", false).await;
        say(&pool, ids[8], "operator", true).await;
        // Refinement opened, before the first turn: the agent asked nothing
        // (scenario B).
        set(ids[9], "UPDATE items SET stage='refinement' WHERE id=?1").await;
        // A Nucleus note asks the agent to shorten a refused plan (scenario B).
        set(ids[10], "UPDATE items SET stage='refinement', plan_version=1, plan_draft='PLAN-TEXT' WHERE id=?1").await;
        say(&pool, ids[10], "agent", false).await;
        say(&pool, ids[10], "nucleus", true).await;
        // A plan to approve, but the operator wrote after it: the agent's turn
        // comes first, so the plan line waits too.
        set(ids[11], "UPDATE items SET stage='refinement', plan_version=1, plan_draft='PLAN-TEXT' WHERE id=?1").await;
        say(&pool, ids[11], "agent", false).await;
        say(&pool, ids[11], "operator", true).await;
        pool.close().await;

        let sources: Vec<Box<dyn Source>> = vec![Box::new(WorkItems { workspace_root: ws })];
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
        let id = new_item(&pool, &e, "labeled:1").await.unwrap().id;
        sqlx::query("UPDATE items SET stage='failed' WHERE id=?1").bind(id).execute(&pool).await.unwrap();
        sqlx::query("PRAGMA wal_checkpoint(TRUNCATE)").execute(&pool).await.unwrap();
        pool.close().await;
        let work = ws.join(crate::work::WORK_DB_PATH);
        let legacy = ws.join(store::LEGACY_DB_PATH);
        for suffix in ["-wal", "-shm"] {
            let _ = std::fs::remove_file(format!("{}{suffix}", work.display()));
        }
        std::fs::rename(&work, &legacy).unwrap();

        let got = WorkItems { workspace_root: ws.clone() }.pending().await.unwrap();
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
        pool.close().await;

        let sources: Vec<Box<dyn Source>> = vec![Box::new(SkillSuggestions { workspace_root: ws })];
        let list = collect(&sources, &CredentialRules::default()).await;
        assert_eq!(list.lines.len(), 1);
        let l = &list.lines[0];
        assert_eq!(l.text, format!("skill suggestion #{a} · new skill pending → accept or reject suggestion #{a}"));
        assert_eq!(l.route, format!("/skills?suggestion={a}"));
        assert_eq!(l.source_text.as_deref(), Some("MODEL-RATIONALE-TEXT"));
        assert!(l.source_label.is_some());
        assert!(!l.text.contains("model-named-skill") && !l.text.contains("MODEL"));
    }
}
