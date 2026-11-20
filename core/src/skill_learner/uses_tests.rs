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
        node: None, forwarded: None })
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
        // Two uses by the same task on one day are one row: one session-day.
        assert_eq!(
            p.used_by.iter().map(|u| (u.label.as_str(), u.sessions, u.days)).collect::<Vec<_>>(),
            vec![("engineer-acme", 1, 1), ("reminders", 0, 1)]
        );
        assert!(p.last_used.as_deref().unwrap() > "2026-01-02", "the newest use, not the imported stamp");

        let mut lib = crate::skills::read_library(&w.roots);
        attach(&mut lib, &recs);
        let s = lib.personal.iter().find(|s| s.dir_name == "private-probe").unwrap();
        assert_eq!(s.used_by.len(), 2);
        assert!(s.last_used.is_some());

        let (lines, unknown) = uses(&pool, Some("engineer-acme"), "2000-01-01T00:00:00.000Z").await.unwrap();
        assert_eq!(lines.len(), 1);
        assert_eq!((lines[0].skill.as_str(), lines[0].sessions, lines[0].days, lines[0].tasks), ("private-probe", 1, 1, 1));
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

// ─── C8 review fix round ────────────────────────────────────────────────────

/// C8-2: a session that runs the recorder again and again adds one row per
/// skill, label, session (or task) and day; another session or another day
/// adds its own.
#[tokio::test]
async fn one_row_per_skill_label_session_and_day() {
    limited(async {
        let w = ws();
        skill(&w.roots.personal, "private-probe", "");
        let pool = crate::skill_learner::open(&w.ws).await.unwrap();
        let me = who(&nucleus(Some("engineer-acme"), None, None), Some("sess-a"));
        for _ in 0..20 {
            record(&pool, &w.roots, &skill_call("private-probe", Some("sess-a")), &me).await.unwrap();
        }
        let n: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM skill_uses").fetch_one(&pool).await.unwrap();
        assert_eq!(n, 1, "20 calls of one session on one day");
        let other = who(&nucleus(Some("engineer-acme"), None, None), Some("sess-b"));
        record(&pool, &w.roots, &skill_call("private-probe", Some("sess-b")), &other).await.unwrap();
        let task_only = who(&nucleus(Some("engineer-acme"), Some("task-9"), None), None);
        record(&pool, &w.roots, &skill_call("private-probe", None), &task_only).await.unwrap();
        record(&pool, &w.roots, &skill_call("private-probe", None), &task_only).await.unwrap();
        let n: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM skill_uses").fetch_one(&pool).await.unwrap();
        assert_eq!(n, 3);
        // An earlier day of the same session is its own row.
        sqlx::query("UPDATE skill_uses SET used_at = '2026-01-01T10:00:00.000Z' WHERE session_id = 'sess-a'")
            .execute(&pool)
            .await
            .unwrap();
        record(&pool, &w.roots, &skill_call("private-probe", Some("sess-a")), &me).await.unwrap();
        let n: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM skill_uses").fetch_one(&pool).await.unwrap();
        assert_eq!(n, 4);
    })
    .await
}

/// C8-2: migration 13 keeps the first row of each key of a store written by
/// migration 12 and adds the index.
#[tokio::test]
async fn migration_13_removes_repeated_rows_and_adds_the_index() {
    limited(async {
        let w = ws();
        let path = w.ws.join(crate::skill_learner::DB_PATH);
        let pool = crate::db::open(&path).await.unwrap();
        let upto12: Vec<_> = crate::skill_learner::MIGRATIONS.iter().filter(|m| m.version <= 12).collect();
        assert_eq!(upto12.last().unwrap().version, 12);
        crate::migrate::migrate_steps(&pool, &crate::skill_learner::MIGRATIONS[..upto12.len()]).await.unwrap();
        for at in ["2026-02-01T08:00:00.000Z", "2026-02-01T09:00:00.000Z", "2026-02-02T08:00:00.000Z"] {
            sqlx::query(
                "INSERT INTO skill_uses (skill, tree, agent_label, task_id, session_id, source, used_at)
                 VALUES ('p', 'personal', 'x', NULL, 's', 'hook', ?1)",
            )
            .bind(at)
            .execute(&pool)
            .await
            .unwrap();
        }
        crate::migrate::migrate_steps(&pool, crate::skill_learner::MIGRATIONS).await.unwrap();
        let rows: Vec<(String,)> = sqlx::query_as("SELECT used_at FROM skill_uses ORDER BY id").fetch_all(&pool).await.unwrap();
        assert_eq!(rows, vec![("2026-02-01T08:00:00.000Z".to_string(),), ("2026-02-02T08:00:00.000Z".to_string(),)]);
        let dup = sqlx::query(
            "INSERT INTO skill_uses (skill, tree, agent_label, task_id, session_id, source, used_at)
             VALUES ('p', 'personal', 'x', NULL, 's', 'hook', '2026-02-02T23:00:00.000Z')",
        )
        .execute(&pool)
        .await;
        assert!(dup.is_err(), "the unique index refuses a second row of the day");
        migrate_v13(&pool).await.unwrap();
    })
    .await
}

/// C8-3: a name in another letter case is not the skill.
#[test]
fn a_name_must_match_the_folder_letter_case() {
    let w = ws();
    skill(&w.roots.personal, "probe", "");
    assert_eq!(resolve_skill(&w.roots, "probe"), Some(("probe".into(), SkillTier::Personal)));
    assert_eq!(resolve_skill(&w.roots, "PROBE"), None);
    assert_eq!(resolve_skill(&w.roots, "Probe"), None);
}

/// C8-8 (M1): a name that is not a valid folder name is refused even when a
/// SKILL.md exists at the path it names.
#[test]
fn a_name_that_leaves_the_tree_is_refused_even_when_its_file_exists() {
    let w = ws();
    std::fs::create_dir_all(&w.roots.personal).unwrap();
    let outside = w.roots.personal.parent().unwrap().join("outside");
    std::fs::create_dir_all(&outside).unwrap();
    std::fs::write(outside.join(SKILL_FILE), "---\nname: outside\n---\n").unwrap();
    assert!(w.roots.personal.join("../outside").join(SKILL_FILE).is_file());
    assert_eq!(resolve_skill(&w.roots, "../outside"), None);
}

/// C8-8 (M2): a store whose folder is not `memory` imports nothing, even
/// when the folder above it holds skill trees.
#[tokio::test]
async fn a_store_not_in_memory_imports_nothing_from_the_trees_above_it() {
    limited(async {
        let tmp = tempfile::tempdir().unwrap();
        let ws = tmp.path().join("ws");
        skill(&crate::skills::personal_skills_root(&ws), "stamped", "last_used: 2026-03-04\n");
        let pool = crate::db::open(&ws.join("other/skill_learner.db")).await.unwrap();
        crate::migrate::migrate_steps(&pool, crate::skill_learner::MIGRATIONS).await.unwrap();
        let n: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM skill_uses").fetch_one(&pool).await.unwrap();
        assert_eq!(n, 0);
    })
    .await
}

/// C8-1: the failure log's path and kinds are the same in Rust and in the
/// hook script.
#[test]
fn the_hook_script_and_the_reader_name_the_same_failure_log() {
    let script = include_str!("../../../tools/stamp-skill-last-used.py");
    assert!(script.contains(&format!("FAILURE_LOG = \"{FAILURE_LOG}\"")));
    assert!(script.contains(&format!("FAILURE_LOG_MAX = {} * 1024", FAILURE_LOG_MAX / 1024)));
    for k in FAILURE_KINDS {
        assert!(script.contains(&format!("\"{k}\"")), "{k}");
    }
    for (code, kind) in [(EXIT_SETTINGS, "settings"), (EXIT_STORE, "store"), (EXIT_WRITE, "write"), (EXIT_DEADLINE, "deadline"), (EXIT_PAYLOAD, "payload")] {
        assert!(script.contains(&format!("{code}: \"{kind}\"")), "{code} {kind}");
    }
}

#[test]
fn the_failure_log_is_read_with_its_rotated_copy() {
    let w = ws();
    let log = w.ws.join(FAILURE_LOG);
    std::fs::create_dir_all(log.parent().unwrap()).unwrap();
    assert!(read_failures(&w.ws).times.is_empty());
    std::fs::write(&log, "2026-11-10T10:00:00Z\tstore\ngarbage\n2026-11-12T10:00:00Z\ttimeout\n").unwrap();
    let f = read_failures(&w.ws);
    assert_eq!(f.times.len(), 3, "a line that does not parse still counts");
    assert!(f.complete_since.is_none());
    std::fs::write(format!("{}.1", log.display()), "2026-11-01T10:00:00Z\tfailed\n").unwrap();
    let f = read_failures(&w.ws);
    assert_eq!(f.times.len(), 4);
    assert_eq!(f.complete_since, parse_time("2026-11-01T10:00:00Z"));
    let at = parse_time("2026-11-11T00:00:00Z").unwrap();
    assert_eq!(f.since(at), 1, "the line that does not parse has the time of the line before it");
}

#[test]
fn the_archive_is_blocked_without_a_recent_hook_row_and_held_in_doubt() {
    let now = Utc::now();
    let mut a = Activity::default();
    assert_eq!(a.archive_blocked(now), Some(BLOCKED_NO_RECORD));
    a.since = Some(now - chrono::Duration::days(200));
    assert_eq!(a.archive_blocked(now), Some(BLOCKED_SILENT));
    a.last_hook = Some(now - chrono::Duration::days(8));
    assert_eq!(a.archive_blocked(now), Some(BLOCKED_SILENT));
    a.last_hook = Some(now - chrono::Duration::days(6));
    assert_eq!(a.archive_blocked(now), None);
    assert_eq!(a.archivable_since("x"), a.since);
    a.failures.times = vec![now - chrono::Duration::days(10); MAX_FAILURES_IN_IDLE + 1];
    assert_eq!(a.archivable_since("x"), None);
    a.failures.times.truncate(MAX_FAILURES_IN_IDLE);
    assert_eq!(a.archivable_since("x"), a.since);
    a.failures.complete_since = Some(now - chrono::Duration::days(100));
    assert_eq!(a.archivable_since("x"), None, "the log was rotated after the evidence");
}

#[tokio::test]
async fn health_shows_the_last_hook_use_and_failures_of_7_days() {
    limited(async {
        let w = ws();
        skill(&w.roots.personal, "private-probe", "");
        let pool = crate::skill_learner::open(&w.ws).await.unwrap();
        let now = Utc::now();
        assert_eq!(health(Some(&pool), &w.ws, now).await.unwrap(), RecordHealth::default());
        record(&pool, &w.roots, &skill_call("private-probe", Some("s")), &who(&Origin::Terminal, None)).await.unwrap();
        let log = w.ws.join(FAILURE_LOG);
        std::fs::create_dir_all(log.parent().unwrap()).unwrap();
        let old = (now - chrono::Duration::days(9)).format("%Y-%m-%dT%H:%M:%SZ");
        let new = (now - chrono::Duration::days(1)).format("%Y-%m-%dT%H:%M:%SZ");
        std::fs::write(&log, format!("{old}\tstore\n{new}\twrite\n{new}\ttimeout\n")).unwrap();
        let h = health(Some(&pool), &w.ws, now).await.unwrap();
        assert!(h.last_hook_use.is_some());
        assert_eq!(h.failures_7d, 2);
    })
    .await
}

/// C8-6: rows older than 400 days are removed; the latest of them per
/// skill and label stays as one summary row when no newer row exists.
#[tokio::test]
async fn retention_folds_old_rows_into_one_summary_per_skill_and_label() {
    limited(async {
        let w = ws();
        let pool = crate::skill_learner::open(&w.ws).await.unwrap();
        let now = parse_time("2026-11-19T12:00:00Z").unwrap();
        for (label, session, at) in [
            ("old-only", "s1", "2025-01-01T10:00:00.000Z"),
            ("old-only", "s2", "2025-02-01T10:00:00.000Z"),
            ("mixed", "s3", "2025-01-01T10:00:00.000Z"),
            ("mixed", "s4", "2026-11-01T10:00:00.000Z"),
        ] {
            sqlx::query(
                "INSERT INTO skill_uses (skill, tree, agent_label, task_id, session_id, source, used_at)
                 VALUES ('p', 'personal', ?1, NULL, ?2, 'hook', ?3)",
            )
            .bind(label)
            .bind(session)
            .bind(at)
            .execute(&pool)
            .await
            .unwrap();
        }
        assert_eq!(prune(&pool, now).await.unwrap(), 3);
        let rows: Vec<(String, String, String)> =
            sqlx::query_as("SELECT agent_label, source, used_at FROM skill_uses ORDER BY agent_label, used_at").fetch_all(&pool).await.unwrap();
        assert_eq!(
            rows,
            vec![
                ("mixed".into(), "hook".into(), "2026-11-01T10:00:00.000Z".into()),
                ("old-only".into(), "summary".into(), "2025-02-01T10:00:00.000Z".into()),
            ]
        );
        // Again a year later: still one summary, the latest.
        assert_eq!(prune(&pool, now).await.unwrap(), 0);
        let a = activity(&pool, SkillTier::Personal).await.unwrap();
        assert_eq!(a.last.get("p"), parse_time("2026-11-01T10:00:00Z").as_ref());
    })
    .await
}

/// C8-10: an old row without session or task (an imported stamp) leaves
/// its summary; before the fix the summary had the row's unique key and
/// was dropped with it.
#[tokio::test]
async fn retention_keeps_a_summary_of_an_old_imported_row() {
    limited(async {
        let w = ws();
        let pool = crate::skill_learner::open(&w.ws).await.unwrap();
        sqlx::query(
            "INSERT INTO skill_uses (skill, tree, agent_label, task_id, session_id, source, used_at)
             VALUES ('p', 'personal', 'unknown', NULL, NULL, 'import', '2025-01-01T00:00:00.000Z')",
        )
        .execute(&pool)
        .await
        .unwrap();
        prune(&pool, parse_time("2026-11-19T12:00:00Z").unwrap()).await.unwrap();
        let rows: Vec<(String, String)> = sqlx::query_as("SELECT source, used_at FROM skill_uses").fetch_all(&pool).await.unwrap();
        assert_eq!(rows, vec![("summary".to_string(), "2025-01-01T00:00:00.000Z".to_string())]);
    })
    .await
}

/// C4-2: a link in place of the failure log's folder or file is refused;
/// nothing is written through it.
#[test]
fn the_failure_log_never_follows_a_link() {
    let w = ws();
    let outside = w.ws.parent().unwrap().join("victim.json");
    std::fs::write(&outside, "{\"hooks\":{}}").unwrap();
    std::fs::create_dir_all(w.ws.join("memory/logs")).unwrap();
    std::os::unix::fs::symlink(&outside, w.ws.join("memory").join(FAILURE_DIR).join(FAILURE_FILE)).unwrap();
    log_failure(&w.ws, "store");
    assert_eq!(std::fs::read_to_string(&outside).unwrap(), "{\"hooks\":{}}");
    assert!(read_failures(&w.ws).complete_since.is_some(), "an unreadable log holds the archive");
    std::fs::remove_file(w.ws.join("memory/logs").join(FAILURE_FILE)).unwrap();
    log_failure(&w.ws, "store");
    assert_eq!(read_failures(&w.ws).times.len(), 1);
}
