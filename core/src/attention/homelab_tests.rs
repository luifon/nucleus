//! Tests of the list on the homelab (ADR-051, "One list on the homelab").
//! Each test names the review finding or the part of the design it covers.
use super::notes::{self, Kind, NoteItem};
use super::remote::{self, Added, NotConfirmed, Offline, Read, Remote, Section};
use super::snapshot::SyncDir;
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
async fn edit_category_records_history() {
    let dir = tempfile::tempdir().unwrap();
    let db = ledger(dir.path()).await;
    add_category(&db, "Work").await.unwrap();
    let task = super::add(&db, new_item("Pay bill", "Home")).await.unwrap();
    let body = serde_json::json!({"expected_updated_at": task.updated_at, "category": "work"});
    edit_op(&db, &task.id, body, Some("move")).await.unwrap();

    assert_eq!(listing(&db, false).await.unwrap().items[0].category, "Work");
    let audit = super::history(&db, &task.id).await.unwrap();
    assert_eq!(audit.events.len(), 2);
    assert_eq!(audit.events[1].detail["changes"], serde_json::json!({
        "category": {"old": "Home", "new": "Work"}
    }));
}

#[tokio::test]
async fn edit_category_rejects_unknown() {
    let dir = tempfile::tempdir().unwrap();
    let db = ledger(dir.path()).await;
    add_category(&db, "Work").await.unwrap();
    let task = super::add(&db, new_item("Pay bill", "Home")).await.unwrap();
    let body = serde_json::json!({"expected_updated_at": task.updated_at, "category": "Missing", "title": "Changed"});
    let error = edit_op(&db, &task.id, body, None).await.unwrap_err();
    assert!(error.is::<super::UnknownCategory>(), "{error}");
    assert!(error.to_string().contains("Home, Work"), "{error}");
    assert_eq!(listing(&db, false).await.unwrap().items[0].title, task.title);
    assert_eq!(updates(&db, &task.id).await, 0);
}

#[tokio::test]
async fn edit_category_preserves_when_omitted() {
    let dir = tempfile::tempdir().unwrap();
    let db = ledger(dir.path()).await;
    add_category(&db, "Work").await.unwrap();
    let task = super::add(&db, new_item("Pay bill", "Home")).await.unwrap();
    let body = serde_json::json!({"expected_updated_at": task.updated_at, "category": "Work"});
    let moved = edit_op(&db, &task.id, body, None).await.unwrap();
    let body = serde_json::json!({"expected_updated_at": moved["updated_at"], "urgent": true});
    let saved = edit_op(&db, &task.id, body, None).await.unwrap();
    assert_eq!(saved["category"], "Work");
    let audit = super::history(&db, &task.id).await.unwrap();
    assert!(audit.events[2].detail["changes"].get("category").is_none());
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

#[test]
fn a_fully_escaped_remote_key_in_broken_toml_does_not_select_local_mode() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("nucleus.toml"),
        r#"["needs_me"]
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

// ── the snapshot ──────────────────────────────────────────────────────────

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

/// Review 4, finding 12: the operation records grow with every change; the
/// snapshot does not carry them (nor the problems), so its size and every
/// read of it do not grow with them.
#[tokio::test]
async fn the_snapshot_leaves_out_the_operation_records_and_problems() {
    let dir = tempfile::tempdir().unwrap();
    let db = ledger(dir.path()).await;
    let sync = SyncDir::new(dir.path().join("sync"));
    add_with(&db, new_item("With an id", "Home"), Some("op-1"), Utc::now()).await.unwrap();
    super::problems::record(&db, "note", "x.md 0", serde_json::json!({}), Utc::now()).await.unwrap();
    snapshot::publish(&db, &sync, Utc::now(), TimeDelta::hours(1)).await.unwrap();
    let (copy, _) = snapshot::open(&sync.snapshot()).await.unwrap();
    let tables: Vec<String> = sqlx::query_scalar("SELECT name FROM sqlite_master WHERE type = 'table'").fetch_all(&copy).await.unwrap();
    assert!(!tables.iter().any(|t| t == "operations" || t == "problems"), "{tables:?}");
    assert_eq!(listing(&copy, false).await.unwrap().items.len(), 1);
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

// ── backups and restore ───────────────────────────────────────────────────

/// A real SQLite database of one page of 512 bytes: a good backup copy as
/// far as the backup folder can tell (header, size and integrity check).
fn one_page() -> Vec<u8> {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("one.db");
    let conn = rusqlite::Connection::open(&path).unwrap();
    conn.execute_batch("PRAGMA page_size = 512; PRAGMA user_version = 1;").unwrap();
    drop(conn);
    let bytes = std::fs::read(&path).unwrap();
    assert_eq!(bytes.len(), 512);
    bytes
}

/// Review 5, finding 12: a copy whose page was damaged after it was
/// written, with its size unchanged, neither stops the next backup nor
/// takes a kept place; it is set aside as `.corrupt`.
#[tokio::test]
async fn a_backup_with_a_damaged_page_neither_stops_the_next_nor_takes_a_place() {
    let dir = tempfile::tempdir().unwrap();
    let db = ledger(dir.path()).await;
    for i in 0..200 {
        add_with(&db, new_item(&format!("Task {i} {}", "x".repeat(200)), "Home"), None, Utc::now()).await.unwrap();
    }
    let backups = dir.path().join("backups");
    let now = at("2026-12-07T03:00:00Z");
    let older = backup::write_backup(&db, &backups, now - TimeDelta::hours(2)).await.unwrap();
    let copy = backup::write_backup(&db, &backups, now).await.unwrap();
    assert!(backup::is_good_copy(&copy));
    assert!(!backup::due(&backups, now + TimeDelta::minutes(15), TimeDelta::hours(1)).unwrap());
    let mut bytes = std::fs::read(&copy).unwrap();
    let page_size = usize::from(u16::from_be_bytes([bytes[16], bytes[17]]));
    assert!(bytes.len() >= 4 * page_size, "{} bytes", bytes.len());
    bytes[2 * page_size..3 * page_size].fill(0xff);
    let len = bytes.len();
    std::fs::write(&copy, &bytes).unwrap();
    assert_eq!(std::fs::metadata(&copy).unwrap().len() as usize, len);
    assert!(!backup::is_good_copy(&copy));
    assert!(backup::due(&backups, now + TimeDelta::minutes(15), TimeDelta::hours(1)).unwrap());
    backup::prune(&backups, 1, 0).unwrap();
    assert!(older.is_file(), "the good copy keeps its place");
    assert!(!copy.exists());
    let aside = copy.with_file_name(format!("{}.corrupt", copy.file_name().unwrap().to_str().unwrap()));
    assert!(aside.is_file());
}

#[tokio::test]
async fn backups_keep_48_hourly_and_30_daily_and_a_future_copy_does_not_stop_them() {
    let dir = tempfile::tempdir().unwrap();
    let backups = dir.path().join("backups");
    std::fs::create_dir(&backups).unwrap();
    let start = at("2026-10-01T00:00:00Z");
    let page = one_page();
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
async fn only_real_copies_count_as_backups_and_the_newest_is_always_kept() {
    let dir = tempfile::tempdir().unwrap();
    let db = ledger(dir.path()).await;
    let backups = dir.path().join("backups");
    std::fs::create_dir(&backups).unwrap();
    let now = at("2026-12-07T03:00:30Z");
    // An empty file, a folder, and a header whose stated size is not the
    // file's, each with a copy's name.
    std::fs::write(backups.join("attention-20261207T030000Z.db"), b"").unwrap();
    std::fs::create_dir(backups.join("attention-20261207T025900Z.db")).unwrap();
    let mut longer = one_page();
    longer.resize(1024, 0);
    std::fs::write(backups.join("attention-20261207T025800Z.db"), &longer).unwrap();
    assert!(backup::copies(&backups).unwrap().is_empty());
    assert!(backup::due(&backups, now, TimeDelta::hours(1)).unwrap(), "a fake copy does not stop the backup");
    let written = backup::write_backup(&db, &backups, now + TimeDelta::seconds(1)).await.unwrap();
    // Retention 0 and 0 still keeps the newest copy.
    backup::prune(&backups, 0, 0).unwrap();
    assert!(written.is_file());
    assert_eq!(backup::copies(&backups).unwrap().len(), 1);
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

/// Review 4, finding 3, for what stays: a restore keeps the records of the
/// operations applied after the copy, so the same id sent again returns its
/// stored result and does not apply a second time.
#[tokio::test]
async fn a_restore_keeps_the_operation_records_so_a_repeat_does_not_apply_again() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("data/attention.db");
    let db = open_file(&path, true).await.unwrap();
    add_category(&db, "Home").await.unwrap();
    let backups = backup::backup_dir(&path);
    let copy = backup::write_backup(&db, &backups, Utc::now()).await.unwrap();
    let added = add_with(&db, new_item("After the copy", "Home"), Some("op-after"), Utc::now()).await.unwrap();
    super::problems::record(&db, "note", "n.md 1", serde_json::json!({}), Utc::now()).await.unwrap();
    backup::restore(&db, &path, &copy, &backups, false, false).await.unwrap();
    assert!(listing(&db, true).await.unwrap().items.is_empty(), "the task is gone with the restore");
    let again = add_with(&db, new_item("After the copy", "Home"), Some("op-after"), Utc::now()).await.unwrap();
    assert_eq!(again.id, added.id, "the stored result");
    assert!(listing(&db, true).await.unwrap().items.is_empty(), "not applied a second time");
    assert_eq!(super::problems::list(&db, false).await.unwrap().len(), 1, "problems stay");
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

// ── settings, modes, literal paths ────────────────────────────────────────

#[test]
fn the_settings_fall_back_to_local_only_without_any_needs_me_section() {
    let dir = tempfile::tempdir().unwrap();
    let toml = dir.path().join("nucleus.toml");
    let load = |text: &str| {
        std::fs::write(&toml, text).unwrap();
        remote::load_section(dir.path())
    };
    assert_eq!(load("[home]\nwidgets = []\n").unwrap().mode, remote::Mode::Local, "no section");
    // Review 4, finding 14: a file that does not parse is an error, whatever
    // it contains, so no spelling of the key can select the local file.
    for text in [
        "[home]\nwidgets = [\n",
        "# needs_me = remote\n[home\n",
        "[needs_me]\nmode = \"remote\"\n[broken\n",
        "[\"needs_me\"]\nmode = \"remote\"\n[broken\n",
        "needs_me = { mode = \"remote\" }\n[broken\n",
    ] {
        assert!(load(text).is_err(), "{text}");
    }
    assert_eq!(
        load("[needs_me]\nmode = \"remote\"\nssh_host = \"h\"\nprogram = \"/p\"\nsync_dir = \"/s\"\n").unwrap().mode,
        remote::Mode::Remote
    );
}

#[test]
fn the_settings_are_an_error_when_the_needs_me_table_cannot_be_read_safely() {
    let dir = tempfile::tempdir().unwrap();
    let toml = dir.path().join("nucleus.toml");
    let load = |text: &str| {
        std::fs::write(&toml, text).unwrap();
        remote::load_section(dir.path())
    };
    assert!(load("[\"needs\\u005fme\"]\nmode = \"remote\"\n[broken\n").is_err());
    // A valid table without mode.
    assert!(load("[needs_me]\nssh_host = \"h\"\n").is_err());
    // A setting that no longer exists.
    assert!(load("[needs_me]\nmode = \"remote\"\nstate_dir = \"/x\"\n").is_err());
    // No file: local.
    std::fs::remove_file(&toml).unwrap();
    assert_eq!(remote::load_section(dir.path()).unwrap().mode, remote::Mode::Local);
}

fn section(call: u64) -> Section {
    Section {
        mode: remote::Mode::Remote,
        ssh_host: Some("h".into()),
        program: Some("/p".into()),
        sync_dir: Some("/vault/.needs-me".into()),
        notes_dir: None,
        call_timeout_secs: call,
        connect_timeout_secs: 2,
        ssh_program: "ssh".into(),
        run_as: String::new(),
    }
}

#[test]
fn the_call_deadline_stays_below_freedesks_limits() {
    assert!(Remote::from_section(section(8)).is_err());
    assert!(Remote::from_section(section(6)).is_ok());
    assert!(Remote::from_section(section(2)).is_err(), "connect must be below the call deadline");
}

#[test]
fn the_notes_folder_defaults_to_the_daily_notes_subfolder_and_is_kept_apart_from_the_sync_folder() {
    let remote = Remote::from_section(section(6)).unwrap();
    assert_eq!(remote.notes_dir, Path::new("/vault/2-Daily-Notes/_needs-me"));
    let mut inside = section(6);
    inside.notes_dir = Some("/vault/.needs-me/notes".into());
    assert!(Remote::from_section(inside).is_err());
}

#[tokio::test]
async fn the_database_is_private_also_when_it_existed() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("data/attention.db");
    open_file(&path, true).await.unwrap().close().await;
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
    std::fs::set_permissions(path.parent().unwrap(), std::fs::Permissions::from_mode(0o755)).unwrap();
    open_file(&path, false).await.unwrap().close().await;
    assert_eq!((mode(&path), mode(path.parent().unwrap())), (0o600, 0o700));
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

// ── operation ids ─────────────────────────────────────────────────────────

fn env_with(op: Option<&str>) -> crate::cmd::attention::Env {
    crate::cmd::attention::Env {
        zone: chrono_tz::UTC,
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
    // The status question writes nothing and finds the stored result.
    let status = super::ops::status(&db, "op-done").await.unwrap();
    assert_eq!((status["outcome"].as_str(), &status["result"]), (Some("applied"), &first));
    assert_eq!(super::ops::status(&db, "op-never").await.unwrap()["outcome"], "unknown");
    let rows: i64 = sqlx::query_scalar("SELECT count(*) FROM operations").fetch_one(&db).await.unwrap();
    assert_eq!(rows, 1);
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

/// Review 4, finding 13: the time of the request is not part of an add's
/// identity, so the same add with the same id and another time (or none)
/// returns the stored task.
#[tokio::test]
async fn the_same_add_with_another_request_time_is_the_same_operation() {
    let dir = tempfile::tempdir().unwrap();
    let db = ledger(dir.path()).await;
    let first = add_with(&db, new_item("Call supplier", "Home"), Some("test-add"), at("2026-12-07T10:00:00Z")).await.unwrap();
    let again = add_with(&db, new_item("Call supplier", "Home"), Some("test-add"), at("2026-12-07T10:05:00Z")).await.unwrap();
    assert_eq!(first.id, again.id);
    assert_eq!(listing(&db, true).await.unwrap().items.len(), 1);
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
async fn two_adds_with_the_same_fields_and_no_source_key_are_two_tasks() {
    let dir = tempfile::tempdir().unwrap();
    let db = ledger(dir.path()).await;
    let start = at("2026-12-06T09:59:59Z");
    let one = add_with(&db, new_item("Same", "Home"), Some("a1"), start).await.unwrap();
    let two = add_with(&db, new_item("Same", "Home"), Some("a2"), start + TimeDelta::seconds(5)).await.unwrap();
    assert_ne!(one.id, two.id);
    let three = super::add(&db, new_item("Same", "Home")).await.unwrap();
    assert_ne!(three.id, two.id);
}

#[tokio::test]
async fn operation_records_older_than_30_days_are_deleted() {
    let dir = tempfile::tempdir().unwrap();
    let db = ledger(dir.path()).await;
    add_with(&db, new_item("Old", "Home"), Some("old"), Utc::now()).await.unwrap();
    add_with(&db, new_item("New", "Home"), Some("new"), Utc::now()).await.unwrap();
    sqlx::query("UPDATE operations SET recorded_at = '2020-01-01T00:00:00.000000Z' WHERE op_id = 'old'")
        .execute(&db)
        .await
        .unwrap();
    assert_eq!(super::ops::prune(&db, Utc::now()).await.unwrap(), 1);
    assert_eq!(super::ops::status(&db, "old").await.unwrap()["outcome"], "unknown");
    assert_eq!(super::ops::status(&db, "new").await.unwrap()["outcome"], "applied");
}

/// ADR-052, round 11: `reminder-fired` and `reminder-fired-batch` are
/// gone. They never took an operation id, but a record under such a name
/// (or any command this program no longer has) is only data: the list
/// still opens and reads, the record's status and pruning still work, and
/// its id is not taken by a new change.
#[tokio::test]
async fn a_stored_operation_of_a_removed_command_does_not_stop_the_list() {
    let dir = tempfile::tempdir().unwrap();
    let db = ledger(dir.path()).await;
    add_with(&db, new_item("Kept", "Home"), Some("kept"), Utc::now()).await.unwrap();
    sqlx::query(
        "INSERT INTO operations(op_id, command, payload_sha256, result, requested_at, recorded_at)
         VALUES ('fired', 'reminder-fired', 'x', '[]', '2026-12-01T08:00:00.000000Z', '2026-12-01T08:00:00.000000Z')",
    )
    .execute(&db)
    .await
    .unwrap();
    db.close().await;
    let db = open_at(&dir.path().join("attention.db")).await.unwrap();
    assert_eq!(listing(&db, true).await.unwrap().items.len(), 1);
    assert_eq!(super::ops::status(&db, "fired").await.unwrap()["outcome"], "applied");
    let error = add_with(&db, new_item("Other", "Home"), Some("fired"), Utc::now()).await.unwrap_err();
    assert!(error.is::<super::ops::OperationReused>(), "{error:#}");
    let now = at("2026-12-01T08:00:00Z") + super::ops::KEEP_FOR + TimeDelta::days(1);
    assert_eq!(super::ops::prune(&db, now).await.unwrap(), 1);
    assert_eq!(super::ops::status(&db, "fired").await.unwrap()["outcome"], "unknown");
}

// ── export for the moves ──────────────────────────────────────────────────

/// The export copies committed rows that are still in the write-ahead log,
/// refuses while a writer holds the lock, and does not change the list; a
/// write after the export makes the list differ from the copy, which the
/// procedures check with `compare` (review 4, finding 5).
#[tokio::test]
async fn the_export_is_complete_changes_nothing_and_a_later_write_is_found() {
    let dir = tempfile::tempdir().unwrap();
    let source = dir.path().join("attention.db");
    let target = dir.path().join("export.db");
    let db = ledger(dir.path()).await;
    sqlx::query("PRAGMA wal_checkpoint(TRUNCATE)").execute(&db).await.unwrap();
    let mut reader = db.begin().await.unwrap();
    let _: i64 = sqlx::query_scalar("SELECT count(*) FROM attention_items").fetch_one(&mut *reader).await.unwrap();
    let task = add_with(&db, new_item("Only in WAL", "Home"), Some("wal-add"), Utc::now()).await.unwrap();
    let writer = db.begin_with("BEGIN IMMEDIATE").await.unwrap();
    let blocked = super::transfer::export(&source, &target).await;
    assert!(format!("{:#}", blocked.unwrap_err()).contains("a writer is still running"));
    assert!(!target.exists());
    writer.rollback().await.unwrap();
    let before = snapshot::digest(&db, None).await.unwrap();
    let exported = super::transfer::export(&source, &target).await.unwrap();
    assert_eq!(exported.lock, "EXCLUSIVE");
    reader.rollback().await.unwrap();
    assert_eq!(snapshot::digest(&db, None).await.unwrap(), before, "the export changed the list");
    assert_eq!(exported.digest, before);
    let moved = open_at(&target).await.unwrap();
    assert_eq!(listing(&moved, true).await.unwrap().items[0].id, task.id);
    assert_eq!(super::ops::status(&moved, "wal-add").await.unwrap()["outcome"], "applied");
    assert!(super::transfer::compare(&source, &target).await.unwrap().same);
    // A process that still had the old list open writes after the export.
    add_with(&db, new_item("Late write", "Home"), None, Utc::now()).await.unwrap();
    let found = super::transfer::compare(&source, &target).await.unwrap();
    assert!(!found.same);
    assert!(found.different.contains(&"attention_items".to_owned()));
}


#[tokio::test]
async fn compare_finds_a_changed_row_after_a_migration_added_columns() {
    let dir = tempfile::tempdir().unwrap();
    let db = ledger(dir.path()).await;
    add_with(&db, new_item("Same", "Home"), None, Utc::now()).await.unwrap();
    let copy = dir.path().join("copy.db");
    super::transfer::export(&dir.path().join("attention.db"), &copy).await.unwrap();
    // A column the reference does not have is left out of the comparison.
    sqlx::query("ALTER TABLE attention_events ADD COLUMN later TEXT").execute(&db).await.unwrap();
    assert!(super::transfer::compare(&dir.path().join("attention.db"), &copy).await.unwrap().same);
    sqlx::query("UPDATE attention_items SET title = 'Changed'").execute(&db).await.unwrap();
    let found = super::transfer::compare(&dir.path().join("attention.db"), &copy).await.unwrap();
    assert_eq!(found.different, ["attention_items"]);
}

// ── offline notes ─────────────────────────────────────────────────────────

#[test]
fn only_markdown_notes_are_filed_and_conflict_copies_are_shown_apart() {
    for (name, kind) in [
        ("Groceries.md", Kind::Note),
        ("2026-12-07 101500 Call the supplier.md", Kind::Note),
        ("Caf\u{e9} list.MD", Kind::Note),
        ("README.md", Kind::FolderNote),
        ("readme.md", Kind::FolderNote),
        // The folder's own note under the vault's naming rule of 2026-12-10.
        ("Needs me index.md", Kind::FolderNote),
        ("needs ME INDEX.MD", Kind::FolderNote),
        ("index.md", Kind::FolderNote),
        ("README.sync-conflict-20261207-101500-ABCDEFG.md", Kind::ConflictCopy),
        // Only a name that ends in "index" and holds the folder's words
        // ("needs", "me") is the folder's own note; other names are tasks.
        ("Reindex.md", Kind::Note),
        ("Book index draft.md", Kind::Note),
        ("Stock index.md", Kind::Note),
        ("Buy index cards.md", Kind::Note),
        (".syncthing.Groceries.md.tmp", Kind::Other),
        (".Groceries.md.swp", Kind::Other),
        ("~Groceries.md", Kind::Other),
        ("Groceries.txt", Kind::Other),
        ("Groceries.sync-conflict-20261207-101500-ABCDEFG.md", Kind::ConflictCopy),
    ] {
        assert_eq!(notes::classify("_needs-me", OsStr::new(name)), kind, "{name}");
    }
}

fn vault(dir: &Path) -> (PathBuf, PathBuf) {
    let vault = dir.join("vault");
    std::fs::create_dir_all(vault.join("2-Daily-Notes/_needs-me")).unwrap();
    std::fs::write(vault.join("2-Daily-Notes/_needs-me/README.md"), "# Needs-me notes\n").unwrap();
    (vault.join(".needs-me"), vault.join("2-Daily-Notes/_needs-me"))
}

#[tokio::test]
async fn the_folders_own_note_under_its_new_name_is_never_filed_moved_or_deleted() {
    let dir = tempfile::tempdir().unwrap();
    let db = ledger(dir.path()).await;
    let (_, folder) = vault(dir.path());
    std::fs::remove_file(folder.join("README.md")).unwrap();
    std::fs::write(folder.join("Needs me index.md"), "# Needs-me notes\n").unwrap();
    std::fs::write(folder.join("Errands.md"), "Buy milk\n").unwrap();
    let waiting = notes::waiting(&db, &folder, std::time::SystemTime::now(), std::time::Duration::ZERO).await.unwrap();
    assert_eq!(waiting.notes.len(), 1, "the folder's own note is not a note");
    assert_eq!(notes::block(&folder).notes.len(), 1);
    let read = sha(&folder.join("Needs me index.md"));
    let refused = notes::file(&db, &folder, "Needs me index.md", &read, vec![item("Home", "x")], Utc::now(), chrono_tz::UTC)
        .await
        .unwrap_err();
    assert!(super::is_refusal(&refused), "{refused:#}");
    let work = work_dir(dir.path());
    let now = Utc::now() + TimeDelta::seconds(5);
    let taken = notes::take(&db, &folder, &work, now, std::time::Duration::ZERO, chrono_tz::UTC).await.unwrap();
    assert_eq!(taken.notes.len(), 1);
    answer(&work, serde_json::json!({"notes": [{"note": "note-1.md", "items": [{"category": "Home", "title": "Buy milk"}]}]}));
    notes::apply(&db, &folder, &work, now, chrono_tz::UTC).await.unwrap();
    assert_eq!(std::fs::read_to_string(folder.join("Needs me index.md")).unwrap(), "# Needs-me notes\n");
    assert!(!folder.join("Errands.md").exists());
    assert_eq!(listing(&db, true).await.unwrap().items.len(), 1);
}

/// A task note whose name merely ends in "index" is filed; when two notes
/// both qualify as the folder's own note, neither is filed and the job says
/// so (a problem record, and a remark on each in the Mac's block).
#[tokio::test]
async fn a_task_named_index_is_filed_and_two_folder_notes_are_reported() {
    let dir = tempfile::tempdir().unwrap();
    let db = ledger(dir.path()).await;
    let (_, folder) = vault(dir.path());
    std::fs::write(folder.join("Needs me index.md"), "# Needs-me notes\n").unwrap();
    std::fs::write(folder.join("Stock index.md"), "Check the stock index fund\n").unwrap();
    let work = work_dir(dir.path());
    let now = Utc::now() + TimeDelta::seconds(5);
    let taken = notes::take(&db, &folder, &work, now, std::time::Duration::ZERO, chrono_tz::UTC).await.unwrap();
    assert_eq!(taken.notes.iter().map(|n| n.file.as_str()).collect::<Vec<_>>(), ["Stock index.md"]);
    assert!(folder.join("README.md").exists() && folder.join("Needs me index.md").exists());
    let problems = super::problems::list(&db, false).await.unwrap();
    assert_eq!(problems.len(), 1, "{problems:?}");
    let detail = problems[0].detail.to_string();
    assert!(detail.contains("Needs me index.md") && detail.contains("README.md"), "{detail}");
    let block = notes::block(&folder);
    let remarks: Vec<_> = block.notes.iter().filter(|n| n.note.is_some()).map(|n| n.file.as_str()).collect();
    assert_eq!(remarks, ["Needs me index.md", "README.md"]);
}

fn item(category: &str, title: &str) -> NoteItem {
    NoteItem { category: category.into(), title: title.into(), ..Default::default() }
}

/// The SHA-256 of a note's bytes now, as `note waiting` reports it.
fn sha(path: &Path) -> String {
    notes::digest_of(&std::fs::read(path).unwrap())
}

/// The filing job's working folder.
fn work_dir(dir: &Path) -> PathBuf {
    let work = dir.join("work");
    std::fs::create_dir_all(&work).unwrap();
    work
}

/// The take folders under `notes-taken/` next to the test ledger.
fn takes(dir: &Path) -> Vec<String> {
    names(&dir.join(notes::TAKEN_DIR))
}

/// The ids of the tasks filed from the take `take`, by key.
async fn keys(db: &sqlx::SqlitePool) -> Vec<String> {
    let mut keys: Vec<String> = listing(db, true).await.unwrap().items.into_iter().filter_map(|i| i.source_key).collect();
    keys.sort();
    keys
}

#[tokio::test]
async fn a_note_is_filed_once_with_its_ids_and_archived_by_month() {
    let dir = tempfile::tempdir().unwrap();
    let db = ledger(dir.path()).await;
    let (_, folder) = vault(dir.path());
    std::fs::write(folder.join("Errands.md"), "Buy milk and call the plumber\n").unwrap();
    let waiting = notes::waiting(&db, &folder, std::time::SystemTime::now(), std::time::Duration::ZERO).await.unwrap();
    assert_eq!(waiting.notes.len(), 1, "the README is not a note");
    assert_eq!(waiting.categories, ["Home"]);
    let now = at("2026-12-07T15:00:00Z");
    let read = waiting.notes[0].sha256.clone();
    let filed = notes::file(&db, &folder, "Errands.md", &read, vec![item("Home", "Buy milk"), item("Home", "Call the plumber")], now, chrono_tz::UTC)
        .await
        .unwrap();
    assert_eq!(filed.ids.len(), 2);
    assert_eq!(filed.outcome, "filed");
    let take_id = keys(&db).await[0].split('#').next().unwrap().to_owned();
    let archived = folder.join(format!("filed/2026-12/Errands [{take_id}].md"));
    assert_eq!(PathBuf::from(&filed.moved_to), archived);
    let text = std::fs::read_to_string(&archived).unwrap();
    assert!(text.starts_with("Buy milk and call the plumber\n"));
    assert!(text.contains(&filed.ids.join(", ")), "{text}");
    assert!(text.lines().any(|l| l.starts_with("needs-me-take: 20261207T150000Z-")), "{text}");
    assert!(!folder.join("Errands.md").exists());
    assert!(takes(dir.path()).is_empty(), "the taken note is deleted");
    let items = listing(&db, true).await.unwrap().items;
    assert_eq!(items.len(), 2);
    assert!(items.iter().all(|i| i.source == notes::SOURCE));
    let keys = keys(&db).await;
    assert!(keys[0].starts_with("20261207T150000Z-") && keys[0].ends_with("#1") && keys[1].ends_with("#2"), "{keys:?}");
    // The note is gone from the folder: nothing to file again.
    assert!(notes::waiting(&db, &folder, std::time::SystemTime::now(), std::time::Duration::ZERO).await.unwrap().notes.is_empty());
    let error = notes::file(&db, &folder, "Errands.md", &read, vec![item("Home", "Buy milk")], now, chrono_tz::UTC).await.unwrap_err();
    assert_eq!(super::refusal_kind(&error), Some("note_changed"));
    assert_eq!(listing(&db, true).await.unwrap().items.len(), 2);
}

/// Decision 1: the job takes a note before it reads it, and a run that
/// stops after any step leaves the taken note; the next run continues from
/// it with the same keys and writes one archive.
#[tokio::test]
async fn the_job_continues_a_taken_note_after_a_stop_at_each_step() {
    let dir = tempfile::tempdir().unwrap();
    let db = ledger(dir.path()).await;
    let (_, folder) = vault(dir.path());
    let work = work_dir(dir.path());
    let root = dir.path().join(notes::TAKEN_DIR);
    // Later than the notes' modification times, so they are settled.
    let now = Utc::now() + TimeDelta::seconds(5);
    let month = folder.join("filed").join(now.format("%Y-%m").to_string());
    let take = || notes::take(&db, &folder, &work, now, std::time::Duration::ZERO, chrono_tz::UTC);
    std::fs::write(folder.join("Errands.md"), "Buy milk\n").unwrap();

    // 1. A stop after the take folder was made, before the note was moved
    //    into it: the empty folder is deleted and the note is taken.
    std::fs::create_dir_all(root.join("20261207T145900Z-0123abcd")).unwrap();
    let first = take().await.unwrap();
    assert_eq!(first.notes.len(), 1);
    let take_id = first.notes[0].take.clone();
    assert_eq!(takes(dir.path()), [take_id.clone()]);
    assert!(!folder.join("Errands.md").exists(), "taken out of the vault");
    assert_eq!(std::fs::read(root.join(&take_id).join("Errands.md")).unwrap(), b"Buy milk\n");

    // 2. A stop after the take, before the session answered: the next run
    //    gives the same taken note to the session again.
    let second = take().await.unwrap();
    assert_eq!(second.notes.iter().map(|n| n.take.clone()).collect::<Vec<_>>(), [take_id.clone()]);
    assert_eq!(std::fs::read(work.join("session/notes/note-1.md")).unwrap(), b"Buy milk\n");

    // 3. A stop after the commit, before the archive (a file named like the
    //    filed folder makes the archive fail): the next run writes the
    //    archive without a session and adds nothing.
    std::fs::write(folder.join("filed"), "").unwrap();
    answer(&work, serde_json::json!({"notes": [{"note": "note-1.md", "items": [{"category": "Home", "title": "Buy milk"}]}]}));
    let applied = notes::apply(&db, &folder, &work, now, chrono_tz::UTC).await.unwrap();
    assert_eq!(applied.notes[0].outcome, "failed");
    assert_eq!(keys(&db).await, [format!("{take_id}#1")]);
    assert!(root.join(&take_id).join("Errands.md").exists(), "the taken note stays");
    std::fs::remove_file(folder.join("filed")).unwrap();
    let third = take().await.unwrap();
    assert!(third.notes.is_empty(), "no session for a committed note");
    assert_eq!(third.finished, ["Errands.md"]);
    assert_eq!(names(&month), [format!("Errands [{take_id}].md")]);
    assert!(takes(dir.path()).is_empty());
    assert_eq!(listing(&db, true).await.unwrap().items.len(), 1);

    // 4. A stop after the archive, before the taken note was deleted: the
    //    next run finds the archive by its take id and writes no second one.
    std::fs::create_dir(root.join(&take_id)).unwrap();
    std::fs::write(root.join(&take_id).join("Errands.md"), "Buy milk\n").unwrap();
    let fourth = take().await.unwrap();
    assert_eq!(fourth.finished, ["Errands.md"]);
    assert_eq!(names(&month), [format!("Errands [{take_id}].md")], "one archive");
    assert!(takes(dir.path()).is_empty());
    assert_eq!(listing(&db, true).await.unwrap().items.len(), 1);
}

/// Review 3, finding 1: the archive's name comes from the take id
/// (`<name> [<take id>].md`) and is created only when no file has it. Two
/// notes of one name get two archives; a file of the archive's name without
/// the take's line is never replaced and the taken note stays; with the
/// take's line it is the archive and only the taken note is deleted.
#[tokio::test]
async fn the_archive_is_named_by_the_take_id_and_never_replaces_a_file() {
    let dir = tempfile::tempdir().unwrap();
    let db = ledger(dir.path()).await;
    let (_, folder) = vault(dir.path());
    let work = work_dir(dir.path());
    let month = folder.join("filed/2026-12");
    std::fs::create_dir_all(&month).unwrap();
    std::fs::write(month.join("todo.md"), "an older archive, edited by hand\n").unwrap();
    let now = at("2026-12-07T15:00:00Z");
    let mut archives = Vec::new();
    for (text, title) in [("first\n", "First"), ("second\n", "Second")] {
        std::fs::write(folder.join("todo.md"), text).unwrap();
        let read = sha(&folder.join("todo.md"));
        let filed = notes::file(&db, &folder, "todo.md", &read, vec![item("Home", title)], now, chrono_tz::UTC).await.unwrap();
        let take_id = keys(&db).await.into_iter().find(|k| !archives.iter().any(|(t, _): &(String, String)| k.starts_with(t.as_str()))).unwrap();
        let take_id = take_id.split('#').next().unwrap().to_owned();
        assert_eq!(PathBuf::from(&filed.moved_to), month.join(format!("todo [{take_id}].md")));
        archives.push((take_id, text.to_owned()));
    }
    assert_eq!(std::fs::read_to_string(month.join("todo.md")).unwrap(), "an older archive, edited by hand\n");
    for (take_id, text) in &archives {
        assert!(std::fs::read_to_string(month.join(format!("todo [{take_id}].md"))).unwrap().starts_with(text.as_str()));
    }

    // A taken note whose archive name is held by another file.
    let take_id = "20261207T150000Z-0123abcd";
    let root = dir.path().join(notes::TAKEN_DIR);
    std::fs::create_dir(root.join(take_id)).unwrap();
    std::fs::write(root.join(take_id).join("Errands.md"), "Buy milk\n").unwrap();
    let held = month.join(format!("Errands [{take_id}].md"));
    std::fs::write(&held, "written by hand\n").unwrap();
    let taken = notes::take(&db, &folder, &work, Utc::now(), std::time::Duration::ZERO, chrono_tz::UTC).await.unwrap();
    assert_eq!(taken.notes.len(), 1);
    answer(&work, serde_json::json!({"notes": [{"note": "note-1.md", "items": [{"category": "Home", "title": "Buy milk"}]}]}));
    let applied = notes::apply(&db, &folder, &work, Utc::now(), chrono_tz::UTC).await.unwrap();
    assert_eq!(applied.notes[0].outcome, "failed");
    assert!(applied.notes[0].error.as_deref().unwrap().contains("is not the archive of the take"), "{applied:?}");
    assert_eq!(std::fs::read_to_string(&held).unwrap(), "written by hand\n", "never replaced");
    assert!(root.join(take_id).join("Errands.md").exists(), "the taken note stays");
    assert_eq!(listing(&db, true).await.unwrap().items.len(), 3);

    // The same file with the take's line counts as the archive.
    std::fs::write(&held, format!("Buy milk\n\n---\nfiled\nneeds-me-take: {take_id}\n")).unwrap();
    let again = notes::take(&db, &folder, &work, Utc::now(), std::time::Duration::ZERO, chrono_tz::UTC).await.unwrap();
    assert_eq!(again.finished, ["Errands.md"]);
    assert!(std::fs::read_to_string(&held).unwrap().starts_with("Buy milk\n"));
    assert_eq!(names(&month).len(), 4, "the older file, two archives of todo.md and one of Errands.md");
    assert!(takes(dir.path()).is_empty());
    assert_eq!(listing(&db, true).await.unwrap().items.len(), 3);
}

/// Review 3, finding 2: a note is taken by one rename, and the job takes
/// nothing when the folder of taken notes is on another file system than
/// the notes folder.
#[tokio::test]
async fn a_note_is_taken_by_one_rename_on_one_file_system_only() {
    let dir = tempfile::tempdir().unwrap();
    let db = ledger(dir.path()).await;
    let (_, folder) = vault(dir.path());
    let root = dir.path().join("taken");
    std::fs::create_dir(&root).unwrap();
    let now = Utc::now();
    std::fs::write(folder.join("Renamed.md"), "Buy milk\n").unwrap();
    notes::check_same_file_system(&folder, &root).unwrap();
    let taken = notes::take_note(&folder, &root, "Renamed.md", now).unwrap().unwrap();
    assert_eq!(std::fs::read(&taken.path).unwrap(), b"Buy milk\n");
    assert!(!folder.join("Renamed.md").exists());
    // A note gone before the take: nothing is taken and no folder is left.
    assert!(notes::take_note(&folder, &root, "Gone.md", now).unwrap().is_none());
    assert_eq!(names(&root).len(), 1);

    // A notes folder on another file system (`/dev` on macOS, `/proc` on
    // Linux): the job refuses before it takes or reads anything.
    use std::os::unix::fs::MetadataExt;
    let here = std::fs::metadata(dir.path()).unwrap().dev();
    let Some(other) = ["/dev", "/proc"].into_iter().map(Path::new).find(|p| std::fs::metadata(p).is_ok_and(|m| m.dev() != here)) else {
        return;
    };
    let error = notes::check_same_file_system(other, &root).unwrap_err();
    assert!(format!("{error:#}").contains("on another file system"), "{error:#}");
    let error = notes::take(&db, other, &work_dir(dir.path()), now, std::time::Duration::ZERO, chrono_tz::UTC).await.unwrap_err();
    assert!(format!("{error:#}").contains("so no note is taken"), "{error:#}");
    assert!(takes(dir.path()).is_empty());
    assert!(!dir.path().join("work").join(notes::MANIFEST_FILE).exists());
}

/// A note written again in the vault after it was taken (an edit that
/// Syncthing brings back) is a new note for a later run; the taken note is
/// filed with what the session read from it.
#[tokio::test]
async fn an_edit_in_the_vault_after_the_take_is_a_new_note() {
    let dir = tempfile::tempdir().unwrap();
    let db = ledger(dir.path()).await;
    let (_, folder) = vault(dir.path());
    let work = work_dir(dir.path());
    let now = Utc::now() + TimeDelta::seconds(5);
    std::fs::write(folder.join("A.md"), "Buy milk\n").unwrap();
    let first = notes::take(&db, &folder, &work, now, std::time::Duration::ZERO, chrono_tz::UTC).await.unwrap();
    std::fs::write(folder.join("A.md"), "Buy batteries\n").unwrap();
    answer(&work, serde_json::json!({"notes": [{"note": "note-1.md", "items": [{"category": "Home", "title": "Buy milk"}]}]}));
    let applied = notes::apply(&db, &folder, &work, now, chrono_tz::UTC).await.unwrap();
    assert_eq!(applied.notes[0].outcome, "filed");
    assert_eq!(std::fs::read_to_string(folder.join("A.md")).unwrap(), "Buy batteries\n", "the new note is not touched");
    let second = notes::take(&db, &folder, &work, now, std::time::Duration::ZERO, chrono_tz::UTC).await.unwrap();
    assert_eq!(second.notes.len(), 1);
    assert_ne!(second.notes[0].take, first.notes[0].take);
    assert_eq!(std::fs::read(work.join("session/notes/note-1.md")).unwrap(), b"Buy batteries\n");
}

/// The program, not the session, keeps a task inside the list's
/// categories: a name the list does not have is replaced by the closest
/// existing one, and the description says so. A bad field refuses the
/// whole note before it is taken.
#[tokio::test]
async fn an_unknown_category_is_replaced_by_the_closest_and_a_bad_task_files_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let db = ledger(dir.path()).await;
    add_category(&db, "Health").await.unwrap();
    let (_, folder) = vault(dir.path());
    std::fs::write(folder.join("Mixed.md"), "two tasks\n").unwrap();
    let read = sha(&folder.join("Mixed.md"));
    let mut bad_date = item("Home", "Later");
    bad_date.due_at = Some("next Friday".into());
    let error = notes::file(&db, &folder, "Mixed.md", &read, vec![item("Home", "Fine"), bad_date], Utc::now(), chrono_tz::UTC)
        .await
        .unwrap_err();
    assert!(super::is_refusal(&error), "{error:#}");
    assert!(listing(&db, true).await.unwrap().items.is_empty(), "one check for the note");
    assert!(folder.join("Mixed.md").exists());
    // An empty list of tasks and a name outside the folder are refused.
    assert!(super::is_refusal(&notes::file(&db, &folder, "Mixed.md", &read, vec![], Utc::now(), chrono_tz::UTC).await.unwrap_err()));
    assert!(super::is_refusal(&notes::file(&db, &folder, "../attention.db", &read, vec![item("Home", "x")], Utc::now(), chrono_tz::UTC).await.unwrap_err()));
    assert!(super::is_refusal(&notes::file(&db, &folder, "README.md", &read, vec![item("Home", "x")], Utc::now(), chrono_tz::UTC).await.unwrap_err()));
    let mut pets = item("Helth", "Take the dog to the vet");
    pets.named_category = Some("Pets".into());
    let filed = notes::file(&db, &folder, "Mixed.md", &read, vec![item("home", "Fine"), pets], Utc::now(), chrono_tz::UTC)
        .await
        .unwrap();
    let items = listing(&db, true).await.unwrap().items;
    let by_id = |id: &str| items.iter().find(|i| i.id == id).unwrap().clone();
    assert_eq!(by_id(&filed.ids[0]).category, "Home");
    assert_eq!(by_id(&filed.ids[0]).description, None);
    let vet = by_id(&filed.ids[1]);
    assert_eq!(vet.category, "Health");
    assert_eq!(vet.description.as_deref(), Some("The note named the category Pets, which does not exist; filed under Health."));
}

/// A note the session cannot read as tasks is archived as not filed, with
/// the reason in the archive and one problem record that names it.
#[tokio::test]
async fn a_note_the_session_cannot_read_is_archived_with_one_problem() {
    let dir = tempfile::tempdir().unwrap();
    let db = ledger(dir.path()).await;
    let (_, folder) = vault(dir.path());
    let work = work_dir(dir.path());
    let now = Utc::now() + TimeDelta::seconds(5);
    std::fs::write(folder.join("Unclear.md"), "the blue one??\n").unwrap();
    notes::take(&db, &folder, &work, now, std::time::Duration::ZERO, chrono_tz::UTC).await.unwrap();
    answer(&work, serde_json::json!({"notes": [{"note": "note-1.md", "cannot_file": "It names no task."}]}));
    let applied = notes::apply(&db, &folder, &work, now, chrono_tz::UTC).await.unwrap();
    assert_eq!(applied.notes[0].outcome, "not_filed");
    let archived = folder.join("filed").join(now.format("%Y-%m").to_string()).join(format!("Unclear [{}].md", applied.notes[0].take));
    let text = std::fs::read_to_string(&archived).unwrap();
    assert!(text.starts_with("the blue one??\n") && text.contains("Not filed on the needs-me list: It names no task."), "{text}");
    let found = super::problems::list(&db, false).await.unwrap();
    assert_eq!(found.len(), 1);
    assert_eq!(found[0].detail["file"], "Unclear.md");
    assert_eq!(found[0].detail["archived"], archived.display().to_string());
    assert!(listing(&db, true).await.unwrap().items.is_empty());
    assert!(!folder.join("Unclear.md").exists() && takes(dir.path()).is_empty());
}

#[tokio::test]
async fn a_note_changed_in_the_last_two_minutes_waits_for_a_later_run() {
    let dir = tempfile::tempdir().unwrap();
    let db = ledger(dir.path()).await;
    let (_, folder) = vault(dir.path());
    std::fs::write(folder.join("Fresh.md"), "being written\n").unwrap();
    std::fs::write(folder.join("Fresh.sync-conflict-20261207-101500-ABCDEFG.md"), "other version\n").unwrap();
    let waiting = notes::waiting(&db, &folder, std::time::SystemTime::now(), notes::SETTLE).await.unwrap();
    assert!(waiting.notes.is_empty());
    assert_eq!(waiting.settling, 1);
    assert_eq!(waiting.conflict_copies.len(), 1);
    let later = std::time::SystemTime::now() + notes::SETTLE;
    assert_eq!(notes::waiting(&db, &folder, later, notes::SETTLE).await.unwrap().notes.len(), 1);
}

#[tokio::test]
async fn a_synced_replacement_is_not_filed_with_tasks_read_from_the_old_note() {
    let dir = tempfile::tempdir().unwrap();
    let db = ledger(dir.path()).await;
    let (_, folder) = vault(dir.path());
    let note = folder.join("Errands.md");
    std::fs::write(&note, "Buy milk\n").unwrap();
    let now = Utc::now();
    let waiting = notes::waiting(&db, &folder, now.into(), std::time::Duration::ZERO).await.unwrap();
    assert_eq!(waiting.notes[0].file, "Errands.md");
    assert_eq!(std::fs::read_to_string(&note).unwrap(), "Buy milk\n");

    let incoming = folder.join(".syncthing.Errands.md.tmp");
    std::fs::write(&incoming, "Buy batteries\n").unwrap();
    std::fs::rename(incoming, &note).unwrap();
    let _ = notes::file(&db, &folder, "Errands.md", &waiting.notes[0].sha256, vec![item("Home", "Buy milk")], now, chrono_tz::UTC).await;

    assert!(listing(&db, true).await.unwrap().items.is_empty());
    assert_eq!(std::fs::read_to_string(&note).unwrap(), "Buy batteries\n");
}

#[tokio::test]
async fn note_waiting_skips_links_and_oversized_notes_without_blocking_small_ones() {
    let dir = tempfile::tempdir().unwrap();
    let db = ledger(dir.path()).await;
    let (_, folder) = vault(dir.path());
    let small = folder.join("Small.md");
    std::fs::write(&small, "Buy milk\n").unwrap();
    std::os::unix::fs::symlink(&small, folder.join("Link.md")).unwrap();
    std::fs::File::create(folder.join("Large.md")).unwrap().set_len(32 * 1024 * 1024).unwrap();
    let waiting = notes::waiting(&db, &folder, std::time::SystemTime::now(), std::time::Duration::ZERO).await.unwrap();
    let files: Vec<_> = waiting.notes.iter().map(|note| note.file.as_str()).collect();
    assert!(!files.contains(&"Link.md"));
    assert_eq!(files, ["Small.md"]);
}

#[test]
fn an_offline_note_name_fits_on_linux_with_sixty_multibyte_letters() {
    let dir = tempfile::tempdir().unwrap();
    let (_, folder) = vault(dir.path());
    let title = "𐐀".repeat(60);
    let input = new_item(&title, "Home");
    assert!(super::check_new(input.clone()).is_ok());
    let path = notes::write(&folder, &input, Utc::now(), chrono_tz::UTC).unwrap();
    assert!(std::fs::read_to_string(&path).unwrap().contains(&title));
    let name = path.file_name().unwrap().to_str().unwrap();
    assert!(name.len() <= 255, "{name} is {} bytes", name.len());
}

/// Syncthing does not copy a file whose name holds a word of the exclusion
/// floor, so the name of a note leaves those words out. The text keeps the
/// title, and the same request with another title is still refused.
#[test]
fn an_offline_note_with_a_credential_word_in_its_title_has_a_name_that_syncs() {
    let floor = crate::vault::exclude::Exclusions::new(&[], "").unwrap();
    let dir = tempfile::tempdir().unwrap();
    let (_, folder) = vault(dir.path());
    let op = "0b1c2d3e-0000-4000-8000-00000000000";
    for (n, title, part) in [
        (1, "Reset password", "Reset"),
        (2, "Trocar a senha do banco", "Trocar a do banco"),
        (3, "Renew the API-KEY, then the secret/token", "Renew the then the token"),
        (4, "Passwords", "task"),
        (5, "Clean the homelab", "Clean the homelab"),
    ] {
        let id = format!("{op}{n}");
        let path = notes::write_for(&folder, &new_item(title, "Home"), &id, Utc::now(), chrono_tz::UTC).unwrap();
        let name = path.file_name().unwrap().to_str().unwrap();
        assert_eq!(name, format!("{part} (op {id}).md"));
        assert!(!floor.path_excluded(&format!("2-Daily-Notes/_needs-me/{name}")), "{name}");
        let text = std::fs::read_to_string(&path).unwrap();
        assert_eq!(notes::parse_written(&text).unwrap().title, title);
    }
    let again = |title: &str| notes::write_for(&folder, &new_item(title, "Home"), &format!("{op}1"), Utc::now(), chrono_tz::UTC);
    assert!(again("Reset password").is_ok());
    assert!(super::is_refusal(&again("Reset secret").unwrap_err()));
}

/// The filed folder is never followed through a link: nothing is written
/// where the link points; the tasks are committed and the taken note waits
/// until the folder is a real folder.
#[tokio::test]
async fn a_filed_folder_that_is_a_link_is_not_used() {
    let dir = tempfile::tempdir().unwrap();
    let db = ledger(dir.path()).await;
    let (_, folder) = vault(dir.path());
    let elsewhere = dir.path().join("elsewhere");
    std::fs::create_dir(&elsewhere).unwrap();
    std::os::unix::fs::symlink(&elsewhere, folder.join("filed")).unwrap();
    let note = folder.join("Errands.md");
    std::fs::write(&note, "Buy milk\n").unwrap();
    let error = notes::file(&db, &folder, "Errands.md", &sha(&note), vec![item("Home", "Buy milk")], Utc::now(), chrono_tz::UTC)
        .await
        .unwrap_err();
    assert!(format!("{error:#}").contains("not a folder"), "{error:#}");
    assert!(names(&elsewhere).is_empty());
    assert_eq!(takes(dir.path()).len(), 1, "the taken note waits");
    assert_eq!(listing(&db, true).await.unwrap().items.len(), 1);
    std::fs::remove_file(folder.join("filed")).unwrap();
    let taken = notes::take(&db, &folder, &work_dir(dir.path()), Utc::now(), std::time::Duration::ZERO, chrono_tz::UTC).await.unwrap();
    assert_eq!(taken.finished, ["Errands.md"]);
    assert_eq!(listing(&db, true).await.unwrap().items.len(), 1);
}

// ── the operation id in a note's name (decision 2) ────────────────────────

fn keyed(title: &str, key: &str) -> NewItem {
    let mut input = new_item(title, "Home");
    input.source = "dashboard".into();
    input.source_key = Some(key.into());
    input
}

/// The Mac names a note by the add's operation id and creates it only once:
/// the same add written again returns the same note, the same request with
/// another title is refused, and the note's text carries no id.
#[test]
fn the_same_offline_add_written_twice_is_one_note() {
    let dir = tempfile::tempdir().unwrap();
    let (_, folder) = vault(dir.path());
    let input = keyed("Buy batteries", "form-1");
    let op = super::ops::add_op_id("dashboard", Some("form-1"));
    let first = notes::write(&folder, &input, Utc::now(), chrono_tz::UTC).unwrap();
    let name = first.file_name().unwrap().to_str().unwrap().to_owned();
    assert_eq!(name, format!("Buy batteries (op {op}).md"));
    assert_eq!(notes::op_in_name(&name), Some(op.as_str()));
    assert_eq!(notes::write(&folder, &input, Utc::now(), chrono_tz::UTC).unwrap(), first);
    let mut changed = input.clone();
    changed.title = "Buy other batteries".into();
    assert!(super::is_refusal(&notes::write(&folder, &changed, Utc::now(), chrono_tz::UTC).unwrap_err()));
    // A CLI add: the id of the command's operation; the same id again (a
    // retry inside the command) is the same note.
    let cli = new_item("Call the bank", "Home");
    let one = notes::write_for(&folder, &cli, "0b1c2d3e-0000-4000-8000-000000000001", Utc::now(), chrono_tz::UTC).unwrap();
    let two = notes::write_for(&folder, &cli, "0b1c2d3e-0000-4000-8000-000000000001", Utc::now(), chrono_tz::UTC).unwrap();
    assert_eq!(one, two);
    assert_eq!(names(&folder).len(), 3, "two notes and the README");
    let text = std::fs::read_to_string(&first).unwrap();
    assert!(!text.contains("op_id") && !text.contains("add_sha256"), "{text}");
    // After the note was filed (archived under filed/), it is still found.
    let month = folder.join("filed/2026-12");
    std::fs::create_dir_all(&month).unwrap();
    std::fs::rename(&first, month.join(&name)).unwrap();
    assert_eq!(notes::find_written(&folder, &op).unwrap(), Some(month.join(&name)));
    assert_eq!(notes::write(&folder, &input, Utc::now(), chrono_tz::UTC).unwrap(), month.join(&name));
}

/// The same add sent online after the connection returned, then its note
/// filed: the filing adds nothing for the note and records why. A note name
/// with an operation id that the list does not hold files a new task and
/// records no operation.
#[tokio::test]
async fn a_note_of_an_add_made_online_first_adds_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let db = ledger(dir.path()).await;
    let (_, folder) = vault(dir.path());
    let input = keyed("Buy batteries", "form-1");
    let op = super::ops::add_op_id("dashboard", Some("form-1"));
    let path = notes::write(&folder, &input, Utc::now(), chrono_tz::UTC).unwrap();
    let online = add_with(&db, input.clone(), Some(&op), Utc::now()).await.unwrap();
    let name = path.file_name().unwrap().to_str().unwrap();
    let filed = notes::file(&db, &folder, name, &sha(&path), vec![item("Home", "Buy batteries")], Utc::now(), chrono_tz::UTC)
        .await
        .unwrap();
    assert_eq!(filed.outcome, "skipped");
    assert!(filed.ids.is_empty());
    assert_eq!(listing(&db, true).await.unwrap().items.iter().map(|i| i.id.clone()).collect::<Vec<_>>(), [online.id]);
    let archive = std::fs::read_to_string(&filed.moved_to).unwrap();
    assert!(archive.contains("was already made online"), "{archive}");
    let found = super::problems::list(&db, false).await.unwrap();
    assert_eq!(found.len(), 1);
    assert_eq!(found[0].detail["file"], name);
    // A hand-written note with an unknown id in its name: a new task, no
    // operation recorded, so the real add of that id makes its own task.
    let claimed = "0b1c2d3e-0000-4000-8000-000000000002";
    let hand = folder.join(format!("Buy bread (op {claimed}).md"));
    std::fs::write(&hand, "Buy bread\n").unwrap();
    let bread = notes::file(&db, &folder, hand.file_name().unwrap().to_str().unwrap(), &sha(&hand), vec![item("Home", "Buy bread")], Utc::now(), chrono_tz::UTC)
        .await
        .unwrap();
    assert_eq!(bread.outcome, "filed");
    assert_eq!(super::ops::status(&db, claimed).await.unwrap()["outcome"], "unknown");
    let real = add_with(&db, new_item("Call the bank", "Home"), Some(claimed), Utc::now()).await.unwrap();
    assert_ne!(real.id, bread.ids[0]);
    assert_eq!(listing(&db, true).await.unwrap().items.len(), 3);
}

/// Review 3, finding 3: a note is skipped as added online only when it
/// still holds exactly the applied add of the id in its name (the digest of
/// the add read back from the note equals the stored digest). A hand-written
/// note, or the Mac's note edited by hand, under that name is filed.
#[tokio::test]
async fn a_name_with_an_applied_id_does_not_hide_a_different_note() {
    let dir = tempfile::tempdir().unwrap();
    let db = ledger(dir.path()).await;
    let (_, folder) = vault(dir.path());
    let mut input = keyed("Buy batteries", "form-1");
    input.description = Some("AA, not AAA.\n\nTwo packs.\n".into());
    input.due_at = Some("2026-12-20".into());
    input.urgent = Some(false);
    input.source_url = Some("https://example.com/batteries".into());
    let op = super::ops::add_op_id("dashboard", Some("form-1"));
    let path = notes::write(&folder, &input, Utc::now(), chrono_tz::UTC).unwrap();
    let name = path.file_name().unwrap().to_str().unwrap().to_owned();
    let text = std::fs::read_to_string(&path).unwrap();
    assert_eq!(notes::parse_written(&text), Some(input.clone()), "{text}");
    add_with(&db, input.clone(), Some(&op), Utc::now()).await.unwrap();

    // The Mac's note edited by hand (another title): filed as a new note.
    std::fs::write(&path, text.replace("# Buy batteries", "# Buy batteries and bulbs")).unwrap();
    let edited = notes::file(&db, &folder, &name, &sha(&path), vec![item("Home", "Buy batteries and bulbs")], Utc::now(), chrono_tz::UTC)
        .await
        .unwrap();
    assert_eq!(edited.outcome, "filed");

    // A hand-written note under the same name: filed as a new note.
    std::fs::write(&path, "Call the bank\n").unwrap();
    let hand = notes::file(&db, &folder, &name, &sha(&path), vec![item("Home", "Call the bank")], Utc::now(), chrono_tz::UTC)
        .await
        .unwrap();
    assert_eq!(hand.outcome, "filed");
    assert!(super::problems::list(&db, false).await.unwrap().is_empty());

    // The Mac's note unchanged: skipped.
    std::fs::write(&path, &text).unwrap();
    let same = notes::file(&db, &folder, &name, &sha(&path), vec![item("Home", "Buy batteries")], Utc::now(), chrono_tz::UTC)
        .await
        .unwrap();
    assert_eq!(same.outcome, "skipped");
    let titles: Vec<String> = listing(&db, true).await.unwrap().items.into_iter().map(|i| i.title).collect();
    assert_eq!(titles.len(), 3, "{titles:?}");
    assert!(titles.contains(&"Buy batteries and bulbs".to_owned()) && titles.contains(&"Call the bank".to_owned()));
}

// ── size and name limits ──────────────────────────────────────────────────

/// A large note is never read in full and gets one problem record; the
/// Mac's block names it as too large; small notes are taken as usual.
#[tokio::test]
async fn a_large_note_gets_one_problem_and_is_never_copied() {
    let dir = tempfile::tempdir().unwrap();
    let db = ledger(dir.path()).await;
    let (_, folder) = vault(dir.path());
    std::fs::write(folder.join("Small.md"), "Buy milk\n").unwrap();
    std::fs::File::create(folder.join("Large.md")).unwrap().set_len(notes::MAX_NOTE_BYTES + 1).unwrap();
    let work = work_dir(dir.path());
    for _ in 0..2 {
        let taken = notes::take(&db, &folder, &work, Utc::now(), std::time::Duration::ZERO, chrono_tz::UTC).await.unwrap();
        assert_eq!(taken.too_large, ["Large.md"]);
        assert_eq!(taken.notes.iter().map(|n| n.file.as_str()).collect::<Vec<_>>(), ["Small.md"]);
    }
    assert_eq!(names(&work.join("session/notes")), ["note-1.md"]);
    let problems = super::problems::list(&db, false).await.unwrap();
    assert_eq!(problems.len(), 1);
    assert_eq!(problems[0].detail["file"], "Large.md");
    assert!(folder.join("Large.md").exists());
    let block = notes::block(&folder);
    let large = block.notes.iter().find(|n| n.file == "Large.md").unwrap();
    assert!(large.note.as_deref().unwrap().contains("Larger than 64 KiB"));
}

/// A note name longer than 227 bytes is not taken; an unreadable note does
/// not stop the others.
#[tokio::test]
async fn a_long_name_and_an_unreadable_note_do_not_stop_the_others() {
    let dir = tempfile::tempdir().unwrap();
    let db = ledger(dir.path()).await;
    let (_, folder) = vault(dir.path());
    let long = format!("{}.md", "a".repeat(notes::MAX_NAME_BYTES));
    std::fs::write(folder.join(&long), "Buy milk\n").unwrap();
    let locked = folder.join("Locked.md");
    std::fs::write(&locked, "secret\n").unwrap();
    std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o000)).unwrap();
    std::fs::write(folder.join("Fine.md"), "Call the bank\n").unwrap();
    let waiting = notes::waiting(&db, &folder, std::time::SystemTime::now(), std::time::Duration::ZERO).await.unwrap();
    std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o600)).unwrap();
    assert_eq!(waiting.name_too_long, [long.clone()]);
    assert_eq!(waiting.notes.iter().map(|n| n.file.as_str()).collect::<Vec<_>>(), ["Fine.md"]);
    assert_eq!(waiting.unreadable.len(), 1, "{:?}", waiting.unreadable);
    assert!(super::is_refusal(
        &notes::file(&db, &folder, &long, &sha(&folder.join(&long)), vec![item("Home", "Buy milk")], Utc::now(), chrono_tz::UTC)
            .await
            .unwrap_err()
    ));
}

// ── the session reads copies and proposes; the program files ──────────────

fn answer(work: &Path, value: serde_json::Value) {
    std::fs::write(work.join("session/answer.json"), value.to_string()).unwrap();
}

/// `take` moves each waiting note out of the vault and copies it for the
/// session; `apply` files from the answer only.
#[tokio::test]
async fn take_copies_the_notes_and_apply_files_them_from_the_answer() {
    let dir = tempfile::tempdir().unwrap();
    let db = ledger(dir.path()).await;
    let (_, folder) = vault(dir.path());
    std::fs::write(folder.join("Errands.md"), "Buy milk and call the plumber\n").unwrap();
    std::fs::write(folder.join("Unclear.md"), "the blue one??\n").unwrap();
    let work = work_dir(dir.path());
    let now = Utc::now();
    let taken = notes::take(&db, &folder, &work, now, std::time::Duration::ZERO, chrono_tz::UTC).await.unwrap();
    assert_eq!(taken.notes.len(), 2);
    for note in &taken.notes {
        let copied = std::fs::read(work.join("session/notes").join(&note.copy)).unwrap();
        assert_eq!(copied, std::fs::read(dir.path().join(notes::TAKEN_DIR).join(&note.take).join(&note.file)).unwrap());
        assert!(!folder.join(&note.file).exists());
    }
    assert!(work.join("manifest.json").is_file());
    answer(
        &work,
        serde_json::json!({"notes": [
            {"note": "note-1.md", "items": [{"category": "Home", "title": "Buy milk"}, {"category": "Home", "title": "Call the plumber", "due_at": "2026-12-12"}]},
            {"note": "note-2.md", "cannot_file": "It names no task."}
        ]}),
    );
    let applied = notes::apply(&db, &folder, &work, now, chrono_tz::UTC).await.unwrap();
    assert_eq!(applied.failed, 0);
    let outcomes: Vec<_> = applied.notes.iter().map(|n| (n.file.as_str(), n.outcome.as_str())).collect();
    assert_eq!(outcomes, [("Errands.md", "filed"), ("Unclear.md", "not_filed")]);
    assert_eq!(listing(&db, true).await.unwrap().items.len(), 2);
    assert!(takes(dir.path()).is_empty());
    let again = notes::take(&db, &folder, &work, now, std::time::Duration::ZERO, chrono_tz::UTC).await.unwrap();
    assert!(again.notes.is_empty());
    assert!(names(&work.join("session/notes")).is_empty(), "earlier copies are deleted");
}

/// An answer that is missing or fails the schema files nothing; the taken
/// notes stay for the next run.
#[tokio::test]
async fn an_answer_that_is_missing_or_breaks_the_schema_files_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let db = ledger(dir.path()).await;
    let (_, folder) = vault(dir.path());
    std::fs::write(folder.join("A.md"), "Buy milk\n").unwrap();
    std::fs::write(folder.join("B.md"), "Call the bank\n").unwrap();
    let work = work_dir(dir.path());
    let now = Utc::now();
    notes::take(&db, &folder, &work, now, std::time::Duration::ZERO, chrono_tz::UTC).await.unwrap();
    let invalid = |e: anyhow::Error| e.chain().any(|c| c.is::<notes::AnswerInvalid>());
    assert!(invalid(notes::apply(&db, &folder, &work, now, chrono_tz::UTC).await.unwrap_err()), "no answer file");
    let good = serde_json::json!({"category": "Home", "title": "Buy milk"});
    for bad in [
        serde_json::json!({"notes": [{"note": "note-1.md", "items": [good]}]}),
        serde_json::json!({"notes": [{"note": "note-1.md", "items": [good]}, {"note": "note-2.md", "items": [good]}, {"note": "note-3.md", "items": [good]}]}),
        serde_json::json!({"notes": [{"note": "note-1.md", "items": [good]}, {"note": "note-1.md", "items": [good]}, {"note": "note-2.md", "items": [good]}]}),
        serde_json::json!({"notes": [{"note": "note-1.md", "items": [good], "cannot_file": "x"}, {"note": "note-2.md", "items": [good]}]}),
        serde_json::json!({"notes": [{"note": "note-1.md", "items": [good]}, {"note": "note-2.md", "items": [{"category": "Home", "title": "x", "run": "rm -rf /"}]}]}),
        serde_json::json!({"notes": [{"note": "note-1.md", "items": [good]}, {"note": "note-2.md", "items": [{"category": "Home", "title": "x", "due_at": "Friday"}]}]}),
        serde_json::json!({"notes": [{"note": "note-1.md", "items": [good]}, {"note": "../A.md", "items": [good]}]}),
        serde_json::json!({"notes": [{"note": "note-1.md", "items": []}, {"note": "note-2.md", "items": [good]}]}),
        serde_json::json!({"notes": [{"note": "note-1.md", "items": [good]}, {"note": "note-2.md", "cannot_file": ""}]}),
        serde_json::json!([]),
    ] {
        answer(&work, bad.clone());
        assert!(invalid(notes::apply(&db, &folder, &work, now, chrono_tz::UTC).await.unwrap_err()), "{bad}");
    }
    std::fs::write(work.join("session/answer.json"), vec![b' '; 600 * 1024]).unwrap();
    assert!(invalid(notes::apply(&db, &folder, &work, now, chrono_tz::UTC).await.unwrap_err()), "too large");
    assert!(listing(&db, true).await.unwrap().items.is_empty());
    assert_eq!(takes(dir.path()).len(), 2, "both notes stay taken");
    let next = notes::take(&db, &folder, &work, now, std::time::Duration::ZERO, chrono_tz::UTC).await.unwrap();
    assert_eq!(next.notes.len(), 2);
}

/// Decision 5: a restore refuses while the filing job holds its lock, and
/// `note file` by hand refuses while a run or a restore holds it.
#[tokio::test]
async fn a_restore_and_a_hand_filing_refuse_while_the_filing_job_runs() {
    let dir = tempfile::tempdir().unwrap();
    let db = ledger(dir.path()).await;
    let (_, folder) = vault(dir.path());
    let db_path = dir.path().join("attention.db");
    let backups = dir.path().join("backups");
    let copy = backup::write_backup(&db, &backups, Utc::now()).await.unwrap();
    let held = super::files::try_lock(&notes::lock_path_for(&db_path)).unwrap().unwrap();
    let error = backup::restore(&db, &db_path, &copy, &backups, true, false).await.unwrap_err();
    assert!(format!("{error:#}").contains("filing job of offline notes is running"), "{error:#}");
    std::fs::write(folder.join("A.md"), "Buy milk\n").unwrap();
    let error = notes::file(&db, &folder, "A.md", &sha(&folder.join("A.md")), vec![item("Home", "Buy milk")], Utc::now(), chrono_tz::UTC)
        .await
        .unwrap_err();
    assert!(super::is_refusal(&error), "{error:#}");
    assert!(folder.join("A.md").exists());
    drop(held);
    backup::restore(&db, &db_path, &copy, &backups, true, false).await.unwrap();
}


// ── the Mac: reads, offline notes, unanswered changes ─────────────────────

/// A stand-in for `ssh` that runs `body` (shell text that prints the reply).
fn fake_ssh(dir: &Path, body: &str) -> String {
    let script = dir.join("ssh");
    std::fs::write(&script, format!("#!/bin/sh\ncat > /dev/null\n{body}\n")).unwrap();
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
    script.display().to_string()
}

fn remote_with(ssh: String, sync: &Path, call: u64) -> Remote {
    Remote::from_section(Section {
        mode: remote::Mode::Remote,
        ssh_host: Some("homelab-test".into()),
        program: Some("/needs-me".into()),
        sync_dir: Some(sync.to_owned()),
        notes_dir: None,
        call_timeout_secs: call,
        connect_timeout_secs: 1,
        ssh_program: ssh,
        run_as: String::new(),
    })
    .unwrap()
}

#[tokio::test]
async fn an_offline_add_is_one_note_in_the_vault_and_other_changes_are_refused() {
    let dir = tempfile::tempdir().unwrap();
    let (sync, folder) = vault(dir.path());
    let down = remote_with(fake_ssh(dir.path(), "echo 'ssh: connect to host h port 22: Connection refused' >&2; exit 255"), &sync, 2);
    let mut input = new_item("Call the supplier", "Home");
    input.description = Some("Ask about the delivery.\nSecond line.".into());
    input.planned_at = Some("2026-12-09".into());
    input.due_at = Some("2026-12-10".into());
    let Added::Noted { path, message } = down.add(input).await.unwrap() else { panic!("not written as a note") };
    assert_eq!(path.parent().unwrap(), folder);
    assert!(message.contains("The homelab is not reachable") && message.contains("written as the note"), "{message}");
    let text = std::fs::read_to_string(&path).unwrap();
    for line in ["source: needs-me-offline", "# Call the supplier", "- Category: Home", "- Do on: 2026-12-09", "- Deadline: 2026-12-10", "Ask about the delivery.\nSecond line."] {
        assert!(text.contains(line), "{line:?} in {text}");
    }
    assert!(text.starts_with("---\ncreated: "));
    // The same title again: another note, never a replaced one.
    let Added::Noted { path: second, .. } = down.add(new_item("Call the supplier", "Home")).await.unwrap() else { panic!() };
    assert_ne!(second, path);
    assert_eq!(names(&folder).len(), 3, "two notes and the README");
    // An add with a source key (a dashboard form) sent twice while offline
    // gives one note.
    let mut keyed = new_item("From the form", "Home");
    keyed.source_key = Some("request-1".into());
    let Added::Noted { path: one, .. } = down.add(keyed.clone()).await.unwrap() else { panic!() };
    let Added::Noted { path: two, .. } = down.add(keyed).await.unwrap() else { panic!() };
    assert_eq!(one, two);
    assert_eq!(names(&folder).len(), 4, "three notes and the README");
    // Edit, done and delete are refused with the plain message.
    let error = down.write(&["edit".into(), "t1".into()], "{}").await.unwrap_err();
    assert!(error.is::<Offline>());
    assert!(error.to_string().contains("The change was not made"), "{error}");
    assert_eq!(names(&folder).len(), 4);
    // The read shows the notes apart from the list.
    let viewed = down.read(&Read::List { history: false }).await.unwrap();
    assert_eq!(viewed.origin.source, "unavailable");
    assert!(viewed.value["items"].as_array().unwrap().is_empty());
    assert_eq!(viewed.notes.notes.len(), 3);
    assert_eq!(viewed.notes.notes[0].title, "Call the supplier");
    // Other reads have no empty form: an error that says why.
    assert!(down.read(&Read::History { id: "x".into() }).await.is_err());
}

#[tokio::test]
async fn a_slow_homelab_costs_one_deadline_and_the_read_comes_from_the_snapshot() {
    let dir = tempfile::tempdir().unwrap();
    let db = ledger(dir.path()).await;
    let (sync_root, folder) = vault(dir.path());
    let sync = SyncDir::new(&sync_root);
    add_with(&db, new_item("From the copy", "Home"), None, Utc::now()).await.unwrap();
    let published = snapshot::publish(&db, &sync, Utc::now(), TimeDelta::hours(1)).await.unwrap().unwrap();
    std::fs::write(folder.join("Written by hand.md"), "# Water the plants\n").unwrap();
    let slow = remote_with(fake_ssh(dir.path(), "sleep 30"), &sync_root, 2);
    let started = std::time::Instant::now();
    let viewed = slow.read(&Read::List { history: false }).await.unwrap();
    assert!(started.elapsed() < std::time::Duration::from_secs(4), "{:?}", started.elapsed());
    assert_eq!(viewed.origin.source, "snapshot");
    assert_eq!(viewed.origin.taken_at.as_deref(), Some(published.taken_at.as_str()));
    assert!(viewed.origin.note.as_deref().unwrap().contains("copy of the list from"));
    assert_eq!(viewed.value["items"][0]["title"], "From the copy");
    assert_eq!(viewed.notes.label, "offline notes, not yet on the list");
    assert_eq!(viewed.notes.notes[0].title, "Water the plants");
    assert_eq!(viewed.value["items"].as_array().unwrap().len(), 1);
    let output = viewed.into_output();
    assert_eq!(output["origin"]["source"], "snapshot");
    assert_eq!(output["notes"]["notes"][0]["file"], "Written by hand.md");
    // A change sent without an answer is not reported as unmade, and the
    // Mac keeps no record of it.
    let started = std::time::Instant::now();
    let error = slow.write(&["edit".into(), "t1".into()], "{}").await.unwrap_err();
    assert!(started.elapsed() < remote::WRITE_BUDGET + std::time::Duration::from_secs(1), "{:?}", started.elapsed());
    assert!(error.is::<NotConfirmed>(), "{error}");
    assert!(error.to_string().starts_with("The homelab did not answer (no answer within 2 s). It is not confirmed whether the change was made"));
    assert!(error.to_string().contains("Read the list"));
    assert!(!error.to_string().contains("The change was not made"));
    // Review 5, finding 7: the copy on the Mac is older than the change, so
    // the message says that it cannot show the change, with both times.
    let text = error.to_string();
    assert!(
        text.contains(&format!("The copy of the list on this machine is from {}, before the change was sent", published.taken_at)),
        "{text}"
    );
    assert!(text.contains("only if it is not there") && !text.contains("it shows whether the change is there"), "{text}");
    let unconfirmed = error.downcast_ref::<NotConfirmed>().unwrap();
    assert!(unconfirmed.sent_at.as_str() > published.taken_at.as_str());
    // Without a copy the message says so.
    let no_copy = remote_with(fake_ssh(dir.path(), "sleep 30"), &dir.path().join("no-sync"), 2);
    let error = no_copy.write(&["edit".into(), "t1".into()], "{}").await.unwrap_err();
    assert!(error.to_string().contains("There is no copy of the list on this machine"), "{error}");
    // An add without an answer is not written as a note either: it may be
    // on the list.
    assert!(slow.add(new_item("Unanswered", "Home")).await.unwrap_err().is::<NotConfirmed>());
    assert_eq!(names(&folder), ["README.md", "Written by hand.md"]);
}

#[tokio::test]
async fn a_read_with_the_longest_deadline_answers_within_freedesks_limit() {
    let dir = tempfile::tempdir().unwrap();
    let db = ledger(dir.path()).await;
    let sync = SyncDir::new(dir.path().join("sync"));
    snapshot::publish(&db, &sync, Utc::now(), TimeDelta::hours(1)).await.unwrap();
    let slow = remote_with(fake_ssh(dir.path(), "sleep 30"), &sync.root, remote::MAX_CALL_SECS);
    let started = std::time::Instant::now();
    let viewed = slow.read(&Read::List { history: false }).await.unwrap();
    // FreeDesk stops a read after 8 s; the SSH part gets at most
    // READ_BUDGET - SNAPSHOT_RESERVE, the copy and the notes the rest.
    assert!(started.elapsed() < remote::READ_BUDGET, "{:?}", started.elapsed());
    assert_eq!(viewed.origin.source, "snapshot");
}

// ── removing a category ───────────────────────────────────────────────────

async fn remove_op(db: &sqlx::SqlitePool, name: &str, move_to: &str, op: Option<&str>) -> anyhow::Result<serde_json::Value> {
    let command = crate::cmd::attention::Command::CategoryRemove { name: name.into(), move_to: move_to.into() };
    crate::cmd::attention::execute(db, command, "", &env_with(op)).await
}

/// Every table of the list, for "nothing changed".
async fn content(db: &sqlx::SqlitePool) -> serde_json::Value {
    serde_json::to_value(snapshot::digest(db, None).await.unwrap()).unwrap()
}

async fn category_of(db: &sqlx::SqlitePool, id: &str) -> String {
    sqlx::query_scalar("SELECT category FROM attention_items WHERE id=?").bind(id).fetch_one(db).await.unwrap()
}

async fn version_and_times(db: &sqlx::SqlitePool, id: &str) -> (i64, serde_json::Value) {
    let (version, times): (i64, String) = sqlx::query_as("SELECT version, field_times FROM attention_items WHERE id=?")
        .bind(id)
        .fetch_one(db)
        .await
        .unwrap();
    (version, serde_json::from_str(&times).unwrap())
}

fn weekly(category: &str) -> super::series::NewSeries {
    serde_json::from_value(serde_json::json!({
        "category": category, "title": "Weekly report", "rrule": "FREQ=WEEKLY;BYDAY=FR", "lead_days": 1,
        "starts_on": "2026-11-29"
    }))
    .unwrap()
}

#[tokio::test]
async fn removing_a_category_moves_open_and_closed_items_and_series_with_their_history() {
    let dir = tempfile::tempdir().unwrap();
    let db = ledger(dir.path()).await;
    add_category(&db, "Errands").await.unwrap();
    let closed = super::add(&db, new_item("Closed first", "Errands")).await.unwrap();
    let cancelled = super::add(&db, new_item("Cancelled second", "Errands")).await.unwrap();
    let open = super::add(&db, new_item("Open", "Errands")).await.unwrap();
    let other = super::add(&db, new_item("Other", "Home")).await.unwrap();
    for (task, status) in [(&closed, "completed"), (&cancelled, "cancelled")] {
        edit_op(&db, &task.id, serde_json::json!({"expected_updated_at": task.updated_at, "status": status}), None).await.unwrap();
    }
    let series = super::series::add(&db, weekly("Errands"), at("2026-12-01T12:00:00Z"), chrono_tz::UTC).await.unwrap();
    // The references ignore letter case, so a row can hold another spelling.
    sqlx::query("UPDATE attention_items SET category='errands' WHERE id=?").bind(&open.id).execute(&db).await.unwrap();
    sqlx::query("UPDATE attention_series SET category='ERRANDS'").execute(&db).await.unwrap();
    let before = listing(&db, true).await.unwrap().items;
    let (closed_version, closed_times) = version_and_times(&db, &closed.id).await;

    // Both names are matched without regard to case.
    let result = remove_op(&db, "errands", "home", Some("remove")).await.unwrap();
    assert_eq!(result, serde_json::json!({"removed": "Errands", "moved_to": "Home", "items": 3, "series": 1}));

    let after = listing(&db, true).await.unwrap();
    assert_eq!(after.categories, ["Home"]);
    for item in &after.items {
        let old = before.iter().find(|i| i.id == item.id).unwrap();
        let mut expected = serde_json::to_value(old).unwrap();
        if item.id == other.id {
            assert_eq!(updates(&db, &item.id).await, 0);
        } else {
            assert!(item.updated_at > old.updated_at);
            expected["category"] = "Home".into();
            expected["updated_at"] = item.updated_at.clone().into();
            let event = super::history(&db, &item.id).await.unwrap().events.pop().unwrap();
            assert_eq!((event.event_type.as_str(), &event.occurred_at), ("updated", &item.updated_at));
            assert_eq!(event.detail, serde_json::json!({
                "category": "Home", "category_removed": "Errands", "actor": "cli",
                "changes": {"category": {"old": old.category, "new": "Home"}},
            }));
        }
        assert_eq!(serde_json::to_value(item).unwrap(), expected, "only the category and the version changed");
    }
    let mut expected_times = closed_times;
    assert!(expected_times["status"].is_string(), "the time of the earlier edit is there");
    expected_times["category"] = after.items.iter().find(|i| i.id == closed.id).unwrap().updated_at.clone().into();
    assert_eq!(version_and_times(&db, &closed.id).await, (closed_version + 1, expected_times));
    let updated = |id: &str| after.items.iter().find(|i| i.id == id).unwrap().updated_at.clone();
    assert!(updated(&open.id) <= updated(&closed.id) && updated(&closed.id) <= updated(&cancelled.id), "the order of the last changes stays");
    // An editor opened before the removal is told to reload.
    let stale = edit_op(&db, &open.id, serde_json::json!({"expected_updated_at": open.updated_at, "title": "x"}), None).await;
    assert!(stale.unwrap_err().is::<super::Conflict>());

    // The series files its next task under the target.
    let moved = super::series::list(&db).await.unwrap().remove(0);
    assert_eq!((moved.id.as_str(), moved.category.as_str()), (series.id.as_str(), "Home"));
    assert_ne!(moved.updated_at, series.updated_at);
    let detail: String = sqlx::query_scalar("SELECT detail FROM attention_series_events WHERE series_id=? AND event_type='updated'")
        .bind(&series.id)
        .fetch_one(&db)
        .await
        .unwrap();
    assert_eq!(serde_json::from_str::<serde_json::Value>(&detail).unwrap(), serde_json::json!({"category": "Home", "category_removed": "Errands"}));
    let pass = super::series::materialize(&db, at("2026-12-03T12:00:00Z"), chrono_tz::UTC).await.unwrap();
    assert!(pass.failed.is_empty());
    assert_eq!(pass.filed[0].category, "Home");
}

/// The parts of a series are filed with one timestamp. The dashboard sorts
/// by the last change and keeps the listing's order for equal ones.
#[tokio::test]
async fn removing_a_category_keeps_the_order_of_items_changed_at_the_same_moment() {
    let dir = tempfile::tempdir().unwrap();
    let db = ledger(dir.path()).await;
    add_category(&db, "Errands").await.unwrap();
    for title in ["One", "Two", "Three", "Four"] {
        super::add(&db, new_item(title, "Errands")).await.unwrap();
    }
    sqlx::query("UPDATE attention_items SET created_at='2026-12-01T10:00:00Z', updated_at='2026-12-01T10:00:00Z'")
        .execute(&db)
        .await
        .unwrap();
    let shown = async || -> Vec<String> {
        let mut items = listing(&db, true).await.unwrap().items;
        items.sort_by_key(|i| std::cmp::Reverse(at(&i.updated_at)));
        items.into_iter().map(|i| i.id).collect()
    };
    let before = shown().await;
    remove_op(&db, "Errands", "Home", None).await.unwrap();
    assert_eq!(shown().await, before);
}

/// Rows from an import can hold values that an edit refuses or corrects
/// (a cancelled task with a completion time, another status).
#[tokio::test]
async fn removing_a_category_changes_no_other_field_of_an_imported_row() {
    let dir = tempfile::tempdir().unwrap();
    let db = ledger(dir.path()).await;
    add_category(&db, "Errands").await.unwrap();
    let import = || serde_json::from_value(serde_json::json!({
        "source": "old-store", "category": "Errands", "events": [],
        "tasks": [{"id": "1", "title": "Imported", "status": "archived", "owner": "agent", "priority": "low",
                   "completed_at": "2026-01-02 10:00:00", "created_at": "2026-01-01 10:00:00", "updated_at": "2026-01-02 10:00:00"}],
    })).unwrap();
    super::import(&db, import()).await.unwrap();
    let before = listing(&db, true).await.unwrap().items.remove(0);
    remove_op(&db, "Errands", "Home", None).await.unwrap();
    let after = listing(&db, true).await.unwrap().items.remove(0);
    let mut expected = serde_json::to_value(&before).unwrap();
    expected["category"] = "Home".into();
    expected["updated_at"] = after.updated_at.clone().into();
    assert_eq!(serde_json::to_value(&after).unwrap(), expected);
}

#[tokio::test]
async fn a_refused_category_removal_changes_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let db = ledger(dir.path()).await;
    add_category(&db, "Errands").await.unwrap();
    super::add(&db, new_item("Buy milk", "Errands")).await.unwrap();
    let before = content(&db).await;
    for (name, target, text) in [
        ("Missing", "Home", "category not found: Missing. Existing categories: Errands, Home"),
        ("Errands", "Missing", "category not found: Missing. Existing categories: Errands, Home"),
        ("Errands", "errands", "Errands cannot be moved to itself; name another category with --move-to"),
    ] {
        let error = remove_op(&db, name, target, Some("refused")).await.unwrap_err();
        assert!(super::is_refusal(&error));
        assert_eq!(error.to_string(), text);
    }
    assert_eq!(content(&db).await, before);
}

#[tokio::test]
async fn a_category_removal_that_fails_half_way_changes_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let db = ledger(dir.path()).await;
    add_category(&db, "Errands").await.unwrap();
    super::add(&db, new_item("Buy milk", "Errands")).await.unwrap();
    sqlx::query("CREATE TRIGGER keep BEFORE DELETE ON categories BEGIN SELECT RAISE(ABORT, 'stopped before the delete'); END")
        .execute(&db)
        .await
        .unwrap();
    let before = content(&db).await;
    let error = remove_op(&db, "Errands", "Home", Some("half")).await.unwrap_err();
    assert!(format!("{error:#}").contains("stopped before the delete"));
    assert_eq!(content(&db).await, before);
}

#[tokio::test]
async fn a_repeated_category_removal_returns_the_stored_result_and_moves_nothing_more() {
    let dir = tempfile::tempdir().unwrap();
    let db = ledger(dir.path()).await;
    add_category(&db, "Errands").await.unwrap();
    super::add(&db, new_item("Buy milk", "Errands")).await.unwrap();
    let first = remove_op(&db, "Errands", "Home", Some("op-remove")).await.unwrap();
    // The name is in use again when the lost request arrives a second time.
    add_category(&db, "Errands").await.unwrap();
    super::add(&db, new_item("Buy bread", "Errands")).await.unwrap();
    let before = content(&db).await;
    assert_eq!(remove_op(&db, "Errands", "Home", Some("op-remove")).await.unwrap(), first);
    assert_eq!(content(&db).await, before);
    // The same id with another target is another change.
    add_category(&db, "Work").await.unwrap();
    let error = remove_op(&db, "Errands", "Work", Some("op-remove")).await.unwrap_err();
    assert!(error.is::<super::ops::OperationReused>());
}

/// An agent repeats an add with its source key long after the operation's
/// record is gone: the original filing names the removed category.
#[tokio::test]
async fn a_repeated_add_of_a_moved_item_returns_the_old_item() {
    let dir = tempfile::tempdir().unwrap();
    let db = ledger(dir.path()).await;
    for name in ["Errands", "Work"] {
        add_category(&db, name).await.unwrap();
    }
    let filed = super::add(&db, keyed_in("Errands", "Buy milk", "k1")).await.unwrap();
    // An item that an edit moved away before the removal.
    let edited = super::add(&db, keyed_in("Errands", "Buy bread", "k2")).await.unwrap();
    edit_op(&db, &edited.id, serde_json::json!({"expected_updated_at": edited.updated_at, "category": "Work"}), None).await.unwrap();
    // A row from before the filing receipts: only its present values.
    let older = super::add(&db, keyed_in("Errands", "Buy eggs", "k3")).await.unwrap();
    sqlx::query("UPDATE attention_events SET detail='{}' WHERE item_id=?").bind(&older.id).execute(&db).await.unwrap();

    // Two removals in sequence.
    remove_op(&db, "Errands", "Home", None).await.unwrap();
    remove_op(&db, "Home", "Work", None).await.unwrap();
    for (task, title, key) in [(&filed, "Buy milk", "k1"), (&edited, "Buy bread", "k2"), (&older, "Buy eggs", "k3")] {
        let again = super::add(&db, keyed_in("errands", title, key)).await.unwrap();
        assert_eq!((again.id.as_str(), again.category.as_str()), (task.id.as_str(), "Work"));
    }
    assert_eq!(listing(&db, true).await.unwrap().items.len(), 3);

    // Other details, a category the item never had, and a new key are
    // refused as before.
    let error = super::add(&db, keyed_in("Errands", "Buy cheese", "k1")).await.unwrap_err();
    assert!(error.is::<super::FilingConflict>(), "{error}");
    for (category, key) in [("Missing", "k1"), ("Missing", "k3"), ("Errands", "k4")] {
        let error = super::add(&db, keyed_in(category, "Buy milk", key)).await.unwrap_err();
        assert!(error.is::<super::UnknownCategory>(), "{error}");
    }
    let error = super::add(&db, new_item("Buy milk", "Errands")).await.unwrap_err();
    assert!(error.is::<super::UnknownCategory>(), "{error}");

    // The same repeats after the name was added again.
    add_category(&db, "Errands").await.unwrap();
    for (task, title, key) in [(&filed, "Buy milk", "k1"), (&edited, "Buy bread", "k2"), (&older, "Buy eggs", "k3")] {
        assert_eq!(super::add(&db, keyed_in("Errands", title, key)).await.unwrap().id, task.id);
    }
}

fn keyed_in(category: &str, title: &str, key: &str) -> NewItem {
    NewItem { source: "agent".into(), source_key: Some(key.into()), ..new_item(title, category) }
}

/// A note that waited, or was taken, while its category was removed is
/// filed under the closest existing name, which can be another one than the
/// category that received the items. The description says so.
#[tokio::test]
async fn a_note_that_names_a_removed_category_is_filed_under_the_closest_name() {
    let dir = tempfile::tempdir().unwrap();
    let db = ledger(dir.path()).await;
    for name in ["Errand", "Errands"] {
        add_category(&db, name).await.unwrap();
    }
    let (_, folder) = vault(dir.path());
    std::fs::write(folder.join("Milk.md"), "Category: Errands\n\nBuy milk\n").unwrap();
    let work = work_dir(dir.path());
    let now = Utc::now();
    notes::take(&db, &folder, &work, now, std::time::Duration::ZERO, chrono_tz::UTC).await.unwrap();
    // The session read the categories before the removal.
    remove_op(&db, "Errands", "Home", None).await.unwrap();
    answer(&work, serde_json::json!({"notes": [{"note": "note-1.md", "items": [{"category": "Errands", "title": "Buy milk"}]}]}));
    let applied = notes::apply(&db, &folder, &work, now, chrono_tz::UTC).await.unwrap();
    assert_eq!((applied.failed, applied.notes[0].outcome.as_str()), (0, "filed"));
    let items = listing(&db, true).await.unwrap().items;
    assert_eq!(category_of(&db, &items[0].id).await, "Errand");
    assert_eq!(
        items[0].description.as_deref(),
        Some("The note named the category Errands, which does not exist; filed under Errand.")
    );
}
