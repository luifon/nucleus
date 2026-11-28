use super::{command_output, Sources, MAX_FEED_BYTES};
use anyhow::{Context, Result};
use chrono::{DateTime, Datelike, Days, NaiveDate, TimeZone, Utc};
use chrono_tz::Tz;
use serde::{Deserialize, Serialize};
use ts_rs::TS;

#[derive(Clone, Copy, Deserialize, clap::ValueEnum)]
#[serde(rename_all = "lowercase")]
pub enum CalendarPeriod {
    Week,
    Month,
}

#[derive(Serialize, TS)]
#[ts(export)]
pub struct Calendar {
    pub calendars: Vec<String>,
    pub events: Vec<CalendarEvent>,
    pub days: Vec<CalendarDay>,
}

#[derive(Deserialize, Serialize, TS)]
#[ts(export)]
pub struct CalendarEvent {
    pub title: String,
    pub calendar: String,
    #[ts(type = "string")]
    pub start: DateTime<Utc>,
    #[ts(type = "string")]
    pub end: DateTime<Utc>,
    #[serde(rename = "allDay")]
    pub all_day: bool,
    pub location: Option<String>,
}

#[derive(Serialize, TS)]
#[ts(export)]
pub struct CalendarDay {
    pub date: String,
    pub events: Vec<usize>,
}

#[derive(Deserialize)]
struct Feed {
    calendars: Vec<String>,
    events: Vec<CalendarEvent>,
}

pub(super) fn day_start(date: NaiveDate, zone: Tz) -> Option<DateTime<Utc>> {
    // Some zones advance across midnight. Take the first valid minute.
    let midnight = date.and_hms_opt(0, 0, 0)?;
    (0..1440)
        .find_map(|minutes| {
            zone.from_local_datetime(&(midnight + chrono::TimeDelta::minutes(minutes)))
                .earliest()
        })
        .map(|instant| instant.with_timezone(&Utc))
}

pub async fn calendar(
    sources: &Sources,
    selected: NaiveDate,
    period: CalendarPeriod,
    zone: Tz,
) -> Result<Calendar> {
    let app = sources
        .calendar_app
        .as_ref()
        .context("calendar reader is not configured")?;
    let first = match period {
        CalendarPeriod::Week => selected,
        CalendarPeriod::Month => selected.with_day(1).context("invalid calendar month")?,
    };
    let start = first
        .checked_sub_days(Days::new(first.weekday().num_days_from_monday().into()))
        .context("calendar start is out of range")?;
    let length = match period {
        CalendarPeriod::Week => 7,
        CalendarPeriod::Month => 42,
    };
    let end = start
        .checked_add_days(Days::new(length))
        .context("calendar end is out of range")?;
    let from = day_start(start, zone).context("calendar start is unavailable in this time zone")?;
    let until = day_start(end, zone).context("calendar end is unavailable in this time zone")?;
    let scratch = tempfile::Builder::new()
        .prefix("nucleus-home-calendar-")
        .tempdir()?;
    let output = scratch.path().join("events.json");
    let mut command = tokio::process::Command::new("/usr/bin/open");
    command
        .args(["-W", "-n", "-g", "-a"])
        .arg(app)
        .arg("--args")
        .arg(from.to_rfc3339_opts(chrono::SecondsFormat::Secs, true))
        .arg(until.to_rfc3339_opts(chrono::SecondsFormat::Secs, true))
        .arg(&output);
    command_output(&mut command, 45)
        .await
        .context("running calendar reader")?;
    use tokio::io::AsyncReadExt;
    let mut bytes = Vec::new();
    tokio::fs::File::open(output)
        .await
        .context("calendar reader returned no data; check calendar access")?
        .take(MAX_FEED_BYTES + 1)
        .read_to_end(&mut bytes)
        .await?;
    anyhow::ensure!(
        bytes.len() as u64 <= MAX_FEED_BYTES,
        "calendar feed is too large"
    );
    let mut feed: Feed = serde_json::from_slice(&bytes).context("invalid calendar feed")?;
    feed.events.sort_by_key(|event| event.start);
    let days = (0..length)
        .map(|offset| {
            // The checked end above guarantees this addition.
            let day = start + Days::new(offset);
            let events = day_start(day, zone)
                .zip(day_start(day + Days::new(1), zone))
                .map(|(from, until)| {
                    feed.events
                        .iter()
                        .enumerate()
                        .filter_map(|(i, event)| {
                            (event.start < until && event.end > from).then_some(i)
                        })
                        .collect()
                })
                .unwrap_or_default();
            CalendarDay {
                date: day.to_string(),
                events,
            }
        })
        .collect();
    Ok(Calendar {
        calendars: feed.calendars,
        events: feed.events,
        days,
    })
}
