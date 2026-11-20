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

/// The readings folder's name below `memory/`.
pub const READINGS_SUBDIR: &str = "usage-limits";

/// True for a reading file's name as [`write_reading`] makes it:
/// `<13 digits>-<pid>-<8 hex>.json`.
pub fn is_reading_name(name: &str) -> bool {
    let Some(stem) = name.strip_suffix(".json") else { return false };
    let parts: Vec<&str> = stem.split('-').collect();
    parts.len() == 3
        && parts[0].len() == 13
        && parts[0].bytes().all(|b| b.is_ascii_digit())
        && !parts[1].is_empty()
        && parts[1].bytes().all(|b| b.is_ascii_digit())
        && parts[2].len() == 8
        && parts[2].bytes().all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
}

/// Write one reading file (C4 fix round: through the folder's descriptor,
/// no link followed, `crate::memdir`) and keep the folder bounded. Returns
/// the file's name.
pub fn write_reading(workspace_root: &Path, r: &Reading, now: DateTime<Utc>) -> std::io::Result<String> {
    let dir = crate::memdir::open_subdir(workspace_root, READINGS_SUBDIR, true)?;
    let unique = uuid::Uuid::new_v4().simple().to_string();
    let name = format!("{:013}-{}-{}.json", now.timestamp_millis(), std::process::id(), &unique[..8]);
    let body = serde_json::to_vec(r).map_err(std::io::Error::other)?;
    crate::memdir::write_new(&dir, &format!(".tmp-{name}"), &name, &body)?;
    prune_dir(&dir, MAX_FILES);
    Ok(name)
}

/// The reading files of the folder (regular files with a reading's name),
/// oldest first.
fn reading_files(dir: impl std::os::fd::AsFd) -> Vec<String> {
    let mut names: Vec<String> = crate::vault::fsx::list(dir)
        .unwrap_or_default()
        .into_iter()
        .filter(|(_, id)| id.kind == crate::vault::fsx::Kind::File)
        .filter_map(|(n, _)| n.to_str().map(str::to_string))
        .filter(|n| is_reading_name(n))
        .collect();
    names.sort();
    names
}

/// Remove the oldest reading files beyond `max`, and temporary files older
/// than a minute (left by a process ended between write and rename); only
/// regular files, only through the folder's descriptor.
fn prune_dir(dir: impl std::os::fd::AsFd, max: usize) {
    let dir = dir.as_fd();
    let files = reading_files(dir);
    if files.len() > max {
        for f in &files[..files.len() - max] {
            let _ = crate::memdir::remove(dir, std::ffi::OsStr::new(f));
        }
    }
    let now_ns = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_nanos() as i128).unwrap_or(0);
    for (n, id) in crate::vault::fsx::list(dir).unwrap_or_default() {
        let old = now_ns - id.mtime_ns > 60_000_000_000;
        if id.kind == crate::vault::fsx::Kind::File && n.to_string_lossy().starts_with(".tmp-") && old {
            let _ = crate::memdir::remove(dir, &n);
        }
    }
}

/// [`prune_dir`] on a workspace's readings folder (tests and tools).
pub fn prune_folder(workspace_root: &Path, max: usize) {
    if let Ok(dir) = crate::memdir::open_subdir(workspace_root, READINGS_SUBDIR, false) {
        prune_dir(&dir, max);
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
/// The process group of the operator's running command, for
/// [`end_operator_group`] (0: none).
static OPERATOR_GROUP: std::sync::atomic::AtomicI32 = std::sync::atomic::AtomicI32::new(0);

/// End the operator's command's process group, if one runs (the status
/// line process's deadline in `main`, and its SIGTERM handler).
pub fn end_operator_group() {
    let g = OPERATOR_GROUP.swap(0, std::sync::atomic::Ordering::SeqCst);
    if g > 0 {
        // SAFETY: kill(2) on the group this process started.
        unsafe {
            libc::kill(-g, libc::SIGKILL);
        }
    }
}

extern "C" fn on_term(_: libc::c_int) {
    // Only async-signal-safe calls: an atomic load, kill(2), _exit(2).
    let g = OPERATOR_GROUP.load(std::sync::atomic::Ordering::SeqCst);
    unsafe {
        if g > 0 {
            libc::kill(-g, libc::SIGKILL);
        }
        libc::_exit(0);
    }
}

/// When Claude Code ends the status line process (a new update cancels the
/// running one), the operator's command's group ends with it (C4-7).
pub fn end_group_on_term() {
    // SAFETY: installs a handler that calls only async-signal-safe functions.
    unsafe {
        libc::signal(libc::SIGTERM, on_term as *const () as libc::sighandler_t);
    }
}

/// Run `command` with `sh -c` in `cwd` (the session's folder from the
/// input, C4-10; this process's folder when `None`), `input` on stdin, for
/// at most `limit`; its standard output when it exits 0 within the limit,
/// else `None`. The command runs in its own process group, which is ended
/// at the limit or when this process is ended.
pub fn run_operator_command(command: &str, input: &[u8], limit: Duration) -> Option<String> {
    run_operator_command_in(command, input, limit, None)
}

pub fn run_operator_command_in(command: &str, input: &[u8], limit: Duration, cwd: Option<&Path>) -> Option<String> {
    use std::os::unix::process::CommandExt;
    let mut cmd = std::process::Command::new("/bin/sh");
    if let Some(d) = cwd.filter(|d| d.is_dir()) {
        cmd.current_dir(d);
    }
    let mut child = cmd
        .arg("-c")
        .arg(command)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .process_group(0)
        .spawn()
        .ok()?;
    let pid = child.id() as i32;
    OPERATOR_GROUP.store(pid, std::sync::atomic::Ordering::SeqCst);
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
        end_operator_group();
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
        end_operator_group();
        return None;
    }
    OPERATOR_GROUP.store(0, std::sync::atomic::Ordering::SeqCst);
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
    let cwd = std::str::from_utf8(input)
        .ok()
        .and_then(|t| serde_json::from_str::<serde_json::Value>(t).ok())
        .and_then(|v| v.get("cwd").and_then(|c| c.as_str()).map(PathBuf::from))
        .filter(|p| p.is_absolute());
    operator_command(claude_dir)
        .and_then(|c| run_operator_command_in(&c, input, OPERATOR_LIMIT, cwd.as_deref()))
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
    /// Readings whose reset time is not the established period's (C5 fix
    /// round); not stored, counted on the period.
    pub ignored: usize,
}

/// A reading's reset time belongs to the established period when it is
/// within this many seconds of the period's (ADR-049 C5 fix round).
pub const PERIOD_TOLERANCE_SECS: i64 = 600;
/// The next period's reset: the old reset plus exactly seven days (review
/// C5R-1), within [`PERIOD_TOLERANCE_SECS`].
pub const WEEK_SECS: i64 = 7 * 86_400;

/// Where one reading went.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Placed {
    Stored,
    /// Stored, and it established the period (the first reading, or the
    /// first of a new week after the old reset passed).
    Established,
    /// The same reading was stored before.
    Repeated,
    /// Its reset time is not the established period's: not stored, counted.
    Ignored,
}

/// The reset of the period `now` lies in, from `anchor` (review DG-1): the
/// anchor plus the smallest whole number of weeks that is not before `now`.
pub fn computed_reset(anchor: i64, now: i64) -> i64 {
    if now <= anchor {
        return anchor;
    }
    let weeks = (now - anchor + WEEK_SECS - 1) / WEEK_SECS;
    anchor + weeks * WEEK_SECS
}

/// Store one checked reading under the period rule (C5 fix round; review
/// DG-1): the period never moves with readings. The first valid reading
/// sets the anchor (its reset); every later period's reset is the anchor
/// plus a whole number of weeks ([`computed_reset`]), computed, never taken
/// from a reading. A reading belongs to the current period when its reset is
/// within [`PERIOD_TOLERANCE_SECS`] of that computed value: stored (and when
/// the computed period changed since the last stored one, the period is
/// established again with the computed reset). Any other reset: ignored and
/// counted, and the time the ignoring started (this ingest's time, review
/// DG-8) is kept (`first_ignored_at`, cleared by a stored reading) for the
/// guard's "period unclear" state (review C5R-2). Only `nucleus usage limits
/// --forget-period --anchor <reset>` from the operator's terminal changes the
/// anchor.
pub async fn record_reading(tx: &mut sqlx::SqliteConnection, r: &Reading, now: DateTime<Utc>) -> Result<Placed> {
    let row: Option<(i64, Option<i64>)> =
        sqlx::query_as("SELECT resets_at, anchor FROM limit_periods WHERE provider = ?1").bind(&r.provider).fetch_optional(&mut *tx).await?;
    let reset = r.seven_day.resets_at;
    let (establish, period) = match row {
        None => (true, reset),
        Some((stored, anchor)) => {
            let current = computed_reset(anchor.unwrap_or(stored), now.timestamp());
            if (reset - current).abs() <= PERIOD_TOLERANCE_SECS {
                (current != stored, current)
            } else {
                sqlx::query("UPDATE limit_periods SET ignored = ignored + 1, first_ignored_at = COALESCE(first_ignored_at, ?2) WHERE provider = ?1")
                    .bind(&r.provider)
                    .bind(now.to_rfc3339_opts(chrono::SecondsFormat::Millis, true))
                    .execute(&mut *tx)
                    .await?;
                return Ok(Placed::Ignored);
            }
        }
    };
    if establish {
        sqlx::query(
            "INSERT INTO limit_periods (provider, resets_at, established_at, anchor) VALUES (?1, ?2, ?3, ?2)
             ON CONFLICT(provider) DO UPDATE SET resets_at = excluded.resets_at, established_at = excluded.established_at, ignored = 0,
               first_ignored_at = NULL, anchor = COALESCE(limit_periods.anchor, excluded.anchor)",
        )
        .bind(&r.provider)
        .bind(period)
        .bind(&r.read_at)
        .execute(&mut *tx)
        .await?;
    } else {
        sqlx::query("UPDATE limit_periods SET first_ignored_at = NULL WHERE provider = ?1").bind(&r.provider).execute(&mut *tx).await?;
    }
    let res = sqlx::query(
        "INSERT OR IGNORE INTO limit_readings
           (provider, read_at, used_percent, resets_at, five_hour_percent, five_hour_resets_at, session_id)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
    )
    .bind(&r.provider)
    .bind(&r.read_at)
    .bind(r.seven_day.used_percent)
    .bind(reset)
    .bind(r.five_hour.map(|w| w.used_percent))
    .bind(r.five_hour.map(|w| w.resets_at))
    .bind(&r.session_id)
    .execute(&mut *tx)
    .await?;
    Ok(match (res.rows_affected() == 1, establish) {
        (true, true) => Placed::Established,
        (true, false) => Placed::Stored,
        (false, _) => Placed::Repeated,
    })
}

/// A reading built by code (tests and the probe's checks): `used`
/// percent, the reset `resets_at` (Unix seconds), read at `at`.
pub fn reading_of(used: f64, resets_at: i64, at: DateTime<Utc>) -> Reading {
    Reading {
        v: FILE_VERSION,
        provider: PROVIDER_CLAUDE.into(),
        read_at: at.to_rfc3339_opts(chrono::SecondsFormat::Millis, true),
        seven_day: Window { used_percent: used, resets_at },
        five_hour: None,
        session_id: None,
    }
}

/// The established period of `provider`: (reset, readings ignored).
pub async fn period(pool: &SqlitePool, provider: &str) -> Result<Option<(i64, i64)>> {
    if !table_exists(pool, "limit_periods").await? {
        return Ok(None);
    }
    Ok(sqlx::query_as("SELECT resets_at, ignored FROM limit_periods WHERE provider = ?1").bind(provider).fetch_optional(pool).await?)
}

async fn table_exists(pool: &SqlitePool, name: &str) -> Result<bool> {
    let t: Option<String> = sqlx::query_scalar("SELECT name FROM sqlite_master WHERE type = 'table' AND name = ?1").bind(name).fetch_optional(pool).await?;
    Ok(t.is_some())
}

/// A reading whose own time is this far after the refresh's time is
/// refused (C4-6).
pub const FUTURE_SLACK: chrono::Duration = chrono::Duration::minutes(2);
/// The most reading files one refresh reads.
const MAX_READ: usize = 2000;

/// Store the reading files in `limit_readings` (C4 fix round):
///
/// 1. the folder is opened without following a link and must be a real
///    directory of this user (`crate::memdir`); otherwise nothing is read or
///    removed and the refresh reports it;
/// 2. every file is read first, outside any transaction: only regular files
///    with a reading's name, opened relative to the folder's descriptor,
///    non-blocking, at most 4 KiB;
/// 3. readings that pass the checks are stored in transactions of
///    [`BATCH`]: the windows checked against the reading's own time, a time
///    more than [`FUTURE_SLACK`] after `now` refused, the stored time never
///    later than `now`;
/// 4. only the files this run read and stored (or found already stored) are
///    removed, through the folder's descriptor. A file that is not a valid
///    reading stays and is counted (the status line's cap removes the
///    oldest).
pub async fn ingest(pool: &SqlitePool, workspace_root: &Path, now: DateTime<Utc>) -> Result<IngestStats> {
    let mut stats = IngestStats::default();
    let dir = match crate::memdir::open_subdir(workspace_root, READINGS_SUBDIR, false) {
        Ok(d) => d,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(stats),
        Err(e) => anyhow::bail!("the readings folder memory/{READINGS_SUBDIR} was not read: {e}"),
    };
    let mut read: Vec<(String, Reading)> = Vec::new();
    for name in reading_files(&dir).into_iter().take(MAX_READ) {
        let bytes = match crate::memdir::read_regular(&dir, std::ffi::OsStr::new(&name), MAX_FILE) {
            Ok(Some(b)) => b,
            _ => {
                stats.invalid += 1;
                continue;
            }
        };
        match std::str::from_utf8(&bytes).ok().and_then(parse_file) {
            Some((mut r, at)) if at <= now + FUTURE_SLACK => {
                if at > now {
                    r.read_at = now.to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
                }
                read.push((name, r));
            }
            _ => stats.invalid += 1,
        }
    }
    // Oldest first: the period rule depends on the order.
    read.sort_by(|a, b| a.1.read_at.cmp(&b.1.read_at));
    for chunk in read.chunks(BATCH) {
        let mut tx = pool.begin().await?;
        for (_, r) in chunk {
            match record_reading(&mut tx, r, now).await? {
                Placed::Stored | Placed::Established => stats.stored += 1,
                Placed::Repeated => stats.repeated += 1,
                Placed::Ignored => stats.ignored += 1,
            }
        }
        tx.commit().await?;
        for (name, _) in chunk {
            let _ = crate::memdir::remove(&dir, std::ffi::OsStr::new(name));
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

/// The value later packages use (C4-6): a reading file can be written by
/// any session that can write `memory/`, so a single reading proves
/// nothing. Within one reset period the used share never decreases, so the
/// value is the **highest** share among the stored readings whose reset is
/// still ahead (every period not yet over: a false reading can name only a
/// future reset), with that reading's reset time; `read_at` is the newest
/// of those readings, for the age. A false reading can therefore raise the
/// value until its reset passes (a later package's guard makes work wait),
/// never lower it. `None` when there is none or the store predates the
/// table. The session id is not part of it.
pub async fn current(pool: &SqlitePool, provider: &str, now: DateTime<Utc>) -> Result<Option<LimitReading>> {
    if !table_exists(pool, "limit_readings").await? {
        return Ok(None);
    }
    // C5 fix round: the period is the established one; a reading counts
    // only when its reset is the period's.
    let Some((p, _)) = period(pool, provider).await? else { return Ok(None) };
    if p <= now.timestamp() {
        return Ok(None);
    }
    let top: Option<LimitReading> = sqlx::query_as(
        "SELECT provider, read_at, used_percent, resets_at, five_hour_percent, five_hour_resets_at
         FROM limit_readings WHERE provider = ?1 AND abs(resets_at - ?2) <= ?3 ORDER BY used_percent DESC, read_at DESC, id DESC LIMIT 1",
    )
    .bind(provider)
    .bind(p)
    .bind(PERIOD_TOLERANCE_SECS)
    .fetch_optional(pool)
    .await?;
    let Some(mut top) = top else { return Ok(None) };
    top.resets_at = p;
    let newest: Option<(String, Option<f64>, Option<i64>)> = sqlx::query_as(
        "SELECT read_at, five_hour_percent, five_hour_resets_at FROM limit_readings
          WHERE provider = ?1 AND abs(resets_at - ?2) <= ?3 ORDER BY read_at DESC, id DESC LIMIT 1",
    )
    .bind(provider)
    .bind(p)
    .bind(PERIOD_TOLERANCE_SECS)
    .fetch_optional(pool)
    .await?;
    if let Some((read_at, fh, fh_at)) = newest {
        top.read_at = read_at;
        top.five_hour_percent = fh;
        top.five_hour_resets_at = fh_at;
    }
    Ok(Some(top))
}

/// Since when valid readings have been ignored for another reset time with
/// no reading of the established period in between (review C5R-2).
pub async fn first_ignored_at(pool: &SqlitePool, provider: &str) -> Result<Option<DateTime<Utc>>> {
    if !table_exists(pool, "limit_periods").await? {
        return Ok(None);
    }
    let v: Option<Option<String>> =
        sqlx::query_scalar("SELECT first_ignored_at FROM limit_periods WHERE provider = ?1").bind(provider).fetch_optional(pool).await?;
    Ok(v.flatten().and_then(|s| DateTime::parse_from_rfc3339(&s).ok()).map(|t| t.with_timezone(&Utc)))
}

/// `nucleus usage limits --forget-period --anchor <reset>`: remove the
/// stored readings whose reset is still ahead (the operator clears a false
/// high value) and set the anchor to the reset the operator gives (review
/// DG-1: no reading file sets it). The caller holds the refresh lock and is
/// the operator's terminal.
pub async fn forget_period_with_anchor(pool: &SqlitePool, provider: &str, now: DateTime<Utc>, anchor: i64) -> Result<u64> {
    let n = forget_period(pool, provider, now).await?;
    if table_exists(pool, "limit_periods").await? {
        let p = computed_reset(anchor, now.timestamp());
        sqlx::query("INSERT INTO limit_periods (provider, resets_at, established_at, anchor) VALUES (?1, ?2, ?3, ?4)")
            .bind(provider)
            .bind(p)
            .bind(now.to_rfc3339_opts(chrono::SecondsFormat::Millis, true))
            .bind(anchor)
            .execute(pool)
            .await?;
    }
    Ok(n)
}

/// Remove the readings of the period not yet over and the period itself
/// (tests, and the first half of [`forget_period_with_anchor`]).
pub async fn forget_period(pool: &SqlitePool, provider: &str, now: DateTime<Utc>) -> Result<u64> {
    let n = sqlx::query("DELETE FROM limit_readings WHERE provider = ?1 AND resets_at > ?2")
        .bind(provider)
        .bind(now.timestamp())
        .execute(pool)
        .await?
        .rows_affected();
    // The next valid reading establishes the period again (C5 fix round).
    if table_exists(pool, "limit_periods").await? {
        sqlx::query("DELETE FROM limit_periods WHERE provider = ?1").bind(provider).execute(pool).await?;
    }
    Ok(n)
}

/// Reading files waiting for a refresh.
pub fn pending_files(workspace_root: &Path) -> usize {
    crate::memdir::open_subdir(workspace_root, READINGS_SUBDIR, false).map(|d| reading_files(&d).len()).unwrap_or(0)
}

#[cfg(test)]
#[path = "limits_tests.rs"]
mod tests;
