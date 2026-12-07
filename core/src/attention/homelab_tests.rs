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
fn the_notes_folder_defaults_to_the_vaults_inbox_and_is_kept_apart_from_the_sync_folder() {
    let remote = Remote::from_section(section(6)).unwrap();
    assert_eq!(remote.notes_dir, Path::new("/vault/0-Inbox/Needs-me"));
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

/// Review 5, finding 5: with `--retire-source` the export moves the old
/// list away and blocks its path inside the locked step. A writer that
/// already had the list open writes only into the moved file (found by
/// `compare`); a program started later can neither open the old path nor
/// create a new list there.
#[tokio::test]
async fn the_export_retires_the_old_list_under_its_lock() {
    let dir = tempfile::tempdir().unwrap();
    let source = dir.path().join("attention.db");
    let target = dir.path().join("export.db");
    let retired = dir.path().join("retired");
    let db = ledger(dir.path()).await;
    let task = add_with(&db, new_item("Before the export", "Home"), None, Utc::now()).await.unwrap();
    // The folder must exist and be on the same file system.
    assert!(super::transfer::export_with_retire(&source, &target, Some(&retired)).await.is_err());
    assert!(!target.exists() && source.is_file());
    std::fs::create_dir(&retired).unwrap();
    let exported = super::transfer::export_with_retire(&source, &target, Some(&retired)).await.unwrap();
    let moved = exported.retired.as_ref().unwrap();
    assert_eq!(PathBuf::from(&moved.database), retired.join("attention.db"));
    assert!(source.is_dir(), "a folder blocks the old path");
    // A program started now cannot open or create the list there.
    assert!(open_file(&source, false).await.is_err());
    assert!(open_file(&source, true).await.is_err());
    assert!(open_at(&source).await.is_err());
    // The process that had the list open writes into the moved file.
    add_with(&db, new_item("Late write", "Home"), None, Utc::now()).await.unwrap();
    db.close().await;
    let found = super::transfer::compare(&retired.join("attention.db"), &target).await.unwrap();
    assert!(!found.same && found.different.contains(&"attention_items".to_owned()));
    let copy = open_at(&target).await.unwrap();
    assert_eq!(listing(&copy, true).await.unwrap().items.iter().map(|i| i.id.clone()).collect::<Vec<_>>(), [task.id]);
    // A second export into the same folder is refused: the names are taken.
    assert!(super::transfer::export_with_retire(&retired.join("attention.db"), &dir.path().join("again.db"), Some(&retired)).await.is_err());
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
        ("README.md", Kind::Other),
        ("readme.md", Kind::Other),
        (".syncthing.Groceries.md.tmp", Kind::Other),
        (".Groceries.md.swp", Kind::Other),
        ("~Groceries.md", Kind::Other),
        ("Groceries.txt", Kind::Other),
        ("Groceries.sync-conflict-20261207-101500-ABCDEFG.md", Kind::ConflictCopy),
    ] {
        assert_eq!(notes::classify(OsStr::new(name)), kind, "{name}");
    }
}

fn vault(dir: &Path) -> (PathBuf, PathBuf) {
    let vault = dir.join("vault");
    std::fs::create_dir_all(vault.join("0-Inbox/Needs-me")).unwrap();
    std::fs::write(vault.join("0-Inbox/Needs-me/README.md"), "# Needs-me notes\n").unwrap();
    (vault.join(".needs-me"), vault.join("0-Inbox/Needs-me"))
}

fn item(category: &str, title: &str) -> NoteItem {
    NoteItem { category: category.into(), title: title.into(), ..Default::default() }
}

/// The SHA-256 of a note's bytes now, as the filing session would read them.
fn sha(path: &Path) -> String {
    notes::digest_of(&std::fs::read(path).unwrap())
}

#[tokio::test]
async fn a_note_is_filed_once_with_its_ids_and_moved_by_month() {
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
    assert!(!filed.already_filed);
    let moved = folder.join("filed/2026-12/Errands.md");
    assert_eq!(PathBuf::from(&filed.moved_to), moved);
    let text = std::fs::read_to_string(&moved).unwrap();
    assert!(text.starts_with("Buy milk and call the plumber\n"));
    assert!(text.contains(&filed.ids.join(", ")), "{text}");
    assert!(!folder.join("Errands.md").exists());
    let items = listing(&db, true).await.unwrap().items;
    assert_eq!(items.len(), 2);
    assert!(items.iter().all(|i| i.source == notes::SOURCE && i.source_key.as_deref().unwrap().starts_with("Errands.md#")));
    // The note is gone from the folder: a second run has nothing to file.
    assert!(notes::waiting(&db, &folder, std::time::SystemTime::now(), std::time::Duration::ZERO).await.unwrap().notes.is_empty());
    assert!(notes::file(&db, &folder, "Errands.md", &read, vec![item("Home", "Buy milk")], now, chrono_tz::UTC).await.is_err());
    assert_eq!(listing(&db, true).await.unwrap().items.len(), 2);
    // A filed note's keys are retired: `<name>#<position>@<tag>`.
    assert!(items.iter().all(|i| i.source_key.as_deref().unwrap().contains('@')), "{items:?}");
}

/// A run that added a note's tasks and stopped before the move: the next
/// run finds the tasks by their source keys, adds nothing, and moves the
/// note, whatever tasks its session read this time.
#[tokio::test]
async fn a_run_that_stopped_after_adding_moves_the_note_and_adds_nothing_twice() {
    let dir = tempfile::tempdir().unwrap();
    let db = ledger(dir.path()).await;
    let (_, folder) = vault(dir.path());
    std::fs::write(folder.join("Errands.md"), "Buy milk\n").unwrap();
    // A file named like the filed folder makes the move fail after the
    // commit.
    std::fs::write(folder.join("filed"), "").unwrap();
    let now = Utc::now();
    let read = sha(&folder.join("Errands.md"));
    assert!(notes::file(&db, &folder, "Errands.md", &read, vec![item("Home", "Buy milk")], now, chrono_tz::UTC).await.is_err());
    assert_eq!(listing(&db, true).await.unwrap().items.len(), 1);
    assert!(folder.join("Errands.md").exists(), "the note stays until it is moved");
    std::fs::remove_file(folder.join("filed")).unwrap();
    let again = notes::file(&db, &folder, "Errands.md", &read, vec![item("Home", "Buy milk"), item("Home", "Other")], now, chrono_tz::UTC)
        .await
        .unwrap();
    assert!(again.already_filed);
    assert_eq!(again.ids.len(), 1);
    assert_eq!(listing(&db, true).await.unwrap().items.len(), 1);
    assert!(!folder.join("Errands.md").exists());
}

/// The program, not the session, keeps a task inside the list's
/// categories: a name the list does not have is replaced by the closest
/// existing one, and the description says so. A bad field refuses the
/// whole note.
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

#[tokio::test]
async fn a_note_problem_is_recorded_once_per_text_of_the_note() {
    let dir = tempfile::tempdir().unwrap();
    let db = ledger(dir.path()).await;
    let (_, folder) = vault(dir.path());
    std::fs::write(folder.join("Unclear.md"), "something about the thing\n").unwrap();
    let waiting = || async {
        notes::waiting(&db, &folder, std::time::SystemTime::now(), std::time::Duration::ZERO).await.unwrap()
    };
    assert_eq!(waiting().await.notes.len(), 1);
    let read = sha(&folder.join("Unclear.md"));
    assert!(notes::problem(&db, &folder, "Unclear.md", &read, "no task in it", Utc::now()).await.unwrap());
    assert!(!notes::problem(&db, &folder, "Unclear.md", &read, "no task in it", Utc::now()).await.unwrap());
    // With a problem recorded for its text, the note waits for the
    // operator: no run starts a session for it.
    let found = waiting().await;
    assert!(found.notes.is_empty());
    assert_eq!(found.with_problem, ["Unclear.md"]);
    // Edited by the operator: waiting again.
    std::fs::write(folder.join("Unclear.md"), "something about the thing, edited\n").unwrap();
    assert_eq!(waiting().await.notes.len(), 1);
    // A problem for the text that was read is not recorded against a
    // newer text.
    assert!(super::refusal_kind(&notes::problem(&db, &folder, "Unclear.md", &read, "old", Utc::now()).await.unwrap_err()) == Some("note_changed"));
    let edited = sha(&folder.join("Unclear.md"));
    assert!(notes::problem(&db, &folder, "Unclear.md", &edited, "still no task", Utc::now()).await.unwrap());
    let found = super::problems::list(&db, false).await.unwrap();
    assert_eq!(found.len(), 2);
    assert_eq!(found[0].detail["file"], "Unclear.md");
    assert!(folder.join("Unclear.md").exists());
}

/// A new note with the name of a filed one (a person reuses `todo.md`) is
/// a new note: the move retired the first note's keys. Also when the new
/// note has exactly the bytes of the filed one.
#[tokio::test]
async fn a_new_note_with_the_name_of_a_filed_note_is_filed_as_new() {
    let dir = tempfile::tempdir().unwrap();
    let db = ledger(dir.path()).await;
    let (_, folder) = vault(dir.path());
    let todo = folder.join("todo.md");
    std::fs::write(&todo, "first\n").unwrap();
    notes::file(&db, &folder, "todo.md", &sha(&todo), vec![item("Home", "First")], Utc::now(), chrono_tz::UTC).await.unwrap();
    std::fs::write(&todo, "second\n").unwrap();
    let second = notes::file(&db, &folder, "todo.md", &sha(&todo), vec![item("Home", "Second")], Utc::now(), chrono_tz::UTC).await.unwrap();
    assert!(!second.already_filed);
    assert_eq!(listing(&db, true).await.unwrap().items.len(), 2);
    std::fs::write(&todo, "first\n").unwrap();
    let third = notes::file(&db, &folder, "todo.md", &sha(&todo), vec![item("Home", "First")], Utc::now(), chrono_tz::UTC).await.unwrap();
    assert!(!third.already_filed, "the same bytes as a filed note are a new note");
    assert_eq!(listing(&db, true).await.unwrap().items.len(), 3);
    assert_eq!(names(&folder.join("filed").join(Utc::now().format("%Y-%m").to_string())), ["todo 2.md", "todo 3.md", "todo.md"]);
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
async fn editing_a_note_after_its_tasks_commit_does_not_file_them_again() {
    let dir = tempfile::tempdir().unwrap();
    let db = ledger(dir.path()).await;
    let (_, folder) = vault(dir.path());
    let note = folder.join("Errands.md");
    let filed_folder = folder.join("filed");
    std::fs::write(&note, "Buy milk\n").unwrap();
    std::fs::write(&filed_folder, "").unwrap();
    let now = Utc::now();
    assert!(notes::file(&db, &folder, "Errands.md", &sha(&note), vec![item("Home", "Buy milk")], now, chrono_tz::UTC)
        .await
        .is_err());
    assert_eq!(listing(&db, true).await.unwrap().items.len(), 1);

    std::fs::write(&note, "Buy milk\n\nCheck the price first.\n").unwrap();
    std::fs::remove_file(&filed_folder).unwrap();
    let _ = notes::file(&db, &folder, "Errands.md", &sha(&note), vec![item("Home", "Buy milk")], now, chrono_tz::UTC).await;

    assert_eq!(listing(&db, true).await.unwrap().items.len(), 1);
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

// ── note identity: the name and the bytes that were read (review 5, 2–3) ──

/// A move that stopped after the note got its hidden name: the next run
/// writes the filed copy, retires the keys and deletes the hidden file; a
/// new note with that name, which arrived meanwhile, is a new note.
#[tokio::test]
async fn a_move_interrupted_after_the_rename_is_finished_by_the_next_run() {
    let dir = tempfile::tempdir().unwrap();
    let db = ledger(dir.path()).await;
    let (_, folder) = vault(dir.path());
    let note = folder.join("Errands.md");
    std::fs::write(&note, "Buy milk\n").unwrap();
    std::fs::write(folder.join("filed"), "").unwrap();
    let now = Utc::now();
    assert!(notes::file(&db, &folder, "Errands.md", &sha(&note), vec![item("Home", "Buy milk")], now, chrono_tz::UTC).await.is_err());
    std::fs::remove_file(folder.join("filed")).unwrap();
    // The state a stop right after the rename leaves.
    std::fs::rename(&note, folder.join(".Errands.md.filing")).unwrap();
    std::fs::write(&note, "Buy bread\n").unwrap();
    let work = dir.path().join("work");
    std::fs::create_dir(&work).unwrap();
    let taken = notes::take(&db, &folder, &work, Utc::now(), std::time::Duration::ZERO, chrono_tz::UTC).await.unwrap();
    assert_eq!(taken.recovered, ["Errands.md"]);
    assert!(!folder.join(".Errands.md.filing").exists());
    let month = folder.join("filed").join(now.format("%Y-%m").to_string());
    let filed_copy = std::fs::read_to_string(month.join("Errands.md")).unwrap();
    assert!(filed_copy.starts_with("Buy milk\n"), "{filed_copy}");
    // The new note is taken as a new note and gets its own task.
    assert_eq!(taken.notes.len(), 1);
    let read = taken.notes[0].sha256.clone();
    let second = notes::file(&db, &folder, "Errands.md", &read, vec![item("Home", "Buy bread")], now, chrono_tz::UTC).await.unwrap();
    assert!(!second.already_filed);
    let titles: Vec<String> = listing(&db, true).await.unwrap().items.into_iter().map(|i| i.title).collect();
    assert_eq!(titles.len(), 2, "{titles:?}");
}

/// A note deleted after its tasks were added (a run stopped before the
/// move, then the operator deleted the note): the next run retires its
/// keys, so a later note with that name is filed as a new note.
#[tokio::test]
async fn the_keys_of_a_note_deleted_after_a_partial_filing_are_retired() {
    let dir = tempfile::tempdir().unwrap();
    let db = ledger(dir.path()).await;
    let (_, folder) = vault(dir.path());
    let note = folder.join("todo.md");
    std::fs::write(&note, "Buy milk\n").unwrap();
    std::fs::write(folder.join("filed"), "").unwrap();
    let now = Utc::now();
    let _ = notes::file(&db, &folder, "todo.md", &sha(&note), vec![item("Home", "Buy milk")], now, chrono_tz::UTC).await;
    std::fs::remove_file(folder.join("filed")).unwrap();
    std::fs::remove_file(&note).unwrap();
    let work = dir.path().join("work");
    std::fs::create_dir(&work).unwrap();
    let taken = notes::take(&db, &folder, &work, now, std::time::Duration::ZERO, chrono_tz::UTC).await.unwrap();
    assert_eq!(taken.recovered, ["todo.md"]);
    std::fs::write(&note, "Call the bank\n").unwrap();
    let filed = notes::file(&db, &folder, "todo.md", &sha(&note), vec![item("Home", "Call the bank")], now, chrono_tz::UTC).await.unwrap();
    assert!(!filed.already_filed);
    assert_eq!(listing(&db, true).await.unwrap().items.len(), 2);
}

/// After a partial filing, an edit that adds a task adds only that task.
#[tokio::test]
async fn an_edit_after_a_partial_filing_adds_only_the_new_task() {
    let dir = tempfile::tempdir().unwrap();
    let db = ledger(dir.path()).await;
    let (_, folder) = vault(dir.path());
    let note = folder.join("Errands.md");
    std::fs::write(&note, "- Buy milk\n").unwrap();
    std::fs::write(folder.join("filed"), "").unwrap();
    let now = Utc::now();
    let _ = notes::file(&db, &folder, "Errands.md", &sha(&note), vec![item("Home", "Buy milk")], now, chrono_tz::UTC).await;
    std::fs::remove_file(folder.join("filed")).unwrap();
    std::fs::write(&note, "- Buy milk\n- Call the plumber\n").unwrap();
    let filed = notes::file(
        &db,
        &folder,
        "Errands.md",
        &sha(&note),
        vec![item("Home", "Buy milk"), item("Home", "Call the plumber")],
        now,
        chrono_tz::UTC,
    )
    .await
    .unwrap();
    assert!(!filed.already_filed);
    let mut titles: Vec<String> = listing(&db, true).await.unwrap().items.into_iter().map(|i| i.title).collect();
    titles.sort();
    assert_eq!(titles, ["Buy milk", "Call the plumber"]);
}

/// The filed folder is never followed through a link: the note stays and
/// nothing is written where the link points.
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
    assert!(note.exists());
    assert!(names(&elsewhere).is_empty());
}

// ── the operation id in an offline note (review 5, 4) ─────────────────────

fn keyed(title: &str, key: &str) -> NewItem {
    let mut input = new_item(title, "Home");
    input.source = "dashboard".into();
    input.source_key = Some(key.into());
    input
}

/// The dashboard's request reaches the list online first; its offline
/// note, filed later, adds nothing and names the same task.
#[tokio::test]
async fn an_offline_note_filed_after_its_add_arrived_online_adds_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let db = ledger(dir.path()).await;
    let (_, folder) = vault(dir.path());
    let input = keyed("Buy batteries", "form-1");
    let path = notes::write(&folder, &input, Utc::now(), chrono_tz::UTC).unwrap();
    let text = std::fs::read_to_string(&path).unwrap();
    let op = notes::NoteOp::for_add(&input);
    assert!(text.contains(&format!("op_id: {}", op.op_id)) && text.contains(&format!("add_sha256: {}", op.add_sha256)), "{text}");
    let online = add_with(&db, input.clone(), Some(&op.op_id), Utc::now()).await.unwrap();
    let name = path.file_name().unwrap().to_str().unwrap();
    let filed = notes::file(&db, &folder, name, &sha(&path), vec![item("Home", "Buy batteries")], Utc::now(), chrono_tz::UTC)
        .await
        .unwrap();
    assert!(filed.already_filed);
    assert_eq!(filed.ids, [online.id.clone()]);
    assert_eq!(listing(&db, true).await.unwrap().items.len(), 1);
    // And the other order: filed first, then the request online again.
    let second = keyed("Buy cables", "form-2");
    let path = notes::write(&folder, &second, Utc::now(), chrono_tz::UTC).unwrap();
    let name = path.file_name().unwrap().to_str().unwrap();
    let filed = notes::file(&db, &folder, name, &sha(&path), vec![item("Home", "Buy cables")], Utc::now(), chrono_tz::UTC)
        .await
        .unwrap();
    let op = notes::NoteOp::for_add(&second);
    let again = add_with(&db, second, Some(&op.op_id), Utc::now()).await.unwrap();
    assert_eq!(filed.ids, [again.id]);
    assert_eq!(listing(&db, true).await.unwrap().items.len(), 2);
}

/// Two notes of one request (two offline requests that both missed the
/// waiting note) give one task; a note of the same request with another
/// task is refused on the Mac.
#[tokio::test]
async fn two_notes_of_one_request_give_one_task() {
    let dir = tempfile::tempdir().unwrap();
    let db = ledger(dir.path()).await;
    let (_, folder) = vault(dir.path());
    let input = keyed("Buy batteries", "form-1");
    let first = notes::write(&folder, &input, Utc::now(), chrono_tz::UTC).unwrap();
    assert_eq!(notes::write(&folder, &input, Utc::now(), chrono_tz::UTC).unwrap(), first, "the waiting note is returned");
    let copy = folder.join("copy of the same request.md");
    std::fs::copy(&first, &copy).unwrap();
    let mut changed = input.clone();
    changed.title = "Buy other batteries".into();
    assert!(super::is_refusal(&notes::write(&folder, &changed, Utc::now(), chrono_tz::UTC).unwrap_err()));
    let name = first.file_name().unwrap().to_str().unwrap();
    let one = notes::file(&db, &folder, name, &sha(&first), vec![item("Home", "Buy batteries")], Utc::now(), chrono_tz::UTC)
        .await
        .unwrap();
    let two = notes::file(&db, &folder, "copy of the same request.md", &sha(&copy), vec![item("Home", "Buy batteries")], Utc::now(), chrono_tz::UTC)
        .await
        .unwrap();
    assert!(two.already_filed);
    assert_eq!(one.ids, two.ids);
    assert_eq!(listing(&db, true).await.unwrap().items.len(), 1);
}

// ── size and name limits (review 5, 8–9) ──────────────────────────────────

/// A large note is never read in full and gets one problem record; the
/// Mac's block names it as too large; small notes are taken as usual.
#[tokio::test]
async fn a_large_note_gets_one_problem_and_is_never_copied() {
    let dir = tempfile::tempdir().unwrap();
    let db = ledger(dir.path()).await;
    let (_, folder) = vault(dir.path());
    std::fs::write(folder.join("Small.md"), "Buy milk\n").unwrap();
    std::fs::File::create(folder.join("Large.md")).unwrap().set_len(notes::MAX_NOTE_BYTES + 1).unwrap();
    let work = dir.path().join("work");
    std::fs::create_dir(&work).unwrap();
    for _ in 0..2 {
        let taken = notes::take(&db, &folder, &work, Utc::now(), std::time::Duration::ZERO, chrono_tz::UTC).await.unwrap();
        assert_eq!(taken.too_large, ["Large.md"]);
        assert_eq!(taken.notes.iter().map(|n| n.file.as_str()).collect::<Vec<_>>(), ["Small.md"]);
    }
    assert_eq!(names(&work.join("session/notes")), ["note-1.md"]);
    let problems = super::problems::list(&db, false).await.unwrap();
    assert_eq!(problems.len(), 1);
    assert_eq!(problems[0].detail["file"], "Large.md");
    let block = notes::block(&folder);
    let large = block.notes.iter().find(|n| n.file == "Large.md").unwrap();
    assert!(large.note.as_deref().unwrap().contains("Larger than 64 KiB"));
}

/// A note name longer than 240 bytes is not filed (the hidden name of the
/// move must fit Linux's 255 bytes); an unreadable note does not stop the
/// others.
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

// ── the filing session reads copies and proposes; the program files ───────
// (review 5, findings 1, 2 and 10)

fn answer(work: &Path, value: serde_json::Value) {
    std::fs::write(work.join("session/answer.json"), value.to_string()).unwrap();
}

/// `take` copies each waiting note under a name of its own with the
/// digest of the copied bytes; `apply` files from the answer only.
#[tokio::test]
async fn take_copies_the_notes_and_apply_files_them_from_the_answer() {
    let dir = tempfile::tempdir().unwrap();
    let db = ledger(dir.path()).await;
    let (_, folder) = vault(dir.path());
    std::fs::write(folder.join("Errands.md"), "Buy milk and call the plumber\n").unwrap();
    std::fs::write(folder.join("Unclear.md"), "the blue one??\n").unwrap();
    let work = dir.path().join("work");
    std::fs::create_dir(&work).unwrap();
    let now = Utc::now();
    let taken = notes::take(&db, &folder, &work, now, std::time::Duration::ZERO, chrono_tz::UTC).await.unwrap();
    assert_eq!(taken.notes.len(), 2);
    for note in &taken.notes {
        let copied = std::fs::read(work.join("session/notes").join(&note.copy)).unwrap();
        assert_eq!(notes::digest_of(&copied), note.sha256);
        assert_eq!(copied, std::fs::read(folder.join(&note.file)).unwrap());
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
    assert_eq!(outcomes, [("Errands.md", "filed"), ("Unclear.md", "problem")]);
    assert_eq!(listing(&db, true).await.unwrap().items.len(), 2);
    assert!(!folder.join("Errands.md").exists());
    assert!(folder.join("Unclear.md").exists());
    // The next run takes nothing: the unclear note has a problem record.
    let again = notes::take(&db, &folder, &work, now, std::time::Duration::ZERO, chrono_tz::UTC).await.unwrap();
    assert!(again.notes.is_empty());
    assert_eq!(again.with_problem, ["Unclear.md"]);
    assert!(names(&work.join("session/notes")).is_empty(), "earlier copies are deleted");
}

/// An answer that is missing or fails the schema files nothing; the notes
/// stay.
#[tokio::test]
async fn an_answer_that_is_missing_or_breaks_the_schema_files_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let db = ledger(dir.path()).await;
    let (_, folder) = vault(dir.path());
    std::fs::write(folder.join("A.md"), "Buy milk\n").unwrap();
    std::fs::write(folder.join("B.md"), "Call the bank\n").unwrap();
    let work = dir.path().join("work");
    std::fs::create_dir(&work).unwrap();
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
    assert!(folder.join("A.md").exists() && folder.join("B.md").exists());
}

/// A note that changed after it was copied is not filed in this run, and
/// its problem is not recorded against the new text.
#[tokio::test]
async fn apply_leaves_a_note_that_changed_after_it_was_copied() {
    let dir = tempfile::tempdir().unwrap();
    let db = ledger(dir.path()).await;
    let (_, folder) = vault(dir.path());
    std::fs::write(folder.join("A.md"), "Buy milk\n").unwrap();
    std::fs::write(folder.join("B.md"), "??\n").unwrap();
    let work = dir.path().join("work");
    std::fs::create_dir(&work).unwrap();
    let now = Utc::now();
    notes::take(&db, &folder, &work, now, std::time::Duration::ZERO, chrono_tz::UTC).await.unwrap();
    std::fs::write(folder.join("A.md"), "Buy batteries\n").unwrap();
    std::fs::write(folder.join("B.md"), "Call the bank\n").unwrap();
    answer(
        &work,
        serde_json::json!({"notes": [
            {"note": "note-1.md", "items": [{"category": "Home", "title": "Buy milk"}]},
            {"note": "note-2.md", "cannot_file": "No task."}
        ]}),
    );
    let applied = notes::apply(&db, &folder, &work, now, chrono_tz::UTC).await.unwrap();
    assert_eq!(applied.notes.iter().map(|n| n.outcome.as_str()).collect::<Vec<_>>(), ["changed", "changed"]);
    assert_eq!(applied.failed, 0);
    assert!(listing(&db, true).await.unwrap().items.is_empty());
    assert!(super::problems::list(&db, false).await.unwrap().is_empty());
    assert_eq!(notes::waiting(&db, &folder, std::time::SystemTime::now(), std::time::Duration::ZERO).await.unwrap().notes.len(), 2);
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
