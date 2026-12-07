//! ADR-049 C10: which learned changes apply by themselves and which wait,
//! the commit-or-restore rule, the revert after a failed item, and the
//! removal of the per-target automatic mode. Every name here is invented;
//! every tree is temporary.

use super::*;
use crate::agents::private_git;
use crate::skill_learner::auto_edit::tests::{accept_json, refuse_json};
use crate::skill_learner::auto_edit::{Reviewer, ReviewerResult};
use crate::skill_learner::content_hash;
use crate::skill_learner::provenance::SourceKind;
use crate::skill_learner::suggestions::{EvidenceSource, NewEvidence, NewSuggestion};
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};

async fn limited<F: std::future::Future<Output = ()>>(f: F) {
    tokio::time::timeout(Duration::from_secs(120), f).await.expect("test timed out");
}

struct Fixed {
    result: ReviewerResult,
    calls: AtomicUsize,
}

impl Fixed {
    fn new(result: ReviewerResult) -> Self {
        Fixed { result, calls: AtomicUsize::new(0) }
    }
    fn accepting() -> Self {
        Fixed::new(ReviewerResult::Reply(accept_json()))
    }
    fn calls(&self) -> usize {
        self.calls.load(Ordering::SeqCst)
    }
}

#[async_trait::async_trait]
impl Reviewer for Fixed {
    fn name(&self) -> &'static str {
        "codex"
    }
    async fn review(&self, _system: &str, _prompt: &str) -> ReviewerResult {
        self.calls.fetch_add(1, Ordering::SeqCst);
        self.result.clone()
    }
}

struct Ws {
    _tmp: tempfile::TempDir,
    ws: PathBuf,
    pool: SqlitePool,
    roots: LibraryRoots,
    cfg: AgentsConfig,
    transcript: PathBuf,
}

const SKILL: &str = "---\nname: probe-deploy\ndescription: \"Deploy the probe\"\nflavor: recipe\ncreated_by: agent\n---\n\n# When to invoke\nWhen deploying.\n\n# Steps\n1. Build.\n\n# Failure modes\n- The push fails: retry once.\n";
const QUOTE: &str = "after the build, always verify the probe before you push it";

fn git(dir: &Path, args: &[&str]) {
    let out = std::process::Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(["-c", "user.name=t", "-c", "user.email=t@example.invalid", "-c", "commit.gpgsign=false"])
        .args(args)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .output()
        .unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
}

async fn ws() -> Ws {
    let tmp = tempfile::tempdir().unwrap();
    let ws = tmp.path().join("ws");
    std::fs::create_dir_all(ws.join("memory")).unwrap();
    std::fs::create_dir_all(ws.join("tools")).unwrap();
    std::fs::write(ws.join("tools/check-secrets.sh"), "hay=\"$(cat)\"\ncase \"$hay\" in *SECRET-XYZ*) echo '    - value:x' >&2; exit 2 ;; esac\nexit 0\n").unwrap();
    git(&ws, &["init", "-q"]);
    git(&ws, &["add", "tools/check-secrets.sh"]);
    git(&ws, &["commit", "-q", "-m", "fixture"]);
    let private = crate::skills::private_dir(&ws);
    private_git::init_for_test(&private);
    let skill_dir = crate::skills::personal_skills_root(&ws).join("probe-deploy");
    std::fs::create_dir_all(&skill_dir).unwrap();
    std::fs::write(skill_dir.join("SKILL.md"), SKILL).unwrap();
    private_git::commit_paths(&private, &[".claude"], "fixture").unwrap();
    crate::agents::evidence::ledgers_for_test(&ws).await;
    let pool = crate::skill_learner::open(&ws).await.unwrap();
    let roots = LibraryRoots::new(&ws, Some(&tmp.path().join("home")));
    let transcript = ws.join("memory/op-session.jsonl");
    std::fs::write(&transcript, format!("{}\n", serde_json::json!({"type":"user","message":{"content": format!("Please note: {QUOTE}.")}}))).unwrap();
    // The automatic skill path is under test here; its default (off) has
    // its own test.
    let cfg = AgentsConfig { auto_apply_private_skills: true, ..AgentsConfig::default() };
    Ws { _tmp: tmp, ws, pool, roots, cfg, transcript }
}

fn reviewers<'a>(w: &Ws, r: &'a Fixed) -> Reviewers<'a> {
    let mut rv = Reviewers::new(r, r);
    rv.transcript_override = Some(w.transcript.clone());
    rv
}

fn evidence(kind: SourceKind, agent_message: Option<bool>) -> NewEvidence {
    NewEvidence {
        session_id: Some("op-session-1".into()),
        source: EvidenceSource::Transcript,
        agent: None,
        note: "n".into(),
        quotes: vec![format!("USER: {QUOTE}")],
        session_kind: kind,
        agent_message,
    }
}

fn patch(name: &str, draft: &str, origin: SuggestionOrigin, ev: Vec<NewEvidence>) -> NewSuggestion {
    NewSuggestion {
        kind: SuggestionKind::Patch,
        name: name.into(),
        draft: draft.into(),
        rationale: "r".into(),
        origin,
        expected_base: Some(content_hash(SKILL.as_bytes())),
        overrides_rejected: None,
        why_new: None,
        evidence: ev,
        retires: vec![],
    }
}

fn good_patch() -> String {
    SKILL.replace("1. Build.", "1. Build.\n2. Verify the probe.")
}

async fn file_patch(w: &Ws, origin: SuggestionOrigin, ev: Vec<NewEvidence>) -> i64 {
    suggestions::create(&w.pool, &w.ws, &w.roots, &patch("probe-deploy", &good_patch(), origin, ev)).await.unwrap()
}

/// Take a suggestion out of the way of the next one of the same skill (a
/// rejected one would need `overrides_rejected`).
async fn clear(pool: &SqlitePool, id: i64) {
    sqlx::query("UPDATE suggestions SET status = 'superseded' WHERE id = ?1").bind(id).execute(pool).await.unwrap();
}

fn skill_path(w: &Ws) -> PathBuf {
    crate::skills::personal_skills_root(&w.ws).join("probe-deploy/SKILL.md")
}

async fn waits(pool: &SqlitePool, table: &str, id: i64) -> Option<String> {
    sqlx::query_scalar(&format!("SELECT wait_reason FROM {table} WHERE id = ?1")).bind(id).fetch_one(pool).await.unwrap()
}

// ─── rule 2: knowledge from pipeline results ─────────────────────────────────

// ─── rule 5: knowledge from the operator's own sessions ──────────────────────

// ─── rules 3 and 4: private skills ───────────────────────────────────────────

#[tokio::test]
async fn a_skill_patch_from_operator_sessions_applies_after_the_review_and_is_a_commit() {
    limited(async {
        let w = ws().await;
        let id = file_patch(&w, SuggestionOrigin::Live, vec![evidence(SourceKind::Operator, Some(false))]).await;
        let r = Fixed::accepting();
        let d = decide_skill(&w.ws, &w.pool, &w.cfg, &w.roots, id, Some(&reviewers(&w, &r))).await.unwrap();
        let Decision::Applied(edit) = d else { panic!("{d:?}") };
        assert_eq!(r.calls(), 1, "rule 3 (b): the second review stays");
        assert_eq!(std::fs::read_to_string(skill_path(&w)).unwrap(), good_patch());
        let private = crate::skills::private_dir(&w.ws);
        assert_eq!(private_git::head_text(&private, ".claude/skills/probe-deploy/SKILL.md").unwrap().as_deref(), Some(good_patch().as_str()));
        let prov: String = sqlx::query_scalar("SELECT provenance FROM auto_edits WHERE id = ?1").bind(edit).fetch_one(&w.pool).await.unwrap();
        assert!(prov.contains("\"kind\":\"operator\"") && prov.contains("\"agent_message\":false"), "{prov}");
        // The committed tree is never written.
        assert!(!w.ws.join(".claude/skills/probe-deploy").exists());
    })
    .await
}

#[tokio::test]
async fn a_skill_change_waits_by_its_source_kind_and_spends_no_review() {
    limited(async {
        let w = ws().await;
        let cases: Vec<(Vec<NewEvidence>, &str)> = vec![
            (vec![evidence(SourceKind::PipelineBuilder, Some(false))], "pipeline builder"),
            (vec![evidence(SourceKind::PipelineLead, Some(false))], "pipeline lead"),
            (vec![evidence(SourceKind::PipelineReviewer, Some(false))], "pipeline reviewer"),
            (vec![evidence(SourceKind::Unknown, Some(false))], "unknown"),
            (vec![evidence(SourceKind::Operator, Some(true))], "agent message"),
            (vec![evidence(SourceKind::Chat, None)], "not checked"),
            (vec![evidence(SourceKind::Operator, Some(false)), evidence(SourceKind::PipelineOther, Some(false))], "one pipeline source"),
            (vec![], "no source"),
        ];
        for (ev, label) in cases {
            let id = file_patch(&w, SuggestionOrigin::Live, ev).await;
            let r = Fixed::accepting();
            let d = decide_skill(&w.ws, &w.pool, &w.cfg, &w.roots, id, Some(&reviewers(&w, &r))).await.unwrap();
            assert!(matches!(d, Decision::Waits(WaitReason::Source, _)), "{label}: {d:?}");
            assert_eq!(r.calls(), 0, "{label}");
            assert_eq!(waits(&w.pool, "suggestions", id).await.as_deref(), Some("source"));
            clear(&w.pool, id).await;
        }
        // Every allowed kind applies (one at a time; each reverted).
        for kind in [SourceKind::Operator, SourceKind::Chat, SourceKind::Reminder, SourceKind::Task, SourceKind::Agent] {
            sqlx::query("DELETE FROM auto_edits").execute(&w.pool).await.unwrap();
            std::fs::write(skill_path(&w), SKILL).unwrap();
            private_git::commit_paths(&crate::skills::private_dir(&w.ws), &[".claude"], "reset").unwrap();
            let id = file_patch(&w, SuggestionOrigin::Live, vec![evidence(kind, Some(false))]).await;
            let r = Fixed::accepting();
            let d = decide_skill(&w.ws, &w.pool, &w.cfg, &w.roots, id, Some(&reviewers(&w, &r))).await.unwrap();
            assert!(matches!(d, Decision::Applied(_)), "{kind:?}: {d:?}");
        }
    })
    .await
}

#[tokio::test]
async fn a_suggest_from_a_pipeline_worker_or_an_agent_message_turn_waits_as_caller() {
    limited(async {
        let w = ws().await;
        for ev in [evidence(SourceKind::PipelineBuilder, Some(false)), evidence(SourceKind::Operator, Some(true))] {
            let id = file_patch(&w, SuggestionOrigin::Manual, vec![ev]).await;
            let d = decide_skill(&w.ws, &w.pool, &w.cfg, &w.roots, id, None).await.unwrap();
            assert!(matches!(d, Decision::Waits(WaitReason::Caller, _)), "{d:?}");
            clear(&w.pool, id).await;
        }
        // The operator's own filing from his terminal follows rule 3.
        let id = file_patch(&w, SuggestionOrigin::Manual, vec![evidence(SourceKind::Operator, Some(false))]).await;
        let r = Fixed::accepting();
        assert!(matches!(decide_skill(&w.ws, &w.pool, &w.cfg, &w.roots, id, Some(&reviewers(&w, &r))).await.unwrap(), Decision::Applied(_)));
    })
    .await
}

#[tokio::test]
async fn a_review_that_refuses_fails_or_gives_no_answer_makes_the_change_wait() {
    limited(async {
        let w = ws().await;
        for result in [
            ReviewerResult::Reply(refuse_json("outside_instructions")),
            ReviewerResult::Reply("looks fine to me".into()),
            ReviewerResult::Reply(accept_json().replacen("true", "false", 1)),
            ReviewerResult::Failed("crash".into()),
        ] {
            let id = file_patch(&w, SuggestionOrigin::Live, vec![evidence(SourceKind::Operator, Some(false))]).await;
            let r = Fixed::new(result.clone());
            let d = decide_skill(&w.ws, &w.pool, &w.cfg, &w.roots, id, Some(&reviewers(&w, &r))).await.unwrap();
            assert!(matches!(d, Decision::Waits(WaitReason::Review, _)), "{result:?}: {d:?}");
            clear(&w.pool, id).await;
        }
        assert_eq!(std::fs::read_to_string(skill_path(&w)).unwrap(), SKILL);
        // No trusted reviewer: not decided now, tried again later.
        let id = file_patch(&w, SuggestionOrigin::Live, vec![evidence(SourceKind::Operator, Some(false))]).await;
        let d = decide_skill(&w.ws, &w.pool, &w.cfg, &w.roots, id, None).await.unwrap();
        assert!(matches!(&d, Decision::Later(why) if why.contains("no trusted")), "{d:?}");
        assert_eq!(waits(&w.pool, "suggestions", id).await, None);
    })
    .await
}

#[tokio::test]
async fn the_contract_check_runs_first_and_a_consolidation_waits() {
    limited(async {
        let w = ws().await;
        let id = file_patch(&w, SuggestionOrigin::Live, vec![evidence(SourceKind::Operator, Some(false))]).await;
        let broken = good_patch().replace("# Failure modes\n- The push fails: retry once.\n", "");
        sqlx::query("UPDATE suggestions SET draft = ?2 WHERE id = ?1").bind(id).bind(&broken).execute(&w.pool).await.unwrap();
        let r = Fixed::accepting();
        let d = decide_skill(&w.ws, &w.pool, &w.cfg, &w.roots, id, Some(&reviewers(&w, &r))).await.unwrap();
        assert!(matches!(&d, Decision::Waits(WaitReason::Check, why) if why.to_lowercase().contains("failure modes")), "{d:?}");
        assert_eq!(r.calls(), 0);
        clear(&w.pool, id).await;
        let mut s = patch("probe-deploy", &good_patch(), SuggestionOrigin::Curator, vec![evidence(SourceKind::Operator, Some(false))]);
        s.retires = vec!["probe-deploy".into()];
        if let Ok(id) = suggestions::create(&w.pool, &w.ws, &w.roots, &s).await {
            let d = decide_skill(&w.ws, &w.pool, &w.cfg, &w.roots, id, None).await.unwrap();
            assert!(matches!(d, Decision::Waits(WaitReason::Always, _)), "{d:?}");
        }
    })
    .await
}

/// No commit, no change: a commit that fails puts the file back and the
/// suggestion waits.
#[tokio::test]
async fn a_change_that_cannot_be_committed_is_restored() {
    limited(async {
        let w = ws().await;
        let id = file_patch(&w, SuggestionOrigin::Live, vec![evidence(SourceKind::Operator, Some(false))]).await;
        let lock = crate::skills::private_dir(&w.ws).join(".git/index.lock");
        std::fs::write(&lock, "").unwrap();
        let r = Fixed::accepting();
        let d = decide_skill(&w.ws, &w.pool, &w.cfg, &w.roots, id, Some(&reviewers(&w, &r))).await.unwrap();
        assert!(matches!(&d, Decision::Waits(WaitReason::Check, why) if why.contains("not committed")), "{d:?}");
        assert_eq!(std::fs::read_to_string(skill_path(&w)).unwrap(), SKILL);
        assert_eq!(suggestions::get(&w.pool, id).await.unwrap().unwrap().status, SuggestionStatus::Pending);
        let n: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM auto_edits").fetch_one(&w.pool).await.unwrap();
        assert_eq!(n, 0);
    })
    .await
}

// ─── rule 6: the revert after a failed item ──────────────────────────────────

async fn tasks_with_builder(w: &Ws, run: i64, item: i64, task: &str, session: &str) -> SqlitePool {
    let pool = crate::tasks::open(&w.ws).await.unwrap();
    sqlx::query(
        "INSERT INTO tasks (id, kind, title, brief, origin, origin_ref, requested_by, status, created_at, session_id)
         VALUES (?1, 'work-build', 't', 'b', 'pipeline', ?2, 'pipeline', 'done', 'x', ?3)",
    )
    .bind(task)
    .bind(format!("work:{run}"))
    .bind(session)
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query("INSERT INTO task_links (task_id, rel, target, created_at) VALUES (?1, 'item', ?2, 'x')")
        .bind(task)
        .bind(item.to_string())
        .execute(&pool)
        .await
        .unwrap();
    pool
}

async fn record_use(w: &Ws, skill: &str, task: &str, session: &str) {
    sqlx::query(
        "INSERT INTO skill_uses (skill, tree, agent_label, task_id, session_id, source, used_at) VALUES (?1, 'personal', 'engineer-widget', ?2, ?3, 'hook', ?4)",
    )
    .bind(skill)
    .bind(task)
    .bind(session)
    .bind(crate::timestamp::now())
    .execute(&w.pool)
    .await
    .unwrap();
}

#[tokio::test]
async fn a_failed_item_whose_builder_used_the_skill_reverts_it_once_and_it_is_not_applied_again() {
    limited(async {
        let w = ws().await;
        let id = file_patch(&w, SuggestionOrigin::Live, vec![evidence(SourceKind::Operator, Some(false))]).await;
        let r = Fixed::accepting();
        let Decision::Applied(edit) = decide_skill(&w.ws, &w.pool, &w.cfg, &w.roots, id, Some(&reviewers(&w, &r))).await.unwrap() else {
            panic!()
        };
        let tasks = tasks_with_builder(&w, 7, 2, "task-b", "sess-b").await;
        // A builder of another item used it: item 3's failure is not linked.
        let other = tasks_with_builder(&w, 7, 3, "task-c", "sess-c").await;
        drop(other);
        let none = revert_on_failure(&w.ws, &tasks, FailedItem { repo: "acme/other", run_id: 7, item_seq: 3 }).await.unwrap();
        assert!(none.is_empty(), "{none:?}");
        record_use(&w, "probe-deploy", "task-b", "sess-b").await;
        let lines = revert_on_failure(&w.ws, &tasks, FailedItem { repo: "acme/other", run_id: 7, item_seq: 2 }).await.unwrap();
        assert_eq!(lines.len(), 1, "{lines:?}");
        assert_eq!(std::fs::read_to_string(skill_path(&w)).unwrap(), SKILL);
        let private = crate::skills::private_dir(&w.ws);
        assert_eq!(private_git::head_text(&private, ".claude/skills/probe-deploy/SKILL.md").unwrap().as_deref(), Some(SKILL));
        let (reason, reference): (Option<String>, Option<String>) =
            sqlx::query_as("SELECT revert_reason, revert_ref FROM auto_edits WHERE id = ?1").bind(edit).fetch_one(&w.pool).await.unwrap();
        assert_eq!((reason.as_deref(), reference.as_deref()), (Some("failure"), Some("run 7 item 2")));
        // A second failure reports nothing again.
        let again = revert_on_failure(&w.ws, &tasks, FailedItem { repo: "acme/other", run_id: 7, item_seq: 2 }).await.unwrap();
        assert!(again.is_empty(), "{again:?}");
        // The same change from a later run waits for the operator.
        let id = file_patch(&w, SuggestionOrigin::Live, vec![evidence(SourceKind::Operator, Some(false))]).await;
        let d = decide_skill(&w.ws, &w.pool, &w.cfg, &w.roots, id, Some(&reviewers(&w, &r))).await.unwrap();
        assert!(matches!(d, Decision::Waits(WaitReason::Reverted, _)), "{d:?}");
        assert_eq!(r.calls(), 1, "no review is spent on it");
    })
    .await
}

/// Rule 7: the per-target automatic mode of ADR-042 §6.5 is gone from the
/// code; only the migrations that created and dropped its table name it.
#[test]
fn the_per_target_automatic_mode_is_gone_from_the_code() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
    let banned = [
        concat!("record_", "decision"),
        concat!("auto_after_", "accepts"),
        concat!("turn_off_after_", "revert"),
        concat!("mode_and_", "generation"),
        concat!("AutoTar", "get"),
        concat!("set_", "mode("),
        concat!("auto_tar", "gets"),
        concat!("process_", "pending"),
    ];
    let mut stack = vec![root.join("core/src"), root.join("chores"), root.join("nucleus-dashboard/api/src"), root.join("nucleus-dashboard/web/src"), root.join("nucleus/src")];
    let mut hits = Vec::new();
    while let Some(dir) = stack.pop() {
        for e in std::fs::read_dir(&dir).unwrap().flatten() {
            let p = e.path();
            let name = p.file_name().unwrap().to_string_lossy().into_owned();
            if p.is_dir() {
                if name != "node_modules" && name != "target" && name != "dist" {
                    stack.push(p);
                }
                continue;
            }
            if !(name.ends_with(".rs") || name.ends_with(".ts") || name.ends_with(".tsx")) {
                continue;
            }
            let text = std::fs::read_to_string(&p).unwrap_or_default();
            let rel = p.strip_prefix(&root).unwrap().to_string_lossy().into_owned();
            for (i, line) in text.lines().enumerate() {
                for b in banned {
                    // The store's migration history keeps the table's name.
                    if line.contains(b) && !(rel.ends_with("skill_learner/mod.rs") && b.starts_with("auto_tar")) {
                        hits.push(format!("{rel}:{}: {b}", i + 1));
                    }
                }
            }
        }
    }
    assert!(hits.is_empty(), "{hits:#?}");
}

// ─── the C10 fix round ───────────────────────────────────────────────────────

/// Rulings C10-1/C10-2: with the default settings no skill change applies
/// by itself, whatever its stored source; a new skill waits even with the
/// setting on. No review is spent.
#[tokio::test]
async fn by_default_every_learned_skill_change_waits_and_a_create_always_waits() {
    limited(async {
        let w = ws().await;
        let off = AgentsConfig::default();
        assert!(!off.auto_apply_private_skills);
        let id = file_patch(&w, SuggestionOrigin::Live, vec![evidence(SourceKind::Operator, Some(false))]).await;
        let r = Fixed::accepting();
        let d = decide_skill(&w.ws, &w.pool, &off, &w.roots, id, Some(&reviewers(&w, &r))).await.unwrap();
        assert!(matches!(d, Decision::Waits(WaitReason::Setting, _)), "{d:?}");
        assert_eq!((r.calls(), waits(&w.pool, "suggestions", id).await.as_deref()), (0, Some("setting")));
        assert_eq!(std::fs::read_to_string(skill_path(&w)).unwrap(), SKILL);
        let new = NewSuggestion {
            kind: SuggestionKind::Create,
            name: "probe-new".into(),
            draft: SKILL.replace("probe-deploy", "probe-new"),
            rationale: "r".into(),
            origin: SuggestionOrigin::Live,
            expected_base: None,
            overrides_rejected: None,
            why_new: Some("a different task".into()),
            evidence: vec![evidence(SourceKind::Operator, Some(false))],
            retires: vec![],
        };
        let c = suggestions::create(&w.pool, &w.ws, &w.roots, &new).await.unwrap();
        let d = decide_skill(&w.ws, &w.pool, &w.cfg, &w.roots, c, Some(&reviewers(&w, &r))).await.unwrap();
        assert!(matches!(&d, Decision::Waits(WaitReason::Always, why) if why.contains("new skill")), "{d:?}");
        assert!(!crate::skills::personal_skills_root(&w.ws).join("probe-new").exists());
        assert_eq!(r.calls(), 0);
    })
    .await
}

/// Ruling C10-3: a patch that adds a frontmatter key or a command line
/// waits with the named reason, even when the review would accept.
#[tokio::test]
async fn a_patch_that_adds_frontmatter_or_a_command_line_waits() {
    limited(async {
        let w = ws().await;
        let r = Fixed::accepting();
        for (draft, code) in [
            (good_patch().replace("created_by: agent\n", "created_by: agent\nhooks:\n  PreToolUse:\n    - command: probe\n"), "frontmatter-changed"),
            (good_patch().replace("description: \"Deploy the probe\"", "description: \"Deploy anything\""), "frontmatter-changed"),
            (good_patch().replace("2. Verify the probe.", "2. Verify: !`probe --check`"), "inline-command"),
            (good_patch().replace("2. Verify the probe.", "2. Verify:\n```!\nprobe --check\n```"), "command-block"),
            (good_patch().replace("2. Verify the probe.", "2. Read @~/.probe first."), "import"),
        ] {
            let id = suggestions::create(&w.pool, &w.ws, &w.roots, &patch("probe-deploy", &draft, SuggestionOrigin::Live, vec![evidence(SourceKind::Operator, Some(false))]))
                .await
                .unwrap();
            let d = decide_skill(&w.ws, &w.pool, &w.cfg, &w.roots, id, Some(&reviewers(&w, &r))).await.unwrap();
            assert!(matches!(&d, Decision::Waits(WaitReason::Check, why) if why.contains(code)), "{code}: {d:?}");
            clear(&w.pool, id).await;
        }
        assert_eq!(r.calls(), 0);
        assert_eq!(std::fs::read_to_string(skill_path(&w)).unwrap(), SKILL);
    })
    .await
}

/// Review C10-8: a commit that fails leaves the suggestions this accept
/// marked superseded pending again, and nothing staged.
#[tokio::test]
async fn a_failed_commit_leaves_no_superseded_sibling_and_nothing_staged() {
    limited(async {
        let w = ws().await;
        let id = file_patch(&w, SuggestionOrigin::Live, vec![evidence(SourceKind::Operator, Some(false))]).await;
        // A second pending suggestion of the same skill (the store files one
        // at a time; an older one can remain from before), copied by SQL.
        sqlx::query("CREATE TABLE sib_copy AS SELECT * FROM suggestions WHERE id = ?1").bind(id).execute(&w.pool).await.unwrap();
        let sib: i64 = sqlx::query_scalar("SELECT MAX(id) + 1 FROM suggestions").fetch_one(&w.pool).await.unwrap();
        sqlx::query("UPDATE sib_copy SET id = ?1, wait_reason = 'setting'").bind(sib).execute(&w.pool).await.unwrap();
        sqlx::query("INSERT INTO suggestions SELECT * FROM sib_copy").execute(&w.pool).await.unwrap();
        // The commit fails after `git add`: a pre-existing lock on HEAD's ref.
        let private = crate::skills::private_dir(&w.ws);
        let head_ref = String::from_utf8(std::process::Command::new("git").arg("-C").arg(&private).args(["symbolic-ref", "HEAD"]).output().unwrap().stdout).unwrap();
        let lock = private.join(".git").join(format!("{}.lock", head_ref.trim()));
        std::fs::write(&lock, "").unwrap();
        let r = Fixed::accepting();
        let d = decide_skill(&w.ws, &w.pool, &w.cfg, &w.roots, id, Some(&reviewers(&w, &r))).await.unwrap();
        assert!(matches!(&d, Decision::Waits(WaitReason::Check, why) if why.contains("not committed")), "{d:?}");
        let s = suggestions::get(&w.pool, sib).await.unwrap().unwrap();
        assert_eq!((s.status, s.superseded_by), (SuggestionStatus::Pending, None), "the sibling is pending again");
        let staged = std::process::Command::new("git").arg("-C").arg(&private).args(["diff", "--cached", "--name-only"]).output().unwrap();
        assert_eq!(String::from_utf8_lossy(&staged.stdout).trim(), "", "nothing left staged");
        std::fs::remove_file(&lock).unwrap();
    })
    .await
}

/// Review C10-10 M1: a revert older than 30 days holds the same text (it
/// waits) and not a different one (it is decided).
#[tokio::test]
async fn an_old_revert_holds_only_its_own_text() {
    limited(async {
        let w = ws().await;
        let old = (chrono::Utc::now() - chrono::Duration::days(REVERT_HOLD_DAYS + 5)).to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
        sqlx::query(
            "INSERT INTO auto_edits (target_kind, name, suggestion_id, path, previous_text, new_text, reviewer, review_json, local_day, applied_at, reverted_at, revert_reason)
             VALUES ('skill', 'probe-deploy', 99, 'p', ?1, ?2, 'codex', '{}', 'd', ?3, ?3, 'operator')",
        )
        .bind(SKILL)
        .bind(good_patch())
        .bind(&old)
        .execute(&w.pool)
        .await
        .unwrap();
        assert!(held_by_revert(&w.pool, TargetKind::Skill, "probe-deploy", &good_patch()).await.unwrap(), "the same text waits");
        assert!(!held_by_revert(&w.pool, TargetKind::Skill, "probe-deploy", &SKILL.replace("1. Build.", "1. Build twice.")).await.unwrap(), "another text is decided");
    })
    .await
}

/// Review C10-10 M2: a use of the skill recorded before the change applied
/// does not link a failure to it.
#[tokio::test]
async fn a_use_before_the_change_does_not_link_a_failure() {
    limited(async {
        let w = ws().await;
        let tasks = tasks_with_builder(&w, 7, 2, "task-b", "sess-b").await;
        // The use first, then the change.
        record_use(&w, "probe-deploy", "task-b", "sess-b").await;
        tokio::time::sleep(Duration::from_millis(20)).await;
        let id = file_patch(&w, SuggestionOrigin::Live, vec![evidence(SourceKind::Operator, Some(false))]).await;
        let r = Fixed::accepting();
        assert!(matches!(decide_skill(&w.ws, &w.pool, &w.cfg, &w.roots, id, Some(&reviewers(&w, &r))).await.unwrap(), Decision::Applied(_)));
        let lines = revert_on_failure(&w.ws, &tasks, FailedItem { repo: "acme/other", run_id: 7, item_seq: 2 }).await.unwrap();
        assert!(lines.is_empty(), "{lines:?}");
    })
    .await
}
