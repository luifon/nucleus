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

/// A file with a valid SQLite header that states one page of 512 bytes, the
/// size of the file: a backup copy as far as the backup folder can tell.
fn one_page() -> Vec<u8> {
    let mut page = b"SQLite format 3\0".to_vec();
    page.resize(512, 0);
    page[16..18].copy_from_slice(&512u16.to_be_bytes());
    page[24..28].copy_from_slice(&1u32.to_be_bytes());
    page[28..32].copy_from_slice(&1u32.to_be_bytes());
    page[92..96].copy_from_slice(&1u32.to_be_bytes());
    page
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
    NoteItem {
        category: category.into(),
        title: title.into(),
        description: None,
        source_url: None,
        due_at: None,
        planned_at: None,
        urgent: None,
    }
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
    let filed = notes::file(&db, &folder, "Errands.md", vec![item("Home", "Buy milk"), item("Home", "Call the plumber")], now, chrono_tz::UTC)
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
    assert!(notes::file(&db, &folder, "Errands.md", vec![item("Home", "Buy milk")], now, chrono_tz::UTC).await.is_err());
    assert_eq!(listing(&db, true).await.unwrap().items.len(), 2);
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
    assert!(notes::file(&db, &folder, "Errands.md", vec![item("Home", "Buy milk")], now, chrono_tz::UTC).await.is_err());
    assert_eq!(listing(&db, true).await.unwrap().items.len(), 1);
    assert!(folder.join("Errands.md").exists(), "the note stays until it is moved");
    std::fs::remove_file(folder.join("filed")).unwrap();
    let again = notes::file(&db, &folder, "Errands.md", vec![item("Home", "Buy milk"), item("Home", "Other")], now, chrono_tz::UTC)
        .await
        .unwrap();
    assert!(again.already_filed);
    assert_eq!(again.ids.len(), 1);
    assert_eq!(listing(&db, true).await.unwrap().items.len(), 1);
    assert!(!folder.join("Errands.md").exists());
}

#[tokio::test]
async fn a_note_with_an_unknown_category_adds_nothing_and_stays() {
    let dir = tempfile::tempdir().unwrap();
    let db = ledger(dir.path()).await;
    let (_, folder) = vault(dir.path());
    std::fs::write(folder.join("Mixed.md"), "two tasks\n").unwrap();
    let error = notes::file(&db, &folder, "Mixed.md", vec![item("Home", "Fine"), item("Garden", "Water")], Utc::now(), chrono_tz::UTC)
        .await
        .unwrap_err();
    assert_eq!(super::refusal_kind(&error), Some("unknown_category"), "{error:#}");
    assert!(listing(&db, true).await.unwrap().items.is_empty(), "one transaction for the note");
    assert!(folder.join("Mixed.md").exists());
    // An empty list of tasks and a name outside the folder are refused.
    assert!(super::is_refusal(&notes::file(&db, &folder, "Mixed.md", vec![], Utc::now(), chrono_tz::UTC).await.unwrap_err()));
    assert!(super::is_refusal(&notes::file(&db, &folder, "../attention.db", vec![item("Home", "x")], Utc::now(), chrono_tz::UTC).await.unwrap_err()));
    assert!(super::is_refusal(&notes::file(&db, &folder, "README.md", vec![item("Home", "x")], Utc::now(), chrono_tz::UTC).await.unwrap_err()));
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
    assert!(notes::problem(&db, &folder, "Unclear.md", "no task in it", Utc::now()).await.unwrap());
    assert!(!notes::problem(&db, &folder, "Unclear.md", "no task in it", Utc::now()).await.unwrap());
    // With a problem recorded for its text, the note waits for the
    // operator: no run starts a session for it.
    let found = waiting().await;
    assert!(found.notes.is_empty());
    assert_eq!(found.with_problem, ["Unclear.md"]);
    // Edited by the operator: waiting again.
    std::fs::write(folder.join("Unclear.md"), "something about the thing, edited\n").unwrap();
    assert_eq!(waiting().await.notes.len(), 1);
    assert!(notes::problem(&db, &folder, "Unclear.md", "still no task", Utc::now()).await.unwrap());
    let found = super::problems::list(&db, false).await.unwrap();
    assert_eq!(found.len(), 2);
    assert_eq!(found[0].detail["file"], "Unclear.md");
    assert!(folder.join("Unclear.md").exists());
}

/// A new note with the name of a filed one (a person reuses `todo.md`) is
/// a new note: its source keys carry the digest of its text.
#[tokio::test]
async fn a_new_note_with_the_name_of_a_filed_note_is_filed_as_new() {
    let dir = tempfile::tempdir().unwrap();
    let db = ledger(dir.path()).await;
    let (_, folder) = vault(dir.path());
    std::fs::write(folder.join("todo.md"), "first\n").unwrap();
    notes::file(&db, &folder, "todo.md", vec![item("Home", "First")], Utc::now(), chrono_tz::UTC).await.unwrap();
    std::fs::write(folder.join("todo.md"), "second\n").unwrap();
    let second = notes::file(&db, &folder, "todo.md", vec![item("Home", "Second")], Utc::now(), chrono_tz::UTC).await.unwrap();
    assert!(!second.already_filed);
    assert_eq!(listing(&db, true).await.unwrap().items.len(), 2);
    assert_eq!(names(&folder.join("filed").join(Utc::now().format("%Y-%m").to_string())), ["todo 2.md", "todo.md"]);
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
    assert!(notes::file(&db, &folder, "Errands.md", vec![item("Home", "Buy milk")], now, chrono_tz::UTC)
        .await
        .is_err());
    assert_eq!(listing(&db, true).await.unwrap().items.len(), 1);

    std::fs::write(&note, "Buy milk\n\nCheck the price first.\n").unwrap();
    std::fs::remove_file(&filed_folder).unwrap();
    let _ = notes::file(&db, &folder, "Errands.md", vec![item("Home", "Buy milk")], now, chrono_tz::UTC).await;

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
    let _ = notes::file(&db, &folder, "Errands.md", vec![item("Home", "Buy milk")], now, chrono_tz::UTC).await;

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
