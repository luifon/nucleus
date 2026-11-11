//! The "what needs you" sources whose stores core owns (ADR-046): work
//! items and their refinement questions (ADR-036), skill suggestions
//! (ADR-038), approval requests (ADR-040, ADR-041), and knowledge
//! suggestions, monthly agent reviews and automatic edits (ADR-042). Each
//! opens its store read-only and treats a store that does not exist yet as
//! empty.

use super::{AutoEditTarget, Entry, Pending, ReviewVerdict, Source, WorkStop};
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

/// How the login source reads the broker's state (ADR-045 `status`).
#[async_trait::async_trait]
pub trait BrokerStatus: Send + Sync {
    /// `None`: no broker on this machine.
    async fn status(&self) -> Result<Option<crate::broker::protocol::BrokerState>>;
}

/// The broker behind its socket, after the client's owner check
/// ([`crate::broker::client::broker_uid`]): a socket another user put there
/// is not asked. No socket: no broker.
pub struct SocketStatus {
    pub socket: PathBuf,
}

#[async_trait::async_trait]
impl BrokerStatus for SocketStatus {
    async fn status(&self) -> Result<Option<crate::broker::protocol::BrokerState>> {
        use crate::broker::{client, protocol::OutRequest};
        if !self.socket.exists() {
            return Ok(None);
        }
        let uid = client::broker_uid(&self.socket)?;
        let r = client::request_to_broker(&self.socket, uid, &OutRequest::Status).await?;
        match (r.ok, r.state) {
            (true, Some(s)) => Ok(Some(s)),
            _ => anyhow::bail!("the broker refused the status request: {}", r.error.unwrap_or_default()),
        }
    }
}

/// ADR-045 logins that need the operator: a locked broker that refused
/// login requests while locked (its `status`), and a login that stopped at
/// a step only the operator can do, recorded by `nucleus broker login`
/// (chore state [`crate::cmd::broker::OPERATOR_STEP_KEY`]) until a login
/// succeeds.
pub struct BrokerLogins {
    pub workspace_root: PathBuf,
    pub broker: Box<dyn BrokerStatus>,
}

impl BrokerLogins {
    /// The broker at its default socket.
    pub fn for_workspace(workspace_root: &std::path::Path) -> Self {
        BrokerLogins {
            workspace_root: workspace_root.to_path_buf(),
            broker: Box::new(SocketStatus { socket: PathBuf::from(crate::broker::client::DEFAULT_SOCKET) }),
        }
    }
}

#[async_trait::async_trait]
impl Source for BrokerLogins {
    fn name(&self) -> &'static str {
        "login steps"
    }

    async fn pending(&self) -> Result<Vec<Entry>> {
        use crate::needs_you::LoginNeed;
        let mut out = Vec::new();
        if let Some(s) = self.broker.status().await? {
            if !s.unlocked && s.refused_while_locked > 0 {
                out.push(Entry::new(Pending::Login { need: LoginNeed::BrokerLocked { refused: s.refused_while_locked } }));
            }
        }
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
        let Some(pool) = crate::skill_learner::open_read_only(&self.workspace_root).await? else {
            return Ok(Vec::new());
        };
        let list = knowledge::list(&pool, &[SuggestionStatus::Pending]).await;
        pool.close().await;
        Ok(list?
            .into_iter()
            .map(|k| Entry::new(Pending::KnowledgeSuggestion { id: k.id }).with_source_text(k.rationale).since(k.created_at))
            .collect())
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
        let Some(pool) = crate::skill_learner::open_read_only(&self.workspace_root).await? else {
            return Ok(Vec::new());
        };
        let items = track_record::items(&pool, true).await;
        pool.close().await;
        Ok(items?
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

/// How long an automatic edit stays on the list (the daily digest of
/// ADR-042 §6): it reports each edit in the daily message once.
pub const AUTO_EDIT_HOURS: i64 = 24;

/// ADR-042 §6 automatic edits applied in the last [`AUTO_EDIT_HOURS`] hours
/// and not reverted. Only the edit id and what kind of target it changed
/// reach the line; the target's name and the edit's text do not.
pub struct AutoEdits {
    pub workspace_root: PathBuf,
}

#[async_trait::async_trait]
impl Source for AutoEdits {
    fn name(&self) -> &'static str {
        "automatic edits"
    }

    async fn pending(&self) -> Result<Vec<Entry>> {
        let Some(pool) = crate::skill_learner::open_read_only(&self.workspace_root).await? else {
            return Ok(Vec::new());
        };
        let since = (chrono::Utc::now() - chrono::Duration::hours(AUTO_EDIT_HOURS))
            .to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
        let rows: std::result::Result<Vec<(i64, String, String)>, _> = sqlx::query_as(
            "SELECT id, target_kind, applied_at FROM auto_edits
              WHERE reverted_at IS NULL AND applied_at >= ?1 ORDER BY id",
        )
        .bind(since)
        .fetch_all(&pool)
        .await;
        pool.close().await;
        Ok(rows?
            .into_iter()
            .filter_map(|(id, kind, at)| {
                let target = match kind.as_str() {
                    "skill" => AutoEditTarget::Skill,
                    "knowledge" => AutoEditTarget::Knowledge,
                    _ => return None,
                };
                Some(Entry::new(Pending::AutoEdit { id, target }).since(at))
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

    struct FixedBroker(Option<crate::broker::protocol::BrokerState>);

    #[async_trait::async_trait]
    impl BrokerStatus for FixedBroker {
        async fn status(&self) -> Result<Option<crate::broker::protocol::BrokerState>> {
            Ok(self.0.clone())
        }
    }

    fn broker_state(unlocked: bool, refused: u64) -> crate::broker::protocol::BrokerState {
        crate::broker::protocol::BrokerState {
            unlocked,
            store_reachable: true,
            refused_while_locked: refused,
            failed_unlocks: 0,
            unlock_blocked_secs: 0,
        }
    }

    /// ADR-045 §4 and ADR-046: a locked broker that refused logins is
    /// listed until it is unlocked; a login that stopped at the operator's
    /// step is listed until a login succeeds. No broker, no record: nothing.
    #[tokio::test]
    async fn logins_that_need_the_operator_are_listed() {
        use crate::needs_you::LoginNeed;
        let d = ws();
        let src = |state| BrokerLogins { workspace_root: d.path().to_path_buf(), broker: Box::new(FixedBroker(state)) };
        assert!(src(None).pending().await.unwrap().is_empty());
        assert!(src(Some(broker_state(false, 0))).pending().await.unwrap().is_empty(), "locked, nobody refused");
        assert!(src(Some(broker_state(true, 4))).pending().await.unwrap().is_empty(), "unlocked again");
        let p = src(Some(broker_state(false, 3))).pending().await.unwrap();
        assert_eq!(p.len(), 1);
        assert_eq!(p[0].pending, Pending::Login { need: LoginNeed::BrokerLocked { refused: 3 } });
        assert!(!d.path().join(crate::chore_state::DB_PATH).exists(), "a read creates no store");

        // The login client's record of an operator step, then a success.
        let key = crate::cmd::broker::OPERATOR_STEP_KEY;
        crate::chore_state::set_watermark(d.path(), key, "2026-11-11T10:00:00.000Z").await.unwrap();
        let list = collect(&[Box::new(src(Some(broker_state(false, 1)))) as Box<dyn Source>], &CredentialRules::default()).await;
        let texts: Vec<&str> = list.lines.iter().map(|l| l.text.as_str()).collect();
        assert_eq!(
            texts,
            [
                "login · the login broker is locked and refused 1 login request → unlock it with `nucleus broker unlock` in a terminal of your account on this machine",
                "login · a login stopped at a step only you can do → log in with tools/playwright-auth, then run the waiting task again",
            ]
        );
        assert!(list.lines.iter().all(|l| l.kind == Kind::LoginStep));
        assert_eq!(list.lines[1].since.as_deref(), Some("2026-11-11T10:00:00.000Z"));
        crate::chore_state::set_watermark(d.path(), key, "").await.unwrap();
        assert!(src(None).pending().await.unwrap().is_empty());
    }

    /// The production source asks no socket that is missing, and refuses a
    /// socket that is not the broker's (here: a plain file the test owns).
    #[tokio::test]
    async fn the_socket_status_needs_the_brokers_own_socket() {
        let d = ws();
        let missing = SocketStatus { socket: d.path().join("none.sock") };
        assert!(missing.status().await.unwrap().is_none());
        let file = d.path().join("broker.sock");
        std::fs::write(&file, "").unwrap();
        assert!(SocketStatus { socket: file }.status().await.is_err());
    }

    fn area(name: &str) -> crate::agents::profiles::Profile {
        crate::agents::profiles::Profile {
            name: name.into(),
            kind: crate::agents::profiles::ProfileKind::Area,
            source: crate::agents::profiles::ProfileSource::Registry,
            agent_label: format!("area-{name}"),
            description: None,
            skills: vec![],
            permission: None,
            engineer: None,
        }
    }

    #[tokio::test]
    async fn knowledge_suggestions_reviews_and_recent_automatic_edits_are_listed() {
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
        let reviews =
            crate::agents::track_record::monthly_review(d.path(), &pool, &cfg, std::slice::from_ref(&p), "2026-11").await.unwrap();
        assert_eq!(reviews.len(), 1);
        // Two automatic edits: one of today, one older than a day; a third
        // of today that was reverted.
        let now = crate::timestamp::now();
        let old = (chrono::Utc::now() - chrono::Duration::hours(30)).to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
        for (kind, at, reverted) in [("knowledge", now.as_str(), None), ("skill", old.as_str(), None), ("skill", now.as_str(), Some(now.as_str()))] {
            sqlx::query(
                "INSERT INTO auto_edits (target_kind, name, suggestion_id, path, new_text, reviewer, review_json, local_day, applied_at, reverted_at)
                 VALUES (?1, 'TARGET-NAME', 1, 'p', 'NEW-TEXT', 'codex', '{}', '2026-11-11', ?2, ?3)",
            )
            .bind(kind)
            .bind(at)
            .bind(reverted)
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
        assert_eq!(ks[0].number, k);
        assert_eq!(ks[0].source_text.as_deref(), Some("KNOWLEDGE-RATIONALE"));
        let rs = by(Kind::AgentReview);
        assert_eq!(rs.len(), 1);
        assert_eq!(rs[0].number, reviews[0]);
        assert!(rs[0].text.starts_with(&format!("agent review #{} · monthly review recommends ", reviews[0])), "{}", rs[0].text);
        let ae = by(Kind::AutoEdit);
        assert_eq!(ae.len(), 1, "only the unreverted edit of the last day");
        assert_eq!(
            ae[0].text,
            "automatic edit #1 · an agent's knowledge was changed automatically → keep it, or undo it with `nucleus skills revert 1`"
        );
        assert!(ae[0].source_text.is_none());
        let all = serde_json::to_string(&list).unwrap();
        assert!(!all.contains("TARGET-NAME") && !all.contains("NEW-TEXT"), "no target name or edit text reaches a line");
        // The daily message carries the code-written lines, never source text.
        let msg = list.lines.iter().map(|l| l.text.clone()).collect::<Vec<_>>().join("\n");
        assert!(!msg.contains("KNOWLEDGE-RATIONALE"));
    }
}
