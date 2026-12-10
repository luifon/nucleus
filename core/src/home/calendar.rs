use super::{command_output, Sources};
use anyhow::{bail, ensure, Context, Result};
use chrono::{DateTime, Datelike, Days, NaiveDate, TimeDelta, TimeZone, Utc};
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
    /// Where the answer came from: the reader app, or a delivered file
    /// (ADR-054). The fields below are set only for the file.
    pub source: CalendarSource,
    pub state: Option<CalendarState>,
    /// The file's `writtenAt`.
    #[serde(rename = "asOf")]
    #[ts(type = "string | null")]
    pub as_of: Option<DateTime<Utc>>,
    #[serde(rename = "writtenInFuture")]
    pub written_in_future: bool,
    #[serde(rename = "rangeStart")]
    #[ts(type = "string | null")]
    pub range_start: Option<DateTime<Utc>>,
    #[serde(rename = "rangeEnd")]
    #[ts(type = "string | null")]
    pub range_end: Option<DateTime<Utc>>,
    /// A failed read on the writer's side after the file was written.
    pub problem: Option<CalendarProblem>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, TS)]
#[serde(rename_all = "lowercase")]
#[ts(export)]
pub enum CalendarSource {
    Live,
    File,
}

/// The age of a delivered file (ADR-054); `none` when there is no usable
/// file.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, TS)]
#[serde(rename_all = "lowercase")]
#[ts(export)]
pub enum CalendarState {
    Fresh,
    Late,
    Old,
    None,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, TS)]
#[ts(export)]
pub struct CalendarProblem {
    #[serde(rename = "triedAt")]
    #[ts(type = "string")]
    pub tried_at: DateTime<Utc>,
    pub reason: String,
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
    /// The operator's own answer; absent when he was not invited.
    #[serde(default)]
    pub reply: Option<Reply>,
}

#[derive(Clone, Serialize, TS)]
#[ts(export)]
pub struct CalendarDay {
    pub date: String,
    pub events: Vec<usize>,
    /// False for a day the delivered file does not wholly cover: its
    /// events are unknown, which is not the same as an empty day.
    pub delivered: bool,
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
enum Origin {
    App(PathBuf),
    File(PathBuf),
}

#[derive(Clone, PartialEq, Eq, Hash)]
struct Range {
    origin: Origin,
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
        // disconnects. Only one calendar helper runs at a time. A delivered
        // file is read again once this short cache has expired.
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
    // The file wins over the app when both are set; the settings report
    // the ignored one (`Sources::from_settings`).
    let origin = match (&sources.calendar_file, &sources.calendar_app) {
        (Some(file), _) => Origin::File(file.clone()),
        (None, Some(app)) => Origin::App(app.clone()),
        (None, None) => bail!("calendar reader is not configured"),
    };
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
        origin,
        start,
        length,
        zone,
    };
    let load = {
        let origin = range.origin.clone();
        async move {
            match origin {
                Origin::App(app) => read_feed(app, start, length, zone).await,
                Origin::File(path) => tokio::task::spawn_blocking(move || {
                    read_file(&path, start, length, zone, Utc::now())
                })
                .await
                .context("joining calendar file read")?,
            }
        }
    };
    reader().read(range, load).await
}

fn reader() -> &'static CalendarReader {
    static READER: OnceLock<CalendarReader> = OnceLock::new();
    READER.get_or_init(CalendarReader::default)
}

async fn read_feed(app: PathBuf, start: NaiveDate, length: u64, zone: Tz) -> Result<Calendar> {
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
    let feed: Feed = serde_json::from_slice(&bytes).context("invalid calendar feed")?;
    Ok(live(feed, start, length, zone))
}

fn live(feed: Feed, start: NaiveDate, length: u64, zone: Tz) -> Calendar {
    let (events, days) = grid(feed.events, start, length, zone, Covered::All);
    Calendar {
        calendars: feed.calendars,
        events,
        days,
        source: CalendarSource::Live,
        state: None,
        as_of: None,
        written_in_future: false,
        range_start: None,
        range_end: None,
        problem: None,
    }
}

/// Which days of the grid the source covers.
#[derive(Clone, Copy)]
enum Covered {
    /// The live reader is asked for exactly the grid.
    All,
    /// The days wholly inside `[start, end)` of a delivered file.
    Within(DateTime<Utc>, DateTime<Utc>),
    Nothing,
}

/// The grid of `length` days from `start` in `zone`: each covered day lists
/// the events that touch it, by index into the returned events (sorted by
/// start). An uncovered day lists none and is marked not delivered. Events
/// of a delivered file that touch no covered day are dropped. The caller
/// has checked that the grid's end is in range.
fn grid(
    mut events: Vec<CalendarEvent>,
    start: NaiveDate,
    length: u64,
    zone: Tz,
    covered: Covered,
) -> (Vec<CalendarEvent>, Vec<CalendarDay>) {
    let days: Vec<_> = (0..length)
        .map(|offset| {
            let day = start + Days::new(offset);
            let bounds = day_start(day, zone).zip(day_start(day + Days::new(1), zone));
            let delivered = match covered {
                Covered::All => true,
                Covered::Within(from, until) => {
                    bounds.is_some_and(|(begin, end)| begin >= from && end <= until)
                }
                Covered::Nothing => false,
            };
            (day, bounds.filter(|_| delivered), delivered)
        })
        .collect();
    let touches = |event: &CalendarEvent, (from, until): (DateTime<Utc>, DateTime<Utc>)| {
        event.start < until && event.end > from
    };
    if !matches!(covered, Covered::All) {
        events.retain(|event| {
            days.iter()
                .any(|(_, bounds, _)| bounds.is_some_and(|bounds| touches(event, bounds)))
        });
    }
    events.sort_by_key(|event| event.start);
    let days = days
        .into_iter()
        .map(|(day, bounds, delivered)| CalendarDay {
            date: day.to_string(),
            events: bounds
                .map(|bounds| {
                    events
                        .iter()
                        .enumerate()
                        .filter_map(|(i, event)| touches(event, bounds).then_some(i))
                        .collect()
                })
                .unwrap_or_default(),
            delivered,
        })
        .collect();
    (events, days)
}

/// The largest delivered `calendar.json` read (ADR-054); a larger file is
/// treated as missing.
const MAX_FILE_BYTES: u64 = 16 * 1024 * 1024;
const MAX_STATUS_BYTES: u64 = 64 * 1024;

/// The full view's `calendar.json` (ADR-054). Unknown fields are ignored;
/// `version` and `view` are checked before this is parsed.
#[derive(Deserialize)]
struct Delivered {
    #[serde(rename = "writtenAt")]
    written_at: DateTime<Utc>,
    #[serde(rename = "rangeStart")]
    range_start: DateTime<Utc>,
    #[serde(rename = "rangeEnd")]
    range_end: DateTime<Utc>,
    /// Required by the contract and must name a known zone; the grid uses
    /// the dashboard's zone.
    #[serde(rename = "timeZone")]
    time_zone: String,
    #[serde(rename = "lateAfterMinutes")]
    late_after_minutes: u32,
    #[serde(rename = "oldAfterMinutes")]
    old_after_minutes: u32,
    calendars: Vec<String>,
    events: Vec<CalendarEvent>,
}

/// The `status.json` beside it: the writer's last try.
#[derive(Deserialize)]
struct Status {
    version: u32,
    #[serde(rename = "triedAt")]
    tried_at: DateTime<Utc>,
    ok: bool,
    #[serde(default)]
    reason: Option<String>,
}

/// One named file, or nothing: missing, unreadable, a symlink, not a
/// regular file or larger than `limit`. Never lists the folder.
fn read_capped(path: &Path, limit: u64) -> Option<Vec<u8>> {
    use std::{io::Read, os::unix::fs::OpenOptionsExt};
    // Non-blocking, so a pipe in the file's place cannot hold the open;
    // no-follow, so a symlink in the file's place is treated as missing.
    let file = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK | libc::O_NOFOLLOW)
        .open(path)
        .ok()?;
    let metadata = file.metadata().ok()?;
    if !metadata.is_file() || metadata.len() > limit {
        return None;
    }
    let mut bytes = Vec::new();
    file.take(limit + 1).read_to_end(&mut bytes).ok()?;
    (bytes.len() as u64 <= limit).then_some(bytes)
}

/// Whether `path` names a delivered calendar file: its name must be
/// `calendar.json` (ADR-054).
pub(super) fn is_calendar_file(path: &Path) -> bool {
    path.file_name() == Some(std::ffi::OsStr::new("calendar.json"))
}

fn parse_delivered(bytes: &[u8]) -> Option<Delivered> {
    let value: serde_json::Value = serde_json::from_slice(bytes).ok()?;
    if value.get("version") != Some(&serde_json::json!(1))
        || value.get("view").and_then(|view| view.as_str()) != Some("full")
    {
        return None;
    }
    // Serde would also take a JSON array for an event or a person; the
    // contract (and the agents' script) takes only objects.
    let objects = |items: &serde_json::Value| {
        items
            .as_array()
            .is_some_and(|items| items.iter().all(serde_json::Value::is_object))
    };
    let events = value.get("events")?;
    if !objects(events)
        || !events
            .as_array()?
            .iter()
            .all(|event| event.get("attendees").is_none_or(objects))
    {
        return None;
    }
    let file: Delivered = serde_json::from_value(value).ok()?;
    // An unknown zone name makes the file unusable, as for the agents.
    file.time_zone.parse::<Tz>().is_ok().then_some(file)
}

/// The state of a file written at `written_at`, and whether that time is
/// in the future (then the state is `late`).
fn state_at(
    written_at: DateTime<Utc>,
    now: DateTime<Utc>,
    late_after: u32,
    old_after: u32,
) -> (CalendarState, bool) {
    if written_at > now {
        return (CalendarState::Late, true);
    }
    let age = now - written_at;
    let state = if age <= TimeDelta::minutes(late_after.into()) {
        CalendarState::Fresh
    } else if age <= TimeDelta::minutes(old_after.into()) {
        CalendarState::Late
    } else {
        CalendarState::Old
    };
    (state, false)
}

/// The calendar from a delivered full view file at `path` and the
/// `status.json` in its folder (ADR-054). Opens only those two files. A
/// missing or unusable calendar file is state `none`, not an error.
fn read_file(
    path: &Path,
    start: NaiveDate,
    length: u64,
    zone: Tz,
    now: DateTime<Utc>,
) -> Result<Calendar> {
    start
        .checked_add_days(Days::new(length))
        .context("calendar end is out of range")?;
    // A setting that names another file reads nothing: state `none` (the
    // settings report it).
    let named = is_calendar_file(path);
    let delivered = named
        .then(|| read_capped(path, MAX_FILE_BYTES))
        .flatten()
        .and_then(|bytes| parse_delivered(&bytes));
    let status = named
        .then(|| read_capped(&path.with_file_name("status.json"), MAX_STATUS_BYTES))
        .flatten()
        .and_then(|bytes| serde_json::from_slice::<Status>(&bytes).ok())
        .filter(|status| status.version == 1);
    let written_at = delivered.as_ref().map(|file| file.written_at);
    // Without a usable calendar file every failed try is reported.
    let problem = status
        .filter(|status| !status.ok && written_at.is_none_or(|at| status.tried_at > at))
        .map(|status| CalendarProblem {
            tried_at: status.tried_at,
            reason: status
                .reason
                .filter(|reason| !reason.trim().is_empty())
                .unwrap_or_else(|| "no reason given".into()),
        });
    let Some(file) = delivered else {
        let (events, days) = grid(vec![], start, length, zone, Covered::Nothing);
        return Ok(Calendar {
            calendars: vec![],
            events,
            days,
            source: CalendarSource::File,
            state: Some(CalendarState::None),
            as_of: None,
            written_in_future: false,
            range_start: None,
            range_end: None,
            problem,
        });
    };
    let (state, written_in_future) = state_at(
        file.written_at,
        now,
        file.late_after_minutes,
        file.old_after_minutes,
    );
    let (events, days) = grid(
        file.events,
        start,
        length,
        zone,
        Covered::Within(file.range_start, file.range_end),
    );
    Ok(Calendar {
        calendars: file.calendars,
        events,
        days,
        source: CalendarSource::File,
        state: Some(state),
        as_of: Some(file.written_at),
        written_in_future,
        range_start: Some(file.range_start),
        range_end: Some(file.range_end),
        problem,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn empty_calendar() -> Calendar {
        live(
            Feed {
                calendars: vec![],
                events: vec![],
            },
            NaiveDate::from_ymd_opt(2030, 1, 1).unwrap(),
            0,
            chrono_tz::UTC,
        )
    }

    #[tokio::test]
    async fn overlapping_calendar_refreshes_share_a_single_result() {
        let reader = CalendarReader::default();
        let range = Range {
            origin: Origin::App("reader.app".into()),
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

    #[tokio::test]
    async fn the_file_and_the_app_source_do_not_share_a_cached_result() {
        let reader = CalendarReader::default();
        let range = |origin| Range {
            origin,
            start: NaiveDate::from_ymd_opt(2030, 1, 1).unwrap(),
            length: 7,
            zone: chrono_tz::UTC,
        };
        let path = PathBuf::from("/example/full/calendar.json");
        let app = range(Origin::App(path.clone()));
        let file = range(Origin::File(path));
        assert!(app != file);
        let launches = Arc::new(AtomicUsize::new(0));
        let load = |source: CalendarSource| {
            let launches = launches.clone();
            async move {
                launches.fetch_add(1, Ordering::SeqCst);
                Ok(Calendar {
                    source,
                    ..empty_calendar()
                })
            }
        };
        let live = reader.read(app.clone(), load(CalendarSource::Live)).await.unwrap();
        let delivered = reader.read(file.clone(), load(CalendarSource::File)).await.unwrap();
        assert_eq!(launches.load(Ordering::SeqCst), 2);
        assert_eq!((live.source, delivered.source), (CalendarSource::Live, CalendarSource::File));
        // Within the cache time each key keeps its own result.
        let again = reader.read(file, load(CalendarSource::Live)).await.unwrap();
        assert_eq!(again.source, CalendarSource::File);
        assert_eq!(launches.load(Ordering::SeqCst), 2);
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
        assert!(new.events[0].reply.is_none());
    }

    // Delivered file (ADR-054). All data below is invented.

    fn now() -> DateTime<Utc> {
        "2026-12-09T21:15:02Z".parse().unwrap()
    }

    fn day(text: &str) -> NaiveDate {
        text.parse().unwrap()
    }

    fn at(minutes_ago: i64) -> String {
        (now() - TimeDelta::minutes(minutes_ago)).to_rfc3339_opts(chrono::SecondsFormat::Secs, true)
    }

    fn event(title: &str, start: &str, end: &str) -> serde_json::Value {
        serde_json::json!({
            "title": title, "calendar": "Work", "start": start, "end": end, "allDay": false,
            "location": "Room 3", "link": null, "reply": "accepted",
            "attendees": [{"name": "Ana Example", "email": "ana@example.com", "reply": "accepted"}]
        })
    }

    fn full(written_at: &str) -> serde_json::Value {
        serde_json::json!({
            "version": 1,
            "view": "full",
            "writtenAt": written_at,
            "rangeStart": "2026-11-25T03:00:00Z",
            "rangeEnd": "2027-01-24T03:00:00Z",
            "timeZone": "Etc/GMT+3",
            "lateAfterMinutes": 40,
            "oldAfterMinutes": 1440,
            "calendars": ["Work", "Home"],
            "events": [
                event("Budget review", "2026-12-15T13:00:00Z", "2026-12-15T13:45:00Z"),
                event("Planning", "2026-12-14T09:00:00Z", "2026-12-14T09:30:00Z"),
                event("Partial day", "2026-11-25T10:00:00Z", "2026-11-25T11:00:00Z"),
                event("Next week", "2026-12-22T09:00:00Z", "2026-12-22T09:30:00Z"),
            ]
        })
    }

    fn put(dir: &Path, name: &str, value: &serde_json::Value) {
        std::fs::write(dir.join(name), value.to_string()).unwrap();
    }

    fn status(tried_at: &str, ok: bool) -> serde_json::Value {
        serde_json::json!({
            "version": 1, "triedAt": tried_at, "ok": ok,
            "reason": (!ok).then_some("calendar access was refused"),
        })
    }

    fn week(dir: &Path) -> Calendar {
        read_file(
            &dir.join("calendar.json"),
            day("2026-12-14"),
            7,
            chrono_tz::UTC,
            now(),
        )
        .unwrap()
    }

    fn assert_none(calendar: &Calendar) {
        assert_eq!(calendar.source, CalendarSource::File);
        assert_eq!(calendar.state, Some(CalendarState::None));
        assert!(calendar.events.is_empty() && calendar.calendars.is_empty());
        assert_eq!(calendar.days.len(), 7);
        assert!(calendar.days.iter().all(|day| !day.delivered && day.events.is_empty()));
        assert!(calendar.as_of.is_none() && calendar.range_start.is_none());
    }

    #[test]
    fn a_delivered_file_is_fresh_late_or_old_by_its_age() {
        let dir = tempfile::tempdir().unwrap();
        for (minutes, state) in [
            (0, CalendarState::Fresh),
            (40, CalendarState::Fresh),
            (41, CalendarState::Late),
            (120, CalendarState::Late),
            (1440, CalendarState::Late),
            (2 * 1440, CalendarState::Old),
        ] {
            put(dir.path(), "calendar.json", &full(&at(minutes)));
            let calendar = week(dir.path());
            assert_eq!(calendar.state, Some(state), "{minutes} minutes");
            assert!(!calendar.written_in_future);
            assert_eq!(calendar.as_of.unwrap(), now() - TimeDelta::minutes(minutes));
        }
        let calendar = week(dir.path());
        assert_eq!(calendar.source, CalendarSource::File);
        assert_eq!(calendar.calendars, ["Work", "Home"]);
        // Sorted by start, and only the events of the asked week.
        let titles: Vec<_> = calendar.events.iter().map(|event| event.title.as_str()).collect();
        assert_eq!(titles, ["Planning", "Budget review"]);
        assert!(calendar.days.iter().all(|day| day.delivered));
        assert_eq!(calendar.days[0].events, [0]);
        assert_eq!(calendar.days[1].events, [1]);
        assert_eq!(calendar.events[1].attendees[0].name.as_deref(), Some("Ana Example"));
        assert!(calendar.problem.is_none());
    }

    #[test]
    fn an_unusable_calendar_file_is_state_none_and_not_an_error() {
        let dir = tempfile::tempdir().unwrap();
        // Missing.
        assert_none(&week(dir.path()));
        // Unparsable.
        std::fs::write(dir.path().join("calendar.json"), "{\"version\": 1, ").unwrap();
        assert_none(&week(dir.path()));
        // Unknown version.
        let mut file = full(&at(5));
        file["version"] = serde_json::json!(2);
        put(dir.path(), "calendar.json", &file);
        assert_none(&week(dir.path()));
        // The busy view given as the full file.
        let busy = serde_json::json!({
            "version": 1, "view": "busy", "writtenAt": at(5),
            "rangeStart": "2026-11-25T03:00:00Z", "rangeEnd": "2027-01-24T03:00:00Z",
            "timeZone": "Etc/GMT+3", "lateAfterMinutes": 40, "oldAfterMinutes": 1440,
            "events": [{"start": "2026-12-15T13:00:00Z", "end": "2026-12-15T13:45:00Z",
                        "allDay": false, "tentative": false}]
        });
        put(dir.path(), "calendar.json", &busy);
        assert_none(&week(dir.path()));
        // Larger than 16 MiB.
        let large = std::fs::File::create(dir.path().join("calendar.json")).unwrap();
        large.set_len(MAX_FILE_BYTES + 1).unwrap();
        assert_none(&week(dir.path()));
    }

    /// The cases that make the agents' script refuse a file make this
    /// reader refuse it too (ADR-054).
    #[test]
    fn an_unknown_zone_or_a_wrongly_typed_event_is_state_none() {
        let dir = tempfile::tempdir().unwrap();
        type Change = fn(&mut serde_json::Value);
        let file_cases: [(&str, Change); 4] = [
            ("an unknown zone", |file| file["timeZone"] = "Example/Nowhere".into()),
            ("a number zone", |file| file["timeZone"] = 3.into()),
            ("a number calendar name", |file| {
                file["calendars"] = serde_json::json!(["Work", 3])
            }),
            ("minutes beyond u32", |file| {
                file["lateAfterMinutes"] = serde_json::json!(1u64 << 32)
            }),
        ];
        let event_cases: [(&str, Change); 18] = [
            ("no title", |event| drop(event.as_object_mut().unwrap().remove("title"))),
            ("a number title", |event| event["title"] = 3.into()),
            ("no calendar", |event| drop(event.as_object_mut().unwrap().remove("calendar"))),
            ("a list calendar", |event| event["calendar"] = serde_json::json!(["Work"])),
            ("no allDay", |event| drop(event.as_object_mut().unwrap().remove("allDay"))),
            ("a text allDay", |event| event["allDay"] = "false".into()),
            ("a number location", |event| event["location"] = 3.into()),
            ("an object link", |event| {
                event["link"] = serde_json::json!({"href": "https://example.com"})
            }),
            ("an unknown reply", |event| event["reply"] = "maybe".into()),
            ("a boolean reply", |event| event["reply"] = true.into()),
            ("null attendees", |event| event["attendees"] = serde_json::Value::Null),
            ("an object attendees", |event| event["attendees"] = serde_json::json!({})),
            ("a text attendee", |event| event["attendees"] = serde_json::json!(["Ana Example"])),
            ("an array attendee", |event| {
                event["attendees"] = serde_json::json!([["Ana Example", null, null]])
            }),
            ("a number attendee name", |event| event["attendees"][0]["name"] = 3.into()),
            ("a list attendee email", |event| {
                event["attendees"][0]["email"] = serde_json::json!(["ana@example.com"])
            }),
            ("an unknown attendee reply", |event| {
                event["attendees"][0]["reply"] = "maybe".into()
            }),
            ("an array event", |event| {
                *event = serde_json::json!([
                    "Array", "Work", "2026-12-15T13:00:00Z", "2026-12-15T13:45:00Z", false,
                    null, [], null, null
                ])
            }),
        ];
        for (name, change) in file_cases {
            let mut file = full(&at(5));
            change(&mut file);
            put(dir.path(), "calendar.json", &file);
            assert_eq!(week(dir.path()).state, Some(CalendarState::None), "{name}");
        }
        for (name, change) in event_cases {
            let mut file = full(&at(5));
            change(&mut file["events"][0]);
            put(dir.path(), "calendar.json", &file);
            assert_eq!(week(dir.path()).state, Some(CalendarState::None), "{name}");
        }
        // Missing or null optional fields are accepted, as by the script.
        let mut file = full(&at(5));
        for field in ["location", "link", "reply", "attendees"] {
            file["events"][0].as_object_mut().unwrap().remove(field);
        }
        file["events"][1]["attendees"][0]["name"] = serde_json::Value::Null;
        file["events"][1]["attendees"][0]
            .as_object_mut()
            .unwrap()
            .remove("reply");
        put(dir.path(), "calendar.json", &file);
        assert_eq!(week(dir.path()).state, Some(CalendarState::Fresh));
    }

    #[test]
    fn a_file_with_another_name_is_not_read() {
        let dir = tempfile::tempdir().unwrap();
        put(dir.path(), "status.json", &status(&at(1), false));
        for name in ["calendar.json.tmp", "copy-calendar.json", "status.json", "Calendar.json"] {
            put(dir.path(), name, &full(&at(5)));
            let calendar =
                read_file(&dir.path().join(name), day("2026-12-14"), 7, chrono_tz::UTC, now())
                    .unwrap();
            assert_none(&calendar);
            assert!(calendar.problem.is_none(), "{name}: nothing is read");
        }
    }

    #[test]
    fn a_symlink_in_place_of_either_file_is_treated_as_missing() {
        let dir = tempfile::tempdir().unwrap();
        let elsewhere = tempfile::tempdir().unwrap();
        put(elsewhere.path(), "calendar.json", &full(&at(5)));
        put(elsewhere.path(), "status.json", &status(&at(1), false));
        std::os::unix::fs::symlink(
            elsewhere.path().join("calendar.json"),
            dir.path().join("calendar.json"),
        )
        .unwrap();
        std::os::unix::fs::symlink(
            elsewhere.path().join("status.json"),
            dir.path().join("status.json"),
        )
        .unwrap();
        let calendar = week(dir.path());
        assert_none(&calendar);
        assert!(calendar.problem.is_none(), "a symlinked status.json is not read");
        // A real calendar.json beside a symlinked status.json: no problem.
        std::fs::remove_file(dir.path().join("calendar.json")).unwrap();
        put(dir.path(), "calendar.json", &full(&at(120)));
        let calendar = week(dir.path());
        assert_eq!(calendar.state, Some(CalendarState::Late));
        assert!(calendar.problem.is_none());
    }

    #[test]
    fn a_fifo_in_place_of_the_file_is_refused_without_hanging() {
        let dir = tempfile::tempdir().unwrap();
        for name in ["calendar.json", "status.json"] {
            let path = std::ffi::CString::new(
                dir.path().join(name).as_os_str().as_encoded_bytes(),
            )
            .unwrap();
            assert_eq!(unsafe { libc::mkfifo(path.as_ptr(), 0o600) }, 0);
        }
        let path = dir.path().to_owned();
        let (done, answer) = std::sync::mpsc::channel();
        std::thread::spawn(move || done.send(week(&path)).unwrap());
        let calendar = answer
            .recv_timeout(Duration::from_secs(10))
            .expect("reading a FIFO must not block");
        assert_none(&calendar);
        assert!(calendar.problem.is_none());
    }

    #[test]
    fn a_written_at_in_the_future_is_reported_and_late() {
        let dir = tempfile::tempdir().unwrap();
        put(dir.path(), "calendar.json", &full(&at(-60)));
        let calendar = week(dir.path());
        assert_eq!(calendar.state, Some(CalendarState::Late));
        assert!(calendar.written_in_future);
    }

    #[test]
    fn a_failed_try_after_the_file_was_written_is_a_problem() {
        let dir = tempfile::tempdir().unwrap();
        put(dir.path(), "calendar.json", &full(&at(120)));
        // Missing status: nothing added, state unchanged.
        let calendar = week(dir.path());
        assert!(calendar.problem.is_none());
        assert_eq!(calendar.state, Some(CalendarState::Late));
        // Newer and failed.
        put(dir.path(), "status.json", &status(&at(10), false));
        let calendar = week(dir.path());
        assert_eq!(
            calendar.problem,
            Some(CalendarProblem {
                tried_at: now() - TimeDelta::minutes(10),
                reason: "calendar access was refused".into(),
            })
        );
        assert_eq!(calendar.state, Some(CalendarState::Late));
        // Older than the file, or a newer success: no problem.
        put(dir.path(), "status.json", &status(&at(180), false));
        assert!(week(dir.path()).problem.is_none());
        put(dir.path(), "status.json", &status(&at(10), true));
        assert!(week(dir.path()).problem.is_none());
        // A reason or ok of the wrong type: the status is unusable, as for
        // the agents' script.
        let mut wrong = status(&at(10), false);
        wrong["reason"] = 3.into();
        put(dir.path(), "status.json", &wrong);
        assert!(week(dir.path()).problem.is_none());
        let mut wrong = status(&at(10), false);
        wrong["ok"] = "false".into();
        put(dir.path(), "status.json", &wrong);
        assert!(week(dir.path()).problem.is_none());
        // Unreadable status: nothing added.
        std::fs::write(dir.path().join("status.json"), "not json").unwrap();
        let calendar = week(dir.path());
        assert!(calendar.problem.is_none());
        assert_eq!(calendar.state, Some(CalendarState::Late));
    }

    #[test]
    fn a_day_partly_outside_the_delivered_range_is_not_delivered() {
        let dir = tempfile::tempdir().unwrap();
        put(dir.path(), "calendar.json", &full(&at(5)));
        // The November grid starts on 2026-10-26; the range starts at 03:00
        // UTC on 2026-11-25, so that day is only partly covered.
        let month = read_file(
            &dir.path().join("calendar.json"),
            day("2026-10-26"),
            42,
            chrono_tz::UTC,
            now(),
        )
        .unwrap();
        let delivered: Vec<_> = month
            .days
            .iter()
            .filter(|day| day.delivered)
            .map(|day| day.date.as_str())
            .collect();
        assert_eq!(delivered.first(), Some(&"2026-11-26"));
        assert_eq!(delivered.last(), Some(&"2026-12-06"));
        let partial = month.days.iter().find(|day| day.date == "2026-11-25").unwrap();
        assert!(!partial.delivered && partial.events.is_empty());
        assert!(month.events.iter().all(|event| event.title != "Partial day"));
        let json = serde_json::to_value(&month).unwrap();
        assert_eq!(json["source"], "file");
        assert_eq!(json["rangeStart"], "2026-11-25T03:00:00Z");
        assert_eq!(json["rangeEnd"], "2027-01-24T03:00:00Z");
        assert_eq!(json["writtenInFuture"], false);
        assert_eq!(json["days"][30]["delivered"], false);
        assert_eq!(json["days"][31]["delivered"], true);
    }

    #[test]
    fn other_files_in_the_folder_do_not_change_the_answer() {
        let dir = tempfile::tempdir().unwrap();
        put(dir.path(), "calendar.json", &full(&at(5)));
        put(dir.path(), "status.json", &status(&at(1), false));
        let before = serde_json::to_value(week(dir.path())).unwrap();
        let mut other = full(&at(1));
        other["events"] = serde_json::json!([event("Copy", "2026-12-16T09:00:00Z", "2026-12-16T10:00:00Z")]);
        put(dir.path(), "calendar.sync-conflict-20261209-211500-ABCDEFG.json", &other);
        put(dir.path(), ".calendar.json.tmp-1234", &other);
        put(dir.path(), "status.sync-conflict-20261209-211500-ABCDEFG.json", &status(&at(0), true));
        assert_eq!(serde_json::to_value(week(dir.path())).unwrap(), before);
    }

    #[tokio::test]
    async fn the_file_setting_is_read_when_both_settings_are_set() {
        let dir = tempfile::tempdir().unwrap();
        let mut file = full(
            &Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true),
        );
        file["rangeStart"] = serde_json::json!("2000-01-01T00:00:00Z");
        file["rangeEnd"] = serde_json::json!("2100-01-01T00:00:00Z");
        put(dir.path(), "calendar.json", &file);
        let calendar = calendar(
            &Sources {
                calendar_app: Some("/nonexistent/Reader.app".into()),
                calendar_file: Some(dir.path().join("calendar.json")),
                ..Default::default()
            },
            day("2026-12-14"),
            CalendarPeriod::Week,
            chrono_tz::UTC,
        )
        .await
        .unwrap();
        assert_eq!(calendar.source, CalendarSource::File);
        assert_eq!(calendar.state, Some(CalendarState::Fresh));
        assert_eq!(calendar.events.len(), 2);
    }

    /// The file is read again once the short result cache has expired: a
    /// replaced file shows up on the next request after 2 seconds.
    #[tokio::test]
    async fn a_replaced_file_is_read_again_after_the_cache_time() {
        let dir = tempfile::tempdir().unwrap();
        let written = |title: &str| {
            let mut file = full(&Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true));
            file["rangeStart"] = serde_json::json!("2000-01-01T00:00:00Z");
            file["rangeEnd"] = serde_json::json!("2100-01-01T00:00:00Z");
            file["events"] =
                serde_json::json!([event(title, "2026-12-15T13:00:00Z", "2026-12-15T13:45:00Z")]);
            file
        };
        let sources = Sources {
            calendar_file: Some(dir.path().join("calendar.json")),
            ..Default::default()
        };
        let titles = || async {
            calendar(&sources, day("2026-12-14"), CalendarPeriod::Week, chrono_tz::UTC)
                .await
                .unwrap()
                .events
                .into_iter()
                .map(|event| event.title)
                .collect::<Vec<_>>()
        };
        put(dir.path(), "calendar.json", &written("Before"));
        assert_eq!(titles().await, ["Before"]);
        // Replaced as the writer does: a new file renamed over the old one.
        put(dir.path(), "calendar.json.tmp", &written("After"));
        std::fs::rename(
            dir.path().join("calendar.json.tmp"),
            dir.path().join("calendar.json"),
        )
        .unwrap();
        // Within the cache time the earlier answer is reused.
        assert_eq!(titles().await, ["Before"]);
        tokio::time::sleep(Duration::from_millis(2100)).await;
        assert_eq!(titles().await, ["After"]);
    }

    #[tokio::test]
    async fn only_the_app_set_reads_the_app_as_before() {
        // The live answer: every day delivered, no file fields.
        let feed: Feed = serde_json::from_value(serde_json::json!({
            "calendars": ["Work"],
            "events": [event("Budget review", "2026-12-15T13:00:00Z", "2026-12-15T13:45:00Z")]
        }))
        .unwrap();
        let answer = live(feed, day("2026-12-14"), 7, chrono_tz::UTC);
        assert_eq!(answer.source, CalendarSource::Live);
        assert!(answer.state.is_none() && answer.problem.is_none());
        assert!(answer.days.iter().all(|day| day.delivered));
        assert_eq!(answer.days[1].events, [0]);
        let json = serde_json::to_value(&answer).unwrap();
        assert_eq!(json["source"], "live");
        assert!(json["state"].is_null() && json["asOf"].is_null());
        // With only the app set, the app is what is run (here it is missing).
        let error = calendar(
            &Sources {
                calendar_app: Some("/nonexistent/Reader.app".into()),
                ..Default::default()
            },
            day("2026-12-14"),
            CalendarPeriod::Week,
            chrono_tz::UTC,
        )
        .await
        .err()
        .expect("a missing app must fail");
        assert!(format!("{error:#}").contains("calendar app"), "{error:#}");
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
