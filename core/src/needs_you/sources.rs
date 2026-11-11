//! The "what needs you" sources whose stores core owns (ADR-046): work
//! items and their refinement questions (ADR-036), and skill suggestions
//! (ADR-038). Each opens its store read-only and treats a store that does
//! not exist yet as empty.

use super::{Entry, Pending, Source, WorkStop};
use crate::work::{hidden, stage::Stage, store};
use anyhow::Result;
use std::path::PathBuf;

/// Most open work items read (newest first); far above any real backlog.
const WORK_ITEMS_LIMIT: i64 = 500;

/// ADR-036 work items that wait for the operator: a plan to approve, a hold
/// to release, a failed or blocked step to retry or cancel, and the
/// refinement agent's question (reported as a session question). An item
/// whose agent is running, or that is in a stage Nucleus advances on its
/// own, waits for nobody.
pub struct WorkItems {
    pub workspace_root: PathBuf,
}

/// What `item` waits for from the operator, if anything.
pub fn work_pending(item: &store::Item) -> Option<Pending> {
    let n = item.id;
    match item.stage() {
        Stage::Refinement if item.current_task_id.is_some() => None,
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
        if !self.workspace_root.join(crate::work::WORK_DB_PATH).exists() {
            return Ok(Vec::new());
        }
        let pool = store::open_read_only(&self.workspace_root).await?;
        if !store::schema_ready(&pool).await {
            return Ok(Vec::new());
        }
        let items = store::list_items(&pool, true, WORK_ITEMS_LIMIT).await?;
        pool.close().await;
        Ok(items
            .iter()
            .filter_map(|it| work_pending(it).map(|p| Entry::new(p).since(it.updated_at.clone())))
            .collect())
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

    #[tokio::test]
    async fn work_items_waiting_for_a_decision_give_one_line_each_without_issue_text() {
        let tmp = tempfile::tempdir().unwrap();
        let ws = tmp.path().to_path_buf();
        let pool = store::open(&ws).await.unwrap();
        let mut ids = Vec::new();
        for n in 1..=7u32 {
            let mut ev = issue(n, &["nucleus"], "open");
            ev.title = format!("ISSUE-TITLE-{n}");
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
        set(ids[1], "UPDATE items SET stage='refinement', current_task_id='t-1' WHERE id=?1").await;
        set(ids[2], "UPDATE items SET stage='refinement' WHERE id=?1").await;
        set(ids[3], "UPDATE items SET stage='held', hold_json='{\"findings\":[],\"sources\":[]}' WHERE id=?1").await;
        set(ids[4], "UPDATE items SET stage='failed', error='MODEL-ERROR-TEXT' WHERE id=?1").await;
        set(ids[5], "UPDATE items SET stage='implementation' WHERE id=?1").await;
        set(ids[6], "UPDATE items SET stage='cancelled' WHERE id=?1").await;
        pool.close().await;

        let sources: Vec<Box<dyn Source>> = vec![Box::new(WorkItems { workspace_root: ws })];
        let list = collect(&sources, &CredentialRules::default()).await;
        let got: Vec<(Kind, i64)> = list.lines.iter().map(|l| (l.kind, l.number)).collect();
        assert_eq!(
            got,
            vec![(Kind::WorkItem, ids[0]), (Kind::WorkItem, ids[3]), (Kind::WorkItem, ids[4]), (Kind::SessionQuestion, ids[2])]
        );
        assert!(list.lines[0].text.contains("plan v2 ready"));
        assert!(list.lines[1].text.contains("held for 0 hidden-content findings"));
        assert!(list.lines[2].text.contains("retry or cancel"));
        for l in &list.lines {
            assert_eq!(l.route, format!("/work?item={}", l.number));
            for outside in ["ISSUE-TITLE", "PLAN-TEXT", "MODEL-ERROR-TEXT", "body"] {
                assert!(!l.text.contains(outside), "{outside} in {}", l.text);
            }
            assert!(l.source_text.is_none());
        }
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
