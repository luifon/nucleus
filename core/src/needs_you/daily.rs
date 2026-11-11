//! The daily "what needs you" WhatsApp message (ADR-046 §4).
//!
//! Once per configured day, from the configured local time on
//! (`[needs_you]` in nucleus.toml, `NUCLEUS_TZ`), the reminders tick builds
//! the list and, when it is not empty, queues it to the operator's DM. The
//! message carries only code-owned lines: the configured header, each
//! item's code-written line ([`super::Pending::text`]), and the bare
//! dashboard link from `NUCLEUS_PUBLIC_URL` (none when unset). Source text
//! never goes into it. A long list is split like the ADR-036 reports: at
//! most [`MAX_CHARS`] characters per message, at most [`MAX_MESSAGES`]
//! messages, the rest counted in the last one.
//!
//! The rows go through `outbound_queue` with the target `dm` (the target
//! policy delivers them only to the operator; the bot's secret filter reads
//! them). Each row's dedup key names the local date and its part, so a
//! repeated tick queues nothing twice. The day is recorded in chore state
//! once handled, sent or empty: a list that fills up later that day waits
//! for the next day's message (the dashboard shows it at once).

use super::{List, Source};
use crate::config::{NeedsYouConfig, NeedsYouTexts};
use anyhow::{bail, Context, Result};
use chrono::{DateTime, Datelike, NaiveDate, NaiveTime, TimeZone, Weekday};
use std::path::Path;

/// Longest message, in characters (the ADR-036 report limit).
pub const MAX_CHARS: usize = crate::work::pipeline::REPORT_MAX_CHARS;
/// Most messages one day's list sends; the rest is counted in the last.
pub const MAX_MESSAGES: usize = crate::work::pipeline::REPORT_MAX_MESSAGES;
/// `outbound_queue.source` of the message.
pub const SOURCE: &str = "needs-you";
/// The chore-state watermark: the last local date handled.
pub const WATERMARK_KEY: &str = "needs-you:daily";
/// The dashboard page of the view.
pub const DASHBOARD_ROUTE: &str = "/needs-you";

/// `HH:MM` → a time of day.
pub fn parse_time(s: &str) -> Result<NaiveTime> {
    NaiveTime::parse_from_str(s.trim(), "%H:%M").with_context(|| format!("[needs_you] time {s:?} is not HH:MM"))
}

/// `mon` … `sun` (any case, or the full English name) → weekdays.
pub fn parse_days(days: &[String]) -> Result<Vec<Weekday>> {
    days.iter()
        .map(|d| match d.trim().to_ascii_lowercase().get(..3) {
            Some("mon") => Ok(Weekday::Mon),
            Some("tue") => Ok(Weekday::Tue),
            Some("wed") => Ok(Weekday::Wed),
            Some("thu") => Ok(Weekday::Thu),
            Some("fri") => Ok(Weekday::Fri),
            Some("sat") => Ok(Weekday::Sat),
            Some("sun") => Ok(Weekday::Sun),
            _ => bail!("[needs_you] days: {d:?} is not a day (mon … sun)"),
        })
        .collect()
}

/// The local date whose message is due at `now`, if any: a configured day,
/// at or after the configured time, not handled yet (`last` is the last
/// handled date).
pub fn due_date<Tz: TimeZone>(cfg: &NeedsYouConfig, now: &DateTime<Tz>, last: Option<&str>) -> Result<Option<NaiveDate>> {
    let time = parse_time(&cfg.time)?;
    let days = parse_days(&cfg.days)?;
    let local = now.naive_local();
    let today = local.date();
    if !cfg.daily || !days.contains(&today.weekday()) || local.time() < time {
        return Ok(None);
    }
    if last.and_then(|l| NaiveDate::parse_from_str(l, "%Y-%m-%d").ok()).is_some_and(|l| l >= today) {
        return Ok(None);
    }
    Ok(Some(today))
}

/// The view's dashboard page; empty when `public_url` is unset.
pub fn dashboard_link(public_url: Option<&str>) -> String {
    match public_url.map(|u| u.trim().trim_end_matches('/')).filter(|u| !u.is_empty()) {
        Some(base) => format!("{base}{DASHBOARD_ROUTE}"),
        None => String::new(),
    }
}

fn more_line(n: usize) -> String {
    format!("… and {n} more, see the dashboard")
}

/// The day's messages for `list`: none when it is empty. Every line is
/// code-owned; the link stays bare on its own line (WhatsApp breaks a link
/// inside `*` markers).
pub fn messages(texts: &NeedsYouTexts, list: &List, public_url: Option<&str>) -> Vec<String> {
    if list.is_empty() {
        return Vec::new();
    }
    let mut lines: Vec<String> = list.lines.iter().map(|l| format!("• {}", l.text)).collect();
    lines.extend(list.unreadable.iter().map(|s| crate::work::fill_once(&texts.unreadable, &[("source", s)])));
    let link = dashboard_link(public_url);
    let count = list.lines.len().to_string();
    let header = crate::work::fill_once(&texts.header, &[("count", &count)]);
    // Room kept in every message for the closing lines of the last one.
    let reserve = more_line(lines.len()).chars().count() + 1 + if link.is_empty() { 0 } else { link.chars().count() + 1 };

    let mut out: Vec<String> = Vec::new();
    let mut i = 0;
    while i < lines.len() && out.len() < MAX_MESSAGES {
        let mut body = if out.is_empty() { header.clone() } else { texts.continued.clone() };
        let mut took = 0;
        while i < lines.len() {
            let len = body.chars().count() + 1 + lines[i].chars().count();
            if took > 0 && len + reserve > MAX_CHARS {
                break;
            }
            body.push('\n');
            body.push_str(&lines[i]);
            i += 1;
            took += 1;
        }
        out.push(body);
    }
    let last = out.last_mut().expect("a non-empty list gives a message");
    if i < lines.len() {
        last.push('\n');
        last.push_str(&more_line(lines.len() - i));
    }
    if !link.is_empty() {
        last.push('\n');
        last.push_str(&link);
    }
    out
}

/// What one tick did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    /// Not a configured day, before the time, or the day was handled.
    NotDue,
    /// Due, and nothing waits: no message.
    Empty,
    /// The outbound rows queued (or already queued) for the day.
    Queued(Vec<i64>),
}

/// One tick: when the day's message is due, build the list from `sources`
/// and queue it to the operator's DM, then record the day.
pub async fn tick<Tz: TimeZone>(
    workspace_root: &Path,
    cfg: &NeedsYouConfig,
    public_url: Option<&str>,
    sources: &[Box<dyn Source>],
    now: &DateTime<Tz>,
) -> Result<Outcome> {
    if !cfg.daily {
        return Ok(Outcome::NotDue);
    }
    let last = crate::chore_state::watermark(workspace_root, WATERMARK_KEY).await?;
    let Some(day) = due_date(cfg, now, last.as_deref())? else {
        return Ok(Outcome::NotDue);
    };
    // The message never carries source text; the default rules redact none.
    let list = super::collect(sources, &crate::secret_filter::CredentialRules::default()).await;
    let bodies = messages(&cfg.texts, &list, public_url);
    let mut rows = Vec::new();
    if !bodies.is_empty() {
        let wa = crate::whatsapp_queue::open(workspace_root).await?;
        for (i, body) in bodies.iter().enumerate() {
            let key = format!("{SOURCE}:daily:{day}:{i}");
            rows.push(
                crate::whatsapp_queue::enqueue_text_once(&wa, crate::whatsapp_queue::INBOX_CHAT_OPERATOR_DM, body, SOURCE, &key)
                    .await?,
            );
        }
    }
    crate::chore_state::set_watermark(workspace_root, WATERMARK_KEY, &day.format("%Y-%m-%d").to_string()).await?;
    Ok(if rows.is_empty() { Outcome::Empty } else { Outcome::Queued(rows) })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::needs_you::{Entry, NotBuilt, Pending, WorkStop};
    use chrono_tz::Tz;

    const URL: &str = "https://dash.example.test/";

    fn tz() -> Tz {
        "America/Sao_Paulo".parse().unwrap()
    }

    fn at(date: &str, time: &str) -> DateTime<Tz> {
        let naive = chrono::NaiveDateTime::parse_from_str(&format!("{date} {time}"), "%Y-%m-%d %H:%M").unwrap();
        tz().from_local_datetime(&naive).unwrap()
    }

    struct Fixed(Vec<Entry>);

    #[async_trait::async_trait]
    impl Source for Fixed {
        fn name(&self) -> &'static str {
            "fixed"
        }
        async fn pending(&self) -> Result<Vec<Entry>> {
            Ok(self.0.clone())
        }
    }

    fn list(n: i64) -> List {
        List {
            lines: (1..=n).map(|i| Pending::WorkStopped { item: i, stop: WorkStop::Failed }.line()).collect(),
            unreadable: vec![],
        }
    }

    #[test]
    fn due_on_every_day_of_the_week_by_default_from_nine() {
        let cfg = NeedsYouConfig::default();
        // 2026-11-09 is a Monday; the week runs to Sunday the 15th.
        for d in 9..=15 {
            let date = format!("2026-11-{d:02}");
            assert_eq!(due_date(&cfg, &at(&date, "08:59"), None).unwrap(), None, "{date} before nine");
            let due = due_date(&cfg, &at(&date, "09:00"), None).unwrap();
            assert_eq!(due.map(|d| d.to_string()), Some(date.clone()), "{date} at nine, weekends included");
            assert_eq!(due_date(&cfg, &at(&date, "17:30"), None).unwrap().map(|d| d.to_string()), Some(date.clone()));
            assert_eq!(due_date(&cfg, &at(&date, "10:00"), Some(&date)).unwrap(), None, "handled already");
        }
    }

    #[test]
    fn the_days_and_time_settings_change_when_it_is_due() {
        let cfg = NeedsYouConfig { time: "18:30".into(), days: vec!["Mon".into(), "friday".into()], ..Default::default() };
        assert_eq!(due_date(&cfg, &at("2026-11-09", "09:00"), None).unwrap(), None, "before the new time");
        assert!(due_date(&cfg, &at("2026-11-09", "18:30"), None).unwrap().is_some());
        assert_eq!(due_date(&cfg, &at("2026-11-10", "19:00"), None).unwrap(), None, "Tuesday is not a day");
        assert!(due_date(&cfg, &at("2026-11-13", "19:00"), Some("2026-11-09")).unwrap().is_some());
        assert_eq!(due_date(&cfg, &at("2026-11-14", "19:00"), None).unwrap(), None, "Saturday excluded");
        let off = NeedsYouConfig { daily: false, ..Default::default() };
        assert_eq!(due_date(&off, &at("2026-11-09", "10:00"), None).unwrap(), None);
        let bad = NeedsYouConfig { days: vec!["someday".into()], ..Default::default() };
        assert!(due_date(&bad, &at("2026-11-09", "10:00"), None).is_err());
        let bad = NeedsYouConfig { time: "9am".into(), ..Default::default() };
        assert!(due_date(&bad, &at("2026-11-09", "10:00"), None).is_err());
    }

    #[test]
    fn a_short_list_is_one_message_with_a_bare_link() {
        let t = NeedsYouTexts::default();
        assert!(messages(&t, &List::default(), Some(URL)).is_empty());
        let m = messages(&t, &list(2), Some(URL));
        assert_eq!(
            m,
            vec![
                "📋 What needs you (2):\n• work #1 · failed → retry or cancel #1\n• work #2 · failed → retry or cancel #2\nhttps://dash.example.test/needs-you"
                    .to_string()
            ]
        );
        assert!(!m[0].contains('*'));
        let no_link = messages(&t, &list(1), None);
        assert!(!no_link[0].contains("http"), "{}", no_link[0]);
        assert!(no_link[0].ends_with("retry or cancel #1"));
        let empty_url = messages(&t, &list(1), Some("  "));
        assert_eq!(empty_url, no_link);
    }

    #[test]
    fn an_unreadable_source_is_reported_with_a_code_owned_line() {
        let t = NeedsYouTexts::default();
        let l = List { lines: vec![], unreadable: vec!["reminders".into()] };
        let m = messages(&t, &l, None);
        assert_eq!(m, vec!["📋 What needs you (0):\n⚠️ Could not read reminders; check the dashboard.".to_string()]);
    }

    #[test]
    fn a_long_list_is_split_within_the_limit_and_the_rest_counted() {
        let t = NeedsYouTexts::default();
        let m = messages(&t, &list(60), Some(URL));
        assert!(m.len() > 1);
        assert!(m.iter().all(|b| b.chars().count() <= MAX_CHARS), "{:?}", m.iter().map(|b| b.chars().count()).collect::<Vec<_>>());
        assert!(m[1].starts_with("📋 What needs you (continued):"));
        let listed: usize = m.iter().map(|b| b.matches("\n• ").count()).sum();
        assert_eq!(listed, 60, "everything fits in five messages");
        assert!(m.last().unwrap().ends_with("https://dash.example.test/needs-you"));
        assert_eq!(m.iter().filter(|b| b.contains("needs-you")).count(), 1, "the link closes the last message only");

        let m = messages(&t, &list(400), Some(URL));
        assert_eq!(m.len(), MAX_MESSAGES);
        assert!(m.iter().all(|b| b.chars().count() <= MAX_CHARS));
        let listed: usize = m.iter().map(|b| b.matches("\n• ").count()).sum();
        let last = m.last().unwrap();
        assert!(last.contains(&format!("… and {} more, see the dashboard", 400 - listed)), "{last}");
        assert!(last.ends_with("/needs-you"));
    }

    #[tokio::test]
    async fn the_tick_queues_once_a_day_to_the_dm_and_nothing_for_an_empty_list() {
        let tmp = tempfile::tempdir().unwrap();
        let ws = tmp.path();
        let cfg = NeedsYouConfig::default();
        let some: Vec<Box<dyn Source>> =
            vec![Box::new(Fixed(vec![Entry::new(Pending::WorkPlan { item: 3, version: 1 }).with_source_text("MODEL TEXT")]))];

        // Before nine: nothing, and the day stays open.
        assert_eq!(tick(ws, &cfg, Some(URL), &some, &at("2026-11-14", "08:00")).await.unwrap(), Outcome::NotDue);
        // Saturday at nine: one message.
        let Outcome::Queued(rows) = tick(ws, &cfg, Some(URL), &some, &at("2026-11-14", "09:00")).await.unwrap() else {
            panic!("expected a message")
        };
        assert_eq!(rows.len(), 1);
        // A later tick the same day: nothing more.
        assert_eq!(tick(ws, &cfg, Some(URL), &some, &at("2026-11-14", "09:01")).await.unwrap(), Outcome::NotDue);

        let wa = crate::whatsapp_queue::open(ws).await.unwrap();
        let got: Vec<(String, String, String)> =
            sqlx::query_as("SELECT target, source, body FROM outbound_queue").fetch_all(&wa).await.unwrap();
        assert_eq!(got.len(), 1);
        let (target, source, body) = &got[0];
        assert_eq!((target.as_str(), source.as_str()), ("dm", SOURCE), "operator-only target");
        assert!(body.contains("work #3 · plan v1 ready"));
        assert!(!body.contains("MODEL TEXT"), "source text never reaches WhatsApp");

        // Sunday with nothing pending: no message, the day is handled.
        let none: Vec<Box<dyn Source>> = vec![Box::new(NotBuilt { name: "later" })];
        assert_eq!(tick(ws, &cfg, Some(URL), &none, &at("2026-11-15", "09:30")).await.unwrap(), Outcome::Empty);
        assert_eq!(tick(ws, &cfg, Some(URL), &some, &at("2026-11-15", "12:00")).await.unwrap(), Outcome::NotDue);
        let n: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM outbound_queue").fetch_one(&wa).await.unwrap();
        assert_eq!(n, 1);

        // A day outside the settings queues nothing.
        let weekdays = NeedsYouConfig { days: vec!["mon".into()], ..Default::default() };
        assert_eq!(tick(ws, &weekdays, Some(URL), &some, &at("2026-11-17", "10:00")).await.unwrap(), Outcome::NotDue);
        // The next configured day sends again.
        assert!(matches!(tick(ws, &weekdays, Some(URL), &some, &at("2026-11-23", "10:00")).await.unwrap(), Outcome::Queued(_)));
    }
}
