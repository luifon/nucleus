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
    let path = write_reading(ws, &r, measured_now()).unwrap();
    let back: Reading = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    assert_eq!(back, r);
    let dir = ws.join(READINGS_DIR);
    assert!(std::fs::read_dir(&dir).unwrap().flatten().all(|e| !e.file_name().to_string_lossy().starts_with(".tmp-")));
    for i in 0..12 {
        write_reading(ws, &r, measured_now() + chrono::Duration::seconds(i)).unwrap();
    }
    prune_folder(&dir, 5);
    let left = reading_files(&dir);
    assert_eq!(left.len(), 5);
    assert!(left.last().unwrap().file_name().unwrap().to_string_lossy().starts_with(&format!("{:013}", (measured_now() + chrono::Duration::seconds(11)).timestamp_millis())));
}

#[test]
fn the_operators_own_status_line_is_read_from_his_settings_and_run_with_the_same_input() {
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

#[test]
fn the_operators_command_is_ended_at_its_time_limit() {
    let started = Instant::now();
    assert_eq!(run_operator_command("sleep 30", b"{}", StdDuration::from_millis(300)), None);
    assert!(started.elapsed() < StdDuration::from_secs(3), "{:?}", started.elapsed());
    // A command that exits but leaves a child holding its output.
    let started = Instant::now();
    assert_eq!(run_operator_command("(sleep 30 &) ; echo x", b"{}", StdDuration::from_millis(300)), None);
    assert!(started.elapsed() < StdDuration::from_secs(3), "{:?}", started.elapsed());
    assert_eq!(run_operator_command("cat", b"same input", StdDuration::from_secs(2)).as_deref(), Some("same input"));
}

#[tokio::test]
async fn the_refresh_stores_the_files_once_removes_them_and_gives_the_newest() {
    limited(async {
        let tmp = tempfile::tempdir().unwrap();
        let ws = tmp.path();
        std::fs::create_dir_all(ws.join("memory")).unwrap();
        let pool = crate::usage::open(ws).await.unwrap();
        assert_eq!(latest(&pool, PROVIDER_CLAUDE).await.unwrap(), None);
        let r1 = parse_status_input(AFTER_REPLY, measured_now()).unwrap();
        let later = measured_now() + chrono::Duration::minutes(3);
        let mut v: serde_json::Value = serde_json::from_str(AFTER_REPLY).unwrap();
        v["rate_limits"]["seven_day"]["used_percentage"] = serde_json::json!(63);
        let r2 = parse_status_input(&v.to_string(), later).unwrap();
        let p1 = write_reading(ws, &r1, measured_now()).unwrap();
        let copy = std::fs::read(&p1).unwrap();
        write_reading(ws, &r2, later).unwrap();
        std::fs::write(ws.join(READINGS_DIR).join("0000000000001-1-bad.json"), "{\"v\":1}").unwrap();
        let s = ingest(&pool, ws, later).await.unwrap();
        assert_eq!((s.stored, s.repeated, s.invalid), (2, 0, 1));
        assert_eq!(pending_files(ws), 0, "stored and invalid files are removed");
        // The same reading again (a crash before the removal): no second row.
        std::fs::write(ws.join(READINGS_DIR).join("0001795118740000-1-again.json"), copy).unwrap();
        let s = ingest(&pool, ws, later).await.unwrap();
        assert_eq!((s.stored, s.repeated), (0, 1));
        let n: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM limit_readings").fetch_one(&pool).await.unwrap();
        assert_eq!(n, 2);
        let newest = latest(&pool, PROVIDER_CLAUDE).await.unwrap().unwrap();
        assert_eq!((newest.used_percent, newest.resets_at, newest.five_hour_percent), (63.0, 1795302000, None));
        // Readings older than the retention are removed by a later refresh.
        let s = ingest(&pool, ws, later + chrono::Duration::days(KEEP_DAYS + 1)).await.unwrap();
        assert_eq!(s.expired, 2);
    })
    .await
}

#[tokio::test]
async fn an_older_store_without_the_table_has_no_reading() {
    limited(async {
        let tmp = tempfile::tempdir().unwrap();
        let pool = crate::db::open(&tmp.path().join("old.db")).await.unwrap();
        crate::migrate::migrate_steps(&pool, &crate::usage::schema::MIGRATIONS[..1]).await.unwrap();
        assert_eq!(latest(&pool, PROVIDER_CLAUDE).await.unwrap(), None);
    })
    .await
}
