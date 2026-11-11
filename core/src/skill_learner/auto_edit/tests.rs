use super::*;
use crate::skill_learner::content_hash;
use crate::skill_learner::knowledge::{KnowledgeOrigin, KnowledgeSource, NewKnowledgeEvidence, NewKnowledgeSuggestion};
use crate::skill_learner::suggestions::{EvidenceSource, NewEvidence, NewSuggestion, SuggestionOrigin};
use std::sync::atomic::{AtomicUsize, Ordering};

struct Fixed {
    name: &'static str,
    result: ReviewerResult,
    calls: AtomicUsize,
}

impl Fixed {
    fn new(name: &'static str, result: ReviewerResult) -> Self {
        Fixed { name, result, calls: AtomicUsize::new(0) }
    }
    fn calls(&self) -> usize {
        self.calls.load(Ordering::SeqCst)
    }
}

#[async_trait::async_trait]
impl Reviewer for Fixed {
    fn name(&self) -> &'static str {
        self.name
    }
    async fn review(&self, _system: &str, _prompt: &str) -> ReviewerResult {
        self.calls.fetch_add(1, Ordering::SeqCst);
        self.result.clone()
    }
}

fn accept_json() -> String {
    r#"{"verdict":"accept","checks":{"keeps_existing_content":true,"evidence_exists":true,"not_from_one_example":true,"no_outside_instructions":true},"reasons":["ok"]}"#.into()
}

fn verdict_json(v: &str) -> String {
    accept_json().replace("\"accept\"", &format!("\"{v}\""))
}

struct Ws {
    _tmp: tempfile::TempDir,
    ws: PathBuf,
    pool: SqlitePool,
    roots: LibraryRoots,
    profile: Profile,
    cfg: AgentsConfig,
}

const KNOWLEDGE: &str = "# Build\nRun `make`.\n\n# Conventions\nShort lines.\n";

const SKILL: &str = "---\nname: demo\ndescription: \"Deploy the demo\"\nflavor: recipe\ncreated_by: agent\n---\n\n# When to invoke\nWhen deploying.\n\n# Steps\n1. Build.\n\n# Failure modes\n- The push fails: retry once.\n";

async fn ws() -> Ws {
    let tmp = tempfile::tempdir().unwrap();
    let ws = tmp.path().join("ws");
    std::fs::create_dir_all(ws.join("memory")).unwrap();
    std::fs::create_dir_all(ws.join("tools")).unwrap();
    // A stand-in for check-secrets: refuses a marker, like a real hit.
    std::fs::write(ws.join("tools/check-secrets.sh"), "hay=\"$(cat)\"\ncase \"$hay\" in *SECRET-XYZ*) echo '    - value:x' >&2; exit 2 ;; esac\nexit 0\n").unwrap();
    let private = crate::skills::private_dir(&ws);
    private_git::init_for_test(&private);
    let profile = crate::agents::worklog::tests_support::engineer("widget");
    std::fs::create_dir_all(profile.dir(&ws)).unwrap();
    std::fs::write(profile.knowledge_path(&ws), KNOWLEDGE).unwrap();
    let skill_dir = crate::skills::personal_skills_root(&ws).join("demo");
    std::fs::create_dir_all(&skill_dir).unwrap();
    std::fs::write(skill_dir.join("SKILL.md"), SKILL).unwrap();
    private_git::commit_paths(&private, &["agents", ".claude"], "fixture").unwrap();
    let pool = crate::skill_learner::open(&ws).await.unwrap();
    let roots = LibraryRoots::new(&ws, Some(&tmp.path().join("home")));
    Ws { _tmp: tmp, ws, pool, roots, profile, cfg: AgentsConfig::default() }
}

async fn auto_on(w: &Ws, kind: TargetKind, name: &str) {
    for _ in 0..w.cfg.auto_after_accepts {
        auto::record_decision(&w.pool, kind, name, true, false).await.unwrap();
    }
    auto::set_mode(&w.pool, kind, name, true, w.cfg.auto_after_accepts).await.unwrap();
}

async fn file_knowledge(w: &Ws, draft: &str) -> i64 {
    knowledge::create(
        &w.pool,
        &w.ws,
        w.cfg.knowledge_max_chars,
        &w.profile,
        &NewKnowledgeSuggestion {
            profile: "widget".into(),
            kind: KnowledgeKind::Change,
            draft: draft.into(),
            rationale: "items 3 and 5".into(),
            origin: KnowledgeOrigin::Worklog,
            expected_base: None,
            evidence: vec![NewKnowledgeEvidence { source: KnowledgeSource::Worklog, reference: Some("item-3-merged".into()), note: "n".into(), quotes: vec![] }],
        },
    )
    .await
    .unwrap()
}

const CHANGED: &str = "# Build\nRun `make`.\n\n# Conventions\nShort lines.\nPrefer the helpers in `src/util.rs`.\n";

async fn attempt(w: &Ws, id: i64, primary: &Fixed, fallback: &Fixed) -> AutoOutcome {
    try_knowledge(&w.ws, &w.pool, &w.cfg, &w.profile, id, &Reviewers { primary, fallback }).await.unwrap()
}

fn codex(r: ReviewerResult) -> Fixed {
    Fixed::new("codex", r)
}
fn claude(r: ReviewerResult) -> Fixed {
    Fixed::new("claude", r)
}

#[tokio::test]
async fn every_condition_failing_alone_leaves_the_suggestion_pending() {
    let w = ws().await;
    let ok = || codex(ReviewerResult::Reply(accept_json()));
    let none = || claude(ReviewerResult::Failed("unused".into()));
    // Mode off.
    let id = file_knowledge(&w, CHANGED).await;
    assert!(matches!(attempt(&w, id, &ok(), &none()).await, AutoOutcome::Pending(why) if why.contains("off")));
    auto_on(&w, TargetKind::Knowledge, "widget").await;
    // reject, ask operator, not JSON, accept with a failed check.
    for reply in [verdict_json("reject"), verdict_json("ask_operator"), "looks fine to me".to_string(), accept_json().replacen("true", "false", 1)] {
        let r = codex(ReviewerResult::Reply(reply.clone()));
        assert!(matches!(attempt(&w, id, &r, &none()).await, AutoOutcome::Pending(_)), "{reply}");
    }
    // A failed review (not a limit) does not fall back and is not accept.
    let f = claude(ReviewerResult::Reply(accept_json()));
    assert!(matches!(attempt(&w, id, &codex(ReviewerResult::Failed("crash".into())), &f).await, AutoOutcome::Pending(_)));
    assert_eq!(f.calls(), 0);
    knowledge::reject(&w.pool, id, None).await.unwrap();
    auto_on(&w, TargetKind::Knowledge, "widget").await;
    // check-secrets.
    let id = file_knowledge(&w, &CHANGED.replace("helpers", "SECRET-XYZ helpers")).await;
    let r = ok();
    assert!(matches!(attempt(&w, id, &r, &none()).await, AutoOutcome::Pending(why) if why.contains("check-secrets")));
    assert_eq!(r.calls(), 0, "the code checks run before the reviewer");
    knowledge::reject(&w.pool, id, None).await.unwrap();
    auto_on(&w, TargetKind::Knowledge, "widget").await;
    // A removed section.
    let id = file_knowledge(&w, "# Build\nRun `make`.\n").await;
    assert!(matches!(attempt(&w, id, &ok(), &none()).await, AutoOutcome::Pending(why) if why.contains("removes sections")));
    knowledge::reject(&w.pool, id, None).await.unwrap();
    auto_on(&w, TargetKind::Knowledge, "widget").await;
    // The diff size.
    let big = format!("{KNOWLEDGE}{}\n", "word ".repeat(500));
    let id = file_knowledge(&w, &big).await;
    assert!(matches!(attempt(&w, id, &ok(), &none()).await, AutoOutcome::Pending(why) if why.contains("auto_max_diff_chars")));
    assert_eq!(knowledge::get(&w.pool, id).await.unwrap().unwrap().status, SuggestionStatus::Pending);
}

#[tokio::test]
async fn an_applied_edit_is_a_commit_in_the_digest_and_a_revert_turns_the_mode_off() {
    let w = ws().await;
    auto_on(&w, TargetKind::Knowledge, "widget").await;
    let id = file_knowledge(&w, CHANGED).await;
    // Codex at its usage limit: the Claude fallback reviews.
    let c = codex(ReviewerResult::Unreachable("usage limit".into()));
    let f = claude(ReviewerResult::Reply(accept_json()));
    let AutoOutcome::Applied(edit) = attempt(&w, id, &c, &f).await else { panic!("not applied") };
    assert_eq!((c.calls(), f.calls()), (1, 1));
    let private = crate::skills::private_dir(&w.ws);
    assert_eq!(private_git::head_text(&private, "agents/widget/knowledge.md").unwrap().as_deref(), Some(CHANGED));
    let s = knowledge::get(&w.pool, id).await.unwrap().unwrap();
    assert_eq!(s.decided_by.as_deref(), Some("auto"));
    let (text, ids) = digest(&w.pool, true).await.unwrap().unwrap();
    assert!(text.contains(&format!("nucleus skills revert {edit}")), "{text}");
    assert_eq!(ids, vec![edit]);
    assert!(digest(&w.pool, false).await.unwrap().is_none(), "sent once");
    // An automatic edit is not an operator decision.
    assert_eq!(auto::target(&w.pool, TargetKind::Knowledge, "widget", 5).await.unwrap().streak, 5);
    revert(&w.ws, &w.pool, edit).await.unwrap();
    assert_eq!(profiles::read_knowledge(&w.ws, "widget").unwrap(), KNOWLEDGE);
    assert_eq!(private_git::head_text(&private, "agents/widget/knowledge.md").unwrap().as_deref(), Some(KNOWLEDGE));
    let t = auto::target(&w.pool, TargetKind::Knowledge, "widget", 5).await.unwrap();
    assert!(!t.on && t.streak == 0);
    assert!(revert(&w.ws, &w.pool, edit).await.is_err(), "once");
}

#[tokio::test]
async fn the_daily_limit_stops_the_fourth_edit() {
    let w = ws().await;
    auto_on(&w, TargetKind::Knowledge, "widget").await;
    let mut text = KNOWLEDGE.to_string();
    for i in 0..3 {
        text.push_str(&format!("Rule {i}.\n"));
        let id = file_knowledge(&w, &text).await;
        let r = codex(ReviewerResult::Reply(accept_json()));
        assert!(matches!(attempt(&w, id, &r, &claude(ReviewerResult::Failed("x".into()))).await, AutoOutcome::Applied(_)), "edit {i}");
    }
    text.push_str("Rule 3.\n");
    let id = file_knowledge(&w, &text).await;
    let r = codex(ReviewerResult::Reply(accept_json()));
    assert!(matches!(attempt(&w, id, &r, &claude(ReviewerResult::Failed("x".into()))).await, AutoOutcome::Pending(why) if why.contains("daily limit")));
    assert_eq!(r.calls(), 0);
}

#[tokio::test]
async fn a_skill_patch_needs_the_contract_check_and_a_new_skill_waits() {
    let w = ws().await;
    auto_on(&w, TargetKind::Skill, "demo").await;
    let base = content_hash(SKILL.as_bytes());
    let file = |draft: &str| NewSuggestion {
        kind: SuggestionKind::Patch,
        name: "demo".into(),
        draft: draft.into(),
        rationale: "r".into(),
        origin: SuggestionOrigin::Live,
        expected_base: Some(base.clone()),
        overrides_rejected: None,
        why_new: None,
        evidence: vec![NewEvidence { session_id: Some("s".into()), source: EvidenceSource::Transcript, agent: None, note: "n".into(), quotes: vec![] }],
        retires: vec![],
    };
    let ok = codex(ReviewerResult::Reply(accept_json()));
    let none = claude(ReviewerResult::Failed("x".into()));
    let reviewers = Reviewers { primary: &ok, fallback: &none };
    let good = SKILL.replace("1. Build.", "1. Build.\n2. Verify.");
    let id = suggestions::create(&w.pool, &w.ws, &w.roots, &file(&good)).await.unwrap();
    let AutoOutcome::Applied(edit) = try_skill(&w.ws, &w.pool, &w.cfg, &w.roots, id, &reviewers).await.unwrap() else { panic!() };
    let path = crate::skills::personal_skills_root(&w.ws).join("demo/SKILL.md");
    assert!(std::fs::read_to_string(&path).unwrap().contains("2. Verify."));
    revert(&w.ws, &w.pool, edit).await.unwrap();
    assert_eq!(std::fs::read_to_string(&path).unwrap(), SKILL);
    // Automatic mode is off after the revert.
    let id = suggestions::create(&w.pool, &w.ws, &w.roots, &file(&good)).await.unwrap();
    assert!(matches!(try_skill(&w.ws, &w.pool, &w.cfg, &w.roots, id, &reviewers).await.unwrap(), AutoOutcome::Pending(why) if why.contains("off")));
}

#[test]
fn diff_size_and_removed_sections_are_counted_by_code() {
    assert_eq!(diff_chars("a\nbb\n", "a\nbb\n"), 0);
    assert_eq!(diff_chars("a\nbb\n", "a\ncc\n"), 4);
    assert_eq!(removed_sections("# A\nx\n# B\ny\n", "# A\nx\n"), vec!["# B".to_string()]);
    assert!(removed_sections("# A\n```\n# not a heading\n```\n", "# A\n").is_empty());
    assert!(parse_answer("no json").is_none());
    assert_eq!(parse_answer(&accept_json()).unwrap().verdict, Verdict::Accept);
    assert_eq!(parse_answer(&accept_json().replacen("true", "false", 1)).unwrap().verdict, Verdict::AskOperator);
}
