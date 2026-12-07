//! The daily "Blocked" WhatsApp message (ADR-046 §4).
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
//! them). All parts of a day are queued in one transaction under keys that
//! name the local date, so a repeated tick queues nothing twice and never
//! mixes two versions of the list. The day is recorded in chore state once
//! handled, sent or empty: a list that fills up later that day waits for the
//! next day's message (the dashboard shows it at once). A source that
//! cannot be read keeps the day open for an hour of retries first.

use super::{List, Source};
use crate::config::{NeedsYouConfig, NeedsYouTexts};
use anyhow::{Context, Result};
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

/// `mon` … `sun` or the full English name, in any case → weekdays.
pub fn parse_days(days: &[String]) -> Result<Vec<Weekday>> {
    const NAMES: [(&str, &str, Weekday); 7] = [
        ("mon", "monday", Weekday::Mon),
        ("tue", "tuesday", Weekday::Tue),
        ("wed", "wednesday", Weekday::Wed),
        ("thu", "thursday", Weekday::Thu),
        ("fri", "friday", Weekday::Fri),
        ("sat", "saturday", Weekday::Sat),
        ("sun", "sunday", Weekday::Sun),
    ];
    days.iter()
        .map(|d| {
            let d = d.trim().to_ascii_lowercase();
            NAMES
                .iter()
                .find(|(short, long, _)| d == *short || d == *long)
                .map(|(_, _, w)| *w)
                .with_context(|| format!("[needs_you] days: {d:?} is not a day (mon … sun)"))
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

/// Longest item line; a longer one is cut with `…`.
pub const LINE_MAX: usize = MAX_CHARS / 4;
/// Longest dashboard link; a longer `NUCLEUS_PUBLIC_URL` gives no link.
pub const LINK_MAX: usize = 500;

fn clip(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        return s.to_string();
    }
    let mut out: String = s.chars().take(max.saturating_sub(1)).collect();
    out.push('…');
    out
}

/// The day's messages for `list`: none when it is empty. Every line is
/// code-owned; the link stays bare on its own line (WhatsApp breaks a link
/// inside `*` markers). Every message is at most [`MAX_CHARS`] characters,
/// whatever the configured texts: the header lines are cut at
/// [`crate::config::NEEDS_YOU_TEXT_MAX`], each line at [`LINE_MAX`], and a
/// link over [`LINK_MAX`] is left out, so a first line always fits next to
/// the closing lines.
pub fn messages(texts: &NeedsYouTexts, list: &List, public_url: Option<&str>) -> Vec<String> {
    use crate::config::NEEDS_YOU_TEXT_MAX;
    if list.lines.is_empty() {
        return Vec::new();
    }
    let lines: Vec<String> = list.lines.iter().map(|l| clip(&format!("• {}", l.text), LINE_MAX)).collect();
    let link = dashboard_link(public_url);
    let link = if link.chars().count() > LINK_MAX { String::new() } else { link };
    let count = list.lines.len().to_string();
    let header = clip(&crate::work::fill_once(&texts.header, &[("count", &count)]), NEEDS_YOU_TEXT_MAX);
    let continued = clip(&texts.continued, NEEDS_YOU_TEXT_MAX);
    // Room kept in every message for the closing lines of the last one.
    let reserve = more_line(lines.len()).chars().count() + 1 + if link.is_empty() { 0 } else { link.chars().count() + 1 };

    let mut out: Vec<String> = Vec::new();
    let mut i = 0;
    while i < lines.len() && out.len() < MAX_MESSAGES {
        let mut body = if out.is_empty() { header.clone() } else { continued.clone() };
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
    /// Due, but a source could not be read: the day stays open and a later
    /// tick reads the list again, for [`UNREADABLE_RETRY_MINUTES`] at most.
    Retrying(Vec<String>),
    /// Due, and no blocked item was found: no message.
    Empty,
    /// The outbound rows queued (or already queued) for the day.
    Queued(Vec<i64>),
}

/// How long, from the first tick of the day that could not read a source,
/// later ticks read the list again before sending any items found.
pub const UNREADABLE_RETRY_MINUTES: i64 = 60;
/// Chore state: `<date>|<unix seconds>` of the day's first unreadable read.
pub const UNREADABLE_SINCE_KEY: &str = "needs-you:daily:unreadable-since";

/// One tick: when the day's message is due, build the list from `sources`
/// and queue it to the operator's DM, then record the day. A source that
/// cannot be read keeps the day open for [`UNREADABLE_RETRY_MINUTES`]; after
/// that the message goes out if there are items. All parts of the day's
/// message are queued in one transaction, keyed by the date, so a retry
/// never mixes two versions of the list.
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
    let day_s = day.format("%Y-%m-%d").to_string();
    // The message never carries source text; the default rules redact none.
    let mut list = super::collect(sources, &crate::secret_filter::CredentialRules::default()).await;
    // S13: swarm problems have their own once-per-problem notices. Their
    // dashboard entries must not become a second, daily notification path.
    // Review M3: the return-tool line has no notice, so the daily message
    // carries it.
    list.lines.retain(|line| !matches!(line.kind, super::Kind::Swarm | super::Kind::SwarmReturn) || line.route == super::RETURN_TOOL_ROUTE);
    list.unreadable.retain(|name| name != "swarm" && name != "node returns");
    if !list.unreadable.is_empty() {
        let since = crate::chore_state::watermark(workspace_root, UNREADABLE_SINCE_KEY).await?;
        let first = since
            .as_deref()
            .and_then(|v| v.split_once('|'))
            .filter(|(d, _)| *d == day_s)
            .and_then(|(_, t)| t.parse::<i64>().ok());
        let first = match first {
            Some(t) => t,
            None => {
                let t = now.timestamp();
                crate::chore_state::set_watermark(workspace_root, UNREADABLE_SINCE_KEY, &format!("{day_s}|{t}")).await?;
                t
            }
        };
        if now.timestamp() - first < UNREADABLE_RETRY_MINUTES * 60 {
            return Ok(Outcome::Retrying(list.unreadable));
        }
    }
    let bodies = messages(&cfg.texts, &list, public_url);
    let rows = if bodies.is_empty() {
        Vec::new()
    } else {
        let wa = crate::whatsapp_queue::open(workspace_root).await?;
        crate::whatsapp_queue::enqueue_texts_once(
            &wa,
            crate::whatsapp_queue::INBOX_CHAT_OPERATOR_DM,
            &bodies,
            SOURCE,
            &format!("{SOURCE}:daily:{day_s}"),
        )
        .await?
    };
    crate::chore_state::set_watermark(workspace_root, WATERMARK_KEY, &day_s).await?;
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

    struct Broken;

    #[async_trait::async_trait]
    impl Source for Broken {
        fn name(&self) -> &'static str {
            "work items"
        }
        async fn pending(&self) -> Result<Vec<Entry>> {
            anyhow::bail!("database is locked")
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
                "📋 Blocked (2):\n• work #1 · failed → retry or cancel #1\n• work #2 · failed → retry or cancel #2\nhttps://dash.example.test/needs-you"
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
    fn an_unreadable_source_never_adds_a_message_line() {
        let t = NeedsYouTexts::default();
        let l = List { lines: vec![], unreadable: vec!["reminders".into()] };
        let m = messages(&t, &l, None);
        assert!(m.is_empty());
        let mut l = list(1);
        l.unreadable.push("reminders".into());
        assert_eq!(messages(&t, &l, None), messages(&t, &list(1), None));
    }

    #[test]
    fn a_long_list_is_split_within_the_limit_and_the_rest_counted() {
        let t = NeedsYouTexts::default();
        let m = messages(&t, &list(60), Some(URL));
        assert!(m.len() > 1);
        assert!(m.iter().all(|b| b.chars().count() <= MAX_CHARS), "{:?}", m.iter().map(|b| b.chars().count()).collect::<Vec<_>>());
        assert!(m[1].starts_with("📋 Blocked (continued):"));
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
    async fn swarm_dashboard_items_never_repeat_in_the_daily_digest() {
        let tmp = tempfile::tempdir().unwrap();
        let cfg = NeedsYouConfig::default();
        let swarm = || {
            vec![
                Entry::new(Pending::Swarm { state: "SWARM NOTICE".into() }),
                Entry::new(Pending::SwarmReturn { id: 9, records: 2, kept: 1, problems: Vec::new() }),
            ]
        };
        let only: Vec<Box<dyn Source>> = vec![Box::new(Fixed(swarm()))];
        for day in ["2026-11-14", "2026-11-15"] {
            assert_eq!(tick(tmp.path(), &cfg, Some(URL), &only, &at(day, "09:00")).await.unwrap(), Outcome::Empty);
        }
        let mut entries = swarm();
        entries.push(Entry::new(Pending::WorkPlan { item: 3, version: 1 }));
        let mixed: Vec<Box<dyn Source>> = vec![Box::new(Fixed(entries))];
        let Outcome::Queued(rows) = tick(tmp.path(), &cfg, Some(URL), &mixed, &at("2026-11-16", "09:00")).await.unwrap() else { panic!("ordinary daily item remains") };
        let db = crate::whatsapp_queue::open(tmp.path()).await.unwrap();
        let body: String = sqlx::query_scalar("SELECT body FROM outbound_queue WHERE id=?").bind(rows[0]).fetch_one(&db).await.unwrap();
        assert!(body.contains("work #3"));
        assert!(!body.contains("SWARM NOTICE") && !body.contains("node return"));
        db.close().await;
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

    /// Review L2: an unreadable source keeps the day open for an hour of
    /// retries instead of spending the day's only message on a warning.
    #[tokio::test]
    async fn an_unreadable_source_is_retried_before_the_day_is_spent() {
        let tmp = tempfile::tempdir().unwrap();
        let ws = tmp.path();
        let cfg = NeedsYouConfig::default();
        let plan = || Box::new(Fixed(vec![Entry::new(Pending::WorkPlan { item: 4, version: 2 })])) as Box<dyn Source>;
        let failing: Vec<Box<dyn Source>> = vec![Box::new(Broken), plan()];
        let healthy: Vec<Box<dyn Source>> = vec![plan()];

        // 09:00: work.db is locked. Nothing is queued and the day stays open.
        let o = tick(ws, &cfg, None, &failing, &at("2026-11-12", "09:00")).await.unwrap();
        assert_eq!(o, Outcome::Retrying(vec!["work items".into()]));
        assert_eq!(tick(ws, &cfg, None, &failing, &at("2026-11-12", "09:59")).await.unwrap(), Outcome::Retrying(vec!["work items".into()]));
        let wa = crate::whatsapp_queue::open(ws).await.unwrap();
        let n: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM outbound_queue").fetch_one(&wa).await.unwrap();
        assert_eq!(n, 0);
        // 09:30 the next tick reads it: the message carries every line, no warning.
        let Outcome::Queued(_) = tick(ws, &cfg, None, &healthy, &at("2026-11-12", "09:30")).await.unwrap() else {
            panic!("expected the message once the source reads")
        };
        let body: String = sqlx::query_scalar("SELECT body FROM outbound_queue").fetch_one(&wa).await.unwrap();
        assert!(body.contains("work #4 · plan v2 ready") && !body.contains("Could not read"), "{body}");

        // The next day it stays unreadable: after the hour the message goes
        // out with the item. The window starts again each day.
        assert!(matches!(tick(ws, &cfg, None, &failing, &at("2026-11-13", "09:10")).await.unwrap(), Outcome::Retrying(_)));
        assert!(matches!(tick(ws, &cfg, None, &failing, &at("2026-11-13", "10:09")).await.unwrap(), Outcome::Retrying(_)));
        let Outcome::Queued(rows) = tick(ws, &cfg, None, &failing, &at("2026-11-13", "10:10")).await.unwrap() else {
            panic!("expected the message after the retry window")
        };
        let body: String =
            sqlx::query_scalar("SELECT body FROM outbound_queue WHERE id = ?1").bind(rows[0]).fetch_one(&wa).await.unwrap();
        assert!(body.contains("work #4") && !body.contains("Could not read"), "{body}");
        assert_eq!(tick(ws, &cfg, None, &failing, &at("2026-11-13", "11:00")).await.unwrap(), Outcome::NotDue);

        let broken_only: Vec<Box<dyn Source>> = vec![Box::new(Broken)];
        assert!(matches!(tick(ws, &cfg, None, &broken_only, &at("2026-11-14", "09:00")).await.unwrap(), Outcome::Retrying(_)));
        assert_eq!(tick(ws, &cfg, None, &broken_only, &at("2026-11-14", "10:00")).await.unwrap(), Outcome::Empty);
        let total: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM outbound_queue").fetch_one(&wa).await.unwrap();
        assert_eq!(total, 2);
    }

    /// Review L3: configured texts and the URL cannot push a message over
    /// the limit, even when they bypass the load-time check.
    #[test]
    fn the_limit_holds_whatever_the_configured_texts() {
        let t = NeedsYouTexts {
            header: "H".repeat(3000),
            continued: "C".repeat(3000),
        };
        let long_url = format!("https://dash.example.test/{}", "p".repeat(2000));
        for url in [Some(URL), Some(long_url.as_str()), None] {
            for n in [1, 60, 400] {
                let mut l = list(n);
                l.unreadable = vec!["work items".into(), "reminders".into()];
                let m = messages(&t, &l, url);
                assert!(!m.is_empty());
                assert!(m.len() <= MAX_MESSAGES);
                for b in &m {
                    assert!(b.chars().count() <= MAX_CHARS, "{n} lines: {} chars", b.chars().count());
                }
            }
        }
        // A link over the bound is left out rather than cut.
        let m = messages(&NeedsYouTexts::default(), &list(1), Some(&long_url));
        assert!(!m[0].contains("https://"), "{}", m[0]);
    }

    /// Review L4: when a day's set is already (partly) queued, a retry with
    /// a changed list queues nothing more, so the parts never mix.
    #[tokio::test]
    async fn a_retry_with_a_changed_list_never_mixes_two_versions() {
        let tmp = tempfile::tempdir().unwrap();
        let ws = tmp.path();
        let cfg = NeedsYouConfig::default();
        let wa = crate::whatsapp_queue::open(ws).await.unwrap();
        // An earlier tick queued part 0 of an older list; the watermark was
        // not written.
        let old = crate::whatsapp_queue::enqueue_text_once(
            &wa,
            crate::whatsapp_queue::INBOX_CHAT_OPERATOR_DM,
            "OLD PART 0",
            SOURCE,
            "needs-you:daily:2026-11-12:0",
        )
        .await
        .unwrap();
        let many: Vec<Box<dyn Source>> = vec![Box::new(Fixed(
            (1..=400).map(|i| Entry::new(Pending::WorkStopped { item: i, stop: WorkStop::Failed })).collect(),
        ))];
        let o = tick(ws, &cfg, Some(URL), &many, &at("2026-11-12", "09:05")).await.unwrap();
        assert_eq!(o, Outcome::Queued(vec![old]));
        let n: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM outbound_queue").fetch_one(&wa).await.unwrap();
        assert_eq!(n, 1, "no part of the new list joins the old one");

        // A fresh day queues every part at once.
        let Outcome::Queued(rows) = tick(ws, &cfg, Some(URL), &many, &at("2026-11-13", "09:05")).await.unwrap() else {
            panic!("expected the set")
        };
        assert_eq!(rows.len(), MAX_MESSAGES);
        let keys: Vec<String> = sqlx::query_scalar("SELECT dedup_key FROM outbound_queue WHERE dedup_key LIKE 'needs-you:daily:2026-11-13:%' ORDER BY id")
            .fetch_all(&wa)
            .await
            .unwrap();
        assert_eq!(keys, (0..MAX_MESSAGES).map(|i| format!("needs-you:daily:2026-11-13:{i}")).collect::<Vec<_>>());
    }
}
