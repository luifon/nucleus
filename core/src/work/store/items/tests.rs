//! Migrations 17 and 25, the item records, and the checks the coordinator
//! asked for (ADR-049 P2 and P11 notes).

use super::super::tests::{issue, new_run, temp_db};
use super::super::*;
use super::*;
use crate::work::run_state::{ItemEvent, ItemState, RunState, Who};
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
    crate::migrate::migrate_steps(&pool, &MIGRATIONS[..17]).await.unwrap();
    let v: i64 = sqlx::query_scalar("SELECT MAX(version) FROM schema_migrations").fetch_one(&pool).await.unwrap();
    assert_eq!(v, 17);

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
    crate::migrate::migrate_steps(&pool, &MIGRATIONS[..17]).await.unwrap();
    sqlx::query("DELETE FROM schema_migrations WHERE version = 17").execute(&pool).await.unwrap();
    crate::migrate::migrate_steps(&pool, &MIGRATIONS[..17]).await.unwrap();
    let n: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM items").fetch_one(&pool).await.unwrap();
    assert_eq!(n, OLD_ROWS.len() as i64);
}

// ── migration 25 (package P11) ──────────────────────────────────────────

/// What migration 25 makes of each row of [`OLD_ROWS`], in order: (run
/// state, stopped-in state, held-in state, the item's state or `None` when
/// the item is removed, the run keeps a task).
#[allow(clippy::type_complexity)]
const V25: &[(&str, Option<&str>, Option<&str>, Option<&str>, bool)] = &[
    ("queued", None, None, None, false),
    ("planning", None, None, None, false),
    ("planning", None, None, None, false),
    ("planning", None, None, None, false),
    ("building", None, None, Some("building"), false),
    ("building", None, None, Some("ready"), false),
    ("building", None, None, Some("built"), false),
    ("in_review", None, None, Some("joined"), false),
    ("merged", None, None, Some("joined"), false),
    ("not_merged", None, None, Some("joined"), false),
    ("held", None, Some("queued"), None, false),
    ("held", None, Some("planning"), None, false),
    ("held", None, Some("planning"), None, false),
    ("held", None, Some("building"), Some("ready"), false),
    ("failed", Some("queued"), None, None, false),
    ("failed", Some("planning"), None, None, true),
    ("failed", Some("planning"), None, None, false),
    ("failed", Some("building"), None, Some("ready"), true),
    ("failed", Some("building"), None, Some("built"), false),
    ("held", None, Some("building"), Some("ready"), false),
    ("failed", Some("queued"), None, None, false),
    ("blocked", Some("planning"), None, None, false),
    ("blocked", Some("building"), None, Some("ready"), false),
    ("blocked", Some("building"), None, Some("built"), false),
    ("closed", None, None, Some("cancelled"), false),
    ("closed", None, None, Some("joined"), false),
    ("cancelled", None, None, Some("cancelled"), false),
    ("cancelled", None, None, Some("joined"), false),
    ("stale", None, None, Some("cancelled"), false),
    ("stale", None, None, Some("joined"), false),
];

/// Package P11: a database with runs in every old stage (held, blocked,
/// failed, in review, not merged and stale ones included), with tasks, plan
/// versions, confirmations and notices, migrates to the run states in one
/// transaction, and every row is checked afterwards.
#[tokio::test]
async fn every_old_stage_reaches_the_run_states_at_migration_25() {
    let dir = tempfile::tempdir().unwrap();
    let pool = db_at_v16(dir.path()).await;
    crate::migrate::migrate_steps(&pool, &MIGRATIONS[..24]).await.unwrap();
    // A pull request opened in the pr stage, and one of a run blocked there.
    let n = OLD_ROWS.len() as i64;
    for (id, stage, failed, comment) in [(n + 1, "pr", None, "none"), (n + 2, "blocked", Some("pr"), "posted")] {
        sqlx::query(
            "INSERT INTO events (id, source, external_id, kind, title, body, labels_json, state, raw_json, accepted, first_seen_at, last_seen_at)
             VALUES (?1, 'github', 'acme/widget#' || ?1, 'issue', 't', 'b', '[]', 'open', '{}', 1, 't', 't')",
        )
        .bind(id)
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO runs (id, event_id, repo, title, stage, failed_stage, pr_url, comment_state, branch, base_sha, created_at, updated_at)
             VALUES (?1, ?1, 'acme/widget', 'PR run', ?2, ?3, 'https://example.com/pull/' || ?1, ?4, 'nucleus/item-' || ?1, 'b', 't', 't')",
        )
        .bind(id)
        .bind(stage)
        .bind(failed)
        .bind(comment)
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query("INSERT INTO items (run_id, seq, key, kind, title, goal, level, state, head_sha, join_sha, created_at, updated_at)
                     VALUES (?1, 1, 'item-1', 'plan', 't', 'g', 'hard', 'joined', 'h', 'h', 't', 't')")
            .bind(id)
            .execute(&pool)
            .await
            .unwrap();
    }
    // Run 3 (refinement, a turn running): two plan versions, a read
    // message, a pending confirmation for v2 and a notice.
    for v in [1, 2] {
        sqlx::query("INSERT INTO plan_versions (run_id, version, text, proposed_at) VALUES (3, ?1, 'plan text v' || ?1, 't')").bind(v).execute(&pool).await.unwrap();
    }
    sqlx::query("UPDATE runs SET plan_version = 2, plan_draft = 'plan text v2' WHERE id = 3").execute(&pool).await.unwrap();
    sqlx::query("INSERT INTO run_messages (run_id, at, author, via, body, pending_agent, read_by_task) VALUES (3, 't', 'operator', 'whatsapp', 'smaller', 0, 't-ref')")
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query("INSERT INTO run_messages (run_id, at, author, via, body, notice, wa_state) VALUES (3, 't', 'nucleus', 'pipeline', 'note', 'NOTICE', 'queued')")
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO confirmations (scope, run_id, decision, plan_version, question, asked_by, state, created_at, expires_at)
         VALUES ('dm', 3, 'approve_plan', 2, 'Approve plan v2 of item #3?', 'whatsapp', 'pending', 't', '9999')",
    )
    .execute(&pool)
    .await
    .unwrap();
    let before: (i64, i64, i64, i64) = sqlx::query_as(
        "SELECT (SELECT COUNT(*) FROM run_messages), (SELECT COUNT(*) FROM plan_versions), (SELECT COUNT(*) FROM confirmations),
                (SELECT COUNT(*) FROM run_tasks)",
    )
    .fetch_one(&pool)
    .await
    .unwrap();

    crate::migrate::migrate_steps(&pool, MIGRATIONS).await.unwrap();
    let cols: Vec<String> = sqlx::query_scalar("SELECT name FROM pragma_table_info('runs')").fetch_all(&pool).await.unwrap();
    assert!(!cols.iter().any(|c| c == "machine"), "the marker of two machines is gone");
    let broken: Vec<(String, i64)> = sqlx::query_as("SELECT \"table\", rowid FROM pragma_foreign_key_check").fetch_all(&pool).await.unwrap();
    assert!(broken.is_empty(), "{broken:?}");

    for (i, ((old, _, _, task, ..), (state, failed, held, item, keeps_task))) in OLD_ROWS.iter().zip(V25).enumerate() {
        let n = i as i64 + 1;
        let ctx = format!("run {n} ({old})");
        let r = run(&pool, n).await.unwrap();
        assert_eq!(r.run_state().map(RunState::as_str), Some(*state), "{ctx}");
        assert_eq!((r.failed_stage.as_deref(), r.hold_stage.as_deref()), (*failed, *held), "{ctx}");
        let its = items(&pool, n).await.unwrap();
        assert_eq!(its.first().map(|i| i.state.as_str()), *item, "{ctx}");
        assert!(its.len() <= 1, "{ctx}");
        // A lead turn of the old stages that was running is recorded to be
        // cancelled; an implementation task stays the item's builder.
        let recorded: Option<String> = sqlx::query_scalar("SELECT task_id FROM migrated_tasks WHERE run_id = ?1").bind(n).fetch_optional(&pool).await.unwrap();
        let lead_turn = matches!(*old, "eval" | "refinement") && task.is_some();
        assert_eq!(recorded.as_deref(), if lead_turn { *task } else { None }, "{ctx}");
        assert_eq!(r.current_task_id.is_some(), *keeps_task, "{ctx}");
        if *old == "implementation" {
            assert_eq!(its[0].current_task_id.as_deref(), *task, "{ctx}: the builder's task is kept");
        }
        let integ = integration(&pool, n).await.unwrap();
        if its.first().is_none_or(|i| i.state != "joined") {
            assert_eq!(integ.integration_sha, None, "{ctx}: the integration ref starts again at the base");
        }
        if *state != *old {
            let t = transitions(&pool, n).await.unwrap();
            let last = t.last().unwrap();
            assert_eq!((last.from_stage.as_deref(), last.to_stage.as_str()), (Some(*old), *state), "{ctx}");
            assert!(last.reason.starts_with(v25::REASON), "{ctx}");
        }
    }
    // The pull request of a pr-stage run is read and settled in review.
    for id in [n + 1, n + 2] {
        let r = run(&pool, id).await.unwrap();
        assert_eq!((r.stage.as_str(), r.failed_stage.as_deref(), r.branch.as_deref()), ("in_review", None, Some(format!("nucleus/item-{id}").as_str())));
        assert_eq!(items(&pool, id).await.unwrap()[0].state, "joined");
    }
    let note = transitions(&pool, n + 1).await.unwrap().pop().unwrap().reason;
    assert!(note.contains("the issue comment was not posted"), "{note}");
    // Run 3: in planning, its plan versions kept (text plans), the message
    // its cancelled turn read is unread again, the confirmation and the
    // notice are kept.
    let r = run(&pool, 3).await.unwrap();
    assert_eq!((r.plan_version, r.plan_draft.as_deref(), r.last_task_id.as_deref()), (2, Some("plan text v2"), Some("t-ref")));
    assert_eq!(plan_versions(&pool, 3).await.unwrap().len(), 2);
    assert_eq!(plan_json(&pool, 3, 2).await.unwrap(), None, "a text plan");
    let m: (i64, Option<String>) = sqlx::query_as("SELECT pending_agent, read_by_task FROM run_messages WHERE body = 'smaller'").fetch_one(&pool).await.unwrap();
    assert_eq!(m, (1, None));
    let after: (i64, i64, i64, i64) = sqlx::query_as(
        "SELECT (SELECT COUNT(*) FROM run_messages), (SELECT COUNT(*) FROM plan_versions), (SELECT COUNT(*) FROM confirmations),
                (SELECT COUNT(*) FROM run_tasks)",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(after, before, "no message, plan version, confirmation or task record is lost");
    let c: (String, Option<i64>) = sqlx::query_as("SELECT state, plan_version FROM confirmations").fetch_one(&pool).await.unwrap();
    assert_eq!(c, ("pending".into(), Some(2)));
    // A task record of a removed item no longer names it.
    let dangling: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM run_tasks WHERE item_id IS NOT NULL AND item_id NOT IN (SELECT id FROM items)")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(dangling, 0);
    // One open run per event: `finished` is closed.
    let idx: String = sqlx::query_scalar("SELECT sql FROM sqlite_master WHERE name = 'idx_runs_open_event'").fetch_one(&pool).await.unwrap();
    assert!(idx.contains("'finished'"), "{idx}");
    // A second run of the step finds no marker and does nothing.
    sqlx::query("DELETE FROM schema_migrations WHERE version = 25").execute(&pool).await.unwrap();
    crate::migrate::migrate_steps(&pool, MIGRATIONS).await.unwrap();
    assert_eq!(run(&pool, 2).await.unwrap().stage, "planning");
}

/// Migration 25 is one transaction: a failure in the middle leaves the
/// database as it was.
#[tokio::test]
async fn migration_25_is_one_transaction() {
    let dir = tempfile::tempdir().unwrap();
    let pool = db_at_v16(dir.path()).await;
    crate::migrate::migrate_steps(&pool, &MIGRATIONS[..24]).await.unwrap();
    sqlx::query("UPDATE runs SET stage = 'no-such-stage' WHERE id = 20").execute(&pool).await.unwrap();
    assert!(crate::migrate::migrate_steps(&pool, MIGRATIONS).await.is_err());
    let stages: Vec<String> = sqlx::query_scalar("SELECT stage FROM runs WHERE id IN (2, 5) ORDER BY id").fetch_all(&pool).await.unwrap();
    assert_eq!(stages, ["eval", "implementation"], "nothing was changed");
    let machine: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM pragma_table_info('runs') WHERE name = 'machine'").fetch_one(&pool).await.unwrap();
    assert_eq!(machine, 1);
}

#[test]
fn the_v25_targets_cover_every_old_stage() {
    for s in ["queued", "eval", "refinement", "implementation", "pr", "in_review", "merged", "not_merged", "closed", "cancelled", "stale"] {
        assert!(v25::target(s, None, None, false).is_ok(), "{s}");
    }
    for s in ["queued", "eval", "refinement", "implementation", "pr"] {
        assert!(v25::target("failed", Some(s), None, false).is_ok(), "{s}");
        assert!(v25::target("blocked", Some(s), None, true).is_ok(), "{s}");
    }
    assert_eq!(v25::target("blocked", Some("queued"), None, false).unwrap().stage, "failed", "a blocked run resumes only from planning on");
    assert!(v25::target("held", None, Some("pr"), false).is_err());
    assert!(v25::target("eval-ish", None, None, false).is_err());
}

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
    for d in ["core/src", "core/tests", "nucleus/src", "nucleus/tests", "nucleus-dashboard/api/src", "chores"] {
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

/// Package P11 removed the issue pipeline's old stages and everything that
/// kept them alive. This search runs in the repository's own tests, so a
/// later change cannot bring a name back. SQL string literals in the
/// migrations (the old stage names as data) are not names in the code.
#[test]
fn the_old_issue_stages_are_gone_from_the_code() {
    let removed = [
        "RunState::Eval",
        "RunState::Refinement",
        "RunState::Implementation",
        "RunState::Pr ",
        "RunState::Pr,",
        "RunState::Pr)",
        "RunState::Pr =",
        "RunEvent::EvalStarted",
        "RunEvent::EvalSimple",
        "RunEvent::EvalNeedsPlan",
        "RunEvent::ImplementationDone",
        "work::stage",
        "super::stage",
        "fn step_eval",
        "fn step_refinement",
        "fn step_implementation",
        "fn step_pr",
        "fn finish_refinement_turn",
        "fn eval_brief",
        "fn refinement_brief",
        "fn implementation_brief",
        "fn parse_eval",
        "fn check_push_target",
        "follow_old_stage_for_one_item_run",
        "item_state_for_old_stage",
        "on_run_states",
        "MACHINE_ISSUE_STAGES",
        "MACHINE_RUN_STATES",
        "advance_if_plan",
        "record_turn(",
    ];
    let me = "core/src/work/store/items/tests.rs";
    let mut found = Vec::new();
    for (path, text) in workspace_sources() {
        if path == me {
            continue;
        }
        for name in removed {
            if text.contains(name) {
                found.push(format!("{path}: {name}"));
            }
        }
    }
    assert!(found.is_empty(), "{found:#?}");
    assert!(!Path::new(env!("CARGO_MANIFEST_DIR")).join("src/work/stage.rs").exists());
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

/// An admitted issue is a run on the run states in queued, with no item
/// until a plan is approved (package P11).
#[tokio::test]
async fn an_admitted_issue_is_a_queued_run_without_items() {
    let (_d, pool) = temp_db().await;
    let (ev, _, _) = upsert_event(&pool, &issue(1, &["nucleus"], "open")).await.unwrap();
    let nr = NewRun { event: &ev, repo: "acme/widget", rev_title: "t", rev_body: "b", gate_event_id: "g1", label_event_id: None, gate_actor: "a", gate_at: "t" };
    let r = create_run(&pool, &nr).await.unwrap().unwrap();
    assert_eq!(r.run_state(), Some(RunState::Queued));
    assert!(items(&pool, r.id).await.unwrap().is_empty());
    assert!(create_run(&pool, &nr).await.unwrap().is_none(), "one open run per event");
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

/// Migration 26 (the P11 fix round): an old pull-request run without a
/// recorded pull request is marked for the lookup (review P11-02); every
/// stored "ran sandboxed" fact is reset (P11-03); an item migration 25
/// marked built without a build check goes back to collected (P11-09).
#[tokio::test]
async fn migration_26_marks_lookups_resets_sandbox_facts_and_rechecks_migrated_items() {
    let dir = tempfile::tempdir().unwrap();
    let pool = db_at_v16(dir.path()).await;
    crate::migrate::migrate_steps(&pool, &MIGRATIONS[..25]).await.unwrap();
    // 1: moved on by migration 25 without a pull request; 2: in review with
    // one; 3: a run of the new code.
    let b = OLD_ROWS.len() as i64 + 100;
    for (id, stage, branch, pr) in [
        (b + 1, "building", Some("nucleus/item-1"), None),
        (b + 2, "in_review", Some("nucleus/item-2"), Some("https://example.com/pull/2")),
        (b + 3, "testing", Some("nucleus/run-3"), None),
    ] {
        sqlx::query(
            "INSERT INTO events (id, source, external_id, kind, title, body, labels_json, state, raw_json, accepted, first_seen_at, last_seen_at)
             VALUES (?1, 'github', 'acme/widget#' || ?1, 'issue', 't', 'b', '[]', 'open', '{}', 1, 't', 't')",
        )
        .bind(id)
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO runs (id, event_id, repo, title, stage, pr_url, branch, base_sha, tests_sandboxed, created_at, updated_at)
             VALUES (?1, ?1, 'acme/widget', 't', ?2, ?3, ?4, 'b', 1, 't', 't')",
        )
        .bind(id)
        .bind(stage)
        .bind(pr)
        .bind(branch)
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO items (run_id, seq, key, kind, title, goal, level, state, head_sha, build_status, build_sandboxed, created_at, updated_at)
             VALUES (?1, 1, 'item-1', 'plan', 't', 'g', 'hard', 'built', 'h', ?2, 1, 't', 't')",
        )
        .bind(id)
        .bind(if id == b + 3 { Some("passed") } else { None })
        .execute(&pool)
        .await
        .unwrap();
    }
    crate::migrate::migrate_steps(&pool, MIGRATIONS).await.unwrap();
    let lookup = |id: i64| {
        let pool = pool.clone();
        async move { publication_lookup(&pool, id).await.unwrap() }
    };
    assert_eq!(lookup(b + 1).await.as_deref(), Some("nucleus/item-1"));
    assert_eq!(lookup(b + 2).await, None, "a recorded pull request");
    assert_eq!(lookup(b + 3).await, None, "a run branch of the new code");
    let facts: Vec<(i64, i64)> =
        sqlx::query_as("SELECT r.tests_sandboxed, i.build_sandboxed FROM runs r JOIN items i ON i.run_id = r.id ORDER BY r.id").fetch_all(&pool).await.unwrap();
    assert!(facts.iter().all(|f| *f == (0, 0)), "every sandboxed fact is reset: {facts:?}");
    let states: Vec<String> = sqlx::query_scalar("SELECT state FROM items WHERE run_id > ?1 ORDER BY run_id").bind(b).fetch_all(&pool).await.unwrap();
    assert_eq!(states, ["collected", "built", "built"], "only the migrated item without a check is checked again");
    let logged: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM item_transitions WHERE from_state = 'built' AND to_state = 'collected' AND reason LIKE 'migration 26%'")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(logged, 1);
}

/// Review P11-03: a "ran sandboxed" fact counts for a merge only when the
/// current sandbox proof recorded it.
#[tokio::test]
async fn a_sandboxed_fact_counts_only_under_the_current_proof_version() {
    let (_d, pool) = crate::work::store::tests::temp_db().await;
    let (ev, _, _) = crate::work::store::upsert_event(&pool, &crate::work::store::tests::issue(3, &["nucleus"], "open")).await.unwrap();
    let r = crate::work::store::tests::new_run(&pool, &ev, "labeled:1").await.unwrap();
    sqlx::query("INSERT INTO items (run_id, seq, key, kind, title, goal, level, state, build_status, build_sandboxed, created_at, updated_at)
                 VALUES (?1, 1, 'a', 'plan', 't', 'g', 'hard', 'built', 'passed', 1, 't', 't')")
        .bind(r.id)
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query("UPDATE runs SET tests_sandboxed = 1 WHERE id = ?1").bind(r.id).execute(&pool).await.unwrap();
    let f = gate_facts(&pool, r.id).await.unwrap();
    assert!(!f.tests_sandboxed && !f.builds_sandboxed, "no proof version: an earlier build's fact");
    let v = crate::work::gates::SANDBOX_PROOF_VERSION;
    sqlx::query("UPDATE runs SET tests_sandbox_rule = ?2 WHERE id = ?1").bind(r.id).bind(v).execute(&pool).await.unwrap();
    sqlx::query("UPDATE items SET build_sandbox_rule = ?2 WHERE run_id = ?1").bind(r.id).bind(v - 1).execute(&pool).await.unwrap();
    let f = gate_facts(&pool, r.id).await.unwrap();
    assert!(f.tests_sandboxed && !f.builds_sandboxed, "an older proof version does not count");
    sqlx::query("UPDATE items SET build_sandbox_rule = ?2 WHERE run_id = ?1").bind(r.id).bind(v).execute(&pool).await.unwrap();
    assert!(gate_facts(&pool, r.id).await.unwrap().builds_sandboxed);
}

/// ADR-049 C1: once a newer build has migrated work.db, a state change of
/// a run or an item by this build is refused inside its own transaction
/// and writes nothing.
#[tokio::test]
async fn c1_a_run_or_item_state_change_is_refused_in_a_newer_work_db() {
    tokio::time::timeout(std::time::Duration::from_secs(30), async {
        let (_d, pool) = temp_db().await;
        let (ev, _, _) = upsert_event(&pool, &issue(1, &["nucleus"], "open")).await.unwrap();
        let r = new_run(&pool, &ev, "labeled:1").await.unwrap();
        sqlx::query("DELETE FROM item_transitions").execute(&pool).await.unwrap();
        sqlx::query("DELETE FROM items").execute(&pool).await.unwrap();
        let mut tx = pool.begin_with("BEGIN IMMEDIATE").await.unwrap();
        let ids = insert_plan_items(&mut tx, r.id, 1, 8, &[it("a", "hard", &[])]).await.unwrap();
        tx.commit().await.unwrap();
        let logged = item_transitions(&pool, ids[0]).await.unwrap().len();
        let newer = SCHEMA.versions().last().unwrap() + 1;
        sqlx::query("INSERT INTO schema_migrations VALUES (?1, 'a newer build', 'now')").bind(newer).execute(&pool).await.unwrap();

        let e = advance_item(&pool, ids[0], ItemState::Waiting, ItemEvent::DependenciesJoined, Who::Code, "deps", vec![]).await.unwrap_err();
        assert_eq!(e.downcast_ref::<crate::migrate::SchemaAhead>().unwrap().unknown, vec![newer]);
        assert_eq!(item(&pool, ids[0]).await.unwrap().state, "waiting");
        assert_eq!(item_transitions(&pool, ids[0]).await.unwrap().len(), logged, "no transition logged");

        let from = r.run_state().unwrap();
        let e = advance_run(&pool, r.id, from, crate::work::run_state::RunEvent::Cancel, Who::Operator, "cancel", vec![], None).await.unwrap_err();
        assert!(e.downcast_ref::<crate::migrate::SchemaAhead>().is_some(), "{e:#}");
        assert_eq!(run(&pool, r.id).await.unwrap().run_state(), Some(from), "the run did not move");
    })
    .await
    .expect("time limit");
}
