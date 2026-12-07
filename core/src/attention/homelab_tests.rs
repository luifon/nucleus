//! Tests of the list on the homelab (ADR-051, "One list on the homelab").
//! Each test names the review finding it covers.
use super::pending::{self, Kind, PendingAdd, Settings, SyncDir};
use super::remote::{self, Added, NotConfirmed, Offline, Read, Remote, Section};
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

#[tokio::test]
async fn two_connections_replaying_the_same_edit_get_one_result_and_one_event() {
    let dir = tempfile::tempdir().unwrap();
    let first = ledger(dir.path()).await;
    let second = open_at(&dir.path().join("attention.db")).await.unwrap();
    let task = super::add(&first, new_item("Pay bill", "Home")).await.unwrap();
    let body = serde_json::json!({"expected_updated_at": task.updated_at, "status": "completed"});
    let (a, b) = tokio::join!(
        edit_op(&first, &task.id, body.clone(), Some("same-edit")),
        edit_op(&second, &task.id, body, Some("same-edit")),
    );
    assert_eq!(a.unwrap(), b.unwrap());
    assert_eq!(updates(&first, &task.id).await, 1);
}

#[tokio::test]
async fn separately_queued_adds_with_the_same_fields_keep_both_operation_ids() {
    let dir = tempfile::tempdir().unwrap();
    let db = ledger(dir.path()).await;
    let sync = SyncDir::new(dir.path().join("sync"));
    let now = Utc::now();
    let first = PendingAdd::new(new_item("Call the supplier", "Home"), now);
    let second = PendingAdd::new(first.input.clone(), now + TimeDelta::minutes(1));
    pending::keep(&sync, &first).unwrap();
    pending::keep(&sync, &second).unwrap();
    let pass = pending::apply_pass(&db, &sync, now + TimeDelta::minutes(2), &Settings::default()).await.unwrap();
    assert_eq!(pass.applied.len(), 2);
    assert_eq!(listing(&db, true).await.unwrap().items.len(), 2);
}

#[test]
fn a_fully_escaped_remote_key_in_broken_toml_does_not_select_local_mode() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("nucleus.toml"),
        r#"["\u006ee\u0065ds_me"]
mode = "remote"
[broken
"#,
    )
    .unwrap();
    assert!(remote::load_section(dir.path()).is_err());
}

#[tokio::test]
async fn a_truncated_backup_does_not_suppress_the_hourly_backup() {
    let dir = tempfile::tempdir().unwrap();
    let db = ledger(dir.path()).await;
    let backups = dir.path().join("backups");
    let now = at("2026-12-07T03:00:00Z");
    let copy = backup::write_backup(&db, &backups, now).await.unwrap();
    std::fs::OpenOptions::new().write(true).open(copy).unwrap().set_len(512).unwrap();
    assert!(backup::due(&backups, now + TimeDelta::minutes(15), TimeDelta::hours(1)).unwrap());
}

#[tokio::test]
async fn an_old_pending_payload_without_an_id_is_preserved_in_failed() {
    let dir = tempfile::tempdir().unwrap();
    let db = ledger(dir.path()).await;
    let sync = SyncDir::new(dir.path().join("sync"));
    let mut payload = serde_json::to_value(PendingAdd::new(new_item("Old queued task", "Home"), Utc::now())).unwrap();
    let add: PendingAdd = serde_json::from_value(payload.clone()).unwrap();
    payload.as_object_mut().unwrap().remove("change_id");
    let name = add.file_name().unwrap();
    let bytes = serde_json::to_vec(&payload).unwrap();
    std::fs::create_dir_all(sync.pending()).unwrap();
    std::fs::write(sync.pending().join(&name), &bytes).unwrap();

    let pass = pending::apply_pass(&db, &sync, Utc::now(), &Settings::default()).await.unwrap();
    assert_eq!(pass.failed[0].0, name);
    assert_eq!(std::fs::read(sync.failed().join(name)).unwrap(), bytes);
    assert_eq!(pending::problems(&db, false).await.unwrap().len(), 1);
    assert!(listing(&db, true).await.unwrap().items.is_empty());
}

#[tokio::test]
async fn export_copies_uncheckpointed_rows_and_fences_a_preopened_writer() {
    let dir = tempfile::tempdir().unwrap();
    let source = dir.path().join("attention.db");
    let target = dir.path().join("export.db");
    let db = ledger(dir.path()).await;
    sqlx::query("PRAGMA wal_checkpoint(TRUNCATE)").execute(&db).await.unwrap();
    let mut reader = db.begin().await.unwrap();
    let old: i64 = sqlx::query_scalar("SELECT count(*) FROM attention_items").fetch_one(&mut *reader).await.unwrap();
    assert_eq!(old, 0);
    let task = add_with(&db, new_item("Only in WAL", "Home"), Some("wal-add"), Utc::now()).await.unwrap();
    let (busy, frames, copied): (i64, i64, i64) = sqlx::query_as("PRAGMA wal_checkpoint(PASSIVE)").fetch_one(&db).await.unwrap();
    assert_eq!(busy, 0);
    assert!(frames > copied, "the reader must pin uncheckpointed data");
    let exported = super::handover::export(&source, &target, Some("test move")).await.unwrap();
    assert_eq!(exported.lock, "EXCLUSIVE");
    assert!(super::add(&db, new_item("After move", "Home")).await.unwrap_err().is::<super::handover::HandedOver>());
    reader.rollback().await.unwrap();
    let moved = open_at(&target).await.unwrap();
    assert_eq!(listing(&moved, true).await.unwrap().items[0].id, task.id);
    assert_eq!(super::ops::resolve(&moved, &["wal-add".into()], false).await.unwrap()[0].outcome, "applied");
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
    let receipts: i64 = sqlx::query_scalar("SELECT count(*) FROM operations").fetch_one(&db).await.unwrap();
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
    sqlx::query("CREATE TRIGGER no_receipt BEFORE INSERT ON operations BEGIN SELECT RAISE(ABORT, 'refused'); END")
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
    // Waiting 10 minutes is reported once per file: the one applied late
    // and the one still waiting.
    assert_eq!(second.problems, 2);
    // The other never gets its category: failed with a reason and a problem.
    let last = pending::apply_pass(&db, &homelab, start + TimeDelta::hours(25), &settings).await.unwrap();
    assert_eq!(last.failed.len(), 1);
    assert!(last.failed[0].1.contains("category not found: Trips"), "{last:?}");
    let reason = std::fs::read_to_string(homelab.failed().join(format!("{}.reason.txt", trips.file_name().unwrap()))).unwrap();
    assert!(reason.contains("within 24 hours"));
    let kinds: Vec<String> = pending::problems(&db, false).await.unwrap().into_iter().map(|p| p.kind).collect();
    assert_eq!(kinds, ["pending-waiting", "pending-waiting", "failed-file"]);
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
    // A file with SQLite's header and one page stands in for a copy.
    let mut page = b"SQLite format 3\0".to_vec();
    page.resize(512, 0);
    for hour in 0..(24 * 40) {
        let time = start + TimeDelta::hours(hour);
        std::fs::write(backups.join(format!("attention-{}.db", time.format("%Y%m%dT%H%M%SZ"))), &page).unwrap();
    }
    std::fs::write(backups.join("attention-pre-restore-20261001T000000Z.db"), &page).unwrap();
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
        state_dir: Some("/state".into()),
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
/// the operation id of a change).
fn fake_ssh(dir: &Path, sync: &SyncDir, body: &str) -> String {
    let script = dir.join("ssh");
    let seen = dir.join("seen");
    std::fs::write(
        &script,
        format!(
            "#!/bin/sh\nfor last; do :; done\ncat > /dev/null\nls '{}' > '{}' 2>/dev/null\nID=$(printf '%s' \"$last\" | sed -n \"s/.*'--op-id' '\\([^']*\\)'.*/\\1/p\")\n{body}\n",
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
        state_dir: Some(sync.root.with_file_name("mac-state")),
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
    // Confirmed with the same operation id: deleted, and the file existed
    // during the call.
    let ok = remote_with(fake_ssh(dir.path(), &sync, &format!(
        "cat <<EOF\n{{\"needs_me_reply\":1,\"status\":\"ok\",\"op_id\":\"$ID\",\"result\":{ITEM}}}\nEOF"
    )), &sync, 4);
    assert!(matches!(ok.add(new_item("A", "Home")).await.unwrap(), Added::Filed(_)));
    assert_eq!(std::fs::read_to_string(dir.path().join("seen")).unwrap().lines().count(), 1);
    assert!(names(&sync.pending()).is_empty());
    // An answer about another change: kept.
    let other = remote_with(fake_ssh(dir.path(), &sync, &reply("ok", &format!(",\"op_id\":\"other\",\"result\":{ITEM}"))), &sync, 4);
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
    // A category the homelab does not have yet: kept, never dropped.
    let waiting = remote_with(
        fake_ssh(dir.path(), &sync, &reply("refused", ",\"refusal\":\"unknown_category\",\"error\":\"category not found: Nope\"")),
        &sync,
        4,
    );
    let Added::Kept(_, note) = waiting.add(new_item("F", "Nope")).await.unwrap() else { panic!("not kept") };
    assert!(note.contains("does not have this category yet"), "{note}");
    assert_eq!(names(&sync.pending()).len(), 5, "5 adds and no failed folder yet");
    // Any other refusal: the add moves to failed/ with the reason, and the
    // error says how to file it again.
    let refused = remote_with(
        fake_ssh(dir.path(), &sync, &reply("refused", ",\"refusal\":\"rules\",\"error\":\"This request already filed a task\"")),
        &sync,
        4,
    );
    let error = refused.add(new_item("G", "Home")).await.unwrap_err();
    assert!(error.to_string().contains("already filed a task") && error.to_string().contains("refile"), "{error}");
    assert_eq!(names(&sync.pending()).len(), 6, "5 adds and the failed folder");
    let failed = names(&sync.failed());
    assert_eq!(failed.len(), 2, "{failed:?}");
    assert!(failed.iter().any(|n| n.ends_with(".reason.txt")));
    // Input the Mac can check itself is refused before anything is kept.
    assert!(refused.add(new_item(" ", "Home")).await.is_err());
    assert_eq!(names(&sync.pending()).len(), 6);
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
    // A change sent without an answer is not reported as unmade: its
    // outcome is unknown, the question about it got no answer either, and
    // it is recorded for the next read.
    let error = slow.write(&["edit".into(), "t1".into()], "{}").await.unwrap_err();
    assert!(error.is::<NotConfirmed>(), "{error}");
    assert!(error.to_string().starts_with("The homelab did not answer (no answer within 2 s). It is not confirmed whether the change was made"));
    assert!(!error.to_string().contains("The change was not made"));
    assert!(!error.to_string().contains('\n'));
    let viewed = slow.read(&Read::List { history: false }).await.unwrap();
    assert_eq!(viewed.pending.changes.len(), 1);
    assert_eq!(viewed.pending.changes[0].outcome, "unconfirmed");
    // SSH that fails before the program runs: not made, nothing recorded.
    let down = remote_with(fake_ssh(dir.path(), &sync, "echo 'ssh: connect to host h port 22: Connection refused' >&2; exit 255"), &sync, 2);
    let error = down.write(&["edit".into(), "t1".into()], "{}").await.unwrap_err();
    assert!(error.is::<Offline>());
    assert!(error.to_string().starts_with("The homelab is not reachable (ssh: connect to host h port 22: Connection refused). The change was not made."));
    // An add already applied (its id is in the copy) is not shown as pending.
    add_with(&db, kept.input.clone(), Some(&kept.change_id), kept.made_at().unwrap()).await.unwrap();
    snapshot::publish(&db, &sync, Utc::now(), TimeDelta::hours(1)).await.unwrap();
    let viewed = slow.read(&Read::List { history: false }).await.unwrap();
    assert!(viewed.pending.adds.is_empty());
}

// ── operation ids (review 3, findings 2, 3 and 7) ─────────────────────────

fn env_with(op: Option<&str>) -> crate::cmd::attention::Env {
    crate::cmd::attention::Env {
        zone: chrono_tz::UTC,
        join_repeats: true,
        op: op.map(|id| crate::cmd::attention::OpRequest { id: id.into(), requested_at: Utc::now() }),
    }
}

async fn edit_op(db: &sqlx::SqlitePool, id: &str, body: serde_json::Value, op: Option<&str>) -> anyhow::Result<serde_json::Value> {
    let command = crate::cmd::attention::Command::Edit { from_dashboard: false, id: id.into() };
    crate::cmd::attention::execute(db, command, &body.to_string(), &env_with(op)).await
}

async fn updates(db: &sqlx::SqlitePool, id: &str) -> i64 {
    sqlx::query_scalar("SELECT count(*) FROM attention_events WHERE item_id = ? AND event_type = 'updated'")
        .bind(id)
        .fetch_one(db)
        .await
        .unwrap()
}

#[tokio::test]
async fn the_same_operation_id_twice_changes_once_and_returns_the_stored_result() {
    let dir = tempfile::tempdir().unwrap();
    let db = ledger(dir.path()).await;
    let task = add_with(&db, new_item("Pay bill", "Home"), None, Utc::now()).await.unwrap();
    let body = serde_json::json!({"expected_updated_at": task.updated_at, "status": "completed"});
    let first = edit_op(&db, &task.id, body.clone(), Some("op-done")).await.unwrap();
    // The same request again (its answer was lost): no second change, and
    // not a conflict although the task changed since.
    let again = edit_op(&db, &task.id, body, Some("op-done")).await.unwrap();
    assert_eq!(first, again);
    assert_eq!(updates(&db, &task.id).await, 1);
    // Without an operation id the same body is a stale edit.
    let stale = edit_op(&db, &task.id, serde_json::json!({"expected_updated_at": task.updated_at, "status": "open"}), None).await;
    assert!(stale.unwrap_err().is::<super::Conflict>());
}

#[tokio::test]
async fn the_same_operation_id_with_other_content_is_refused_and_changes_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let db = ledger(dir.path()).await;
    let task = add_with(&db, new_item("Pay bill", "Home"), None, Utc::now()).await.unwrap();
    let first = edit_op(&db, &task.id, serde_json::json!({"expected_updated_at": task.updated_at, "title": "Pay bill A"}), Some("op-x")).await.unwrap();
    let error = edit_op(&db, &task.id, serde_json::json!({"expected_updated_at": first["updated_at"], "title": "Pay bill B"}), Some("op-x"))
        .await
        .unwrap_err();
    assert!(error.is::<super::ops::OperationReused>(), "{error:#}");
    assert_eq!(super::refusal_kind(&error), Some("operation_reused"));
    assert_eq!(listing(&db, false).await.unwrap().items[0].title, "Pay bill A");
    assert_eq!(updates(&db, &task.id).await, 1);
    // An add whose id was used for an edit is refused too.
    let error = add_with(&db, new_item("Other", "Home"), Some("op-x"), Utc::now()).await.unwrap_err();
    assert!(error.is::<super::ops::OperationReused>());
}

#[tokio::test]
async fn a_lost_reply_is_found_by_id_and_a_change_that_never_arrived_is_given_up() {
    let dir = tempfile::tempdir().unwrap();
    let db = ledger(dir.path()).await;
    let task = add_with(&db, new_item("Pay bill", "Home"), None, Utc::now()).await.unwrap();
    // Committed, then the process died before its reply left the homelab.
    let committed = edit_op(&db, &task.id, serde_json::json!({"expected_updated_at": task.updated_at, "status": "completed"}), Some("op-lost"))
        .await
        .unwrap();
    let found = super::ops::resolve(&db, &["op-lost".into()], true).await.unwrap();
    assert_eq!(found[0].outcome, "applied");
    assert_eq!(found[0].result.as_ref(), Some(&committed));
    // Asked about before it arrived: recorded as given up, so the answer
    // "not applied" stays true when the change arrives later.
    let found = super::ops::resolve(&db, &["op-late".into()], true).await.unwrap();
    assert_eq!(found[0].outcome, "not_applied");
    let late = edit_op(&db, &task.id, serde_json::json!({"expected_updated_at": committed["updated_at"], "status": "open"}), Some("op-late"))
        .await
        .unwrap_err();
    assert!(late.is::<super::ops::OperationGivenUp>(), "{late:#}");
    assert_eq!(listing(&db, true).await.unwrap().items[0].status, "completed");
    // A question that does not give up writes nothing.
    let found = super::ops::resolve(&db, &["op-other".into()], false).await.unwrap();
    assert_eq!(found[0].outcome, "unknown");
    let rows: i64 = sqlx::query_scalar("SELECT count(*) FROM operations WHERE op_id = 'op-other'").fetch_one(&db).await.unwrap();
    assert_eq!(rows, 0);
}

#[tokio::test]
async fn a_change_and_its_operation_record_commit_together() {
    let dir = tempfile::tempdir().unwrap();
    let db = ledger(dir.path()).await;
    let task = add_with(&db, new_item("Pay bill", "Home"), None, Utc::now()).await.unwrap();
    sqlx::query("CREATE TRIGGER no_record BEFORE INSERT ON operations BEGIN SELECT RAISE(ABORT, 'crash before the record'); END")
        .execute(&db)
        .await
        .unwrap();
    let error = edit_op(&db, &task.id, serde_json::json!({"expected_updated_at": task.updated_at, "status": "completed"}), Some("op-c"))
        .await
        .unwrap_err();
    assert!(format!("{error:#}").contains("crash before the record"));
    assert_eq!(listing(&db, true).await.unwrap().items[0].status, "open", "no change without its record");
    assert_eq!(updates(&db, &task.id).await, 0);
}

#[tokio::test]
async fn a_repeat_by_hand_is_matched_against_the_original_filing_only() {
    let dir = tempfile::tempdir().unwrap();
    let db = ledger(dir.path()).await;
    let start = at("2026-12-06T09:59:59Z");
    let first = add_with(&db, new_item("Pay rent", "Home"), Some("a1"), start).await.unwrap();
    // Edited to other details: a repeat of the original details still joins.
    let fields = serde_json::json!({"expected_updated_at": first.updated_at, "title": "Pay rent (December)"});
    super::edit(&db, &first.id, super::Edit::parse(&fields).unwrap(), &fields, "cli").await.unwrap();
    let again = add_with(&db, new_item("Pay rent", "Home"), Some("a2"), start + TimeDelta::seconds(5)).await.unwrap();
    assert_eq!(again.id, first.id);
    // Local mode never joins two adds.
    let one = super::add(&db, new_item("Same", "Home")).await.unwrap();
    let two = super::add(&db, new_item("Same", "Home")).await.unwrap();
    assert_ne!(one.id, two.id);
}

// ── the Mac: refused adds, refile, unconfirmed changes (findings 1, 3) ───

#[tokio::test]
async fn a_refused_pending_add_moves_to_failed_and_can_be_filed_again() {
    let dir = tempfile::tempdir().unwrap();
    let sync = SyncDir::new(dir.path().join("sync"));
    let refused = remote_with(
        fake_ssh(dir.path(), &sync, "printf '%s' '{\"needs_me_reply\":1,\"status\":\"refused\",\"refusal\":\"rules\",\"error\":\"filing conflict\"}'"),
        &sync,
        4,
    );
    assert!(refused.add(new_item("Keep me", "Home")).await.is_err());
    let failed: Vec<String> = names(&sync.failed()).into_iter().filter(|n| !n.ends_with(".reason.txt")).collect();
    assert_eq!(failed.len(), 1);
    // The read shows it as a failed file with the reason.
    let block = pending::block(&sync, &Default::default()).unwrap();
    assert_eq!(block.failed[0].title.as_deref(), Some("Keep me"));
    assert!(block.failed[0].reason.as_deref().unwrap().contains("filing conflict"));
    // Filed again with a change: a new pending add with the change; the
    // failed file and its reason are gone.
    let down = remote_with(fake_ssh(dir.path(), &sync, "echo 'ssh: connect to host h port 22: Connection refused' >&2; exit 255"), &sync, 4);
    let Added::Kept(kept, _) = down.refile(&failed[0], &serde_json::json!({"category": "Work"})).await.unwrap() else { panic!("not kept") };
    assert_eq!((kept.input.title.as_str(), kept.input.category.as_str()), ("Keep me", "Work"));
    assert!(names(&sync.failed()).is_empty());
}

// ── the pending pass (findings 6, 10, 13) ─────────────────────────────────

#[tokio::test]
async fn an_add_applied_late_and_an_unreadable_file_are_reported() {
    let dir = tempfile::tempdir().unwrap();
    let db = ledger(dir.path()).await;
    let sync = SyncDir::new(dir.path().join("sync"));
    let start = Utc::now();
    let late = PendingAdd::new(new_item("Late", "Garden"), start);
    pending::keep(&sync, &late).unwrap();
    let unreadable = PendingAdd::new(new_item("Unreadable", "Home"), start);
    let path = pending::keep(&sync, &unreadable).unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o000)).unwrap();
    let settings = Settings::default();
    pending::apply_pass(&db, &sync, start, &settings).await.unwrap();
    add_category(&db, "Garden").await.unwrap();
    // 11 minutes later the first file applies; the second still cannot be
    // read (unless the tests run as root, which reads it anyway).
    let pass = pending::apply_pass(&db, &sync, start + TimeDelta::minutes(11), &settings).await.unwrap();
    assert_eq!(pass.applied.first(), Some(&late.file_name().unwrap()));
    let subjects: Vec<String> = pending::problems(&db, false).await.unwrap().into_iter().map(|p| p.subject).collect();
    assert!(subjects.contains(&late.file_name().unwrap()), "{subjects:?}");
    if !pass.applied.contains(&unreadable.file_name().unwrap()) {
        assert!(subjects.contains(&unreadable.file_name().unwrap()), "{subjects:?}");
    }
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).ok();
}

#[tokio::test]
async fn the_homelab_pass_makes_inbound_folders_and_files_private() {
    let dir = tempfile::tempdir().unwrap();
    let db = ledger(dir.path()).await;
    let sync = SyncDir::new(dir.path().join("sync"));
    std::fs::create_dir_all(sync.pending()).unwrap();
    std::fs::set_permissions(sync.pending(), std::fs::Permissions::from_mode(0o755)).unwrap();
    let add = PendingAdd::new(new_item("Waits", "Garden"), Utc::now());
    let name = add.file_name().unwrap();
    std::fs::write(sync.pending().join(&name), serde_json::to_vec(&add).unwrap()).unwrap();
    std::fs::set_permissions(sync.pending().join(&name), std::fs::Permissions::from_mode(0o644)).unwrap();
    pending::apply_pass(&db, &sync, Utc::now(), &Settings::default()).await.unwrap();
    assert_eq!((mode(&sync.pending()), mode(&sync.pending().join(&name))), (0o700, 0o600));
    // The snapshot's folder and file too, also on the unchanged fast path.
    snapshot::publish(&db, &sync, Utc::now(), TimeDelta::hours(1)).await.unwrap();
    std::fs::set_permissions(sync.snapshot_dir(), std::fs::Permissions::from_mode(0o755)).unwrap();
    std::fs::set_permissions(sync.snapshot(), std::fs::Permissions::from_mode(0o644)).unwrap();
    assert!(snapshot::publish(&db, &sync, Utc::now(), TimeDelta::hours(1)).await.unwrap().is_none());
    assert_eq!((mode(&sync.snapshot_dir()), mode(&sync.snapshot())), (0o700, 0o600));
    // The database's folder.
    let data = dir.path().join("data");
    std::fs::create_dir(&data).unwrap();
    std::fs::set_permissions(&data, std::fs::Permissions::from_mode(0o755)).unwrap();
    open_file(&data.join("attention.db"), true).await.unwrap().close().await;
    assert_eq!(mode(&data), 0o700);
}

// ── backups (finding 11) ──────────────────────────────────────────────────

#[tokio::test]
async fn only_real_copies_count_as_backups_and_the_newest_is_always_kept() {
    let dir = tempfile::tempdir().unwrap();
    let db = ledger(dir.path()).await;
    let backups = dir.path().join("backups");
    std::fs::create_dir(&backups).unwrap();
    let now = at("2026-12-07T03:00:30Z");
    // An empty file and a folder with a copy's name.
    std::fs::write(backups.join("attention-20261207T030000Z.db"), b"").unwrap();
    std::fs::create_dir(backups.join("attention-20261207T025900Z.db")).unwrap();
    assert!(backup::copies(&backups).unwrap().is_empty());
    assert!(backup::due(&backups, now, TimeDelta::hours(1)).unwrap(), "a fake copy does not stop the backup");
    let written = backup::write_backup(&db, &backups, now + TimeDelta::seconds(1)).await.unwrap();
    // Retention 0 and 0 still keeps the newest copy.
    backup::prune(&backups, 0, 0).unwrap();
    assert!(written.is_file());
    assert_eq!(backup::copies(&backups).unwrap().len(), 1);
}

// ── settings and the hand-over mark (finding 12, procedures 4 and 8) ─────

#[test]
fn the_settings_are_an_error_when_the_needs_me_table_cannot_be_read_safely() {
    let dir = tempfile::tempdir().unwrap();
    let toml = dir.path().join("nucleus.toml");
    let load = |text: &str| {
        std::fs::write(&toml, text).unwrap();
        remote::load_section(dir.path())
    };
    // An escaped spelling of the key in a file that does not parse.
    assert!(load("[\"needs\\u005fme\"]\nmode = \"remote\"\n[broken\n").is_err());
    assert!(load("[\"NEEDS\\u005Fme\"]\n[broken\n").is_err());
    // A valid table without mode.
    assert!(load("[needs_me]\nssh_host = \"h\"\n").is_err());
    // No file and no table: local.
    std::fs::remove_file(&toml).unwrap();
    assert_eq!(remote::load_section(dir.path()).unwrap().mode, remote::Mode::Local);
}

#[tokio::test]
async fn a_handed_over_list_refuses_every_later_change_and_the_copy_is_equal() {
    let dir = tempfile::tempdir().unwrap();
    let db = ledger(dir.path()).await;
    let task = add_with(&db, new_item("Before the move", "Home"), None, Utc::now()).await.unwrap();
    let source = dir.path().join("attention.db");
    let target = dir.path().join("moved.db");
    // A writer that holds the lock stops the export.
    let writer = db.begin_with("BEGIN IMMEDIATE").await.unwrap();
    let blocked = super::handover::export(&source, &target, Some("test")).await;
    assert!(format!("{:#}", blocked.unwrap_err()).contains("a writer is still running"));
    assert!(!target.exists());
    writer.rollback().await.unwrap();
    // The pool opened before the export stays open, as a running process
    // would keep its connections.
    let exported = super::handover::export(&source, &target, Some("moved to the homelab")).await.unwrap();
    assert!(exported.handed_over_at.is_some());
    assert_eq!(exported.lock, "EXCLUSIVE");
    let compared = super::handover::compare(&source, &target).await.unwrap();
    assert!(compared.same, "{:?}", compared.different);
    // Every later change on the old list is refused in its own transaction.
    let fields = serde_json::json!({"expected_updated_at": task.updated_at, "status": "completed"});
    let error = edit_op(&db, &task.id, fields, Some("after")).await.unwrap_err();
    assert!(error.is::<super::handover::HandedOver>(), "{error:#}");
    assert!(add_with(&db, new_item("After", "Home"), None, Utc::now()).await.unwrap_err().is::<super::handover::HandedOver>());
    // Also the pool-level writes of the dashboard and reminders in local
    // mode, and the job's own records.
    let fields = serde_json::json!({"expected_updated_at": task.updated_at, "title": "After"});
    let edited = super::edit(&db, &task.id, super::Edit::parse(&fields).unwrap(), &fields, "dashboard").await;
    assert!(edited.unwrap_err().is::<super::handover::HandedOver>());
    assert!(add_category(&db, "Later").await.unwrap_err().is::<super::handover::HandedOver>());
    let recorded = pending::record_problem(&db, "failed-file", "x", serde_json::json!({}), Utc::now()).await;
    assert!(recorded.unwrap_err().is::<super::handover::HandedOver>());
    assert_eq!(listing(&db, false).await.unwrap().items[0].title, "Before the move");
    // The local open refuses it; the copy opens.
    assert!(open_at(&source).await.unwrap_err().is::<super::handover::HandedOver>());
    let copy = open_at(&target).await.unwrap();
    assert_eq!(listing(&copy, false).await.unwrap().items[0].title, "Before the move");
}

#[tokio::test]
async fn compare_finds_a_changed_row_after_a_migration_added_columns() {
    let dir = tempfile::tempdir().unwrap();
    let db = ledger(dir.path()).await;
    add_with(&db, new_item("Same", "Home"), None, Utc::now()).await.unwrap();
    let copy = dir.path().join("copy.db");
    super::handover::export(&dir.path().join("attention.db"), &copy, None).await.unwrap();
    // A column the reference does not have is left out of the comparison.
    sqlx::query("ALTER TABLE attention_events ADD COLUMN later TEXT").execute(&db).await.unwrap();
    assert!(super::handover::compare(&dir.path().join("attention.db"), &copy).await.unwrap().same);
    sqlx::query("UPDATE attention_items SET title = 'Changed'").execute(&db).await.unwrap();
    let found = super::handover::compare(&dir.path().join("attention.db"), &copy).await.unwrap();
    assert_eq!(found.different, ["attention_items"]);
}

#[tokio::test]
async fn a_ledger_with_another_shape_under_the_same_version_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("data/attention.db");
    open_file(&path, true).await.unwrap().close().await;
    {
        let db = crate::db::open_own_copy(&path).await.unwrap();
        sqlx::query("DROP TABLE problems").execute(&db).await.unwrap();
        sqlx::query("CREATE TABLE problems (id TEXT PRIMARY KEY)").execute(&db).await.unwrap();
        db.close().await;
    }
    let error = open_file(&path, false).await.unwrap_err();
    assert!(format!("{error:#}").contains("problems"), "{error:#}");
}

// ── reads within FreeDesk's limit, and without any copy (finding 9) ──────

#[tokio::test]
async fn a_read_with_the_longest_deadline_answers_within_freedesks_limit() {
    let dir = tempfile::tempdir().unwrap();
    let db = ledger(dir.path()).await;
    let sync = SyncDir::new(dir.path().join("sync"));
    snapshot::publish(&db, &sync, Utc::now(), TimeDelta::hours(1)).await.unwrap();
    let slow = remote_with(fake_ssh(dir.path(), &sync, "sleep 30"), &sync, remote::MAX_CALL_SECS);
    let started = std::time::Instant::now();
    let viewed = slow.read(&Read::List { history: false }).await.unwrap();
    // FreeDesk stops a read after 8 s; the SSH part gets at most
    // READ_BUDGET - SNAPSHOT_RESERVE, the copy the rest.
    assert!(started.elapsed() < remote::READ_BUDGET, "{:?}", started.elapsed());
    assert_eq!(viewed.origin.source, "snapshot");
}

#[tokio::test]
async fn without_any_usable_copy_the_list_read_still_shows_the_kept_adds() {
    let dir = tempfile::tempdir().unwrap();
    let sync = SyncDir::new(dir.path().join("sync"));
    let down = remote_with(fake_ssh(dir.path(), &sync, "echo 'ssh: Could not resolve hostname h' >&2; exit 255"), &sync, 2);
    let Added::Kept(..) = down.add(new_item("Kept", "Home")).await.unwrap() else { panic!("not kept") };
    let viewed = down.read(&Read::List { history: false }).await.unwrap();
    assert_eq!(viewed.origin.source, "unavailable");
    assert!(viewed.origin.note.as_deref().unwrap().contains("cannot be shown"));
    assert!(viewed.value["items"].as_array().unwrap().is_empty());
    assert_eq!(viewed.pending.adds[0].title.as_deref(), Some("Kept"));
    // Other reads have no empty form: an error that says why.
    assert!(down.read(&Read::History { id: "x".into() }).await.is_err());
}
