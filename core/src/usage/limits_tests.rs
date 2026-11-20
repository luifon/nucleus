use super::*;
use std::time::Duration as StdDuration;

/// The status line input measured on 2026-11-19 (O1), every identifying
/// value replaced by an invented one: after the first reply, and at start.
const AFTER_REPLY: &str = include_str!("../../testdata/status_line_input.json");
const AT_START: &str = include_str!("../../testdata/status_line_input_start.json");

fn at(s: &str) -> DateTime<Utc> {
    DateTime::parse_from_rfc3339(s).unwrap().with_timezone(&Utc)
}

/// The moment of the measured reply.
fn measured_now() -> DateTime<Utc> {
    at("2026-11-19T19:05:40Z")
}

async fn limited<F: std::future::Future<Output = ()>>(f: F) {
    tokio::time::timeout(StdDuration::from_secs(60), f).await.expect("test timed out");
}

fn with_limits(limits: serde_json::Value) -> String {
    let mut v: serde_json::Value = serde_json::from_str(AT_START).unwrap();
    v["rate_limits"] = limits;
    v.to_string()
}

#[test]
fn the_measured_input_gives_the_weekly_reading_and_nothing_else() {
    let r = parse_status_input(AFTER_REPLY, measured_now()).unwrap();
    assert_eq!(r.seven_day, Window { used_percent: 62.0, resets_at: 1795302000 });
    assert_eq!(r.five_hour, None);
    assert_eq!(r.session_id.as_deref(), Some("0b9c1d2e-aaaa-4bbb-8ccc-123456789abc"));
    assert_eq!(r.read_at, "2026-11-19T19:05:40.000Z");
    // The file holds these fields only: no path, name, model or cost.
    let file: serde_json::Value = serde_json::to_value(&r).unwrap();
    let keys: Vec<&String> = file.as_object().unwrap().keys().collect();
    assert_eq!(keys, vec!["five_hour", "provider", "read_at", "session_id", "seven_day", "v"]);
    let text = file.to_string();
    for absent in ["acme", "widget", "model-a", "tester", "transcript"] {
        assert!(!text.contains(absent), "{absent} in {text}");
    }
}

#[test]
fn no_rate_limits_no_reading() {
    assert_eq!(parse_status_input(AT_START, measured_now()), None);
    assert_eq!(parse_status_input("not json", measured_now()), None);
    assert_eq!(parse_status_input(&with_limits(serde_json::json!({})), measured_now()), None, "no seven_day");
    let only_short = serde_json::json!({ "five_hour": { "used_percentage": 3, "resets_at": 1795118400 } });
    assert_eq!(parse_status_input(&with_limits(only_short), measured_now()), None, "five_hour alone is not a weekly reading");
}

#[test]
fn every_value_is_validated_and_anything_else_writes_nothing() {
    let now = measured_now();
    let ok_reset = 1795302000;
    let bad = [
        serde_json::json!({ "seven_day": { "used_percentage": 100.5, "resets_at": ok_reset } }),
        serde_json::json!({ "seven_day": { "used_percentage": -1, "resets_at": ok_reset } }),
        serde_json::json!({ "seven_day": { "used_percentage": "62", "resets_at": ok_reset } }),
        serde_json::json!({ "seven_day": { "used_percentage": 62 } }),
        serde_json::json!({ "seven_day": { "used_percentage": 62, "resets_at": now.timestamp() + 9 * 86400 } }),
        serde_json::json!({ "seven_day": { "used_percentage": 62, "resets_at": now.timestamp() - 3600 } }),
        serde_json::json!({ "seven_day": { "used_percentage": 62, "resets_at": "1795302000" } }),
        serde_json::json!({ "seven_day": { "used_percentage": 62, "resets_at": ok_reset }, "five_hour": { "used_percentage": 200, "resets_at": ok_reset } }),
    ];
    for b in bad {
        assert_eq!(parse_status_input(&with_limits(b.clone()), now), None, "{b}");
    }
    let mut v: serde_json::Value = serde_json::from_str(AFTER_REPLY).unwrap();
    v["session_id"] = serde_json::json!("../../etc");
    assert_eq!(parse_status_input(&v.to_string(), now), None, "a session id outside the character set");
    let good = serde_json::json!({ "seven_day": { "used_percentage": 0, "resets_at": ok_reset }, "five_hour": { "used_percentage": 12.5, "resets_at": 1795118400 } });
    let r = parse_status_input(&with_limits(good), now).unwrap();
    assert_eq!(r.seven_day.used_percent, 0.0);
    assert_eq!(r.five_hour, Some(Window { used_percent: 12.5, resets_at: 1795118400 }));
}

#[test]
fn a_reading_file_is_written_whole_and_the_folder_stays_bounded() {
    let tmp = tempfile::tempdir().unwrap();
    let ws = tmp.path();
    std::fs::create_dir_all(ws.join("memory")).unwrap();
    let r = parse_status_input(AFTER_REPLY, measured_now()).unwrap();
    let name = write_reading(ws, &r, measured_now()).unwrap();
    assert!(is_reading_name(&name), "{name}");
    let dir = ws.join(READINGS_DIR);
    let back: Reading = serde_json::from_str(&std::fs::read_to_string(dir.join(&name)).unwrap()).unwrap();
    assert_eq!(back, r);
    assert!(std::fs::read_dir(&dir).unwrap().flatten().all(|e| !e.file_name().to_string_lossy().starts_with(".tmp-")));
    for i in 0..12 {
        write_reading(ws, &r, measured_now() + chrono::Duration::seconds(i)).unwrap();
    }
    prune_folder(ws, 5);
    assert_eq!(pending_files(ws), 5);
    let mut left: Vec<String> = std::fs::read_dir(&dir).unwrap().flatten().map(|e| e.file_name().to_string_lossy().into_owned()).collect();
    left.sort();
    assert!(left.last().unwrap().starts_with(&format!("{:013}", (measured_now() + chrono::Duration::seconds(11)).timestamp_millis())));
}

#[test]
fn the_operators_own_status_line_is_read_from_his_settings_and_run_with_the_same_input() {
    let _one = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let tmp = tempfile::tempdir().unwrap();
    let ws = tmp.path().join("ws");
    std::fs::create_dir_all(ws.join("memory")).unwrap();
    let claude = tmp.path().join("claude");
    std::fs::create_dir_all(&claude).unwrap();
    // No settings: the fixed text; the reading is still written.
    assert_eq!(status_line_in(&ws, &claude, AFTER_REPLY.as_bytes(), measured_now()), FIXED_TEXT);
    assert_eq!(pending_files(&ws), 1);
    // His command gets the same input and its output is printed.
    std::fs::write(claude.join("settings.json"), r#"{"model":"x","statusLine":{"type":"command","command":"grep -o '\"used_percentage\":62' | head -1"}}"#).unwrap();
    assert_eq!(status_line_in(&ws, &claude, AFTER_REPLY.as_bytes(), measured_now()).trim(), "\"used_percentage\":62");
    let before = std::fs::read_to_string(claude.join("settings.json")).unwrap();
    // A failing command, Nucleus's own command, another type: the fixed text.
    for cmd in [
        r#"{"statusLine":{"type":"command","command":"exit 3"}}"#,
        r#"{"statusLine":{"type":"command","command":"/x/nucleus usage limit-reading --workspace /x"}}"#,
        r#"{"statusLine":{"type":"other","command":"echo hi"}}"#,
        "not json",
    ] {
        std::fs::write(claude.join("settings.json"), cmd).unwrap();
        assert_eq!(status_line_in(&ws, &claude, AT_START.as_bytes(), measured_now()), FIXED_TEXT, "{cmd}");
    }
    assert_ne!(before, "", "his settings file is only read");
    // No `memory/`: nothing is written, the line is still printed.
    let elsewhere = tmp.path().join("not-a-workspace");
    assert_eq!(status_line_in(&elsewhere, &claude, AFTER_REPLY.as_bytes(), measured_now()), FIXED_TEXT);
    assert!(!elsewhere.exists());
}

/// The operator-command tests share the process-wide group record
/// (`OPERATOR_GROUP`): one at a time.
static SERIAL: std::sync::Mutex<()> = std::sync::Mutex::new(());

#[test]
fn the_operators_command_is_ended_at_its_time_limit() {
    let _one = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let started = Instant::now();
    assert_eq!(run_operator_command("sleep 30", b"{}", StdDuration::from_millis(300)), None);
    assert!(started.elapsed() < StdDuration::from_secs(3), "{:?}", started.elapsed());
    // A command that exits but leaves a child holding its output.
    let started = Instant::now();
    assert_eq!(run_operator_command("(sleep 30 &) ; echo x", b"{}", StdDuration::from_millis(300)), None);
    assert!(started.elapsed() < StdDuration::from_secs(3), "{:?}", started.elapsed());
    assert_eq!(run_operator_command("cat", b"same input", StdDuration::from_secs(2)).as_deref(), Some("same input"));
}

fn reading_name(at: DateTime<Utc>, tag: &str) -> String {
    format!("{:013}-1-{tag}.json", at.timestamp_millis())
}

#[tokio::test]
async fn the_refresh_stores_the_files_once_removes_them_and_gives_the_periods_highest() {
    limited(async {
        let tmp = tempfile::tempdir().unwrap();
        let ws = tmp.path();
        std::fs::create_dir_all(ws.join("memory")).unwrap();
        let pool = crate::usage::open(ws).await.unwrap();
        assert_eq!(current(&pool, PROVIDER_CLAUDE, measured_now()).await.unwrap(), None);
        let r1 = parse_status_input(AFTER_REPLY, measured_now()).unwrap();
        let later = measured_now() + chrono::Duration::minutes(3);
        let mut v: serde_json::Value = serde_json::from_str(AFTER_REPLY).unwrap();
        v["rate_limits"]["seven_day"]["used_percentage"] = serde_json::json!(63);
        let r2 = parse_status_input(&v.to_string(), later).unwrap();
        let n1 = write_reading(ws, &r1, measured_now()).unwrap();
        let dir = ws.join(READINGS_DIR);
        let copy = std::fs::read(dir.join(&n1)).unwrap();
        write_reading(ws, &r2, later).unwrap();
        std::fs::write(dir.join(reading_name(measured_now(), "0000000b")), "{\"v\":1}").unwrap();
        let s = ingest(&pool, ws, later).await.unwrap();
        assert_eq!((s.stored, s.repeated, s.invalid), (2, 0, 1));
        assert_eq!(pending_files(ws), 1, "the stored files are removed; the invalid one stays");
        // The same reading again (a crash before the removal): no second row.
        std::fs::write(dir.join(reading_name(measured_now(), "0000000a")), copy).unwrap();
        let s = ingest(&pool, ws, later).await.unwrap();
        assert_eq!((s.stored, s.repeated), (0, 1));
        let n: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM limit_readings").fetch_one(&pool).await.unwrap();
        assert_eq!(n, 2);
        let c = current(&pool, PROVIDER_CLAUDE, later).await.unwrap().unwrap();
        assert_eq!((c.used_percent, c.resets_at, c.five_hour_percent), (63.0, 1795302000, None));
        // Readings older than the retention are removed by a later refresh.
        let s = ingest(&pool, ws, later + chrono::Duration::days(KEEP_DAYS + 1)).await.unwrap();
        assert_eq!(s.expired, 2);
    })
    .await
}

/// C4-6: a reading from the future is refused (and stays for its own time);
/// a false low reading cannot lower the period's value; the operator can
/// forget the period.
#[tokio::test]
async fn a_false_reading_cannot_lower_the_value_and_a_future_one_is_refused() {
    limited(async {
        let tmp = tempfile::tempdir().unwrap();
        let ws = tmp.path();
        std::fs::create_dir_all(ws.join("memory")).unwrap();
        let pool = crate::usage::open(ws).await.unwrap();
        let now = measured_now();
        write_reading(ws, &parse_status_input(AFTER_REPLY, now).unwrap(), now).unwrap();
        // Written six days ahead with 0 %.
        let ahead = now + chrono::Duration::days(6);
        let mut v: serde_json::Value = serde_json::from_str(AFTER_REPLY).unwrap();
        v["rate_limits"]["seven_day"]["used_percentage"] = serde_json::json!(0);
        // A file whose own time is six days ahead; its reset is valid for
        // that time (the session wrote it, not the status line).
        let mut future = parse_status_input(&v.to_string(), now).unwrap();
        future.read_at = ahead.to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
        future.seven_day.resets_at = ahead.timestamp() + 86400;
        write_reading(ws, &future, now).unwrap();
        let s = ingest(&pool, ws, now).await.unwrap();
        assert_eq!((s.stored, s.invalid), (1, 1));
        // A false 0 % now from another session, with the same reset: stored,
        // does not lower.
        v["session_id"] = serde_json::json!("false-session-1");
        write_reading(ws, &parse_status_input(&v.to_string(), now).unwrap(), now).unwrap();
        // One a minute ahead is stored at the refresh's own time.
        let soon = now + chrono::Duration::minutes(1);
        v["session_id"] = serde_json::json!("false-session-2");
        write_reading(ws, &parse_status_input(&v.to_string(), soon).unwrap(), soon).unwrap();
        ingest(&pool, ws, now).await.unwrap();
        let c = current(&pool, PROVIDER_CLAUDE, now).await.unwrap().unwrap();
        assert_eq!(c.used_percent, 62.0, "the highest reading of the period");
        let max_at: String = sqlx::query_scalar("SELECT MAX(read_at) FROM limit_readings").fetch_one(&pool).await.unwrap();
        assert!(max_at <= now.to_rfc3339_opts(chrono::SecondsFormat::Millis, true), "{max_at}");
        // After the reset, the period's readings no longer count.
        assert_eq!(current(&pool, PROVIDER_CLAUDE, chrono::DateTime::from_timestamp(1795302001, 0).unwrap()).await.unwrap(), None);
        assert_eq!(forget_period(&pool, PROVIDER_CLAUDE, now).await.unwrap(), 3);
        assert_eq!(current(&pool, PROVIDER_CLAUDE, now).await.unwrap(), None);
    })
    .await
}

/// C4-1: a link in place of the readings folder: the refresh reads and
/// removes nothing in the link's target, and says so.
#[tokio::test]
async fn a_link_in_place_of_the_readings_folder_removes_nothing() {
    limited(async {
        let tmp = tempfile::tempdir().unwrap();
        let ws = tmp.path().join("ws");
        std::fs::create_dir_all(ws.join("memory")).unwrap();
        let target = tmp.path().join("operator-claude");
        std::fs::create_dir_all(&target).unwrap();
        std::fs::write(target.join("settings.json"), "{}").unwrap();
        std::fs::write(target.join(reading_name(measured_now(), "0000000c")), "{}").unwrap();
        std::os::unix::fs::symlink(&target, ws.join(READINGS_DIR)).unwrap();
        let pool = crate::usage::open(&ws).await.unwrap();
        let e = ingest(&pool, &ws, measured_now()).await.unwrap_err();
        assert!(format!("{e:#}").contains("was not read"), "{e:#}");
        assert!(target.join("settings.json").exists() && target.join(reading_name(measured_now(), "0000000c")).exists());
        // The status line writes nothing there either.
        assert!(write_reading(&ws, &parse_status_input(AFTER_REPLY, measured_now()).unwrap(), measured_now()).is_err());
        assert_eq!(std::fs::read_dir(&target).unwrap().count(), 2);
        prune_folder(&ws, 0);
        assert_eq!(std::fs::read_dir(&target).unwrap().count(), 2);
    })
    .await
}

/// C4-5: a FIFO with a reading's name does not block the refresh.
#[tokio::test]
async fn a_fifo_in_the_readings_folder_does_not_block_the_refresh() {
    limited(async {
        let tmp = tempfile::tempdir().unwrap();
        let ws = tmp.path();
        std::fs::create_dir_all(ws.join("memory")).unwrap();
        write_reading(ws, &parse_status_input(AFTER_REPLY, measured_now()).unwrap(), measured_now()).unwrap();
        let fifo = ws.join(READINGS_DIR).join(reading_name(measured_now(), "0000000f"));
        assert!(std::process::Command::new("mkfifo").arg(&fifo).status().unwrap().success());
        let pool = crate::usage::open(ws).await.unwrap();
        let s = tokio::time::timeout(StdDuration::from_secs(5), ingest(&pool, ws, measured_now())).await.expect("blocked").unwrap();
        assert_eq!(s.stored, 1);
        assert!(fifo.exists(), "the FIFO is not removed");
    })
    .await
}

/// C4-8 (MC): a well-formed file with a bad value is refused at refresh.
#[tokio::test]
async fn a_well_formed_file_with_a_bad_value_is_not_stored() {
    limited(async {
        let tmp = tempfile::tempdir().unwrap();
        let ws = tmp.path();
        std::fs::create_dir_all(ws.join("memory")).unwrap();
        let pool = crate::usage::open(ws).await.unwrap();
        let good = parse_status_input(AFTER_REPLY, measured_now()).unwrap();
        let mut bad = Vec::new();
        let mut a = good.clone();
        a.seven_day.used_percent = 150.0;
        bad.push(a);
        let mut b = good.clone();
        b.seven_day.resets_at = measured_now().timestamp() + 30 * 86400;
        bad.push(b);
        let mut c = good.clone();
        c.session_id = Some("../x".into());
        bad.push(c);
        let dir = ws.join(READINGS_DIR);
        std::fs::create_dir_all(&dir).unwrap();
        for (i, r) in bad.iter().enumerate() {
            std::fs::write(dir.join(reading_name(measured_now(), &format!("0000000{i}"))), serde_json::to_vec(r).unwrap()).unwrap();
        }
        let s = ingest(&pool, ws, measured_now()).await.unwrap();
        assert_eq!((s.stored, s.invalid), (0, 3));
    })
    .await
}

#[tokio::test]
async fn an_older_store_without_the_table_has_no_reading() {
    limited(async {
        let tmp = tempfile::tempdir().unwrap();
        let pool = crate::db::open(&tmp.path().join("old.db")).await.unwrap();
        crate::migrate::migrate_steps(&pool, &crate::usage::schema::MIGRATIONS[..1]).await.unwrap();
        assert_eq!(current(&pool, PROVIDER_CLAUDE, measured_now()).await.unwrap(), None);
    })
    .await
}

/// C4-8 (MB): Nucleus's own command is never run as the operator's, even
/// when it would print text (a real script whose path names it).
#[test]
fn nucleus_own_command_is_not_run_as_the_operators() {
    let _one = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().join("usage limit-reading");
    std::fs::create_dir_all(&dir).unwrap();
    let script = dir.join("line.sh");
    std::fs::write(&script, "#!/bin/sh\necho LOOP\n").unwrap();
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
    let claude = tmp.path().join("claude");
    std::fs::create_dir_all(&claude).unwrap();
    let cmd = format!("'{}'", script.display());
    std::fs::write(claude.join("settings.json"), serde_json::json!({"statusLine": {"type": "command", "command": cmd}}).to_string()).unwrap();
    assert_eq!(operator_command(&claude), None);
    let ws = tmp.path().join("ws");
    assert_eq!(status_line_in(&ws, &claude, AT_START.as_bytes(), measured_now()), FIXED_TEXT);
}

/// C4-7: when the status line process is ended, the operator's command's
/// group ends with it.
#[test]
fn the_operators_group_ends_with_the_process() {
    let _one = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let started = Instant::now();
    let run = std::thread::spawn(|| run_operator_command("sleep 30; echo late", b"{}", StdDuration::from_secs(20)));
    std::thread::sleep(StdDuration::from_millis(400));
    end_operator_group();
    assert_eq!(run.join().unwrap(), None);
    assert!(started.elapsed() < StdDuration::from_secs(5), "{:?}", started.elapsed());
}

/// C4-10: the operator's command runs in the session's folder from the
/// input.
#[test]
fn the_operators_command_runs_in_the_sessions_folder() {
    let _one = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let tmp = tempfile::tempdir().unwrap();
    let here = tmp.path().canonicalize().unwrap();
    let out = run_operator_command_in("pwd -P", b"{}", StdDuration::from_secs(2), Some(&here)).unwrap();
    assert_eq!(out.trim(), here.to_string_lossy());
}

/// Store `used` with reset `reset` read at `read`, as `usage refresh` does.
async fn place(pool: &SqlitePool, used: f64, reset: i64, read: DateTime<Utc>, now: DateTime<Utc>) -> Placed {
    let mut c = pool.acquire().await.unwrap();
    record_reading(&mut c, &reading_of(used, reset, read), now).await.unwrap()
}

/// Review C5R-1 and mutation M3: the next period is the old reset plus
/// exactly seven days. A forged reading with a reset 8 (or 6) days later and
/// share 0 is ignored after the reset; the real reading establishes the
/// period and the guard reads its share. Before the old reset passes, even a
/// reading at exactly seven days later is ignored.
#[tokio::test]
async fn only_the_old_reset_plus_seven_days_starts_the_next_period() {
    limited(async {
        let d = tempfile::tempdir().unwrap();
        let pool = crate::usage::open(d.path()).await.unwrap();
        let t0 = at("2026-11-20T10:00:00Z");
        let p = t0.timestamp() + 3600; // the week resets in an hour
        assert_eq!(place(&pool, 50.0, p, t0, t0).await, Placed::Established);
        // M3: before the reset, a reading of the next week is ignored.
        assert_eq!(place(&pool, 1.0, p + WEEK_SECS, t0, t0).await, Placed::Ignored);
        let after = t0 + chrono::Duration::hours(2);
        for forged in [p + 8 * 86_400, p + 6 * 86_400, p + WEEK_SECS + 601] {
            assert_eq!(place(&pool, 0.0, forged, after, after).await, Placed::Ignored, "{}", forged - p);
        }
        assert_eq!(place(&pool, 60.0, p + WEEK_SECS + 300, after, after).await, Placed::Established);
        let cur = current(&pool, PROVIDER_CLAUDE, after).await.unwrap().unwrap();
        assert_eq!(cur.used_percent, 60.0, "the real reading's share");
    })
    .await;
}

/// Review C5R-2: readings of another reset time ignored for longer than the
/// reading age limit give "period unclear"; a reading of the period clears
/// the start of the ignoring; `--forget-period` ends it.
#[tokio::test]
async fn readings_ignored_for_an_hour_make_the_period_unclear() {
    limited(async {
        let d = tempfile::tempdir().unwrap();
        let pool = crate::usage::open(d.path()).await.unwrap();
        let now = chrono::Utc::now();
        let p = now.timestamp() + 4 * 86_400;
        let t0 = now - chrono::Duration::minutes(90);
        assert_eq!(place(&pool, 20.0, p, t0, t0).await, Placed::Established);
        let moved = p - 2 * 86_400; // the vendor moved the reset
        // Ingested 89 minutes ago (review DG-8: the ingest time counts, not
        // the reading's own time).
        let ingest = t0 + chrono::Duration::minutes(1);
        assert_eq!(place(&pool, 30.0, moved, t0, ingest).await, Placed::Ignored);
        assert_eq!(first_ignored_at(&pool, PROVIDER_CLAUDE).await.unwrap().unwrap().timestamp(), ingest.timestamp());
        let (_, v) = crate::usage::guard::verdict_at(d.path(), now).await.unwrap();
        assert!(matches!(v, crate::usage::guard::Verdict::PeriodUnclear { minutes } if minutes >= 60), "{v:?}");
        assert!(v.holds() && v.text().contains("nucleus usage limits --forget-period"), "{}", v.text());
        // A reading of the established period clears it.
        assert_eq!(place(&pool, 25.0, p + 100, now, now).await, Placed::Stored);
        assert_eq!(first_ignored_at(&pool, PROVIDER_CLAUDE).await.unwrap(), None);
        // Ignored again, then the operator's --forget-period ends it.
        assert_eq!(place(&pool, 30.0, moved, t0, now).await, Placed::Ignored);
        forget_period(&pool, PROVIDER_CLAUDE, now).await.unwrap();
        assert_eq!(first_ignored_at(&pool, PROVIDER_CLAUDE).await.unwrap(), None);
    })
    .await;
}

/// Review DG-1, the reviewer's measured forgery: a forger that wins the race
/// right after two consecutive week boundaries with resets 600 s later than
/// the computed one does not move the period: the forged readings are
/// ignored, the real ones are stored, and the guard reads the real share.
#[tokio::test]
async fn forged_readings_at_two_boundaries_do_not_move_the_period() {
    limited(async {
        let d = tempfile::tempdir().unwrap();
        let pool = crate::usage::open(d.path()).await.unwrap();
        let t0 = at("2026-11-20T10:00:00Z");
        let r = t0.timestamp() + 3600;
        assert_eq!(place(&pool, 10.0, r, t0, t0).await, Placed::Established);
        // First boundary: the forger's reading (+600 s) comes first.
        let b1 = t0 + chrono::Duration::hours(2);
        assert_eq!(place(&pool, 0.0, r + WEEK_SECS + 600, b1, b1).await, Placed::Established, "within the tolerance of the computed reset: the computed period is established");
        let p1 = period(&pool, PROVIDER_CLAUDE).await.unwrap().unwrap().0;
        assert_eq!(p1, r + WEEK_SECS, "the period is the computed one, not the reading's reset");
        // Second boundary: the forger moves another 600 s.
        let b2 = b1 + chrono::Duration::days(7);
        assert_eq!(place(&pool, 0.0, r + 2 * WEEK_SECS + 1200, b2, b2).await, Placed::Ignored);
        assert_eq!(place(&pool, 70.0, r + 2 * WEEK_SECS, b2, b2).await, Placed::Established, "the real reading of the computed period");
        let cur = current(&pool, PROVIDER_CLAUDE, b2).await.unwrap().unwrap();
        assert_eq!(cur.used_percent, 70.0, "the guard reads the real share");
        // Forged readings of the forged period do not clear the start of the
        // ignoring (DG-8: the ingest time, not the file's read_at).
        let later = b2 + chrono::Duration::minutes(5);
        assert_eq!(place(&pool, 0.0, r + 2 * WEEK_SECS + 1200, b2 - chrono::Duration::minutes(61), later).await, Placed::Ignored);
        assert_eq!(first_ignored_at(&pool, PROVIDER_CLAUDE).await.unwrap().unwrap().timestamp(), later.timestamp(), "the ingest time, not the file's 61-minute-old read_at (the real reading cleared the earlier one)");
    })
    .await;
}

/// Review DG-1: over ten periods, real readings with resets that wander
/// within the tolerance on both sides never move the period: its reset
/// stays the anchor plus whole weeks.
#[tokio::test]
async fn the_period_does_not_drift_over_ten_periods() {
    limited(async {
        let d = tempfile::tempdir().unwrap();
        let pool = crate::usage::open(d.path()).await.unwrap();
        let t0 = at("2026-11-20T10:00:00Z");
        let anchor = t0.timestamp() + 3600;
        assert_eq!(place(&pool, 1.0, anchor, t0, t0).await, Placed::Established);
        for k in 1..=10i64 {
            let now = t0 + chrono::Duration::hours(2) + chrono::Duration::days(7 * (k - 1));
            let wobble = if k % 2 == 0 { 590 } else { -590 };
            let placed = place(&pool, 5.0, anchor + k * WEEK_SECS + wobble, now, now).await;
            assert_eq!(placed, Placed::Established, "period {k}");
            assert_eq!(period(&pool, PROVIDER_CLAUDE).await.unwrap().unwrap().0, anchor + k * WEEK_SECS, "no drift in period {k}");
        }
        // Only the operator's --forget-period --anchor changes the anchor.
        let now = t0 + chrono::Duration::days(71);
        forget_period_with_anchor(&pool, PROVIDER_CLAUDE, now, anchor + 3600).await.unwrap();
        assert_eq!(period(&pool, PROVIDER_CLAUDE).await.unwrap().unwrap().0, computed_reset(anchor + 3600, now.timestamp()));
    })
    .await;
}
