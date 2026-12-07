//! Tests of the list on the homelab (ADR-051, "One list on the homelab").
//! Each test names the review finding it covers.
use super::pending::{self, Kind, PendingAdd, Settings, SyncDir};
use super::remote::{self, Added, Offline, Read, Remote, Section};
use super::{add_category, add_with, backup, listing, open_at, open_file, snapshot, NewItem};
use chrono::{DateTime, TimeDelta, Utc};
use std::ffi::OsStr;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

fn new_item(title: &str, category: &str) -> NewItem {
    NewItem {
        category: category.into(),
        title: title.into(),
        description: None,
        source: "cli".into(),
        source_key: None,
        source_url: None,
        due_at: None,
        planned_at: None,
        urgent: None,
    }
}

fn at(text: &str) -> DateTime<Utc> {
    DateTime::parse_from_rfc3339(text).unwrap().to_utc()
}

async fn ledger(dir: &Path) -> sqlx::SqlitePool {
    let db = open_at(&dir.join("attention.db")).await.unwrap();
    add_category(&db, "Home").await.unwrap();
    db
}

fn mode(path: &Path) -> u32 {
    std::fs::metadata(path).unwrap().permissions().mode() & 0o777
}

fn names(dir: &Path) -> Vec<String> {
    let mut found: Vec<String> = match std::fs::read_dir(dir) {
        Ok(entries) => entries.map(|e| e.unwrap().file_name().to_string_lossy().into_owned()).collect(),
        Err(_) => Vec::new(),
    };
    found.sort();
    found
}

/// Keep `add` in the Mac's pending folder, then copy that file into the
/// homelab's folder (standing in for Syncthing).
fn deliver(mac: &SyncDir, homelab: &SyncDir, add: &PendingAdd) {
    pending::keep(mac, add).unwrap();
    pending::private_dir(&homelab.pending()).unwrap();
    let name = add.file_name().unwrap();
    std::fs::copy(mac.pending().join(&name), homelab.pending().join(&name)).unwrap();
}

// ── section 4, point 2: applying the same add twice changes nothing ──────

#[tokio::test]
async fn the_same_change_id_files_one_task_also_when_delivered_twice() {
    let dir = tempfile::tempdir().unwrap();
    let db = ledger(dir.path()).await;
    let (mac, homelab) = (SyncDir::new(dir.path().join("mac")), SyncDir::new(dir.path().join("homelab")));
    let add = PendingAdd::new(new_item("Water the plants", "Home"), Utc::now());
    // The SSH call applied it, its answer was lost: the file stays.
    add_with(&db, add.input.clone(), Some(&add.change_id), add.made_at().unwrap()).await.unwrap();
    deliver(&mac, &homelab, &add);
    let report = pending::apply_pass(&db, &homelab, Utc::now(), &Settings::default()).await.unwrap();
    assert_eq!(report.applied, [add.file_name().unwrap()]);
    // Delivered a second time.
    deliver(&mac, &homelab, &add);
    pending::apply_pass(&db, &homelab, Utc::now(), &Settings::default()).await.unwrap();
    assert_eq!(listing(&db, false).await.unwrap().items.len(), 1);
    assert!(names(&homelab.pending()).is_empty());
    let receipts: i64 = sqlx::query_scalar("SELECT count(*) FROM applied_changes").fetch_one(&db).await.unwrap();
    assert_eq!(receipts, 1);
}

#[tokio::test]
async fn different_payload_with_the_same_change_id_is_preserved_as_failed() {
    let dir = tempfile::tempdir().unwrap();
    let db = ledger(dir.path()).await;
    let sync = SyncDir::new(dir.path().join("sync"));
    let now = Utc::now();
    let mut add = PendingAdd::new(new_item("Pay account A", "Home"), now);
    add_with(&db, add.input.clone(), Some(&add.change_id), add.made_at().unwrap()).await.unwrap();
    add.input.title = "Pay account B".into();
    pending::keep(&sync, &add).unwrap();
    let pass = pending::apply_pass(&db, &sync, now, &Settings::default()).await.unwrap();
    assert!(sync.failed().join(add.file_name().unwrap()).is_file(), "{pass:?}");
}

#[tokio::test]
async fn the_change_id_and_the_task_commit_together() {
    let dir = tempfile::tempdir().unwrap();
    let db = ledger(dir.path()).await;
    sqlx::query("CREATE TRIGGER no_receipt BEFORE INSERT ON applied_changes BEGIN SELECT RAISE(ABORT, 'refused'); END")
        .execute(&db)
        .await
        .unwrap();
    let error = add_with(&db, new_item("A", "Home"), Some("c1"), Utc::now()).await.unwrap_err();
    assert!(format!("{error:#}").contains("refused"));
    assert!(listing(&db, true).await.unwrap().items.is_empty(), "no task without its change id");
}

#[tokio::test]
async fn an_add_repeated_by_hand_within_the_rolling_window_files_one_task() {
    let dir = tempfile::tempdir().unwrap();
    let db = ledger(dir.path()).await;
    // Across an hour boundary: a fixed 10-minute bucket would split these.
    let first = add_with(&db, new_item("Call the bank", "Home"), None, at("2026-12-06T09:59:59Z")).await.unwrap();
    let again = add_with(&db, new_item("Call the bank", "Home"), None, at("2026-12-06T10:00:01Z")).await.unwrap();
    assert_eq!(first.id, again.id);
    let edge = add_with(&db, new_item("Call the bank", "Home"), None, at("2026-12-06T10:09:58Z")).await.unwrap();
    assert_eq!(first.id, edge.id, "9 minutes 59 seconds after the first");
    let later = add_with(&db, new_item("Call the bank", "Home"), None, at("2026-12-06T10:10:01Z")).await.unwrap();
    assert_ne!(first.id, later.id, "10 minutes 2 seconds after the first");
    let other = add_with(&db, new_item("Call the bank today", "Home"), None, at("2026-12-06T10:00:02Z")).await.unwrap();
    assert_ne!(first.id, other.id, "different text is a different task");
    // A retry with a new change id after a lost answer joins the task and
    // records the new id.
    let retried = add_with(&db, new_item("Pay rent", "Home"), Some("a"), at("2026-12-06T12:00:00Z")).await.unwrap();
    let by_hand = add_with(&db, new_item("Pay rent", "Home"), Some("b"), at("2026-12-06T12:03:00Z")).await.unwrap();
    assert_eq!(retried.id, by_hand.id);
}

#[tokio::test]
async fn a_repeat_after_completion_uses_the_original_filing() {
    let dir = tempfile::tempdir().unwrap();
    let db = ledger(dir.path()).await;
    let start = at("2026-12-06T09:59:59Z");
    let input = new_item("Pay rent", "Home");
    let first = add_with(&db, input.clone(), Some("first"), start).await.unwrap();
    let fields = serde_json::json!({"expected_updated_at":first.updated_at,"status":"completed"});
    super::edit(&db, &first.id, super::Edit::parse(&fields).unwrap(), &fields, "cli").await.unwrap();
    let again = add_with(&db, input, Some("retry"), start + TimeDelta::seconds(2)).await.unwrap();
    assert_eq!(first.id, again.id);
}

#[tokio::test]
async fn a_new_add_is_not_acknowledged_as_an_earlier_task_edited_to_match() {
    let dir = tempfile::tempdir().unwrap();
    let db = ledger(dir.path()).await;
    let start = at("2026-12-06T09:59:59Z");
    let first = add_with(&db, new_item("Pay account A", "Home"), Some("first"), start).await.unwrap();
    let fields = serde_json::json!({"expected_updated_at":first.updated_at,"title":"Pay account B"});
    super::edit(&db, &first.id, super::Edit::parse(&fields).unwrap(), &fields, "cli").await.unwrap();
    let second = add_with(&db, new_item("Pay account B", "Home"), Some("second"), start + TimeDelta::seconds(2)).await.unwrap();
    assert_ne!(first.id, second.id);
}

#[tokio::test]
async fn a_long_conflict_filename_does_not_block_the_next_add() {
    let dir = tempfile::tempdir().unwrap();
    let db = ledger(dir.path()).await;
    let sync = SyncDir::new(dir.path().join("sync"));
    let add = PendingAdd::new(new_item("File this task", "Home"), Utc::now());
    pending::keep(&sync, &add).unwrap();
    let name = format!("a.sync-conflict-{}.json", "x".repeat(232));
    std::fs::write(sync.pending().join(name), "conflict evidence").unwrap();
    let pass = pending::apply_pass(&db, &sync, Utc::now(), &Settings::default()).await;
    assert_eq!(listing(&db, false).await.unwrap().items.len(), 1, "{pass:?}");
}

#[tokio::test]
async fn an_open_snapshot_stays_consistent_through_atomic_replacement() {
    let dir = tempfile::tempdir().unwrap();
    let db = ledger(dir.path()).await;
    let sync = SyncDir::new(dir.path().join("sync"));
    let now = Utc::now();
    let max_age = TimeDelta::hours(1);
    snapshot::publish(&db, &sync, now, max_age).await.unwrap();
    let (before, original) = snapshot::open(&sync.snapshot()).await.unwrap();
    add_with(&db, new_item("New since the copy", "Home"), None, now).await.unwrap();
    snapshot::publish(&db, &sync, now + TimeDelta::seconds(1), max_age).await.unwrap();
    let (after, replacement) = snapshot::open(&sync.snapshot()).await.unwrap();
    assert_ne!(original.content_sha256, replacement.content_sha256);
    assert!(listing(&before, false).await.unwrap().items.is_empty());
    assert_eq!(listing(&after, false).await.unwrap().items.len(), 1);
    assert_eq!(names(&sync.snapshot_dir()), ["attention.db"]);
}

#[tokio::test]
async fn a_partial_final_file_is_quarantined_and_a_partial_temporary_file_is_ignored() {
    let dir = tempfile::tempdir().unwrap();
    let db = ledger(dir.path()).await;
    let sync = SyncDir::new(dir.path().join("sync"));
    pending::private_dir(&sync.pending()).unwrap();
    let now = Utc::now();
    let name = PendingAdd::new(new_item("Partial", "Home"), now).file_name().unwrap();
    let temporary = format!(".syncthing.{name}.tmp");
    let partial = b"{\"needs_me_pending\":1,";
    std::fs::write(sync.pending().join(&name), partial).unwrap();
    std::fs::write(sync.pending().join(&temporary), partial).unwrap();
    let pass = pending::apply_pass(&db, &sync, now, &Settings::default()).await.unwrap();
    assert!(pass.applied.is_empty());
    assert_eq!(pass.failed.len(), 1);
    assert_eq!(pass.problems, 1);
    assert_eq!(names(&sync.pending()), [temporary, "failed".to_owned()]);
    assert_eq!(std::fs::read(sync.failed().join(&name)).unwrap(), partial);
    assert!(sync.failed().join(format!("{name}.reason.txt")).is_file());
}

#[tokio::test]
async fn simultaneous_agent_writes_and_pending_delivery_share_the_ledger() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("attention.db");
    let job = ledger(dir.path()).await;
    let agent_one = open_file(&path, false).await.unwrap();
    let agent_two = open_file(&path, false).await.unwrap();
    let sync = SyncDir::new(dir.path().join("sync"));
    let now = Utc::now();
    let pending_add = PendingAdd::new(new_item("One request on two routes", "Home"), now);
    pending::keep(&sync, &pending_add).unwrap();
    let settings = Settings::default();
    let (one, two, pass) = tokio::join!(
        add_with(&agent_one, pending_add.input.clone(), Some(&pending_add.change_id), pending_add.made_at().unwrap()),
        add_with(&agent_two, new_item("Independent request", "Home"), None, now),
        pending::apply_pass(&job, &sync, now, &settings),
    );
    one.unwrap();
    two.unwrap();
    assert_eq!(pass.unwrap().applied, [pending_add.file_name().unwrap()]);
    assert_eq!(listing(&job, false).await.unwrap().items.len(), 2);
    assert_eq!(sqlx::query_scalar::<_, String>("PRAGMA journal_mode").fetch_one(&job).await.unwrap(), "wal");
}

#[tokio::test]
async fn restore_dry_run_checks_unique_indexes_before_approving_a_copy() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("attention.db");
    let db = ledger(dir.path()).await;
    let now = Utc::now();
    for key in ["a", "b"] {
        let mut input = new_item("Same title", "Home");
        input.source_key = Some(key.into());
        add_with(&db, input, None, now).await.unwrap();
    }
    let backups = backup::backup_dir(&path);
    let copy = backup::write_backup(&db, &backups, now).await.unwrap();
    sqlx::query("UPDATE attention_items SET title = source_key").execute(&db).await.unwrap();
    sqlx::query("CREATE UNIQUE INDEX unique_title ON attention_items(title)").execute(&db).await.unwrap();
    let dry_run = backup::restore(&db, &path, &copy, &backups, true, false).await;
    let real_error = backup::restore(&db, &path, &copy, &backups, false, false).await.unwrap_err();
    assert!(format!("{real_error:#}").contains("UNIQUE constraint failed"));
    assert!(dry_run.is_err(), "{dry_run:?}");
}

// ── section 4, point 3: an unknown category waits, then fails ────────────

#[tokio::test]
async fn an_add_with_a_category_the_homelab_does_not_have_yet_waits_then_fails() {
    let dir = tempfile::tempdir().unwrap();
    let db = ledger(dir.path()).await;
    let (mac, homelab) = (SyncDir::new(dir.path().join("mac")), SyncDir::new(dir.path().join("homelab")));
    let settings = Settings { category_wait: TimeDelta::hours(24) };
    let start = Utc::now();
    let garden = PendingAdd::new(new_item("Plant seeds", "Garden"), start);
    let trips = PendingAdd::new(new_item("Book hotel", "Trips"), start + TimeDelta::seconds(1));
    deliver(&mac, &homelab, &garden);
    deliver(&mac, &homelab, &trips);
    let first = pending::apply_pass(&db, &homelab, start, &settings).await.unwrap();
    assert_eq!(first.waiting.len(), 2, "not refused on first contact: {first:?}");
    // The category arrives within the wait: the add is applied.
    add_category(&db, "Garden").await.unwrap();
    let second = pending::apply_pass(&db, &homelab, start + TimeDelta::hours(2), &settings).await.unwrap();
    assert_eq!(second.applied, [garden.file_name().unwrap()]);
    // Waiting 10 minutes is reported once.
    assert_eq!(second.problems, 1);
    // The other never gets its category: failed with a reason and a problem.
    let last = pending::apply_pass(&db, &homelab, start + TimeDelta::hours(25), &settings).await.unwrap();
    assert_eq!(last.failed.len(), 1);
    assert!(last.failed[0].1.contains("category not found: Trips"), "{last:?}");
    let reason = std::fs::read_to_string(homelab.failed().join(format!("{}.reason.txt", trips.file_name().unwrap()))).unwrap();
    assert!(reason.contains("within 24 hours"));
    let kinds: Vec<String> = pending::problems(&db, false).await.unwrap().into_iter().map(|p| p.kind).collect();
    assert_eq!(kinds, ["pending-waiting", "failed-file"]);
}

// ── section 4, point 1: a non-refusal error never deletes the only copy ──

#[tokio::test]
async fn a_busy_ledger_leaves_the_pending_file_for_the_next_pass() {
    let dir = tempfile::tempdir().unwrap();
    let db = ledger(dir.path()).await;
    let (mac, homelab) = (SyncDir::new(dir.path().join("mac")), SyncDir::new(dir.path().join("homelab")));
    let add = PendingAdd::new(new_item("Renew passport", "Home"), Utc::now());
    deliver(&mac, &homelab, &add);
    sqlx::query("CREATE TRIGGER busy BEFORE INSERT ON attention_items BEGIN SELECT RAISE(ABORT, 'database is locked'); END")
        .execute(&db)
        .await
        .unwrap();
    let report = pending::apply_pass(&db, &homelab, Utc::now(), &Settings::default()).await.unwrap();
    assert_eq!(report.waiting.len(), 1);
    assert_eq!(names(&homelab.pending()), [add.file_name().unwrap()]);
    sqlx::query("DROP TRIGGER busy").execute(&db).await.unwrap();
    let report = pending::apply_pass(&db, &homelab, Utc::now(), &Settings::default()).await.unwrap();
    assert_eq!(report.applied.len(), 1);
}

// ── section 4, point 4: names, conflict copies and failed/ evidence ──────

#[test]
fn only_the_programs_own_names_are_adds() {
    let add = PendingAdd::new(new_item("A", "Home"), at("2026-12-06T10:00:00.123456Z"));
    let name = add.file_name().unwrap();
    assert_eq!(name.len(), 68);
    assert_eq!(
        pending::classify(OsStr::new(&name)),
        Kind::Add { at: at("2026-12-06T10:00:00.123456Z"), change_id: add.change_id.clone() }
    );
    let stem = name.trim_end_matches(".json");
    for other in [
        format!(".{name}.123.tmp"),
        format!(".syncthing.{name}.tmp"),
        format!("~syncthing~{name}.tmp"),
        "notes.json".into(),
        name.to_uppercase(),
        // A non-ASCII character across the byte positions the parser reads.
        format!("add-2026120éT100000123456Z-{}.json", add.change_id),
        format!("{stem}x.json"),
    ] {
        assert_eq!(pending::classify(OsStr::new(&other)), Kind::Other, "{other}");
    }
    assert_eq!(
        pending::classify(OsStr::new(&format!("{stem}.sync-conflict-20261206-100000-ABCDEFG.json"))),
        Kind::ConflictCopy
    );
    use std::os::unix::ffi::OsStrExt;
    assert_eq!(pending::classify(OsStr::from_bytes(b"add-\xff\xfe.json")), Kind::Other);
}

#[tokio::test]
async fn conflict_copies_odd_names_and_mismatched_files_never_apply_and_never_stop_the_pass() {
    let dir = tempfile::tempdir().unwrap();
    let db = ledger(dir.path()).await;
    let (mac, homelab) = (SyncDir::new(dir.path().join("mac")), SyncDir::new(dir.path().join("homelab")));
    let good = PendingAdd::new(new_item("Good", "Home"), Utc::now());
    deliver(&mac, &homelab, &good);
    let copy = PendingAdd::new(new_item("Copy", "Home"), Utc::now());
    let conflict = format!("{}.sync-conflict-20261206-100000-ABCDEFG.json", copy.file_name().unwrap().trim_end_matches(".json"));
    std::fs::write(homelab.pending().join(&conflict), serde_json::to_vec(&copy).unwrap()).unwrap();
    // A file whose content names another change id than its name.
    let other = PendingAdd::new(new_item("Mismatch", "Home"), Utc::now());
    let mut wrong = other.clone();
    wrong.change_id = uuid::Uuid::new_v4().to_string();
    std::fs::write(homelab.pending().join(other.file_name().unwrap()), serde_json::to_vec(&wrong).unwrap()).unwrap();
    use std::os::unix::ffi::OsStrExt;
    // Linux file systems accept a name that is not UTF-8; macOS refuses it.
    let _ = std::fs::write(homelab.pending().join(OsStr::from_bytes(b"add-\xff.json")), b"{}");
    std::fs::write(homelab.pending().join("add-2026120éT100000123456Z-x.json"), b"{}").unwrap();
    std::fs::write(homelab.pending().join(".tmp-file.tmp"), b"partial").unwrap();
    let report = pending::apply_pass(&db, &homelab, Utc::now(), &Settings::default()).await.unwrap();
    assert_eq!(report.applied, [good.file_name().unwrap()]);
    assert_eq!(report.failed.len(), 2, "{report:?}");
    let titles: Vec<String> = listing(&db, false).await.unwrap().items.into_iter().map(|i| i.title).collect();
    assert_eq!(titles, ["Good"]);
    assert!(names(&homelab.failed()).contains(&format!("{conflict}.reason.txt")));
    // The odd names are left alone.
    assert!(names(&homelab.pending()).contains(&".tmp-file.tmp".to_owned()));
    assert_eq!(pending::problems(&db, false).await.unwrap().len(), 2);
}

#[tokio::test]
async fn evidence_in_failed_is_never_overwritten_and_always_reported() {
    let dir = tempfile::tempdir().unwrap();
    let db = ledger(dir.path()).await;
    let homelab = SyncDir::new(dir.path().join("homelab"));
    pending::private_dir(&homelab.pending()).unwrap();
    let add = PendingAdd::new(new_item("A", "Home"), Utc::now());
    let name = add.file_name().unwrap();
    std::fs::write(homelab.pending().join(&name), b"first broken body").unwrap();
    pending::apply_pass(&db, &homelab, Utc::now(), &Settings::default()).await.unwrap();
    std::fs::write(homelab.pending().join(&name), b"second broken body").unwrap();
    pending::apply_pass(&db, &homelab, Utc::now(), &Settings::default()).await.unwrap();
    let stem = name.trim_end_matches(".json");
    assert_eq!(std::fs::read(homelab.failed().join(&name)).unwrap(), b"first broken body");
    assert_eq!(std::fs::read(homelab.failed().join(format!("{stem}.1.json"))).unwrap(), b"second broken body");
    assert_eq!(mode(&homelab.failed().join(&name)), 0o600);
    // Each physical file has its own problem.
    assert_eq!(pending::problems(&db, false).await.unwrap().len(), 2);
    // A file that reached failed/ without its record (a pass stopped after
    // the move) gets one on the next pass.
    std::fs::write(homelab.failed().join("add-moved-by-hand.json"), b"x").unwrap();
    let report = pending::apply_pass(&db, &homelab, Utc::now(), &Settings::default()).await.unwrap();
    assert_eq!(report.problems, 1);
}

// ── section 4, point 5: the snapshot ──────────────────────────────────────

#[tokio::test]
async fn the_snapshot_is_published_by_rename_and_read_without_writing_into_the_folder() {
    let dir = tempfile::tempdir().unwrap();
    let db = ledger(dir.path()).await;
    let sync = SyncDir::new(dir.path().join("sync"));
    add_with(&db, new_item("Snapshot me", "Home"), None, Utc::now()).await.unwrap();
    let now = Utc::now();
    let first = snapshot::publish(&db, &sync, now, TimeDelta::hours(1)).await.unwrap();
    assert!(first.is_some());
    assert_eq!(names(&sync.snapshot_dir()), ["attention.db"], "no temporary file is left");
    assert_eq!(mode(&sync.snapshot()), 0o600);
    // Unchanged content within the maximum age: not published again.
    assert!(snapshot::publish(&db, &sync, now + TimeDelta::minutes(5), TimeDelta::hours(1)).await.unwrap().is_none());
    // Older than the maximum age: published again.
    assert!(snapshot::publish(&db, &sync, now + TimeDelta::minutes(61), TimeDelta::hours(1)).await.unwrap().is_some());
    let (copy, info) = snapshot::open(&sync.snapshot()).await.unwrap();
    let titles: Vec<String> = listing(&copy, false).await.unwrap().items.into_iter().map(|i| i.title).collect();
    assert_eq!(titles, ["Snapshot me"]);
    assert!(!info.taken_at.is_empty());
    assert!(sqlx::query("INSERT INTO categories VALUES ('X')").execute(&copy).await.is_err());
    copy.close().await;
    assert_eq!(names(&sync.snapshot_dir()), ["attention.db"], "the read created no file");
}

#[tokio::test]
async fn a_damaged_or_incomplete_snapshot_is_replaced() {
    let dir = tempfile::tempdir().unwrap();
    let db = ledger(dir.path()).await;
    let sync = SyncDir::new(dir.path().join("sync"));
    let now = Utc::now();
    snapshot::publish(&db, &sync, now, TimeDelta::hours(1)).await.unwrap();
    // Not a database at all.
    std::fs::write(sync.snapshot(), b"not a database").unwrap();
    assert!(snapshot::open(&sync.snapshot()).await.is_err());
    assert!(snapshot::publish(&db, &sync, now, TimeDelta::hours(1)).await.unwrap().is_some());
    snapshot::open(&sync.snapshot()).await.unwrap().0.close().await;
    // Readable metadata, a ledger table missing.
    {
        let copy = crate::db::open_own_copy(&sync.snapshot()).await.unwrap();
        sqlx::query("DROP TABLE holidays").execute(&copy).await.unwrap();
        copy.close().await;
    }
    assert!(snapshot::open(&sync.snapshot()).await.is_err());
    assert!(snapshot::publish(&db, &sync, now, TimeDelta::hours(1)).await.unwrap().is_some());
    snapshot::open(&sync.snapshot()).await.unwrap().0.close().await;
}

#[tokio::test]
async fn the_digest_tells_text_from_numbers_and_null_from_empty() {
    let dir = tempfile::tempdir().unwrap();
    let one = open_at(&dir.path().join("one.db")).await.unwrap();
    let two = open_at(&dir.path().join("two.db")).await.unwrap();
    for (db, value) in [(&one, "''"), (&two, "NULL")] {
        add_category(db, "Home").await.unwrap();
        sqlx::query(&format!(
            "INSERT INTO attention_items(id,category,title,description,source,status,owner,priority,created_at,updated_at)
             VALUES ('x','Home','T',{value},'s','open','operator','normal','1','1')"
        ))
        .execute(db)
        .await
        .unwrap();
    }
    let (a, b) = (snapshot::digest(&one, None).await.unwrap(), snapshot::digest(&two, None).await.unwrap());
    assert_ne!(a.tables["attention_items"].sha256, b.tables["attention_items"].sha256);
    assert_eq!(a.tables["categories"], b.tables["categories"]);
    assert!(snapshot::digest(&one, Some(&["missing"])).await.is_err());
}

// ── section 4, point 6: backups and restore ──────────────────────────────

#[tokio::test]
async fn backups_keep_48_hourly_and_30_daily_and_a_future_copy_does_not_stop_them() {
    let dir = tempfile::tempdir().unwrap();
    let backups = dir.path().join("backups");
    std::fs::create_dir(&backups).unwrap();
    let start = at("2026-10-01T00:00:00Z");
    for hour in 0..(24 * 40) {
        let time = start + TimeDelta::hours(hour);
        std::fs::write(backups.join(format!("attention-{}.db", time.format("%Y%m%dT%H%M%SZ"))), b"").unwrap();
    }
    std::fs::write(backups.join("attention-pre-restore-20261001T000000Z.db"), b"").unwrap();
    backup::prune(&backups, 48, 30).unwrap();
    let kept = backup::copies(&backups).unwrap();
    // 48 newest hours span two days; 28 older days keep one copy each.
    assert_eq!(kept.len(), 48 + 28);
    assert!(backups.join("attention-pre-restore-20261001T000000Z.db").exists());
    let now = start + TimeDelta::hours(24 * 40 - 1) + TimeDelta::minutes(30);
    assert!(!backup::due(&backups, now, TimeDelta::hours(1)).unwrap());
    // The clock was set back: a copy dated in the future does not count.
    assert!(backup::due(&backups, start - TimeDelta::days(1), TimeDelta::hours(1)).unwrap());
}

#[tokio::test]
async fn a_restore_brings_back_the_rows_and_saves_the_state_before_it() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("data/attention.db");
    let db = open_file(&path, true).await.unwrap();
    add_category(&db, "Home").await.unwrap();
    add_with(&db, new_item("Before", "Home"), None, Utc::now()).await.unwrap();
    let backups = backup::backup_dir(&path);
    let copy = backup::write_backup(&db, &backups, Utc::now()).await.unwrap();
    add_with(&db, new_item("After", "Home"), None, Utc::now()).await.unwrap();
    let dry = backup::restore(&db, &path, &copy, &backups, true, false).await.unwrap();
    assert_eq!((dry.current_open_items, dry.copy_open_items, dry.restored), (2, 1, false));
    assert_eq!(listing(&db, false).await.unwrap().items.len(), 2, "a dry run changes nothing");
    let done = backup::restore(&db, &path, &copy, &backups, false, false).await.unwrap();
    assert!(done.restored);
    let titles: Vec<String> = listing(&db, false).await.unwrap().items.into_iter().map(|i| i.title).collect();
    assert_eq!(titles, ["Before"]);
    let saved = PathBuf::from(done.saved_before_restore.unwrap());
    let back = backup::restore(&db, &path, &saved, &backups, false, false).await.unwrap();
    assert_eq!(back.current_open_items, 2, "the saved state brings back the later add");
}

#[tokio::test]
async fn a_restore_dry_run_refuses_a_copy_with_other_columns() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("data/attention.db");
    let db = open_file(&path, true).await.unwrap();
    let backups = backup::backup_dir(&path);
    let copy = backup::write_backup(&db, &backups, Utc::now()).await.unwrap();
    {
        let changed = crate::db::open_own_copy(&copy).await.unwrap();
        sqlx::query("ALTER TABLE categories RENAME COLUMN name TO label").execute(&changed).await.unwrap();
        changed.close().await;
    }
    let error = backup::restore(&db, &path, &copy, &backups, true, false).await.unwrap_err();
    assert!(format!("{error:#}").contains("categories: the ledger has"), "{error:#}");
}

#[tokio::test]
async fn a_restore_is_refused_while_the_job_runs_unless_told() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("data/attention.db");
    let db = open_file(&path, true).await.unwrap();
    let backups = backup::backup_dir(&path);
    let copy = backup::write_backup(&db, &backups, Utc::now()).await.unwrap();
    let job = backup::try_job_lock(&path).unwrap().expect("the lock is free");
    let error = backup::restore(&db, &path, &copy, &backups, true, false).await.unwrap_err();
    assert!(format!("{error:#}").contains("the homelab job is running"));
    backup::restore(&db, &path, &copy, &backups, true, true).await.unwrap();
    assert!(backup::try_job_lock(&path).unwrap().is_none(), "a second job cannot start");
    drop(job);
}

// ── section 4, point 8: settings, modes, literal paths ────────────────────

#[test]
fn the_settings_fall_back_to_local_only_without_any_needs_me_section() {
    let dir = tempfile::tempdir().unwrap();
    let toml = dir.path().join("nucleus.toml");
    let load = |text: &str| {
        std::fs::write(&toml, text).unwrap();
        remote::load_section(dir.path())
    };
    assert_eq!(load("[home]\nwidgets = [\n").unwrap().mode, remote::Mode::Local, "no section");
    assert_eq!(load("# needs_me = remote\n[home\n").unwrap().mode, remote::Mode::Local, "only a comment");
    for text in [
        "[needs_me]\nmode = \"remote\"\n[broken\n",
        "[\"needs_me\"]\nmode = \"remote\"\n[broken\n",
        "[ 'needs_me' ]\nmode = \"remote\"\n[broken\n",
        "needs_me = { mode = \"remote\" }\n[broken\n",
        "needs_me.mode = \"remote\"\n[broken\n",
    ] {
        assert!(load(text).is_err(), "{text}");
    }
    assert_eq!(
        load("[needs_me]\nmode = \"remote\"\nssh_host = \"h\"\nprogram = \"/p\"\nsync_dir = \"/s\"\n").unwrap().mode,
        remote::Mode::Remote
    );
}

#[test]
fn the_call_deadline_stays_below_freedesks_limits() {
    let section = |call: u64| Section {
        mode: remote::Mode::Remote,
        ssh_host: Some("h".into()),
        program: Some("/p".into()),
        sync_dir: Some("/s".into()),
        call_timeout_secs: call,
        connect_timeout_secs: 2,
        ssh_program: "ssh".into(),
        run_as: String::new(),
    };
    assert!(Remote::from_section(section(8)).is_err());
    assert!(Remote::from_section(section(6)).is_ok());
    assert!(Remote::from_section(section(2)).is_err(), "connect must be below the call deadline");
}

#[tokio::test]
async fn files_and_folders_are_private_also_when_they_existed() {
    let dir = tempfile::tempdir().unwrap();
    let sync = SyncDir::new(dir.path().join("sync"));
    std::fs::create_dir_all(sync.pending()).unwrap();
    std::fs::set_permissions(sync.pending(), std::fs::Permissions::from_mode(0o755)).unwrap();
    let add = PendingAdd::new(new_item("A", "Home"), Utc::now());
    let file = pending::keep(&sync, &add).unwrap();
    assert_eq!((mode(&sync.pending()), mode(&file)), (0o700, 0o600));
    let path = dir.path().join("data/attention.db");
    open_file(&path, true).await.unwrap().close().await;
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
    open_file(&path, false).await.unwrap().close().await;
    assert_eq!(mode(&path), 0o600);
}

#[tokio::test]
async fn the_database_path_is_literal_and_never_created_by_mistake() {
    let dir = tempfile::tempdir().unwrap();
    let literal = dir.path().join("ledger%20copy.db");
    let decoded = dir.path().join("ledger copy.db");
    assert!(open_file(&literal, false).await.is_err(), "missing and not init");
    assert!(!literal.exists());
    open_file(&literal, true).await.unwrap().close().await;
    assert!(literal.exists() && !decoded.exists());
    assert!(open_file(&dir.path().join("memory/attention.db"), true).await.is_err());
}

// ── section 4, points 1 and 7: the Mac's add and the call deadline ──────

/// A stand-in for `ssh`: records the pending folder at the time of the call
/// in `seen`, then runs `body` (shell text that prints the reply; `$ID` is
/// the change id of an add).
fn fake_ssh(dir: &Path, sync: &SyncDir, body: &str) -> String {
    let script = dir.join("ssh");
    let seen = dir.join("seen");
    std::fs::write(
        &script,
        format!(
            "#!/bin/sh\nfor last; do :; done\ncat > /dev/null\nls '{}' > '{}' 2>/dev/null\nID=$(printf '%s' \"$last\" | sed -n \"s/.*'--change-id' '\\([^']*\\)'.*/\\1/p\")\n{body}\n",
            sync.pending().display(),
            seen.display()
        ),
    )
    .unwrap();
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
    script.display().to_string()
}

fn remote_with(ssh: String, sync: &SyncDir, call: u64) -> Remote {
    Remote::from_section(Section {
        mode: remote::Mode::Remote,
        ssh_host: Some("homelab-test".into()),
        program: Some("/needs-me".into()),
        sync_dir: Some(sync.root.clone()),
        call_timeout_secs: call,
        connect_timeout_secs: 1,
        ssh_program: ssh,
        run_as: String::new(),
    })
    .unwrap()
}

const ITEM: &str = r#"{"id":"t1","category":"Home","title":"A","description":null,"source":"cli","source_key":null,"source_url":null,"status":"open","owner":"operator","priority":"normal","due_at":null,"planned_at":null,"deferred_until":null,"completed_at":null,"created_at":"x","updated_at":"x","blocked_by":null,"series_id":null,"holiday":null}"#;

#[tokio::test]
async fn the_mac_keeps_an_add_before_the_call_and_deletes_it_only_on_an_answer_about_it() {
    let dir = tempfile::tempdir().unwrap();
    let sync = SyncDir::new(dir.path().join("sync"));
    let reply = |status: &str, extra: &str| {
        format!("printf '%s' '{{\"needs_me_reply\":1,\"status\":\"{status}\"{extra}}}'")
    };
    // Confirmed with the same change id: deleted, and the file existed
    // during the call.
    let ok = remote_with(fake_ssh(dir.path(), &sync, &format!(
        "cat <<EOF\n{{\"needs_me_reply\":1,\"status\":\"ok\",\"change_id\":\"$ID\",\"result\":{ITEM}}}\nEOF"
    )), &sync, 4);
    assert!(matches!(ok.add(new_item("A", "Home")).await.unwrap(), Added::Filed(_)));
    assert_eq!(std::fs::read_to_string(dir.path().join("seen")).unwrap().lines().count(), 1);
    assert!(names(&sync.pending()).is_empty());
    // An answer about another change: kept.
    let other = remote_with(fake_ssh(dir.path(), &sync, &reply("ok", &format!(",\"change_id\":\"other\",\"result\":{ITEM}"))), &sync, 4);
    assert!(matches!(other.add(new_item("B", "Home")).await.unwrap(), Added::Kept(..)));
    // A homelab error that is not a refusal of the input (the database
    // moved away): kept.
    let missing = remote_with(fake_ssh(dir.path(), &sync, &reply("error", ",\"error\":\"there is no ledger at /x\"")), &sync, 4);
    assert!(matches!(missing.add(new_item("C", "Home")).await.unwrap(), Added::Kept(..)));
    // SSH cannot connect: kept.
    let down = remote_with(fake_ssh(dir.path(), &sync, "echo 'ssh: connect to host: Connection refused' >&2; exit 255"), &sync, 4);
    assert!(matches!(down.add(new_item("D", "Home")).await.unwrap(), Added::Kept(..)));
    // An answer that is not the program's reply: kept.
    let garbage = remote_with(fake_ssh(dir.path(), &sync, "echo hello"), &sync, 4);
    assert!(matches!(garbage.add(new_item("E", "Home")).await.unwrap(), Added::Kept(..)));
    assert_eq!(names(&sync.pending()).len(), 4);
    // A clear refusal of the input: deleted, and an error.
    let refused = remote_with(fake_ssh(dir.path(), &sync, &reply("refused", ",\"error\":\"category not found: Nope\"")), &sync, 4);
    let error = refused.add(new_item("F", "Nope")).await.unwrap_err();
    assert!(error.to_string().contains("category not found"));
    assert_eq!(names(&sync.pending()).len(), 4);
    // Input the Mac can check itself is refused before anything is kept.
    assert!(refused.add(new_item(" ", "Home")).await.is_err());
    assert_eq!(names(&sync.pending()).len(), 4);
}

#[tokio::test]
async fn a_slow_homelab_costs_one_deadline_and_the_read_comes_from_the_snapshot() {
    let dir = tempfile::tempdir().unwrap();
    let db = ledger(dir.path()).await;
    let sync = SyncDir::new(dir.path().join("sync"));
    add_with(&db, new_item("From the copy", "Home"), None, Utc::now()).await.unwrap();
    let published = snapshot::publish(&db, &sync, Utc::now(), TimeDelta::hours(1)).await.unwrap().unwrap();
    let slow = remote_with(fake_ssh(dir.path(), &sync, "sleep 30"), &sync, 2);
    let kept = PendingAdd::new(new_item("Kept offline", "Home"), Utc::now());
    pending::keep(&sync, &kept).unwrap();
    let started = std::time::Instant::now();
    let viewed = slow.read(&Read::List { history: false }).await.unwrap();
    assert!(started.elapsed() < std::time::Duration::from_secs(4), "{:?}", started.elapsed());
    assert_eq!(viewed.origin.source, "snapshot");
    assert_eq!(viewed.origin.taken_at.as_deref(), Some(published.taken_at.as_str()));
    assert!(viewed.origin.note.as_deref().unwrap().contains("copy of the list from"));
    assert_eq!(viewed.value["items"][0]["title"], "From the copy");
    // The pending add is in its own block, not in the list.
    assert_eq!(viewed.pending.label, "pending, not yet on the list");
    assert_eq!(viewed.pending.adds[0].title.as_deref(), Some("Kept offline"));
    assert_eq!(viewed.value["items"].as_array().unwrap().len(), 1);
    let output = viewed.into_output();
    assert_eq!(output["origin"]["source"], "snapshot");
    // Any other write is refused with one plain message.
    let error = slow.write(&["edit".into(), "t1".into()], "{}").await.unwrap_err();
    assert!(error.is::<Offline>());
    assert!(error.to_string().starts_with("The homelab is not reachable (no answer within 2 s). The change was not made."));
    assert!(!error.to_string().contains('\n'));
    // An add already applied (its id is in the copy) is not shown as pending.
    add_with(&db, kept.input.clone(), Some(&kept.change_id), kept.made_at().unwrap()).await.unwrap();
    snapshot::publish(&db, &sync, Utc::now(), TimeDelta::hours(1)).await.unwrap();
    let viewed = slow.read(&Read::List { history: false }).await.unwrap();
    assert!(viewed.pending.adds.is_empty());
}
