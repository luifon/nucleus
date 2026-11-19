//! Migration 17, the item records, the bridge for one-item runs of the old
//! stages, and the checks the coordinator asked for (ADR-049 P2 notes).

use super::super::tests::{issue, new_run, temp_db};
use super::super::*;
use super::*;
use crate::work::run_state::{ItemEvent, ItemState, Who};
use crate::work::stage::RunState as OldStage;
use std::path::Path;

// ── migration 17 ────────────────────────────────────────────────────────

/// One row per state the old code can produce: (stage, failed_stage,
/// hold_stage, current_task_id, worktree, head_sha, classification,
/// tests_status) → the item state of plan §2.4.
#[allow(clippy::type_complexity)]
const OLD_ROWS: &[(&str, Option<&str>, Option<&str>, Option<&str>, Option<&str>, Option<&str>, Option<&str>, Option<&str>, &str)] = &[
    ("queued", None, None, None, None, None, None, None, "waiting"),
    ("eval", None, None, Some("t-eval"), Some("/c/1"), None, None, None, "waiting"),
    ("refinement", None, None, Some("t-ref"), Some("/c/2"), None, Some("complex"), None, "waiting"),
    ("refinement", None, None, None, Some("/c/3"), None, Some("feature"), None, "waiting"),
    ("implementation", None, None, Some("t-impl"), Some("/c/4"), None, Some("simple"), None, "building"),
    ("implementation", None, None, None, Some("/c/5"), None, Some("simple"), None, "ready"),
    ("pr", None, None, None, Some("/c/6"), Some("aaa6"), Some("simple"), Some("passed"), "joined"),
    ("in_review", None, None, None, None, Some("aaa7"), Some("complex"), Some("failed"), "joined"),
    ("merged", None, None, None, None, Some("aaa8"), Some("simple"), Some("passed"), "joined"),
    ("not_merged", None, None, None, None, Some("aaa9"), Some("simple"), Some("timeout"), "joined"),
    ("held", None, Some("queued"), None, None, None, None, None, "waiting"),
    ("held", None, Some("eval"), None, Some("/c/11"), None, None, None, "waiting"),
    ("held", None, Some("refinement"), None, Some("/c/12"), None, Some("complex"), None, "waiting"),
    ("held", None, Some("implementation"), None, Some("/c/13"), None, Some("complex"), None, "ready"),
    ("failed", Some("queued"), None, None, None, None, None, None, "waiting"),
    ("failed", Some("eval"), None, Some("t-x"), Some("/c/15"), None, None, None, "waiting"),
    ("failed", Some("refinement"), None, None, Some("/c/16"), None, Some("complex"), None, "waiting"),
    ("failed", Some("implementation"), None, Some("t-y"), Some("/c/17"), None, Some("simple"), None, "ready"),
    ("failed", Some("pr"), None, None, Some("/c/18"), Some("aaa18"), Some("simple"), Some("passed"), "joined"),
    ("failed", Some("held"), Some("implementation"), None, Some("/c/19"), None, Some("simple"), None, "ready"),
    ("blocked", Some("queued"), None, None, None, None, None, None, "waiting"),
    ("blocked", Some("refinement"), None, None, Some("/c/21"), None, Some("complex"), None, "waiting"),
    ("blocked", Some("implementation"), None, None, Some("/c/22"), None, Some("simple"), None, "ready"),
    ("blocked", Some("pr"), None, None, Some("/c/23"), Some("aaa23"), Some("simple"), Some("passed"), "joined"),
    ("closed", None, None, None, None, None, None, None, "cancelled"),
    ("closed", None, None, None, None, Some("aaa25"), Some("simple"), Some("passed"), "joined"),
    ("cancelled", None, None, None, None, None, Some("complex"), None, "cancelled"),
    ("cancelled", None, None, None, None, Some("aaa27"), Some("simple"), None, "joined"),
    ("stale", None, None, None, None, None, None, None, "cancelled"),
    ("stale", None, None, None, None, Some("aaa29"), Some("simple"), Some("failed"), "joined"),
];

/// A database at version 16 (P1), built by the real migrations, with one
/// run per row of [`OLD_ROWS`], two tasks per run and a thread message.
async fn db_at_v16(dir: &Path) -> SqlitePool {
    std::fs::create_dir_all(dir.join("memory")).unwrap();
    let pool = crate::db::open(&dir.join(crate::work::WORK_DB_PATH)).await.unwrap();
    crate::migrate::migrate_steps(&pool, &MIGRATIONS[..16]).await.unwrap();
    for (n, (stage, failed, hold, task, wt, head, class, tests, _)) in OLD_ROWS.iter().enumerate() {
        let n = n as i64 + 1;
        sqlx::query(
            "INSERT INTO events (id, source, external_id, kind, title, body, labels_json, state, raw_json, accepted, first_seen_at, last_seen_at)
             VALUES (?1, 'github', 'acme/widget#' || ?1, 'issue', 't', 'b', '[]', 'open', '{}', 1, 't', 't')",
        )
        .bind(n)
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO runs (id, event_id, repo, title, stage, failed_stage, hold_stage, current_task_id, worktree, head_sha,
                               classification, tests_status, approved_plan, approved_version, base_sha, created_at, updated_at)
             VALUES (?1, ?1, 'acme/widget', 'Title ' || ?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9,
                     CASE WHEN ?2 IN ('implementation','pr','in_review','merged','not_merged') THEN 'the plan' END,
                     CASE WHEN ?2 IN ('implementation','pr','in_review','merged','not_merged') THEN 2 END, 'base' || ?1, 't', 't')",
        )
        .bind(n)
        .bind(stage)
        .bind(failed)
        .bind(hold)
        .bind(task)
        .bind(wt)
        .bind(head)
        .bind(class)
        .bind(tests)
        .execute(&pool)
        .await
        .unwrap();
        for (task_id, task_stage) in [(format!("e{n}"), "eval"), (format!("i{n}"), "implementation")] {
            sqlx::query("INSERT INTO run_tasks (run_id, task_id, stage, created_at) VALUES (?1, ?2, ?3, 't')")
                .bind(n)
                .bind(task_id)
                .bind(task_stage)
                .execute(&pool)
                .await
                .unwrap();
        }
        sqlx::query("INSERT INTO run_messages (run_id, at, author, via, body) VALUES (?1, 't', 'agent', 'pipeline', 'm')")
            .bind(n)
            .execute(&pool)
            .await
            .unwrap();
    }
    pool
}

#[tokio::test]
async fn every_run_of_every_old_state_becomes_a_run_with_one_item() {
    let dir = tempfile::tempdir().unwrap();
    let pool = db_at_v16(dir.path()).await;
    pool.close().await;
    let pool = open(dir.path()).await.unwrap();
    assert!(schema_ready(&pool).await);
    let v: i64 = sqlx::query_scalar("SELECT MAX(version) FROM schema_migrations").fetch_one(&pool).await.unwrap();
    assert_eq!(v, SCHEMA_VERSION);

    let cols: Vec<String> = sqlx::query_scalar("SELECT name FROM pragma_table_info('runs')").fetch_all(&pool).await.unwrap();
    assert!(!cols.iter().any(|c| c == "worktree" || c == "head_sha"), "{cols:?}");
    for c in ["result_mode", "result_applied", "forced_reason", "integration_ref", "integration_sha", "tested_sha", "fix_rounds", "merged_sha", "merged_at"] {
        assert!(cols.iter().any(|x| x == c), "runs.{c} missing");
    }
    let broken: Vec<(String, i64)> = sqlx::query_as("SELECT \"table\", rowid FROM pragma_foreign_key_check").fetch_all(&pool).await.unwrap();
    assert!(broken.is_empty(), "{broken:?}");

    for (n, (stage, _, _, task, wt, head, class, tests, want)) in OLD_ROWS.iter().enumerate() {
        let n = n as i64 + 1;
        let ctx = format!("run {n} ({stage})");
        // The run reads as before through the store: same id, stage, clone and commit.
        let r = run(&pool, n).await.unwrap();
        assert_eq!((r.stage.as_str(), r.worktree.as_deref(), r.head_sha.as_deref()), (*stage, *wt, *head), "{ctx}");
        assert_eq!(r.current_task_id.as_deref(), *task, "{ctx}: the run keeps its task");
        let its = items(&pool, n).await.unwrap();
        assert_eq!(its.len(), 1, "{ctx}");
        let it = &its[0];
        assert_eq!((it.seq, it.key.as_str(), it.kind.as_str()), (1, "item-1", "plan"), "{ctx}");
        assert_eq!(it.state, *want, "{ctx}");
        assert_eq!(it.title, format!("Title {n}"), "{ctx}");
        assert_eq!(it.level, if *class == Some("simple") { "simple" } else { "hard" }, "{ctx}");
        assert_eq!((it.clone_path.as_deref(), it.head_sha.as_deref()), (*wt, *head), "{ctx}");
        assert_eq!(it.base_sha.as_deref(), Some(format!("base{n}").as_str()), "{ctx}");
        assert_eq!(it.commit_ref.as_deref(), Some(format!("refs/nucleus/item-{n}").as_str()), "{ctx}");
        assert_eq!(it.build_status.as_deref(), *tests, "{ctx}");
        assert_eq!(it.join_sha.as_deref(), if *want == "joined" { *head } else { None }, "{ctx}");
        assert_eq!(it.current_task_id.as_deref(), if *stage == "implementation" { *task } else { None }, "{ctx}");
        assert_eq!(it.host, None, "{ctx}: the control plane");
        let log = item_transitions(&pool, it.id).await.unwrap();
        assert_eq!(log.len(), 1, "{ctx}");
        assert_eq!((log[0].from_state.as_deref(), log[0].to_state.as_str(), log[0].who.as_str(), log[0].reason.as_str()), (None, *want, "code", "migrated: one-item run"));
        let integ = integration(&pool, n).await.unwrap();
        assert_eq!((integ.result_mode.as_deref(), integ.result_applied.as_deref()), (Some("draft_pr"), Some("draft_pr")), "{ctx}");
        assert_eq!(integ.integration_ref.as_deref(), Some(format!("refs/nucleus/item-{n}").as_str()), "{ctx}");
        assert_eq!(integ.integration_sha.as_deref(), *head, "{ctx}");
        assert_eq!(integ.tested_sha.as_deref(), if tests.is_some() { *head } else { None }, "{ctx}");
        assert_eq!(integ.fix_rounds, 0);
        let tasks: Vec<(String, Option<i64>, Option<String>)> =
            sqlx::query_as("SELECT task_id, item_id, role FROM run_tasks WHERE run_id = ?1 ORDER BY task_id").bind(n).fetch_all(&pool).await.unwrap();
        assert_eq!(tasks, [(format!("e{n}"), Some(it.id), Some("lead".into())), (format!("i{n}"), Some(it.id), Some("builder".into()))], "{ctx}");
        assert_eq!(messages(&pool, n).await.unwrap().len(), 1, "{ctx}: the thread is kept");
    }
    // The notice key is unique per run and kind.
    sqlx::query("UPDATE run_messages SET notice_kind = 'blocked', notice_key = 'k' WHERE run_id = 1").execute(&pool).await.unwrap();
    sqlx::query("INSERT INTO run_messages (run_id, at, author, via, body) VALUES (1, 't', 'nucleus', 'pipeline', 'x')").execute(&pool).await.unwrap();
    assert!(sqlx::query("UPDATE run_messages SET notice_kind = 'blocked', notice_key = 'k' WHERE run_id = 1 AND body = 'x'").execute(&pool).await.is_err());
}

#[tokio::test]
async fn migration_17_runs_once_even_when_the_version_row_was_lost() {
    let dir = tempfile::tempdir().unwrap();
    let pool = db_at_v16(dir.path()).await;
    pool.close().await;
    let pool = open(dir.path()).await.unwrap();
    sqlx::query("DELETE FROM schema_migrations WHERE version = 17").execute(&pool).await.unwrap();
    pool.close().await;
    let pool = open(dir.path()).await.unwrap();
    let n: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM items").fetch_one(&pool).await.unwrap();
    assert_eq!(n, OLD_ROWS.len() as i64);
}

// ── the mapping ─────────────────────────────────────────────────────────

#[test]
fn the_old_stage_mapping_is_total_and_lands_on_item_states() {
    // A new old stage or a new item state fails here until it is mapped and
    // this test is updated.
    assert_eq!(OldStage::ALL.len(), 14);
    assert_eq!(ItemState::ALL.len(), 9);
    let stops: Vec<Option<OldStage>> = std::iter::once(None).chain(OldStage::ALL.into_iter().map(Some)).collect();
    let mut produced = std::collections::BTreeSet::new();
    for stage in OldStage::ALL {
        for failed_stage in &stops {
            for hold_stage in &stops {
                for has_task in [false, true] {
                    for has_head in [false, true] {
                        let s = item_state_for_old_stage(OldProgress { stage, failed_stage: *failed_stage, hold_stage: *hold_stage, has_task, has_head });
                        assert!(ItemState::ALL.contains(&s));
                        produced.insert(s.as_str());
                    }
                }
            }
        }
    }
    assert_eq!(produced.into_iter().collect::<Vec<_>>(), ["building", "cancelled", "joined", "ready", "waiting"]);
    // Every stage of the old enum has a row in the migration test.
    for s in OldStage::ALL {
        assert!(OLD_ROWS.iter().any(|r| r.0 == s.as_str()), "no migration row for stage {}", s.as_str());
    }
}

// ── the bridge ──────────────────────────────────────────────────────────

fn rust_files(dir: &Path, out: &mut Vec<std::path::PathBuf>) {
    for e in std::fs::read_dir(dir).unwrap() {
        let p = e.unwrap().path();
        if p.is_dir() {
            rust_files(&p, out);
        } else if p.extension().is_some_and(|x| x == "rs") {
            out.push(p);
        }
    }
}

fn workspace_sources() -> Vec<(String, String)> {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap().to_path_buf();
    let mut files = Vec::new();
    for d in ["core/src", "nucleus/src", "nucleus/tests", "nucleus-dashboard/api/src", "chores"] {
        if root.join(d).exists() {
            rust_files(&root.join(d), &mut files);
        }
    }
    files
        .into_iter()
        .filter(|p| !p.components().any(|c| c.as_os_str() == "target"))
        .map(|p| (p.strip_prefix(&root).unwrap().to_string_lossy().into_owned(), std::fs::read_to_string(&p).unwrap()))
        .collect()
}

/// P11 deletes the bridge: this list is every place that calls it, so none
/// is left behind.
#[test]
fn the_bridge_has_exactly_the_listed_callers() {
    let name = "follow_old_stage_for_one_item_run(";
    let mut callers = Vec::new();
    for (path, text) in workspace_sources() {
        if path.ends_with("store/items/tests.rs") {
            continue;
        }
        for (at, _) in text.match_indices(name) {
            let before = &text[..at];
            if before.ends_with("fn ") {
                continue; // the definition
            }
            let f = before.rfind("fn ").map(|i| before[i + 3..].split(['(', '<']).next().unwrap().to_string()).unwrap_or_default();
            callers.push(format!("{path}:{f}"));
        }
    }
    callers.sort();
    assert_eq!(
        callers,
        [
            "core/src/work/store.rs:add_run_task",
            "core/src/work/store.rs:advance_where",
            "core/src/work/store.rs:create_run",
            "core/src/work/store.rs:record_turn",
            "core/src/work/store.rs:update_caused",
        ]
    );
}

/// After migration 17 no code outside the store names `runs.worktree` or
/// `runs.head_sha` in SQL: they live on the item.
#[test]
fn no_sql_outside_the_store_names_the_moved_run_columns() {
    let re = regex::Regex::new(r"(?is)\b(FROM|UPDATE|INTO|JOIN)\s+runs\b[^;]*?\b(worktree|head_sha)\b").unwrap();
    for (path, text) in workspace_sources() {
        if path == "core/src/work/store.rs" || path.starts_with("core/src/work/store/") {
            continue;
        }
        for lit in text.split('"').skip(1).step_by(2) {
            assert!(!re.is_match(lit), "{path} names a moved column in SQL: {lit}");
        }
    }
}

#[tokio::test]
async fn a_run_and_its_item_are_created_together_or_not_at_all() {
    let (_d, pool) = temp_db().await;
    let (ev, _, _) = upsert_event(&pool, &issue(1, &["nucleus"], "open")).await.unwrap();
    // A crash while the item is written: no run is left.
    sqlx::query("CREATE TRIGGER no_item BEFORE INSERT ON items BEGIN SELECT RAISE(ABORT, 'injected'); END").execute(&pool).await.unwrap();
    let nr = NewRun { event: &ev, repo: "acme/widget", rev_title: "t", rev_body: "b", gate_event_id: "g1", label_event_id: None, gate_actor: "a", gate_at: "t" };
    assert!(create_run(&pool, &nr).await.is_err());
    let runs: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM runs").fetch_one(&pool).await.unwrap();
    assert_eq!(runs, 0, "no run without an item");
    sqlx::query("DROP TRIGGER no_item").execute(&pool).await.unwrap();
    // A crash while the run is written: no item is left.
    sqlx::query("CREATE TRIGGER no_log BEFORE INSERT ON run_transitions BEGIN SELECT RAISE(ABORT, 'injected'); END").execute(&pool).await.unwrap();
    assert!(create_run(&pool, &nr).await.is_err());
    let n: (i64, i64) = sqlx::query_as("SELECT (SELECT COUNT(*) FROM runs), (SELECT COUNT(*) FROM items)").fetch_one(&pool).await.unwrap();
    assert_eq!(n, (0, 0), "no item without a run");
    sqlx::query("DROP TRIGGER no_log").execute(&pool).await.unwrap();
    let r = create_run(&pool, &nr).await.unwrap().unwrap();
    let its = items(&pool, r.id).await.unwrap();
    assert_eq!((its.len(), its[0].state.as_str(), its[0].level.as_str()), (1, "waiting", "hard"));
    assert_eq!(integration(&pool, r.id).await.unwrap().result_mode.as_deref(), Some("draft_pr"));
}

#[tokio::test]
async fn the_item_follows_the_old_stages_in_the_same_transaction() {
    let (_d, pool) = temp_db().await;
    let (ev, _, _) = upsert_event(&pool, &issue(1, &["nucleus"], "open")).await.unwrap();
    let r = new_run(&pool, &ev, "labeled:1").await.unwrap();
    let state = |pool: SqlitePool| async move { items(&pool, 1).await.unwrap()[0].clone() };
    assert!(advance(&pool, r.id, OldStage::Queued, crate::work::stage::RunEvent::EvalStarted, "eval", vec![("worktree", "/c/1".into())]).await.unwrap());
    assert_eq!(run(&pool, 1).await.unwrap().worktree.as_deref(), Some("/c/1"), "the clone path is stored on the item and read through the run");
    assert_eq!(state(pool.clone()).await.clone_path.as_deref(), Some("/c/1"));
    add_run_task(&pool, 1, "t-eval", OldStage::Eval).await.unwrap();
    assert!(advance(&pool, 1, OldStage::Eval, crate::work::stage::RunEvent::EvalSimple, "simple", vec![("classification", "simple".into()), ("current_task_id", "t-impl".into())]).await.unwrap());
    let it = state(pool.clone()).await;
    assert_eq!((it.state.as_str(), it.level.as_str(), it.current_task_id.as_deref()), ("building", "simple", Some("t-impl")));
    assert!(update(&pool, 1, OldStage::Implementation, vec![("head_sha", "abc".into()), ("tests_status", "passed".into()), ("current_task_id", Val::Text(None))]).await.unwrap());
    let it = state(pool.clone()).await;
    assert_eq!((it.state.as_str(), it.head_sha.as_deref(), it.build_status.as_deref()), ("ready", Some("abc"), Some("passed")));
    assert_eq!(integration(&pool, 1).await.unwrap().tested_sha.as_deref(), Some("abc"));
    assert!(advance(&pool, 1, OldStage::Implementation, crate::work::stage::RunEvent::ImplementationDone, "done", vec![]).await.unwrap());
    let it = state(pool.clone()).await;
    assert_eq!((it.state.as_str(), it.join_sha.as_deref()), ("joined", Some("abc")));
    let log: Vec<(Option<String>, String, String)> = item_transitions(&pool, it.id).await.unwrap().into_iter().map(|t| (t.from_state, t.to_state, t.reason)).collect();
    assert_eq!(
        log,
        [
            (None, "waiting".into(), "the run was created".into()),
            (Some("waiting".into()), "building".into(), "one-item run: stage implementation".into()),
            (Some("building".into()), "ready".into(), "one-item run: stage implementation".into()),
            (Some("ready".into()), "joined".into(), "one-item run: stage pr".into()),
        ]
    );
    let tasks: Vec<(String, Option<i64>, Option<String>)> = sqlx::query_as("SELECT task_id, item_id, role FROM run_tasks").fetch_all(&pool).await.unwrap();
    assert_eq!(tasks, [("t-eval".into(), Some(it.id), Some("lead".into()))]);

    // A failure of the derived change rolls the run's change back too.
    sqlx::query("CREATE TRIGGER no_item_log BEFORE UPDATE ON items BEGIN SELECT RAISE(ABORT, 'injected'); END").execute(&pool).await.unwrap();
    assert!(advance(&pool, 1, OldStage::Pr, crate::work::stage::RunEvent::Cancel, "cancel", vec![]).await.is_err());
    assert_eq!(run(&pool, 1).await.unwrap().stage, "pr", "the run's stage change was rolled back with the item's");
    sqlx::query("DROP TRIGGER no_item_log").execute(&pool).await.unwrap();
}

#[tokio::test]
async fn the_bridge_refuses_a_run_with_more_than_one_item() {
    let (_d, pool) = temp_db().await;
    let (ev, _, _) = upsert_event(&pool, &issue(1, &["nucleus"], "open")).await.unwrap();
    let r = new_run(&pool, &ev, "labeled:1").await.unwrap();
    sqlx::query("INSERT INTO items (run_id, seq, key, kind, title, goal, level, state, created_at, updated_at) VALUES (?1, 2, 'b', 'plan', 't', 'g', 'hard', 'waiting', 't', 't')")
        .bind(r.id)
        .execute(&pool)
        .await
        .unwrap();
    let e = update(&pool, r.id, OldStage::Queued, vec![("error", "x".into())]).await.unwrap_err();
    assert!(e.to_string().contains("only a one-item run"), "{e}");
    assert_eq!(run(&pool, r.id).await.unwrap().error, None, "nothing was written");
    // A run with several items exposes no single clone or commit.
    assert_eq!(run(&pool, r.id).await.unwrap().worktree, None);
}

// ── plan items, item transitions, reviews ───────────────────────────────

fn it<'a>(key: &'a str, level: &'a str, deps: &[&'a str]) -> NewItem<'a> {
    NewItem { key, title: "t", goal: "g", level, depends_on: deps.to_vec() }
}

#[test]
fn plans_are_checked_before_anything_is_stored() {
    assert!(check_plan(&[it("a", "hard", &[]), it("b", "simple", &["a"])], 8).is_ok());
    for (plan, why) in [
        (vec![], "at least one"),
        (vec![it("a", "hard", &[]), it("a", "hard", &[])], "twice"),
        (vec![it("A", "hard", &[])], "a-z"),
        (vec![it(&"x".repeat(33), "hard", &[])], "a-z"),
        (vec![it("a", "lead", &[])], "hard or simple"),
        (vec![it("a", "hard", &["a"])], "itself"),
        (vec![it("a", "hard", &["z"])], "not in the plan"),
        (vec![it("a", "hard", &["b"]), it("b", "hard", &["a"])], "cycle"),
        (vec![it("a", "hard", &[]), it("b", "hard", &[]), it("c", "hard", &[])], "at most 2"),
    ] {
        let e = check_plan(&plan, 2).unwrap_err().to_string();
        assert!(e.contains(why), "{e} (expected {why})");
    }
}

#[tokio::test]
async fn plan_items_their_dependencies_and_their_transitions_are_stored() {
    let (_d, pool) = temp_db().await;
    let (ev, _, _) = upsert_event(&pool, &issue(1, &["nucleus"], "open")).await.unwrap();
    // A run outside the old path: its bridge item is removed first (as the
    // run driver of later packages creates runs without one).
    let r = new_run(&pool, &ev, "labeled:1").await.unwrap();
    sqlx::query("DELETE FROM item_transitions").execute(&pool).await.unwrap();
    sqlx::query("DELETE FROM items").execute(&pool).await.unwrap();
    let mut tx = pool.begin_with("BEGIN IMMEDIATE").await.unwrap();
    let ids = insert_plan_items(&mut tx, r.id, 3, 8, &[it("a", "hard", &[]), it("b", "simple", &["a"]), it("c", "simple", &["a", "b"])]).await.unwrap();
    tx.commit().await.unwrap();
    let its = items(&pool, r.id).await.unwrap();
    assert_eq!(its.iter().map(|i| (i.seq, i.key.as_str(), i.state.as_str(), i.plan_version)).collect::<Vec<_>>(), [(1, "a", "waiting", Some(3)), (2, "b", "waiting", Some(3)), (3, "c", "waiting", Some(3))]);
    assert_eq!(item_deps(&pool, r.id).await.unwrap(), [(ids[1], ids[0]), (ids[2], ids[0]), (ids[2], ids[1])]);
    let mut tx = pool.begin_with("BEGIN IMMEDIATE").await.unwrap();
    assert!(insert_plan_items(&mut tx, r.id, 4, 8, &[it("d", "hard", &[])]).await.is_err(), "a run's items are inserted once");
    tx.rollback().await.unwrap();

    let a = ids[0];
    assert!(advance_item(&pool, a, ItemState::Waiting, ItemEvent::DependenciesJoined, Who::Code, "deps", vec![]).await.unwrap());
    assert!(advance_item(&pool, a, ItemState::Ready, ItemEvent::BuilderStarted, Who::Code, "start", vec![("current_task_id", "t1".into()), ("host", "node-a".into())]).await.unwrap());
    // Stale `from`: false, nothing written.
    assert!(!advance_item(&pool, a, ItemState::Ready, ItemEvent::BuilderStarted, Who::Code, "again", vec![]).await.unwrap());
    // Not in the table, or the wrong actor: an error.
    assert!(advance_item(&pool, a, ItemState::Building, ItemEvent::JoinedClean, Who::Code, "x", vec![]).await.is_err());
    assert!(advance_item(&pool, a, ItemState::Building, ItemEvent::TaskDone, Who::Lead, "x", vec![]).await.is_err());
    assert!(advance_item(&pool, a, ItemState::Building, ItemEvent::TaskDone, Who::Code, "x", vec![("state", "joined".into())]).await.is_err());
    let i = item(&pool, a).await.unwrap();
    assert_eq!((i.state.as_str(), i.host.as_deref(), i.current_task_id.as_deref()), ("building", Some("node-a"), Some("t1")));
    let log: Vec<(Option<String>, String, String)> = item_transitions(&pool, a).await.unwrap().into_iter().map(|t| (t.from_state, t.to_state, t.who)).collect();
    assert_eq!(log, [(None, "waiting".into(), "code".into()), (Some("waiting".into()), "ready".into(), "code".into()), (Some("ready".into()), "building".into(), "code".into())]);

    let id = add_review(&pool, r.id, "abc", "t-rev", Some("codex"), r#"[{"rating":"high"}]"#, 1).await.unwrap();
    let rv = reviews(&pool, r.id).await.unwrap();
    assert_eq!((rv[0].id, rv[0].sha.as_str(), rv[0].runner.as_deref(), rv[0].high), (id, "abc", Some("codex"), 1));
    assert!(add_review(&pool, r.id, "abc", "t", None, "not json", 0).await.is_err());
}

/// Review P2-03: the checks run inside the writer: every invalid plan sent
/// through `insert_plan_items` is refused and writes nothing.
#[tokio::test]
async fn insert_plan_items_refuses_every_invalid_plan_and_writes_nothing() {
    let (_d, pool) = temp_db().await;
    let (ev, _, _) = upsert_event(&pool, &issue(1, &["nucleus"], "open")).await.unwrap();
    let r = new_run(&pool, &ev, "labeled:1").await.unwrap();
    sqlx::query("DELETE FROM item_transitions").execute(&pool).await.unwrap();
    sqlx::query("DELETE FROM items").execute(&pool).await.unwrap();
    let counts = |pool: SqlitePool| async move {
        sqlx::query_as::<_, (i64, i64, i64)>(
            "SELECT (SELECT COUNT(*) FROM items), (SELECT COUNT(*) FROM item_deps), (SELECT COUNT(*) FROM item_transitions)",
        )
        .fetch_one(&pool)
        .await
        .unwrap()
    };
    let long = "x".repeat(33);
    let cases: Vec<(Vec<NewItem>, &str)> = vec![
        (vec![], "at least one"),
        (vec![it("a", "hard", &[]), it("b", "hard", &[]), it("c", "hard", &[])], "at most 2"),
        (vec![it("A", "hard", &[])], "a-z"),
        (vec![it(&long, "hard", &[])], "a-z"),
        (vec![it("a", "hard", &[]), it("a", "simple", &[])], "twice"),
        (vec![it("a", "lead", &[])], "hard or simple"),
        (vec![it("a", "hard", &["a"])], "itself"),
        (vec![it("a", "hard", &["z"])], "not in the plan"),
        (vec![it("a", "hard", &["b"]), it("b", "hard", &["a"])], "cycle"),
    ];
    for (plan, why) in cases {
        let mut tx = pool.begin_with("BEGIN IMMEDIATE").await.unwrap();
        let e = insert_plan_items(&mut tx, r.id, 1, 2, &plan).await.unwrap_err().to_string();
        assert!(e.contains(why), "{e} (expected {why})");
        // Nothing was written inside the caller's transaction either.
        let inside: (i64, i64) = sqlx::query_as("SELECT (SELECT COUNT(*) FROM items), (SELECT COUNT(*) FROM item_deps)")
            .fetch_one(&mut *tx)
            .await
            .unwrap();
        assert_eq!(inside, (0, 0), "{why}");
        tx.rollback().await.unwrap();
        assert_eq!(counts(pool.clone()).await, (0, 0, 0), "{why}");
    }
}
