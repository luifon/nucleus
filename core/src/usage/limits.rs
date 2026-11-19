//! Readings of the subscription's limits from Claude Code's status line
//! (ADR-049 §4.3, package C4; open fact O1, settled 2026-11-19).
//!
//! Claude Code runs a session's status line command at session start, during
//! a reply and at its end (not while the session is idle), with a JSON
//! object on standard input. After the session's first API response that
//! object has `rate_limits.seven_day` (`used_percentage`, 0–100;
//! `resets_at`, Unix seconds, UTC) and may have `rate_limits.five_hour` with
//! the same two fields. Documentation:
//! <https://code.claude.com/docs/en/statusline> ("Available data", "Rate
//! limit usage").
//!
//! Every session Nucleus starts gets `nucleus usage limit-reading` as its
//! status line (`claude_session::session_settings`, ruling D4.1). That
//! command ([`status_line`]):
//!
//! 1. reads only `rate_limits.seven_day`, the optional
//!    `rate_limits.five_hour` and `session_id` from the input; validates
//!    each value (a share 0–100, a reset time from now to 8 days ahead, a
//!    session id of [`MAX_SESSION_ID`] safe characters); writes nothing when
//!    `rate_limits` or `seven_day` is absent or any present value is
//!    invalid; no other field of the input (it holds paths, names and ids)
//!    is stored or logged;
//! 2. writes the reading as one small file into [`READINGS_DIR`], under a
//!    temporary name first and then renamed, and keeps at most
//!    [`MAX_FILES`] files there (the oldest beyond that are removed), so the
//!    folder stays bounded when `usage refresh` does not run;
//! 3. runs the status line command the operator's own Claude settings name
//!    (`statusLine` of `settings.json` in the session's Claude
//!    configuration folder, read only, never written) with the same input,
//!    for at most [`OPERATOR_LIMIT`], and prints its output; with no such
//!    command or on a failure it prints [`FIXED_TEXT`].
//!
//! The command never opens `usage.db`: its one writer stays `usage refresh`,
//! which calls [`ingest`] to store the files in `limit_readings` and remove
//! them. [`latest`] returns the newest stored reading.

use anyhow::Result;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use sqlx::SqlitePool;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

/// The reading files, relative to the workspace root.
pub const READINGS_DIR: &str = "memory/usage-limits";
/// At most this many reading files are kept when no refresh runs.
pub const MAX_FILES: usize = 500;
/// The operator's own status line command runs at most this long.
pub const OPERATOR_LIMIT: Duration = Duration::from_secs(2);
/// The whole `usage limit-reading` process ends after this long (a thread
/// started in `main`).
pub const DEADLINE: Duration = Duration::from_secs(4);
/// Printed when the operator has no status line command or it failed.
pub const FIXED_TEXT: &str = "nucleus";
/// The provider of the Claude Code subscription.
pub const PROVIDER_CLAUDE: &str = "claude";
/// A reset time further ahead than this is not a weekly window.
pub const MAX_RESET_AHEAD: chrono::Duration = chrono::Duration::days(8);
/// A reset time this far in the past is still accepted (clock difference).
const RESET_SLACK: chrono::Duration = chrono::Duration::seconds(60);
pub const MAX_SESSION_ID: usize = 64;
/// The most of the status line input read.
const MAX_INPUT: u64 = 1024 * 1024;
/// The most of a reading file read back, and of the operator's output kept.
const MAX_FILE: u64 = 4096;
const MAX_OUTPUT: usize = 8192;
/// Readings older than this are removed by the refresh.
pub const KEEP_DAYS: i64 = 90;
/// Files stored per transaction.
const BATCH: usize = 200;
/// The current file format.
const FILE_VERSION: u32 = 1;

/// One limit window.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct Window {
    /// Percent of the window used, 0–100.
    pub used_percent: f64,
    /// Unix seconds (UTC) when the window resets.
    pub resets_at: i64,
}

/// One reading as written to a file.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Reading {
    pub v: u32,
    pub provider: String,
    /// The reading's own time (canonical UTC timestamp).
    pub read_at: String,
    pub seven_day: Window,
    pub five_hour: Option<Window>,
    pub session_id: Option<String>,
}

fn valid_window(w: &Window, at: DateTime<Utc>) -> bool {
    let reset = DateTime::<Utc>::from_timestamp(w.resets_at, 0);
    w.used_percent.is_finite()
        && (0.0..=100.0).contains(&w.used_percent)
        && reset.is_some_and(|r| r >= at - RESET_SLACK && r <= at + MAX_RESET_AHEAD)
}

fn valid_session(s: &str) -> bool {
    !s.is_empty() && s.len() <= MAX_SESSION_ID && s.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
}

/// A window of the input: absent → `Ok(None)`; present and valid →
/// `Ok(Some)`; present and anything else → `Err`.
fn window_of(v: Option<&serde_json::Value>, at: DateTime<Utc>) -> std::result::Result<Option<Window>, ()> {
    let Some(v) = v else { return Ok(None) };
    let used = v.get("used_percentage").and_then(|x| x.as_f64()).ok_or(())?;
    let resets = v.get("resets_at").and_then(|x| x.as_i64()).ok_or(())?;
    let w = Window { used_percent: used, resets_at: resets };
    valid_window(&w, at).then_some(Some(w)).ok_or(())
}

/// The reading in a status line input, or `None` (no reading is written).
pub fn parse_status_input(input: &str, now: DateTime<Utc>) -> Option<Reading> {
    let v: serde_json::Value = serde_json::from_str(input).ok()?;
    let limits = v.get("rate_limits")?;
    let seven_day = window_of(limits.get("seven_day"), now).ok()??;
    let five_hour = window_of(limits.get("five_hour"), now).ok()?;
    let session_id = match v.get("session_id") {
        None => None,
        Some(s) => Some(s.as_str().filter(|s| valid_session(s))?.to_string()),
    };
    Some(Reading {
        v: FILE_VERSION,
        provider: PROVIDER_CLAUDE.into(),
        read_at: now.to_rfc3339_opts(chrono::SecondsFormat::Millis, true),
        seven_day,
        five_hour,
        session_id,
    })
}

/// A reading read back from a file, checked again against its own time.
fn parse_file(text: &str) -> Option<(Reading, DateTime<Utc>)> {
    let r: Reading = serde_json::from_str(text).ok()?;
    let at = DateTime::parse_from_rfc3339(&r.read_at).ok()?.with_timezone(&Utc);
    let ok = r.v == FILE_VERSION
        && r.provider == PROVIDER_CLAUDE
        && valid_window(&r.seven_day, at)
        && r.five_hour.as_ref().is_none_or(|w| valid_window(w, at))
        && r.session_id.as_deref().is_none_or(valid_session);
    ok.then_some((r, at))
}

/// Write one reading file atomically and keep the folder bounded.
pub fn write_reading(workspace_root: &Path, r: &Reading, now: DateTime<Utc>) -> std::io::Result<PathBuf> {
    let dir = workspace_root.join(READINGS_DIR);
    std::fs::create_dir_all(&dir)?;
    let unique = uuid::Uuid::new_v4().simple().to_string();
    let name = format!("{:013}-{}-{}.json", now.timestamp_millis(), std::process::id(), &unique[..8]);
    let tmp = dir.join(format!(".tmp-{name}"));
    let body = serde_json::to_vec(r).map_err(std::io::Error::other)?;
    {
        let mut f = std::fs::OpenOptions::new().write(true).create_new(true).open(&tmp)?;
        f.write_all(&body)?;
    }
    let path = dir.join(&name);
    if let Err(e) = std::fs::rename(&tmp, &path) {
        let _ = std::fs::remove_file(&tmp);
        return Err(e);
    }
    prune_folder(&dir, MAX_FILES);
    Ok(path)
}

/// The reading files of a folder, oldest first (names start with the time).
fn reading_files(dir: &Path) -> Vec<PathBuf> {
    let mut files: Vec<PathBuf> = std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .filter(|e| {
            let n = e.file_name();
            let n = n.to_string_lossy();
            !n.starts_with('.') && n.ends_with(".json")
        })
        .map(|e| e.path())
        .collect();
    files.sort();
    files
}

/// Remove the oldest reading files beyond `max`, and temporary files older
/// than a minute (left by a process that was ended between write and
/// rename).
pub fn prune_folder(dir: &Path, max: usize) {
    let files = reading_files(dir);
    if files.len() > max {
        for f in &files[..files.len() - max] {
            let _ = std::fs::remove_file(f);
        }
    }
    for e in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        let old = e.metadata().and_then(|m| m.modified()).is_ok_and(|t| t.elapsed().is_ok_and(|d| d > Duration::from_secs(60)));
        if e.file_name().to_string_lossy().starts_with(".tmp-") && old {
            let _ = std::fs::remove_file(e.path());
        }
    }
}

/// The session's Claude configuration folder: `CLAUDE_CONFIG_DIR` of the
/// session (the status line command inherits it), else the workspace's
/// (a test instance's own folder, or `~/.claude`).
pub fn session_claude_dir(workspace_root: &Path) -> PathBuf {
    match std::env::var_os("CLAUDE_CONFIG_DIR").filter(|v| !v.is_empty()) {
        Some(d) => PathBuf::from(d),
        None => crate::instance::claude_home(workspace_root),
    }
}

/// The status line command of the operator's own settings
/// (`<claude dir>/settings.json`, key `statusLine`, type `command`), read
/// only. `None` when absent, unreadable, or Nucleus's own command.
pub fn operator_command(claude_dir: &Path) -> Option<String> {
    let mut text = String::new();
    std::fs::File::open(claude_dir.join("settings.json")).ok()?.take(MAX_INPUT).read_to_string(&mut text).ok()?;
    let v: serde_json::Value = serde_json::from_str(&text).ok()?;
    let sl = v.get("statusLine")?;
    if sl.get("type").and_then(|t| t.as_str()).is_some_and(|t| t != "command") {
        return None;
    }
    let cmd = sl.get("command")?.as_str()?.trim();
    (!cmd.is_empty() && !cmd.contains("usage limit-reading")).then(|| cmd.to_string())
}

/// Run `command` with `sh -c`, `input` on stdin, for at most `limit`; its
/// standard output when it exits 0 within the limit, else `None`. The
/// command runs in its own process group, which is ended at the limit.
pub fn run_operator_command(command: &str, input: &[u8], limit: Duration) -> Option<String> {
    use std::os::unix::process::CommandExt;
    let mut child = std::process::Command::new("/bin/sh")
        .arg("-c")
        .arg(command)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .process_group(0)
        .spawn()
        .ok()?;
    let pid = child.id() as i32;
    let mut stdin = child.stdin.take()?;
    let input = input.to_vec();
    std::thread::spawn(move || {
        let _ = stdin.write_all(&input);
    });
    let mut stdout = child.stdout.take()?;
    let reader = std::thread::spawn(move || {
        let mut out = Vec::new();
        let _ = (&mut stdout).take(MAX_OUTPUT as u64).read_to_end(&mut out);
        out
    });
    let started = Instant::now();
    let status = loop {
        match child.try_wait() {
            Ok(Some(s)) => break Some(s),
            Ok(None) if started.elapsed() < limit => std::thread::sleep(Duration::from_millis(10)),
            _ => break None,
        }
    };
    let Some(status) = status else {
        // SAFETY: kill(2) on the child's own process group.
        unsafe {
            libc::kill(-pid, libc::SIGKILL);
        }
        let _ = child.wait();
        return None;
    };
    // The group may still hold the output pipe open; do not wait past the limit.
    let deadline = limit.saturating_sub(started.elapsed()).max(Duration::from_millis(50));
    let waited = Instant::now();
    while !reader.is_finished() && waited.elapsed() < deadline {
        std::thread::sleep(Duration::from_millis(5));
    }
    if !reader.is_finished() {
        unsafe {
            libc::kill(-pid, libc::SIGKILL);
        }
        return None;
    }
    let out = reader.join().ok()?;
    status.success().then(|| String::from_utf8_lossy(&out).into_owned())
}

/// The whole status line command: record, then the operator's line. Never
/// fails; the text to print.
pub fn status_line(workspace_root: &Path, input: &[u8], now: DateTime<Utc>) -> String {
    status_line_in(workspace_root, &session_claude_dir(workspace_root), input, now)
}

/// [`status_line`] with the Claude configuration folder given.
pub fn status_line_in(workspace_root: &Path, claude_dir: &Path, input: &[u8], now: DateTime<Utc>) -> String {
    if workspace_root.join("memory").is_dir() {
        if let Some(r) = std::str::from_utf8(input).ok().and_then(|t| parse_status_input(t, now)) {
            let _ = write_reading(workspace_root, &r, now);
        }
    }
    operator_command(claude_dir)
        .and_then(|c| run_operator_command(&c, input, OPERATOR_LIMIT))
        .filter(|o| !o.trim().is_empty())
        .unwrap_or_else(|| FIXED_TEXT.to_string())
}

/// Read the status line input from stdin (bounded).
pub fn read_input() -> Vec<u8> {
    let mut buf = Vec::new();
    let _ = std::io::stdin().take(MAX_INPUT).read_to_end(&mut buf);
    buf
}

// ─── the refresh side (usage.db) ───────────────────────────────────────────

/// What one ingest did.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct IngestStats {
    pub stored: usize,
    /// Files already stored before (same provider, time and session).
    pub repeated: usize,
    /// Files that are not a valid reading; removed.
    pub invalid: usize,
    /// Readings older than [`KEEP_DAYS`] removed from the table.
    pub expired: u64,
}

/// Store the reading files in `limit_readings` and remove them, in
/// transactions of [`BATCH`] files: a file is removed only after the
/// transaction that holds its row committed, so a crash stores it again
/// (the unique index makes that a no-op). Invalid files are removed.
pub async fn ingest(pool: &SqlitePool, workspace_root: &Path, now: DateTime<Utc>) -> Result<IngestStats> {
    let dir = workspace_root.join(READINGS_DIR);
    let mut stats = IngestStats::default();
    for chunk in reading_files(&dir).chunks(BATCH) {
        let mut tx = pool.begin().await?;
        let mut done = Vec::new();
        for path in chunk {
            let mut text = String::new();
            let read = std::fs::File::open(path).and_then(|f| f.take(MAX_FILE).read_to_string(&mut text));
            let Ok(_) = read else { continue };
            let Some((r, _)) = parse_file(&text) else {
                stats.invalid += 1;
                done.push(path.clone());
                continue;
            };
            let res = sqlx::query(
                "INSERT OR IGNORE INTO limit_readings
                   (provider, read_at, used_percent, resets_at, five_hour_percent, five_hour_resets_at, session_id)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            )
            .bind(&r.provider)
            .bind(&r.read_at)
            .bind(r.seven_day.used_percent)
            .bind(r.seven_day.resets_at)
            .bind(r.five_hour.map(|w| w.used_percent))
            .bind(r.five_hour.map(|w| w.resets_at))
            .bind(&r.session_id)
            .execute(&mut *tx)
            .await?;
            if res.rows_affected() == 1 {
                stats.stored += 1;
            } else {
                stats.repeated += 1;
            }
            done.push(path.clone());
        }
        tx.commit().await?;
        for p in done {
            let _ = std::fs::remove_file(p);
        }
    }
    let cutoff = (now - chrono::Duration::days(KEEP_DAYS)).to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
    stats.expired = sqlx::query("DELETE FROM limit_readings WHERE read_at < ?1").bind(cutoff).execute(pool).await?.rows_affected();
    Ok(stats)
}

/// The newest stored reading of a provider, for the dashboard and
/// `nucleus usage limits`. The session id is not part of it.
#[derive(Debug, Clone, PartialEq, Serialize, ts_rs::TS, sqlx::FromRow)]
#[ts(export)]
pub struct LimitReading {
    pub provider: String,
    /// The reading's own time (canonical UTC); its age decides staleness.
    pub read_at: String,
    /// Percent of the weekly (7-day) window used, 0–100.
    pub used_percent: f64,
    /// Unix seconds (UTC) when the weekly window resets.
    #[ts(type = "number")]
    pub resets_at: i64,
    pub five_hour_percent: Option<f64>,
    #[ts(type = "number | null")]
    pub five_hour_resets_at: Option<i64>,
}

/// The newest reading of `provider`; `None` when there is none or the store
/// predates the table (a dashboard reading an older store).
pub async fn latest(pool: &SqlitePool, provider: &str) -> Result<Option<LimitReading>> {
    let exists: Option<String> =
        sqlx::query_scalar("SELECT name FROM sqlite_master WHERE type = 'table' AND name = 'limit_readings'").fetch_optional(pool).await?;
    if exists.is_none() {
        return Ok(None);
    }
    Ok(sqlx::query_as(
        "SELECT provider, read_at, used_percent, resets_at, five_hour_percent, five_hour_resets_at
         FROM limit_readings WHERE provider = ?1 ORDER BY read_at DESC, id DESC LIMIT 1",
    )
    .bind(provider)
    .fetch_optional(pool)
    .await?)
}

/// Reading files waiting for a refresh.
pub fn pending_files(workspace_root: &Path) -> usize {
    reading_files(&workspace_root.join(READINGS_DIR)).len()
}

#[cfg(test)]
#[path = "limits_tests.rs"]
mod tests;
