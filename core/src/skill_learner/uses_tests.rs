use super::*;
use crate::proc_tree::NucleusSession;
use std::time::Duration;

/// Every test here has a time limit.
async fn limited<F: std::future::Future<Output = ()>>(f: F) {
    tokio::time::timeout(Duration::from_secs(60), f).await.expect("test timed out");
}

fn skill(root: &Path, name: &str, extra: &str) {
    let dir = root.join(name);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join(SKILL_FILE), format!("---\nname: {name}\ndescription: d\n{extra}---\nbody\n")).unwrap();
}

struct Ws {
    _tmp: tempfile::TempDir,
    ws: PathBuf,
    roots: LibraryRoots,
}

fn ws() -> Ws {
    let tmp = tempfile::tempdir().unwrap();
    let ws = tmp.path().join("ws");
    std::fs::create_dir_all(ws.join("memory")).unwrap();
    let roots = LibraryRoots::new(&ws, Some(&tmp.path().join("home")));
    Ws { _tmp: tmp, ws, roots }
}

fn nucleus(agent: Option<&str>, worker: Option<&str>, session: Option<&str>) -> Origin {
    Origin::Nucleus(NucleusSession {
        pid: 7,
        kind: "worker".into(),
        agent: agent.map(str::to_string),
        scope: None,
        worker: worker.map(str::to_string),
        session_id: session.map(str::to_string),
        automation: None,
        node: None,
    })
}

fn skill_call(name: &str, session: Option<&str>) -> HookFields {
    HookFields { is_skill: true, skill: Some(name.into()), session_id: session.map(str::to_string) }
}

#[test]
fn labels_and_ids_are_bounded_in_length_and_characters() {
    assert_eq!(clean_label(Some("engineer-acme")), "engineer-acme");
    assert_eq!(clean_label(Some("reminder:12")), "reminder:12");
    assert_eq!(clean_label(None), UNKNOWN_LABEL);
    assert_eq!(clean_label(Some("")), UNKNOWN_LABEL);
    assert_eq!(clean_label(Some("<b>x</b>")), UNKNOWN_LABEL);
    assert_eq!(clean_label(Some("a b")), UNKNOWN_LABEL);
    assert_eq!(clean_label(Some(&"a".repeat(MAX_LABEL))), "a".repeat(MAX_LABEL));
    assert_eq!(clean_label(Some(&"a".repeat(MAX_LABEL + 1))), UNKNOWN_LABEL);
    assert_eq!(clean_id(Some("0b9c1d2e-aaaa-4bbb-8ccc-123456789abc")).as_deref(), Some("0b9c1d2e-aaaa-4bbb-8ccc-123456789abc"));
    assert_eq!(clean_id(Some("abc;rm")), None);
    assert_eq!(clean_id(Some(&"f".repeat(MAX_ID + 1))), None);
    assert_eq!(clean_id(None), None);
}

#[test]
fn a_name_is_a_skill_only_when_one_of_the_two_trees_holds_it() {
    let w = ws();
    skill(&w.roots.personal, "private-probe", "");
    skill(&w.roots.repo, "committed-probe", "");
    skill(&w.roots.personal, "in-both", "");
    skill(&w.roots.repo, "in-both", "");
    skill(w.roots.global.as_ref().unwrap(), "machine-probe", "");
    assert_eq!(resolve_skill(&w.roots, "private-probe"), Some(("private-probe".into(), SkillTier::Personal)));
    assert_eq!(resolve_skill(&w.roots, "committed-probe"), Some(("committed-probe".into(), SkillTier::Repo)));
    assert_eq!(resolve_skill(&w.roots, "in-both"), Some(("in-both".into(), SkillTier::Repo)), "repo loads over personal");
    for other in ["machine-probe", "plugin:private-probe", "../private-probe", "missing", "", ".archive"] {
        assert_eq!(resolve_skill(&w.roots, other), None, "{other}");
    }
}

#[test]
fn the_hook_payload_gives_the_name_and_the_session() {
    let f = parse_hook(r#"{"session_id":"s-1","tool_name":"Skill","tool_input":{"skill":"x"}}"#);
    assert_eq!(f, HookFields { is_skill: true, skill: Some("x".into()), session_id: Some("s-1".into()) });
    let f = parse_hook(r#"{"tool_name":"Skill","tool_input":{},"tool_response":{"commandName":"y"}}"#);
    assert_eq!(f.skill.as_deref(), Some("y"));
    assert!(!parse_hook(r#"{"tool_name":"Bash","tool_input":{"command":"ls"}}"#).is_skill);
    assert_eq!(parse_hook("not json"), HookFields { is_skill: true, skill: None, session_id: None });
}

#[test]
fn who_comes_from_the_process_tree_with_and_without_each_variable() {
    let full = who(&nucleus(Some("engineer-acme"), Some("task-1"), Some("tree-sess")), Some("payload-sess"));
    assert_eq!(full, Who { agent_label: "engineer-acme".into(), task_id: Some("task-1".into()), session_id: Some("payload-sess".into()) });
    let no_payload = who(&nucleus(Some("engineer-acme"), Some("task-1"), Some("tree-sess")), None);
    assert_eq!(no_payload.session_id.as_deref(), Some("tree-sess"));
    let no_agent = who(&nucleus(None, Some("task-1"), None), None);
    assert_eq!(no_agent, Who { agent_label: UNKNOWN_LABEL.into(), task_id: Some("task-1".into()), session_id: None });
    let no_task = who(&nucleus(Some("reminders"), None, None), Some("s"));
    assert_eq!(no_task, Who { agent_label: "reminders".into(), task_id: None, session_id: Some("s".into()) });
    let bad = who(&nucleus(Some("x y"), Some("t;1"), None), Some("s s"));
    assert_eq!(bad, Who { agent_label: UNKNOWN_LABEL.into(), task_id: None, session_id: None });
    assert_eq!(who(&Origin::Terminal, None).agent_label, OPERATOR_LABEL);
    let op = who(&Origin::OperatorSession { session_id: Some("op-sess".into()) }, None);
    assert_eq!(op, Who { agent_label: OPERATOR_LABEL.into(), task_id: None, session_id: Some("op-sess".into()) });
    assert_eq!(who(&Origin::Detached, Some("s")).agent_label, UNKNOWN_LABEL);
    assert_eq!(who(&Origin::Unknown("ps failed".into()), None).agent_label, UNKNOWN_LABEL);
}

#[tokio::test]
async fn a_use_is_one_row_and_an_unknown_name_is_only_counted() {
    limited(async {
        let w = ws();
        skill(&w.roots.personal, "private-probe", "");
        let pool = crate::skill_learner::open(&w.ws).await.unwrap();
        let who_ = who(&nucleus(Some("engineer-acme"), Some("task-1"), None), Some("sess-1"));
        let r = record(&pool, &w.roots, &skill_call("private-probe", Some("sess-1")), &who_).await.unwrap();
        assert_eq!(r, Recorded::Use { skill: "private-probe".into(), tree: SkillTier::Personal });
        let rows: Vec<(String, String, String, Option<String>, Option<String>, String)> =
            sqlx::query_as("SELECT skill, tree, agent_label, task_id, session_id, source FROM skill_uses").fetch_all(&pool).await.unwrap();
        assert_eq!(
            rows,
            vec![("private-probe".into(), "personal".into(), "engineer-acme".into(), Some("task-1".into()), Some("sess-1".into()), "hook".into())]
        );

        let anon = who(&Origin::Detached, None);
        for name in ["secret-looking-name", "plugin:thing"] {
            assert_eq!(record(&pool, &w.roots, &skill_call(name, None), &anon).await.unwrap(), Recorded::UnknownSkill);
        }
        let none = HookFields { is_skill: true, skill: None, session_id: None };
        assert_eq!(record(&pool, &w.roots, &none, &anon).await.unwrap(), Recorded::UnknownSkill);
        let counts: Vec<(String, i64)> = sqlx::query_as("SELECT local_day, uses FROM skill_use_unknown").fetch_all(&pool).await.unwrap();
        assert_eq!(counts, vec![(crate::skill_learner::auto_edit::local_day(), 3)]);
        let n: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM skill_uses").fetch_one(&pool).await.unwrap();
        assert_eq!(n, 1, "an unknown name adds no row");
        // The unknown names are stored nowhere.
        let dump: Vec<(String,)> = sqlx::query_as("SELECT group_concat(skill || agent_label) FROM skill_uses").fetch_all(&pool).await.unwrap();
        assert!(!format!("{dump:?}").contains("secret-looking-name"));

        let bash = HookFields { is_skill: false, skill: Some("private-probe".into()), session_id: None };
        assert_eq!(record(&pool, &w.roots, &bash, &anon).await.unwrap(), Recorded::NotASkillCall);
        let n: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM skill_uses").fetch_one(&pool).await.unwrap();
        assert_eq!(n, 1);
    })
    .await
}

#[tokio::test]
async fn the_migration_imports_the_old_stamps_once_and_marks_them() {
    limited(async {
        let w = ws();
        skill(&w.roots.personal, "stamped-private", "last_used: 2026-03-04\n");
        skill(&w.roots.repo, "stamped-committed", "last_used: \"2026-05-06T10:00:00-03:00\"\n");
        skill(&w.roots.personal, "unstamped", "");
        skill(&w.roots.personal, "bad-stamp", "last_used: soon\n");
        skill(&w.roots.personal, "future-stamp", "last_used: 2999-01-01\n");
        skill(w.roots.global.as_ref().unwrap(), "machine-stamped", "last_used: 2026-03-04\n");
        let pool = crate::skill_learner::open(&w.ws).await.unwrap();
        let rows: Vec<(String, String, String, Option<String>, Option<String>, String, String)> = sqlx::query_as(
            "SELECT skill, tree, agent_label, task_id, session_id, source, used_at FROM skill_uses ORDER BY skill",
        )
        .fetch_all(&pool)
        .await
        .unwrap();
        assert_eq!(
            rows,
            vec![
                ("stamped-committed".into(), "repo".into(), UNKNOWN_LABEL.into(), None, None, "import".into(), "2026-05-06T13:00:00.000Z".into()),
                ("stamped-private".into(), "personal".into(), UNKNOWN_LABEL.into(), None, None, "import".into(), "2026-03-04T00:00:00.000Z".into()),
            ]
        );
        let since: String = sqlx::query_scalar("SELECT value FROM store_meta WHERE key = ?1").bind(SINCE_KEY).fetch_one(&pool).await.unwrap();
        assert!(parse_time(&since).is_some(), "{since}");

        // A second run of the step (a crash before the version row, or a
        // second process) changes nothing.
        migrate_v12(&pool).await.unwrap();
        let n: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM skill_uses").fetch_one(&pool).await.unwrap();
        assert_eq!(n, 2);
        let again: String = sqlx::query_scalar("SELECT value FROM store_meta WHERE key = ?1").bind(SINCE_KEY).fetch_one(&pool).await.unwrap();
        assert_eq!(again, since);
    })
    .await
}

#[tokio::test]
async fn a_store_outside_a_workspace_imports_nothing() {
    limited(async {
        let tmp = tempfile::tempdir().unwrap();
        let ws = tmp.path().join("ws");
        skill(&crate::skills::personal_skills_root(&ws), "stamped", "last_used: 2026-03-04\n");
        let pool = crate::db::open(&ws.join("elsewhere.db")).await.unwrap();
        crate::migrate::migrate_steps(&pool, crate::skill_learner::MIGRATIONS).await.unwrap();
        let n: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM skill_uses").fetch_one(&pool).await.unwrap();
        assert_eq!(n, 0);
    })
    .await
}

#[tokio::test]
async fn readers_group_by_profile_and_keep_imports_out_of_the_profiles() {
    limited(async {
        let w = ws();
        skill(&w.roots.personal, "private-probe", "last_used: 2026-01-01\n");
        skill(&w.roots.repo, "committed-probe", "");
        let pool = crate::skill_learner::open(&w.ws).await.unwrap();
        let eng = who(&nucleus(Some("engineer-acme"), Some("task-1"), None), None);
        let rem = who(&nucleus(Some("reminders"), None, None), None);
        for (name, w_) in [("private-probe", &eng), ("private-probe", &eng), ("private-probe", &rem), ("committed-probe", &rem)] {
            record(&pool, &w.roots, &skill_call(name, None), w_).await.unwrap();
        }
        let recs = records(&pool).await.unwrap();
        let p = &recs[&(SkillTier::Personal, "private-probe".to_string())];
        assert_eq!(p.used_by.iter().map(|u| (u.label.as_str(), u.uses)).collect::<Vec<_>>(), vec![("engineer-acme", 2), ("reminders", 1)]);
        assert!(p.last_used.as_deref().unwrap() > "2026-01-02", "the newest use, not the imported stamp");

        let mut lib = crate::skills::read_library(&w.roots);
        attach(&mut lib, &recs);
        let s = lib.personal.iter().find(|s| s.dir_name == "private-probe").unwrap();
        assert_eq!(s.used_by.len(), 2);
        assert!(s.last_used.is_some());

        let (lines, unknown) = uses(&pool, Some("engineer-acme"), "2000-01-01T00:00:00.000Z").await.unwrap();
        assert_eq!(lines.len(), 1);
        assert_eq!((lines[0].skill.as_str(), lines[0].uses, lines[0].tasks), ("private-probe", 2, 1));
        assert_eq!(unknown, 0);
        let (all, _) = uses(&pool, None, "2000-01-01T00:00:00.000Z").await.unwrap();
        assert_eq!(all.len(), 3, "imports are not listed as uses: {all:?}");
        let (later, _) = uses(&pool, None, "2999-01-01T00:00:00.000Z").await.unwrap();
        assert!(later.is_empty());
    })
    .await
}

#[tokio::test]
async fn only_the_imported_stamp_gives_a_last_use_without_a_profile() {
    limited(async {
        let w = ws();
        skill(&w.roots.personal, "stamped-only", "last_used: 2026-02-02\n");
        let pool = crate::skill_learner::open(&w.ws).await.unwrap();
        let recs = records(&pool).await.unwrap();
        let r = &recs[&(SkillTier::Personal, "stamped-only".to_string())];
        assert_eq!(r.last_used.as_deref(), Some("2026-02-02T00:00:00.000Z"));
        assert!(r.used_by.is_empty());
        let a = activity(&pool, SkillTier::Personal).await.unwrap();
        assert!(a.since.is_some());
        assert_eq!(a.evidence("stamped-only"), a.since, "the start of the record is later than the stamp");
        assert_eq!(a.evidence("no-row"), a.since);
        assert!(Activity::default().evidence("x").is_none());
    })
    .await
}
