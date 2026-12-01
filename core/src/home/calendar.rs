use super::{command_output, Sources};
use anyhow::{ensure, Context, Result};
use chrono::{DateTime, Datelike, Days, NaiveDate, TimeZone, Utc};
use chrono_tz::Tz;
use serde::{Deserialize, Serialize};
use std::{
    collections::HashMap,
    future::Future,
    path::{Path, PathBuf},
    sync::{Arc, OnceLock},
    time::{Duration, Instant},
};
use tokio::sync::Mutex;
use ts_rs::TS;

#[derive(Clone, Copy, Deserialize, clap::ValueEnum)]
#[serde(rename_all = "lowercase")]
pub enum CalendarPeriod {
    Week,
    Month,
}

#[derive(Clone, Serialize, TS)]
#[ts(export)]
pub struct Calendar {
    pub calendars: Vec<String>,
    pub events: Vec<CalendarEvent>,
    pub days: Vec<CalendarDay>,
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize, TS)]
#[ts(export)]
pub struct CalendarPerson {
    pub name: Option<String>,
    pub email: Option<String>,
    #[serde(default)]
    pub reply: Option<Reply>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize, TS)]
#[serde(rename_all = "lowercase")]
#[ts(export, rename = "CalendarReply")]
pub enum Reply {
    Pending,
    Accepted,
    Declined,
    Tentative,
}

/// Accept an invitation: one occurrence, or the whole series.
#[derive(Deserialize, TS)]
#[serde(deny_unknown_fields)]
#[ts(export)]
pub struct CalendarAccept {
    pub id: String,
    #[ts(type = "string")]
    pub start: DateTime<Utc>,
    pub series: bool,
}

#[derive(Debug, thiserror::Error)]
#[error("{0}")]
pub struct AcceptRefused(String);

#[derive(Clone, Deserialize, Serialize, TS)]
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
    /// The organizer and the other invited people, without the calendar's
    /// own account. A reader that does not report people leaves it empty.
    #[serde(default)]
    pub attendees: Vec<CalendarPerson>,
    /// The http(s) address that joins the call.
    #[serde(default)]
    pub link: Option<String>,
    /// With the start, names one occurrence for an answer.
    #[serde(default)]
    pub id: Option<String>,
    #[serde(default)]
    pub recurring: bool,
    /// The operator's own answer; absent when he was not invited.
    #[serde(default)]
    pub reply: Option<Reply>,
    #[serde(default, rename = "canReply")]
    pub can_reply: bool,
}

#[derive(Clone, Serialize, TS)]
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

#[derive(Clone, PartialEq, Eq, Hash)]
struct Range {
    app: PathBuf,
    start: NaiveDate,
    length: u64,
    zone: Tz,
}

type CachedResult = (Instant, Result<Calendar, String>);

#[derive(Default)]
struct CalendarReader {
    recent: Arc<Mutex<HashMap<Range, CachedResult>>>,
}

impl CalendarReader {
    async fn read(
        &self,
        range: Range,
        load: impl Future<Output = Result<Calendar>> + Send + 'static,
    ) -> Result<Calendar> {
        let mut recent = self.recent.clone().lock_owned().await;
        // Reuse the result of a refresh for requests queued during that
        // refresh. A later explicit refresh can retry a transient failure.
        recent.retain(|_, (completed, _)| completed.elapsed() < Duration::from_secs(2));
        if let Some((_, result)) = recent.get(&range) {
            return result.clone().map_err(anyhow::Error::msg);
        }
        // Keep ownership of the child and the lock if the HTTP caller
        // disconnects. Only one calendar helper runs at a time.
        tokio::spawn(async move {
            let result = load.await.map_err(|error| format!("{error:#}"));
            recent.insert(range, (Instant::now(), result.clone()));
            result.map_err(anyhow::Error::msg)
        })
        .await
        .context("joining calendar refresh")?
    }
}

async fn program(app: &Path) -> Result<PathBuf> {
    let mut command = tokio::process::Command::new("/usr/bin/plutil");
    command
        .args(["-extract", "CFBundleExecutable", "raw", "-o", "-"])
        .arg(app.join("Contents/Info.plist"));
    let output = command_output(&mut command, 5)
        .await
        .context("reading calendar app executable")?;
    let executable = std::str::from_utf8(&output)?.trim();
    ensure!(
        matches!(
            Path::new(executable)
                .components()
                .collect::<Vec<_>>()
                .as_slice(),
            [std::path::Component::Normal(_)]
        ),
        "invalid calendar app executable name"
    );
    Ok(app.join("Contents/MacOS").join(executable))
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
    let range = Range {
        app: app.clone(),
        start,
        length,
        zone,
    };
    reader()
        .read(range.clone(), read_feed(range))
        .await
}

fn reader() -> &'static CalendarReader {
    static READER: OnceLock<CalendarReader> = OnceLock::new();
    READER.get_or_init(CalendarReader::default)
}

/// Send the answer through the calendar app's own account. The spawned task
/// keeps the helper running when the HTTP caller disconnects.
pub async fn accept(sources: &Sources, input: CalendarAccept) -> Result<Reply> {
    ensure!(
        !input.id.is_empty() && input.id.len() <= 1000 && !input.id.contains('\0'),
        "invalid event id"
    );
    let app = sources
        .calendar_app
        .clone()
        .context("calendar reader is not configured")?;
    let mut recent = reader().recent.clone().lock_owned().await;
    tokio::spawn(async move {
        let mut command = tokio::process::Command::new(program(&app).await?);
        command
            .arg("accept")
            .arg(&input.id)
            .arg(input.start.to_rfc3339_opts(chrono::SecondsFormat::Secs, true))
            .arg(if input.series { "series" } else { "this" });
        let result = command_output(&mut command, 45).await;
        // The next read must not reuse a feed from before the answer.
        recent.clear();
        parse_answer(&result.context("running calendar reader")?)
    })
    .await
    .context("joining calendar answer")?
}

fn parse_answer(bytes: &[u8]) -> Result<Reply> {
    #[derive(Deserialize)]
    struct Answer {
        reply: Option<Reply>,
        error: Option<String>,
    }
    let answer: Answer = serde_json::from_slice(bytes).context("invalid calendar answer")?;
    match answer {
        Answer { error: Some(error), .. } => Err(AcceptRefused(error).into()),
        Answer { reply, .. } => reply.context("calendar answer has no reply"),
    }
}

async fn read_feed(
    Range {
        app,
        start,
        length,
        zone,
    }: Range,
) -> Result<Calendar> {
    let end = start
        .checked_add_days(Days::new(length))
        .context("calendar end is out of range")?;
    let from = day_start(start, zone).context("calendar start is unavailable in this time zone")?;
    let until = day_start(end, zone).context("calendar end is unavailable in this time zone")?;
    // Run the signed helper inside its bundle as our actual child, so the
    // timeout kills and reaps the reader itself, including a stalled EventKit call.
    let mut command = tokio::process::Command::new(program(&app).await?);
    command
        .arg(from.to_rfc3339_opts(chrono::SecondsFormat::Secs, true))
        .arg(until.to_rfc3339_opts(chrono::SecondsFormat::Secs, true));
    let bytes = command_output(&mut command, 45)
        .await
        .context("running calendar reader")?;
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn empty_calendar() -> Calendar {
        Calendar {
            calendars: vec![],
            events: vec![],
            days: vec![],
        }
    }

    #[tokio::test]
    async fn overlapping_calendar_refreshes_share_a_single_result() {
        let reader = CalendarReader::default();
        let range = Range {
            app: "reader.app".into(),
            start: NaiveDate::from_ymd_opt(2030, 1, 1).unwrap(),
            length: 7,
            zone: chrono_tz::UTC,
        };
        let launches = Arc::new(AtomicUsize::new(0));
        let load = || {
            let launches = launches.clone();
            async move {
                launches.fetch_add(1, Ordering::SeqCst);
                tokio::time::sleep(Duration::from_millis(25)).await;
                Ok(empty_calendar())
            }
        };
        let (one, two) = tokio::join!(
            reader.read(range.clone(), load()),
            reader.read(range, load())
        );
        assert!(one.is_ok() && two.is_ok());
        assert_eq!(launches.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn feed_reads_invited_people_and_accepts_a_reader_without_them() {
        let event = |extra: &str| {
            format!(
                r#"{{"calendars":["c"],"events":[{{"title":"t","calendar":"c","start":"2030-01-01T10:00:00Z","end":"2030-01-01T11:00:00Z","allDay":false{extra}}}]}}"#
            )
        };
        let old: Feed = serde_json::from_str(&event("")).unwrap();
        assert!(old.events[0].attendees.is_empty() && old.events[0].link.is_none());
        // Swift's encoder leaves out absent optionals.
        let new: Feed =
            serde_json::from_str(&event(r#","attendees":[{"name":"Example Person"},{}]"#)).unwrap();
        assert_eq!(
            new.events[0].attendees[0].name.as_deref(),
            Some("Example Person")
        );
        assert_eq!(new.events[0].attendees[1].email, None);
        assert!(!new.events[0].can_reply && new.events[0].reply.is_none());
    }

    #[test]
    fn an_answer_is_a_reply_or_the_readers_refusal() {
        assert_eq!(parse_answer(br#"{"reply":"accepted"}"#).unwrap(), Reply::Accepted);
        let refused = parse_answer(br#"{"error":"not found"}"#).unwrap_err();
        assert!(refused.is::<AcceptRefused>());
        assert!(parse_answer(b"{}").is_err());
    }

    #[cfg(target_os = "macos")]
    #[tokio::test]
    async fn calendar_supervises_the_bundle_executable_directly() {
        use std::os::unix::fs::PermissionsExt;
        let temp = tempfile::tempdir().unwrap();
        let app = temp.path().join("Fixture.app");
        let exec = app.join("Contents/MacOS/FixtureReader");
        std::fs::create_dir_all(exec.parent().unwrap()).unwrap();
        let plist = "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<plist version=\"1.0\"><dict>\n<key>CFBundleExecutable</key><string>FixtureReader</string>\n</dict></plist>";
        std::fs::write(app.join("Contents/Info.plist"), plist).unwrap();
        std::fs::write(
            &exec,
            r#"#!/bin/sh
test "$#" = 2 || exit 3
printf '%s' '{"calendars":[],"events":[]}'
"#,
        )
        .unwrap();
        std::fs::set_permissions(&exec, std::fs::Permissions::from_mode(0o700)).unwrap();
        let result = calendar(
            &Sources {
                calendar_app: Some(app),
                ..Default::default()
            },
            NaiveDate::from_ymd_opt(2030, 1, 1).unwrap(),
            CalendarPeriod::Week,
            chrono_tz::UTC,
        )
        .await
        .unwrap();
        assert_eq!(result.days.len(), 7);
    }

    #[tokio::test]
    async fn timeout_reaps_the_owned_helper_before_returning() {
        let scratch = tempfile::tempdir().unwrap();
        let pidfile = scratch.path().join("pid");
        let mut child = tokio::process::Command::new("/bin/sh");
        child
            .args([
                "-c",
                r#"printf '%s' "$$" > "$1"; exec /bin/sleep 30"#,
                "reader",
            ])
            .arg(&pidfile);
        let result = super::super::command_status(&mut child, Duration::from_millis(500)).await;
        assert!(result.unwrap_err().to_string().contains("timed out"));
        let pid: libc::pid_t = std::fs::read_to_string(pidfile).unwrap().parse().unwrap();
        assert_eq!(unsafe { libc::kill(pid, 0) }, -1);
        assert_eq!(
            std::io::Error::last_os_error().raw_os_error(),
            Some(libc::ESRCH)
        );
    }
}
