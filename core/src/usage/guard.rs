//! The usage guard (ADR-049 §4.3, package C5).
//!
//! ADR-049 §4.3: "One provider's weekly limit is protected, because the
//! operator's own sessions use it. Runs may start a new task on that
//! provider only while the week's usage is below a ceiling that rises with
//! the week. Default points, with a straight line between them: 30% at the
//! start, 70% at half the week, 95% at 12 hours before the reset, 100%
//! after. Above the ceiling, builder work goes to another provider or
//! waits; the lead and the reviewer of a run that is already going
//! continue. The protected provider and the points are settings. The
//! operator's own sessions are never held back."
//!
//! Ruling D5.1: the last 12 hours are a step, 95% until 12 hours before the
//! reset and 100% from then on. The points are `[[usage.guard.point]]`
//! entries of `nucleus.toml`, from the start of the week to the reset:
//! `hours_left` must not increase from one point to the next and `share`
//! must not decrease (a table that would lower the allowed share as the week
//! goes on is refused); two points with the same `hours_left` are a step,
//! the second applies from that time on. Between points the share is a
//! straight line; before the first point it is the first point's share,
//! after the last the last point's.
//!
//! The guard's input is [`super::limits::current`]: the highest share among
//! the stored readings of the period not yet over (a false reading can
//! raise it, never lower it), with the newest reading's age. A reading older
//! than `max_reading_age_minutes`, or none, is [`Reading::Unknown`] (ruling
//! D5.2): builders on the protected provider take the level's next entry or
//! wait; the first lead turn of a new run may start (its session produces a
//! reading, when its sandbox lets it get the status line).

use super::limits::LimitReading;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use std::path::Path;

/// One point of the allowed share over the week.
#[derive(Debug, Clone, Copy, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Point {
    /// Hours left until the weekly reset.
    pub hours_left: f64,
    /// The share (percent) runs may use at that time.
    pub share: f64,
}

/// `[usage.guard]`.
#[derive(Debug, Clone, PartialEq, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct GuardConfig {
    /// `[[usage.guard.point]]`, from the start of the week to the reset.
    #[serde(rename = "point")]
    pub points: Vec<Point>,
    /// A newer reading than this is needed; an older one counts as none.
    pub max_reading_age_minutes: u64,
    /// At most one usage probe per this many minutes (C5 fix round).
    pub probe_interval_minutes: u64,
}

impl Default for GuardConfig {
    fn default() -> Self {
        Self {
            points: vec![
                Point { hours_left: 168.0, share: 30.0 },
                Point { hours_left: 84.0, share: 70.0 },
                Point { hours_left: 12.0, share: 95.0 },
                Point { hours_left: 12.0, share: 100.0 },
            ],
            max_reading_age_minutes: 60,
            probe_interval_minutes: 15,
        }
    }
}

/// Why a `[usage.guard]` table is refused.
#[derive(Debug, Clone, PartialEq)]
pub enum GuardError {
    NoPoints,
    BadPoint { index: usize },
    HoursIncrease { index: usize },
    ShareDecreases { index: usize },
    NoAge,
    NoProbeInterval,
}

impl std::fmt::Display for GuardError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NoPoints => write!(f, "usage-guard-no-points: [usage.guard] needs at least one point"),
            Self::BadPoint { index } => write!(
                f,
                "usage-guard-bad-point: point {index} of [usage.guard] needs hours_left of 0 or more and a share from 0 to 100"
            ),
            Self::HoursIncrease { index } => write!(
                f,
                "usage-guard-order: point {index} of [usage.guard] has more hours_left than the point before it; list the points from the start of the week to the reset"
            ),
            Self::ShareDecreases { index } => write!(
                f,
                "usage-guard-decreasing: point {index} of [usage.guard] allows less than the point before it; the allowed share must not decrease over the week"
            ),
            Self::NoAge => write!(f, "usage-guard-age: [usage.guard] max_reading_age_minutes must be more than 0"),
            Self::NoProbeInterval => write!(f, "usage-guard-probe-interval: [usage.guard] probe_interval_minutes must be more than 0"),
        }
    }
}

impl std::error::Error for GuardError {}

impl GuardConfig {
    pub fn validate(&self) -> Result<(), GuardError> {
        if self.points.is_empty() {
            return Err(GuardError::NoPoints);
        }
        if self.max_reading_age_minutes == 0 {
            return Err(GuardError::NoAge);
        }
        if self.probe_interval_minutes == 0 {
            return Err(GuardError::NoProbeInterval);
        }
        for (i, p) in self.points.iter().enumerate() {
            if !(p.hours_left.is_finite() && p.hours_left >= 0.0 && p.share.is_finite() && (0.0..=100.0).contains(&p.share)) {
                return Err(GuardError::BadPoint { index: i });
            }
            if i > 0 {
                let prev = self.points[i - 1];
                if p.hours_left > prev.hours_left {
                    return Err(GuardError::HoursIncrease { index: i });
                }
                if p.share < prev.share {
                    return Err(GuardError::ShareDecreases { index: i });
                }
            }
        }
        Ok(())
    }

    /// The share runs may use with `hours_left` until the reset.
    pub fn allowed_share(&self, hours_left: f64) -> f64 {
        let h = hours_left.max(0.0);
        let ps = &self.points;
        // The last point whose time has come (its hours_left ≥ h).
        let Some(j) = ps.iter().rposition(|p| p.hours_left >= h) else { return ps[0].share };
        if j + 1 >= ps.len() {
            return ps[j].share;
        }
        let (a, b) = (ps[j], ps[j + 1]);
        let span = a.hours_left - b.hours_left;
        if span <= 0.0 {
            return a.share;
        }
        a.share + (b.share - a.share) * (a.hours_left - h) / span
    }
}

/// `[usage.guard]` of the workspace's `nucleus.toml` (the pipeline reads it
/// at each dispatch, as it reads `[models]`). No file or no table: the
/// defaults. A table that does not pass [`GuardConfig::validate`] is an
/// error.
pub fn guard_at(root: &Path) -> anyhow::Result<GuardConfig> {
    let path = root.join("nucleus.toml");
    let text = match std::fs::read_to_string(&path) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(GuardConfig::default()),
        Err(e) => return Err(anyhow::anyhow!("reading {}: {e}", path.display())),
    };
    let v: toml::Value = toml::from_str(&text).map_err(|e| anyhow::anyhow!("reading {}: {e}", path.display()))?;
    let Some(g) = v.get("usage").and_then(|u| u.get("guard")) else { return Ok(GuardConfig::default()) };
    let c: GuardConfig = g.clone().try_into().map_err(|e| anyhow::anyhow!("reading [usage.guard] of {}: {e}", path.display()))?;
    c.validate()?;
    Ok(c)
}

/// What the guard knows about the protected provider's week.
#[derive(Debug, Clone, PartialEq)]
pub enum Reading {
    /// The period's highest share, its reset (Unix seconds), the newest
    /// reading's age in minutes.
    Known { used: f64, resets_at: i64, age_minutes: i64 },
    /// No reading, or the newest is older than the limit (its age).
    Unknown { age_minutes: Option<i64> },
}

/// Why the last usage probe gave no reading (code-owned, closed list).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProbeCause {
    NotLoggedIn,
    LimitMessage,
    NoRateLimits,
    SessionFailed,
    /// Readings name another reset time than the established week (review
    /// C5R-2): the guard's state "period unclear".
    PeriodUnclear,
}

impl ProbeCause {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::NotLoggedIn => "not-logged-in",
            Self::LimitMessage => "limit-message",
            Self::NoRateLimits => "no-rate-limits",
            Self::SessionFailed => "session-failed",
            Self::PeriodUnclear => "period-unclear",
        }
    }
    pub fn parse(s: &str) -> Option<Self> {
        Some(match s {
            "not-logged-in" => Self::NotLoggedIn,
            "limit-message" => Self::LimitMessage,
            "no-rate-limits" => Self::NoRateLimits,
            "session-failed" => Self::SessionFailed,
            "period-unclear" => Self::PeriodUnclear,
            _ => return None,
        })
    }
    pub fn text(self) -> &'static str {
        match self {
            Self::NotLoggedIn => "the program is not logged in",
            Self::LimitMessage => "the program answered with a usage limit message",
            Self::NoRateLimits => "the program reported no rate limits after its reply",
            Self::SessionFailed => "the probe session did not start or did not reply",
            Self::PeriodUnclear => {
                "the limit's reset time changed: readings name another reset time than the established week; run `nucleus usage limits --forget-period` from the operator's terminal"
            }
        }
    }
    /// From the probe's outcome when no reading came.
    pub fn of(result: &std::result::Result<String, String>) -> Self {
        let t = match result {
            Ok(r) => r.to_ascii_lowercase(),
            Err(e) => e.to_ascii_lowercase(),
        };
        if t.contains("not logged in") || t.contains("/login") {
            Self::NotLoggedIn
        } else if t.contains("usage limit") || t.contains("limit reached") || t.contains("rate limit") {
            Self::LimitMessage
        } else if result.is_err() {
            Self::SessionFailed
        } else {
            Self::NoRateLimits
        }
    }
}

/// The guard's verdict for a new run task on the protected provider.
#[derive(Debug, Clone, PartialEq)]
pub enum Verdict {
    /// Below the allowed share.
    Open { used: f64, allowed: f64 },
    /// At or above the allowed share.
    Over { used: f64, allowed: f64, age_minutes: i64 },
    /// No recent reading (ruling D5.2), and why the last usage probe gave
    /// none when it was tried after the newest reading.
    Unknown { age_minutes: Option<i64>, cause: Option<ProbeCause> },
    /// Valid readings have named another reset time for longer than the
    /// reading age limit and no reading of the established period came
    /// (review C5R-2): counts as no reading; no probe runs; the operator
    /// ends it with `nucleus usage limits --forget-period`.
    PeriodUnclear { minutes: i64 },
}

impl Verdict {
    pub fn holds(&self) -> bool {
        !matches!(self, Verdict::Open { .. })
    }

    /// The code-owned words the run page, the needs-you line and the
    /// pipeline's log show.
    pub fn text(&self) -> String {
        match self {
            Verdict::PeriodUnclear { minutes } => format!(
                "waiting for usage: the limit's reset time changed (readings have named another reset time for {minutes} min); run `nucleus usage limits --forget-period` from the operator's terminal"
            ),
            Verdict::Open { used, allowed } => format!("weekly usage {used:.0}% of {allowed:.0}% allowed now"),
            Verdict::Over { used, allowed, age_minutes } => {
                format!("waiting for usage: {used:.0}% used, {allowed:.0}% allowed now (reading {age_minutes} min old)")
            }
            Verdict::Unknown { age_minutes, cause } => {
                let base = match age_minutes {
                    Some(a) => format!("waiting for usage: no recent reading (the newest is {})", age_words(*a)),
                    None => "waiting for usage: no reading yet".to_string(),
                };
                match cause {
                    Some(c) => format!("{base}; the last usage probe gave none: {}", c.text()),
                    None => base,
                }
            }
        }
    }
}

/// An age in minutes, in words.
pub fn age_words(m: i64) -> String {
    let m = m.max(0);
    if m < 60 {
        format!("{m} min old")
    } else if m < 48 * 60 {
        format!("{}h {}min old", m / 60, m % 60)
    } else {
        format!("{} days old", m / (24 * 60))
    }
}

/// The guard's reading from a stored value (`limits::current`).
pub fn reading(cfg: &GuardConfig, current: Option<&LimitReading>, now: DateTime<Utc>) -> Reading {
    let Some(r) = current else { return Reading::Unknown { age_minutes: None } };
    let age = DateTime::parse_from_rfc3339(&r.read_at).map(|t| (now - t.with_timezone(&Utc)).num_minutes().max(0)).ok();
    match age {
        Some(a) if a <= cfg.max_reading_age_minutes as i64 => Reading::Known { used: r.used_percent, resets_at: r.resets_at, age_minutes: a },
        _ => Reading::Unknown { age_minutes: age },
    }
}

/// The verdict for a reading at `now`.
pub fn verdict(cfg: &GuardConfig, reading: &Reading, now: DateTime<Utc>) -> Verdict {
    match reading {
        Reading::Unknown { age_minutes } => Verdict::Unknown { age_minutes: *age_minutes, cause: None },
        Reading::Known { used, resets_at, age_minutes } => {
            let hours_left = (*resets_at - now.timestamp()) as f64 / 3600.0;
            let allowed = cfg.allowed_share(hours_left);
            if *used >= allowed {
                Verdict::Over { used: *used, allowed, age_minutes: *age_minutes }
            } else {
                Verdict::Open { used: *used, allowed }
            }
        }
    }
}

/// The verdict of the workspace now: its `[usage.guard]` and its stored
/// readings (usage.db, read-only; no store: no reading).
pub async fn verdict_at(root: &Path, now: DateTime<Utc>) -> anyhow::Result<(GuardConfig, Verdict)> {
    let cfg = guard_at(root)?;
    let current = match super::open_read_only(root).await? {
        Some(pool) => {
            let c = super::limits::current(&pool, super::limits::PROVIDER_CLAUDE, now).await;
            pool.close().await;
            c?
        }
        None => None,
    };
    let r = reading(&cfg, current.as_ref(), now);
    let mut v = verdict(&cfg, &r, now);
    if let Verdict::Unknown { cause, .. } = &mut v {
        *cause = failed_probe_after(root, current.as_ref()).await?;
    }
    // Review C5R-2: readings ignored for another reset time for longer than
    // the reading age limit.
    if let Some(pool) = super::open_read_only(root).await? {
        let since = super::limits::first_ignored_at(&pool, super::limits::PROVIDER_CLAUDE).await;
        pool.close().await;
        if let Some(since) = since? {
            let minutes = (now - since).num_minutes();
            if minutes >= cfg.max_reading_age_minutes as i64 {
                v = Verdict::PeriodUnclear { minutes };
            }
        }
    }
    Ok((cfg, v))
}

// ─── the usage probe (C5 fix round, review C5-1) ────────────────────────────

/// The probe's fixed prompt: its reply is discarded; the program reports
/// its limits to the status line after the first reply.
pub const PROBE_PROMPT: &str = "Reply with the single word ok.";
/// The longest a probe session may take.
pub const PROBE_LIMIT: std::time::Duration = std::time::Duration::from_secs(120);
/// How long after the reply the probe waits for the reading file.
pub const PROBE_READING_WAIT: std::time::Duration = std::time::Duration::from_secs(if cfg!(test) { 1 } else { 15 });
pub const PROBE_LOCK: &str = "memory/usage-probe.lock";

/// A one-shot session whose only purpose is a reading.
#[async_trait::async_trait]
pub trait UsageProbe: Send + Sync {
    /// Run it; the reply (discarded except to classify a failure).
    async fn probe(&self) -> std::result::Result<String, String>;
}

/// The production probe: `SessionProfile::one_shot_no_tools` (those
/// sessions always carry the status line, C4) with [`PROBE_PROMPT`].
pub struct SessionProbe {
    pub workspace_root: std::path::PathBuf,
    pub claude: crate::config::ClaudeConfig,
}

#[async_trait::async_trait]
impl UsageProbe for SessionProbe {
    async fn probe(&self) -> std::result::Result<String, String> {
        use crate::session_profile::{ProfileContext, SessionProfile};
        let ctx = ProfileContext { workspace_root: &self.workspace_root, claude: &self.claude, tmux_session: "nucleus-work", agent_label: "usage-probe" };
        let run = SessionProfile::one_shot_no_tools(&ctx).system_prompt("Reply with exactly: ok").window_name("usage-probe").run_one_shot(PROBE_PROMPT);
        match tokio::time::timeout(PROBE_LIMIT, run).await {
            Ok(Ok(out)) => Ok(out.reply),
            Ok(Err(e)) => Err(format!("{e:#}")),
            Err(_) => Err("the probe session timed out".into()),
        }
    }
}

/// A process that does not dispatch run sessions (the dashboard) has no
/// probe: it refuses.
pub struct NoProbe;

#[async_trait::async_trait]
impl UsageProbe for NoProbe {
    async fn probe(&self) -> std::result::Result<String, String> {
        Err("this process does not start usage probes".into())
    }
}

/// The last probe: (started_at, outcome, cause).
pub async fn last_probe(pool: &sqlx::SqlitePool) -> anyhow::Result<Option<(String, Option<String>, Option<String>)>> {
    let t: Option<String> = sqlx::query_scalar("SELECT name FROM sqlite_master WHERE type = 'table' AND name = 'guard_probes'").fetch_optional(pool).await?;
    if t.is_none() {
        return Ok(None);
    }
    Ok(sqlx::query_as("SELECT started_at, outcome, cause FROM guard_probes ORDER BY id DESC LIMIT 1").fetch_optional(pool).await?)
}

/// The cause of the last probe when it finished without a reading and
/// started after the newest reading.
async fn failed_probe_after(root: &Path, current: Option<&LimitReading>) -> anyhow::Result<Option<ProbeCause>> {
    let Some(pool) = super::open_read_only(root).await? else { return Ok(None) };
    let p = last_probe(&pool).await;
    pool.close().await;
    Ok(match p? {
        Some((started, Some(o), Some(c))) if o == "no-reading" && current.is_none_or(|r| r.read_at < started) => ProbeCause::parse(&c),
        _ => None,
    })
}

/// What [`probe_if_due`] did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProbeRun {
    /// One ran within the interval, or one runs now: none started.
    Skipped,
    /// It ran: `None` with a reading stored, else why none came.
    Ran(Option<ProbeCause>),
}

/// Start one usage probe unless one started within
/// `probe_interval_minutes` or one runs now (a lock): run it, store the
/// readings it produced (`usage::ingest_limits`), and record the outcome.
/// The longest a guard that is over waits between two probes (review
/// C5R-2: at most one probe per hour while the share is over).
pub const OVER_PROBE_INTERVAL_MINUTES: u64 = 60;

/// The words of a refused permit in an error's text (`swarm::gate::Waits`).
const WAITS_WORDS: &str = "waits (send gate)";

pub async fn probe_if_due(root: &Path, cfg: &GuardConfig, interval_minutes: u64, probe: &dyn UsageProbe, now: DateTime<Utc>) -> anyhow::Result<ProbeRun> {
    // Serialize the first open/migration too: two cold probes must not
    // race SQLite's initial journal/schema setup before taking this lock.
    crate::restore_gate::admit(root)?;
    std::fs::create_dir_all(root.join("memory"))?;
    let lock_path = root.join(PROBE_LOCK);
    let lock = std::fs::OpenOptions::new().create(true).truncate(false).write(true).open(&lock_path)?;
    if lock.try_lock().is_err() {
        return Ok(ProbeRun::Skipped);
    }
    let pool = super::open(root).await?;
    let since = (now - chrono::Duration::minutes(interval_minutes.max(cfg.probe_interval_minutes) as i64)).to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
    // Review C5R-3: the recent-probe check and initialization share the lock.
    let recent: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM guard_probes WHERE started_at > ?1").bind(&since).fetch_one(&pool).await?;
    if recent > 0 {
        pool.close().await;
        return Ok(ProbeRun::Skipped);
    }
    // Package S3: a probe this node could not start now is not recorded
    // (its session's start would wait at the send gate).
    let start = crate::swarm::gate::Action { kind: crate::swarm::gate::ActionKind::SessionStart, max: crate::claude_session::SESSION_START_MAX };
    if crate::swarm::gate::permit(root, &start).is_err() {
        pool.close().await;
        return Ok(ProbeRun::Skipped);
    }
    let started = now.to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
    let id: i64 = sqlx::query_scalar("INSERT INTO guard_probes (started_at) VALUES (?1) RETURNING id").bind(&started).fetch_one(&pool).await?;
    pool.close().await;
    let result = probe.probe().await;
    // The permit lapsed between the check and the session's start: the
    // probe did not run and is not counted.
    if result.as_ref().err().is_some_and(|e| e.contains(WAITS_WORDS)) {
        let pool = super::open(root).await?;
        sqlx::query("DELETE FROM guard_probes WHERE id = ?1").bind(id).execute(&pool).await?;
        pool.close().await;
        return Ok(ProbeRun::Skipped);
    }
    // The status line writes the reading after the reply: wait for it.
    let deadline = tokio::time::Instant::now() + PROBE_READING_WAIT;
    let mut got = false;
    loop {
        if let Some(stats) = super::ingest_limits(root).await? {
            if stats.stored > 0 {
                got = true;
            }
        }
        if got || tokio::time::Instant::now() >= deadline {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(500)).await;
    }
    let cause = (!got).then(|| ProbeCause::of(&result));
    let pool = super::open(root).await?;
    sqlx::query("UPDATE guard_probes SET finished_at = ?2, outcome = ?3, cause = ?4 WHERE id = ?1")
        .bind(id)
        .bind(crate::timestamp::now())
        .bind(if got { "reading" } else { "no-reading" })
        .bind(cause.map(|c| c.as_str()))
        .execute(&pool)
        .await?;
    pool.close().await;
    // A forked child can briefly inherit the descriptor before exec.
    // Release the lock even if such a descriptor is still open.
    lock.unlock()?;
    Ok(ProbeRun::Ran(cause))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(s: &str) -> DateTime<Utc> {
        DateTime::parse_from_rfc3339(s).unwrap().with_timezone(&Utc)
    }

    #[test]
    fn the_default_share_rises_with_the_week_and_steps_at_12_hours() {
        let c = GuardConfig::default();
        c.validate().unwrap();
        for (hours_left, share) in [
            (200.0, 30.0),
            (168.0, 30.0),
            (126.0, 50.0),
            (84.0, 70.0),
            (48.0, 82.5),
            (12.5, 94.826_388_888_888_89),
            (12.0, 100.0),
            (11.9, 100.0),
            (0.0, 100.0),
            (-3.0, 100.0),
        ] {
            assert!((c.allowed_share(hours_left) - share).abs() < 1e-6, "{hours_left}h: {} not {share}", c.allowed_share(hours_left));
        }
    }

    #[test]
    fn the_verdict_over_a_table_of_time_left_share_and_reading_age() {
        let c = GuardConfig::default();
        let now = at("2026-11-19T12:00:00Z");
        let reset = |hours: i64| now.timestamp() + hours * 3600;
        let row = |used: f64, hours: i64, age: i64| LimitReading {
            provider: "claude".into(),
            read_at: (now - chrono::Duration::minutes(age)).to_rfc3339_opts(chrono::SecondsFormat::Millis, true),
            used_percent: used,
            resets_at: reset(hours),
            five_hour_percent: None,
            five_hour_resets_at: None,
        };
        // (used, hours left, age in minutes) → open?
        for (used, hours, age, open) in [
            (20.0, 160, 5, true),
            (35.0, 160, 5, false),
            (60.0, 84, 30, true),
            (70.0, 84, 30, false),
            (94.0, 13, 59, true),
            (96.0, 13, 59, false),
            (96.0, 6, 59, true),
            (100.0, 6, 59, false),
            (10.0, 160, 61, false),
        ] {
            let v = verdict(&c, &reading(&c, Some(&row(used, hours, age)), now), now);
            assert_eq!(!v.holds(), open, "{used}% {hours}h {age}min: {v:?}");
        }
        let v = verdict(&c, &reading(&c, Some(&row(10.0, 160, 180)), now), now);
        assert_eq!(v, Verdict::Unknown { age_minutes: Some(180), cause: None });
        assert_eq!(v.text(), "waiting for usage: no recent reading (the newest is 3h 0min old)");
        assert_eq!(verdict(&c, &reading(&c, None, now), now).text(), "waiting for usage: no reading yet");
        assert_eq!(
            verdict(&c, &reading(&c, Some(&row(80.0, 96, 12)), now), now).text(),
            "waiting for usage: 80% used, 64% allowed now (reading 12 min old)"
        );
    }

    /// The commented `[usage.guard]` block of nucleus.toml.example is the
    /// code's default.
    #[test]
    fn the_example_states_the_defaults() {
        let ex = include_str!("../../../nucleus.toml.example");
        let start = ex.find("# [usage.guard]\n").expect("the example has the block");
        let block: String = ex[start..]
            .lines()
            .take_while(|l| l.starts_with("# ") && !l.trim_start_matches("# ").is_empty())
            .map(|l| format!("{}\n", &l[2..]))
            .collect();
        let v: toml::Value = toml::from_str(&block).unwrap();
        let g: GuardConfig = v["usage"]["guard"].clone().try_into().unwrap();
        assert_eq!(g, GuardConfig::default(), "{block}");
    }

    async fn put(ws: &std::path::Path, used: f64, resets_at: i64, at: DateTime<Utc>, now: DateTime<Utc>) -> crate::usage::limits::Placed {
        let pool = crate::usage::open(ws).await.unwrap();
        let mut c = pool.acquire().await.unwrap();
        let p = crate::usage::limits::record_reading(&mut c, &crate::usage::limits::reading_of(used, resets_at, at), now).await.unwrap();
        drop(c);
        pool.close().await;
        p
    }

    /// Review C5-2: the reviewer's forged reading (99.5% with a reset 11
    /// hours ahead) does not open the guard: its reset is not the
    /// established period's, so it is ignored and counted.
    #[tokio::test]
    async fn a_forged_near_reset_reading_does_not_open_the_guard() {
        tokio::time::timeout(std::time::Duration::from_secs(30), async {
            use crate::usage::limits::Placed;
            let d = tempfile::tempdir().unwrap();
            std::fs::create_dir_all(d.path().join("memory")).unwrap();
            let now = Utc::now();
            let real = now.timestamp() + 96 * 3600;
            assert_eq!(put(d.path(), 80.0, real, now, now).await, Placed::Established, "the first reading establishes the period");
            let (_, v) = verdict_at(d.path(), now).await.unwrap();
            assert!(matches!(v, Verdict::Over { .. }), "{v:?}");
            assert_eq!(put(d.path(), 99.5, now.timestamp() + 11 * 3600, now, now).await, Placed::Ignored);
            let (_, v) = verdict_at(d.path(), now).await.unwrap();
            assert!(matches!(v, Verdict::Over { used, .. } if used == 80.0), "{v:?}");
            // A higher share of the same period still counts (a reading can
            // raise the share, never lower it).
            let later = now + chrono::Duration::seconds(1);
            assert_eq!(put(d.path(), 85.0, real + 30, later, later).await, Placed::Stored);
            let pool = crate::usage::open(d.path()).await.unwrap();
            assert_eq!(crate::usage::limits::period(&pool, "claude").await.unwrap(), Some((real, 1)));
            pool.close().await;
        })
        .await
        .expect("time limit");
    }

    /// The period after its reset: only a reading whose reset lies 6 to 8
    /// days after the old one establishes the new period.
    #[tokio::test]
    async fn a_new_period_starts_only_a_week_after_the_old_reset() {
        tokio::time::timeout(std::time::Duration::from_secs(30), async {
            use crate::usage::limits::Placed;
            let d = tempfile::tempdir().unwrap();
            std::fs::create_dir_all(d.path().join("memory")).unwrap();
            let t0 = Utc::now() - chrono::Duration::days(3);
            let old_reset = Utc::now().timestamp() - 3600;
            assert_eq!(put(d.path(), 90.0, old_reset, t0, t0).await, Placed::Established);
            let now = Utc::now();
            // The old reset has passed: the old period is not read.
            assert!(matches!(verdict_at(d.path(), now).await.unwrap().1, Verdict::Unknown { .. }));
            assert_eq!(put(d.path(), 20.0, old_reset + 3 * 86_400, now, now).await, Placed::Ignored, "3 days after: not a weekly reset");
            assert_eq!(put(d.path(), 20.0, old_reset + 7 * 86_400, now, now).await, Placed::Established);
            let (_, v) = verdict_at(d.path(), now).await.unwrap();
            assert!(matches!(v, Verdict::Open { used, .. } if used == 20.0), "{v:?}");
        })
        .await
        .expect("time limit");
    }

    #[test]
    fn a_table_that_lowers_the_share_over_the_week_is_refused() {
        let p = |h: f64, s: f64| Point { hours_left: h, share: s };
        let c = |points: Vec<Point>, age: u64| GuardConfig { points, max_reading_age_minutes: age, probe_interval_minutes: 15 };
        assert_eq!(c(vec![], 60).validate(), Err(GuardError::NoPoints));
        assert_eq!(c(vec![p(168.0, 50.0), p(84.0, 40.0)], 60).validate(), Err(GuardError::ShareDecreases { index: 1 }));
        assert_eq!(c(vec![p(84.0, 30.0), p(168.0, 70.0)], 60).validate(), Err(GuardError::HoursIncrease { index: 1 }));
        assert_eq!(c(vec![p(168.0, 101.0)], 60).validate(), Err(GuardError::BadPoint { index: 0 }));
        assert_eq!(c(vec![p(-1.0, 10.0)], 60).validate(), Err(GuardError::BadPoint { index: 0 }));
        assert_eq!(c(vec![p(168.0, 30.0)], 0).validate(), Err(GuardError::NoAge));
        assert!(c(vec![p(168.0, 30.0), p(12.0, 30.0), p(12.0, 100.0)], 60).validate().is_ok(), "a flat part and a step");
        let d = tempfile::tempdir().unwrap();
        std::fs::write(d.path().join("nucleus.toml"), "[usage.guard]\nmax_reading_age_minutes = 30\n[[usage.guard.point]]\nhours_left = 168\nshare = 50\n[[usage.guard.point]]\nhours_left = 1\nshare = 40\n").unwrap();
        let e = guard_at(d.path()).unwrap_err();
        assert!(format!("{e:#}").contains("usage-guard-decreasing"), "{e:#}");
        std::fs::write(d.path().join("nucleus.toml"), "[usage.guard]\nmax_reading_age_minutes = 30\n").unwrap();
        let g = guard_at(d.path()).unwrap();
        assert_eq!((g.max_reading_age_minutes, g.points.len()), (30, 4), "the default points");
        assert!(guard_at(&d.path().join("missing")).unwrap() == GuardConfig::default());
    }
}

#[cfg(test)]
mod probe_lock_tests {
    use super::*;

    /// A probe that takes a while, counting its runs.
    struct Slow(std::sync::atomic::AtomicUsize);

    #[async_trait::async_trait]
    impl UsageProbe for Slow {
        async fn probe(&self) -> std::result::Result<String, String> {
            self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            tokio::time::sleep(std::time::Duration::from_millis(300)).await;
            Ok("ok".into())
        }
    }

    #[tokio::test]
    async fn a_busy_probe_creates_no_database() {
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            let root=tempfile::tempdir().unwrap();
            std::fs::create_dir_all(root.path().join("memory")).unwrap();
            let lock=std::fs::OpenOptions::new().create(true).truncate(false).write(true).open(root.path().join(PROBE_LOCK)).unwrap();
            lock.try_lock().unwrap();
            let probe=Slow(Default::default());
            assert_eq!(probe_if_due(root.path(), &GuardConfig::default(), 15, &probe, Utc::now()).await.unwrap(),ProbeRun::Skipped);
            assert!(!root.path().join(super::super::DB_PATH).exists(),"a competing probe must not initialize the shared database before owning the probe lock");
            assert_eq!(probe.0.load(std::sync::atomic::Ordering::SeqCst),0);
        }).await.unwrap();
    }

    /// Review C5R-3 and mutation M2: two processes that want a probe at the
    /// same moment run one; a held lock runs none.
    #[tokio::test(flavor = "multi_thread")]
    async fn two_probes_at_once_run_one() {
        tokio::time::timeout(std::time::Duration::from_secs(30), async {
            let d = tempfile::tempdir().unwrap();
            std::fs::create_dir_all(d.path().join("memory")).unwrap();
            let cfg = GuardConfig::default();
            let probe = Slow(Default::default());
            let now = Utc::now();
            let (a, b) = tokio::join!(probe_if_due(d.path(), &cfg, 15, &probe, now), probe_if_due(d.path(), &cfg, 15, &probe, now));
            let ran = [a.unwrap(), b.unwrap()].iter().filter(|r| matches!(r, ProbeRun::Ran(_))).count();
            assert_eq!((ran, probe.0.load(std::sync::atomic::Ordering::SeqCst)), (1, 1));
            // A lock held by another process: no probe.
            let lock = std::fs::OpenOptions::new().create(true).truncate(false).write(true).open(d.path().join(PROBE_LOCK)).unwrap();
            lock.try_lock().unwrap();
            let later = now + chrono::Duration::minutes(20);
            assert!(matches!(probe_if_due(d.path(), &cfg, 15, &probe, later).await.unwrap(), ProbeRun::Skipped));
            lock.unlock().unwrap();
            // Over: at most one probe per hour.
            assert!(matches!(probe_if_due(d.path(), &cfg, OVER_PROBE_INTERVAL_MINUTES, &probe, later).await.unwrap(), ProbeRun::Skipped), "20 min after the last");
        })
        .await
        .unwrap();
    }
}
