//! The rare cases, rule B (operator decision of 2026-11-23): a return with
//! no base at all is closed by code. The primary's rows stay, the returning
//! node's differing rows go to one dated file, one notice is owed through
//! the outbox of closed returns, nothing is asked, and the node then takes
//! clones. Partial evidence keeps today's handling (F8).
use super::*;

/// P has no file whose hash matches Q's take-over (its kept file is gone)
/// and the primary's copy has arrived; `clone_row`: whether P's swarm.db
/// records a clone with Q (partial evidence).
async fn no_base_pair(clone_row: bool) -> Pair {
    let pair = Pair::new(1000).await;
    let p = pair.p.path();
    std::fs::remove_file(p.join(super::super::clone::SENT_DIR).join("node-q/tasks.db")).unwrap();
    std::fs::create_dir_all(p.join(changes::COMPARE_DIR)).unwrap();
    std::fs::copy(pair.q.path().join("memory/tasks.db"), p.join(changes::COMPARE_DIR).join("tasks.db")).unwrap();
    super::super::store::open(p).await.unwrap().close().await;
    if clone_row {
        super::super::store::record(p, "node-q", "tasks.db", "received", 2, Some("x")).await.unwrap();
    }
    // P's own rows written while it served: a new task and a finished one.
    sql(&p.join("memory/tasks.db"), &[&task_row("cccccccccccccccccccccccccccccccc", "done"), "UPDATE tasks SET status = 'done' WHERE id = 'aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa'"]).await;
    pair
}

fn stale_files(ws: &Path) -> Vec<PathBuf> {
    std::fs::read_dir(ws.join(super::super::agent::stale::STALE_DIR))
        .map(|d| d.flatten().map(|e| e.path()).collect())
        .unwrap_or_default()
}

#[tokio::test]
async fn a_return_with_no_base_at_all_asks_nothing_keeps_one_file_owes_one_notice_and_takes_clones() {
    tokio::time::timeout(Duration::from_secs(60), async {
        let pair = no_base_pair(false).await;
        let (p, q) = (pair.p.path(), pair.q.path());
        let local = pair.p_local();
        let sender = direct(&pair);
        let mut ended = false;
        for _ in 0..5 {
            if changes::step(p, &local, &sender, 100).await.unwrap() == Stepped::Ended {
                ended = true;
                break;
            }
        }
        assert!(ended, "the return ends by code");
        // Zero questions: nothing was sent, nothing is held on the primary.
        assert!(sender.sent.lock().unwrap().is_empty(), "no record is sent");
        assert!(super::super::agent::open_records(q).await.unwrap().is_empty(), "nothing waits for the operator");
        // The primary's rows stayed.
        let qdb = q.join("memory/tasks.db");
        assert_eq!(scalar(&qdb, "SELECT COUNT(*) FROM tasks WHERE id = 'cccccccccccccccccccccccccccccccc'").await, 0);
        assert_eq!(scalar(&qdb, "SELECT COUNT(*) FROM tasks WHERE id = 'aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa' AND status = 'running'").await, 1);
        // One file, private, of the closed-return format, with both rows.
        let files = stale_files(p);
        assert_eq!(files.len(), 1, "{files:?}");
        let name = files[0].file_name().unwrap().to_str().unwrap().to_string();
        assert!(name.starts_with("no-base-") && name.ends_with("-node-p.json"), "{name}");
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(std::fs::metadata(&files[0]).unwrap().permissions().mode() & 0o777, 0o600);
        let doc: Value = serde_json::from_slice(&std::fs::read(&files[0]).unwrap()).unwrap();
        let recs = doc["returns"][0]["records"].as_array().unwrap();
        assert_eq!(recs.len(), 2, "{doc}");
        assert!(doc["closed_at"].is_string() && doc["who_wrote"].is_string() && doc["returns"][0]["primary"] == "node-q");
        // One owed notice, with the count and the file's name.
        let owed = super::super::agent::superseded::owed(p).await.unwrap();
        assert_eq!(owed.len(), 1);
        assert_eq!(owed[0].kept, 2);
        assert!(owed[0].key.starts_with("swarm:superseded:node-p:no-base-4-"), "{}", owed[0].key);
        let text = super::super::agent::superseded::text(&owed[0]).unwrap();
        assert!(text.contains("2 record(s)") && text.contains(&name) && text.contains("no common base") && text.contains("{link}"), "{text}");
        // It travels in the report as a closed return's does.
        let status = super::super::notices::local_status(p, &local, &wire::NodeState { working: true, may_be_primary: false, why: vec![], copy: None }).await.unwrap();
        assert_eq!(status.superseded.len(), 1);
        // The node then takes clones.
        assert!(state::returning(p).unwrap().is_none());
        assert_eq!(crate::swarm::receive::check(p, &local, &SystemClock, "tasks.db", "node-q", 4), Ok("tasks.db"));
        assert!(!changes::report_state(p).await.0, "may not be primary before the clone");
        changes::clone_installed(p, "tasks.db");
        assert!(changes::report_state(p).await.0);
    })
    .await
    .expect("time limit");
}

#[tokio::test]
async fn partial_evidence_keeps_todays_handling() {
    tokio::time::timeout(Duration::from_secs(60), async {
        // A clone row with the primary, no matching hash: uncertain, every
        // record for the operator, no file.
        let pair = no_base_pair(true).await;
        let p = pair.p.path();
        let sender = direct(&pair);
        changes::step(p, &pair.p_local(), &sender, 100).await.unwrap();
        assert!(!changes::no_base_at_all(p, "node-q").await.unwrap());
        assert!(!sender.sent.lock().unwrap().is_empty(), "the records are sent as today");
        assert!(stale_files(p).is_empty());
        assert!(super::super::agent::superseded::owed(p).await.unwrap().is_empty());
        assert!(state::returning(p).unwrap().is_some(), "the return goes on");
        // A hash base for the database: not "no base" either.
        let pair = Pair::new(1000).await;
        sql(&pair.p.path().join("memory/tasks.db"), &[&task_row("cccccccccccccccccccccccccccccccc", "done")]).await;
        let sender = direct(&pair);
        changes::step(pair.p.path(), &pair.p_local(), &sender, 100).await.unwrap();
        assert!(stale_files(pair.p.path()).is_empty());
        assert!(!sender.sent.lock().unwrap().is_empty());
    })
    .await
    .expect("time limit");
}

#[tokio::test]
async fn a_return_already_in_progress_is_not_closed_by_the_rule() {
    tokio::time::timeout(Duration::from_secs(60), async {
        let pair = no_base_pair(false).await;
        let p = pair.p.path();
        let sender = direct(&pair);
        // An older build compared and sent a record before this rule.
        std::fs::write(p.join("memory/swarm/return-context-v2.json"), serde_json::to_vec(&("node-q", 4u64)).unwrap()).unwrap();
        let t = changes::take_over_answer(pair.q.path(), "node-p").unwrap();
        let t: wire::TakeOver = wire::open(&pair.kq.public_key_b64(), InstanceKind::Live, &t).unwrap();
        changes::compute(p, "node-p", &t.hashes).await.unwrap();
        let pool = super::super::store::open(p).await.unwrap();
        sqlx::query("UPDATE change_records SET attempted_at = 1 WHERE id = (SELECT id FROM change_records WHERE state = 'open' LIMIT 1)").execute(&pool).await.unwrap();
        pool.close().await;
        assert!(!changes::no_base_at_all(p, "node-q").await.unwrap());
        changes::step(p, &pair.p_local(), &sender, 100).await.unwrap();
        assert!(stale_files(p).is_empty());
    })
    .await
    .expect("time limit");
}

#[tokio::test]
async fn no_differing_row_means_no_file_and_no_notice() {
    tokio::time::timeout(Duration::from_secs(60), async {
        let pair = Pair::new(1000).await;
        let p = pair.p.path();
        std::fs::remove_file(p.join(super::super::clone::SENT_DIR).join("node-q/tasks.db")).unwrap();
        std::fs::create_dir_all(p.join(changes::COMPARE_DIR)).unwrap();
        std::fs::copy(pair.q.path().join("memory/tasks.db"), p.join(changes::COMPARE_DIR).join("tasks.db")).unwrap();
        let sender = direct(&pair);
        let mut ended = false;
        for _ in 0..5 {
            if changes::step(p, &pair.p_local(), &sender, 100).await.unwrap() == Stepped::Ended {
                ended = true;
                break;
            }
        }
        assert!(ended);
        assert!(stale_files(p).is_empty());
        assert!(super::super::agent::superseded::owed(p).await.unwrap().is_empty());
    })
    .await
    .expect("time limit");
}

/// Rule B waits until every database has the primary's copy: while one
/// copy is still on its way, the records of the databases already compared
/// are not sent (a sent record would make the return "in progress" and the
/// rule could no longer close it). Once the last copy is there, the rule
/// closes the return.
#[tokio::test]
async fn the_decision_waits_until_every_database_has_the_primarys_copy() {
    tokio::time::timeout(Duration::from_secs(60), async {
        let pair = no_base_pair(false).await;
        let (p, q) = (pair.p.path(), pair.q.path());
        // A second shared database on both nodes; its copy from Q has not
        // arrived yet.
        schema_into(p, "whatsapp.db").await;
        std::fs::copy(p.join("memory/whatsapp.db"), q.join("memory/whatsapp.db")).unwrap();
        record_take_over(q);
        let local = pair.p_local();
        let sender = direct(&pair);
        let first = changes::step(p, &local, &sender, 100).await.unwrap();
        assert!(changes::wants_copy(p, "whatsapp.db"), "the copy of whatsapp.db is asked for");
        assert!(sender.sent.lock().unwrap().is_empty(), "nothing is sent while a copy is missing: {first:?}");
        assert!(stale_files(p).is_empty());
        // The last copy arrives: the rule closes the return.
        std::fs::copy(q.join("memory/whatsapp.db"), p.join(changes::COMPARE_DIR).join("whatsapp.db")).unwrap();
        let mut ended = false;
        for _ in 0..5 {
            if changes::step(p, &local, &sender, 100).await.unwrap() == Stepped::Ended {
                ended = true;
                break;
            }
        }
        assert!(ended, "the return ends by code");
        assert!(sender.sent.lock().unwrap().is_empty(), "no record is sent");
        assert_eq!(stale_files(p).len(), 1);
        assert_eq!(super::super::agent::superseded::owed(p).await.unwrap().len(), 1);
    })
    .await
    .expect("time limit");
}

/// The primary's copy received into the comparison folder is not a clone
/// with the primary: the receiving side's bookkeeping (the one the
/// `nucleus swarm receive` command runs) writes no `clones` row for it, so
/// it does not count as evidence of a shared base and the rule still
/// closes the return.
#[tokio::test]
async fn a_copy_received_for_the_comparison_is_not_clone_evidence() {
    tokio::time::timeout(Duration::from_secs(60), async {
        let pair = no_base_pair(false).await;
        let (p, q) = (pair.p.path(), pair.q.path());
        // The copy has not arrived yet: the first step asks for it.
        std::fs::remove_file(p.join(changes::COMPARE_DIR).join("tasks.db")).unwrap();
        let local = pair.p_local();
        let sender = direct(&pair);
        changes::step(p, &local, &sender, 100).await.unwrap();
        assert!(changes::wants_copy(p, "tasks.db"));
        // It arrives through the receive path.
        std::fs::copy(q.join("memory/tasks.db"), p.join(changes::COMPARE_DIR).join("tasks.db")).unwrap();
        let into_compare = changes::wants_copy(p, "tasks.db");
        changes::after_receive(p, "node-q", "tasks.db", 4, &"ab".repeat(32), into_compare).await.unwrap();
        assert!(super::super::store::list(p).await.unwrap().is_empty(), "no clone row for a comparison copy");
        let mut ended = false;
        for _ in 0..5 {
            if changes::step(p, &local, &sender, 100).await.unwrap() == Stepped::Ended {
                ended = true;
                break;
            }
        }
        assert!(ended, "the return ends by code");
        assert!(sender.sent.lock().unwrap().is_empty(), "no record is sent");
        assert_eq!(stale_files(p).len(), 1);
        // An installed clone (not for the comparison) is recorded.
        changes::after_receive(p, "node-q", "tasks.db", 4, &"ab".repeat(32), false).await.unwrap();
        assert_eq!(super::super::store::list(p).await.unwrap().len(), 1);
    })
    .await
    .expect("time limit");
}
