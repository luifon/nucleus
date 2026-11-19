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

/// The guard's verdict for a new run task on the protected provider.
#[derive(Debug, Clone, PartialEq)]
pub enum Verdict {
    /// Below the allowed share.
    Open { used: f64, allowed: f64 },
    /// At or above the allowed share.
    Over { used: f64, allowed: f64, age_minutes: i64 },
    /// No recent reading (ruling D5.2).
    Unknown { age_minutes: Option<i64> },
}

impl Verdict {
    pub fn holds(&self) -> bool {
        !matches!(self, Verdict::Open { .. })
    }

    /// The code-owned words the run page, the needs-you line and the
    /// pipeline's log show.
    pub fn text(&self) -> String {
        match self {
            Verdict::Open { used, allowed } => format!("weekly usage {used:.0}% of {allowed:.0}% allowed now"),
            Verdict::Over { used, allowed, age_minutes } => {
                format!("waiting for usage: {used:.0}% used, {allowed:.0}% allowed now (reading {age_minutes} min old)")
            }
            Verdict::Unknown { age_minutes: Some(a) } => format!("waiting for usage: no recent reading (the newest is {})", age_words(*a)),
            Verdict::Unknown { age_minutes: None } => "waiting for usage: no reading yet".to_string(),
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
        Reading::Unknown { age_minutes } => Verdict::Unknown { age_minutes: *age_minutes },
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
    let v = verdict(&cfg, &r, now);
    Ok((cfg, v))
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
        assert_eq!(v, Verdict::Unknown { age_minutes: Some(180) });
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

    #[test]
    fn a_table_that_lowers_the_share_over_the_week_is_refused() {
        let p = |h: f64, s: f64| Point { hours_left: h, share: s };
        let c = |points: Vec<Point>, age: u64| GuardConfig { points, max_reading_age_minutes: age };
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
