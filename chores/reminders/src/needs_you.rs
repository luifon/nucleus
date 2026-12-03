//! "What needs you" (ADR-046): the failed-fire source, the full source set,
//! the daily tick, and `nucleus needs-you`.
//!
//! The builder, the lines and the daily message live in
//! `nucleus_core::needs_you`. This crate owns `reminders.db`, so the source
//! of failed reminder fires (ADR-006) is here, and so is the set of every
//! source ([`sources`]) that the reminders tick and the dashboard read.

use anyhow::{Context, Result};
use chrono::{DateTime, Utc};
use clap::{Parser, Subcommand};
use nucleus_core::config::Settings;
use nucleus_core::needs_you::{self, daily, Entry, List, Pending, Source};
use sqlx::{Row, SqlitePool};
use std::path::Path;

/// A reminder whose last occurrence failed is listed while its latest
/// counted failure is at most this many days old. After that it drops off
/// (a failed one-shot cannot be cancelled once it has fired).
pub const FAILED_FIRE_DAYS: i64 = 7;

/// ADR-006 reminders whose last occurrence failed, cancelled ones excepted.
/// Derived from the fire log (`reminder_fires`), not from the alert
/// ladder's `consecutive_failures`, so body and skill-fire reminders count
/// alike:
///
/// - a channel's occurrence failed when its delivery used up the retry
///   budget ([`crate::store::MAX_ATTEMPTS`] failed attempts in a row on that
///   channel) without a success; an attempt that will still be retried is
///   not a failure yet. Failures on several channels at the same tick are
///   one occurrence;
/// - a broken condition watcher (`condition` row) is a failed occurrence
///   until a later success, or a later healthy evaluation of the watcher
///   (`condition_checked_at`), clears it;
/// - a success on a channel clears that channel's failures.
pub struct FailedFires {
    pub pool: SqlitePool,
}

struct ReminderAuthorization {
    pool: SqlitePool,
    workspace_root: std::path::PathBuf,
}

#[async_trait::async_trait]
impl Source for ReminderAuthorization {
    fn name(&self) -> &'static str {
        "reminder command authorization"
    }

    async fn pending(&self) -> Result<Vec<Entry>> {
        let commands = crate::commands::open_existing(&self.workspace_root).await?;
        let unrecorded = crate::commands::find_unrecorded(&self.pool, commands.as_ref(), &self.workspace_root).await?;
        let mut entries = std::collections::BTreeMap::new();
        for item in unrecorded {
            entries.entry(item.reminder).or_insert_with(|| {
                let mut entry = Entry::new(Pending::ReminderAuthorization { reminder: item.reminder });
                entry.source_text = item.title;
                entry
            });
        }
        Ok(entries.into_values().collect())
    }
}

/// One `reminder_fires` row, as the source reads it.
#[derive(Debug, Clone)]
pub struct FireRow {
    pub at: DateTime<Utc>,
    pub channel: String,
    pub success: bool,
}

/// The failed occurrences in a row of one reminder and the time of the
/// latest one, from its fire rows (oldest first) and the time of its last
/// healthy watcher evaluation. `None` when its last occurrence did not fail.
pub fn failed_occurrences(rows: &[FireRow], checked_at: Option<DateTime<Utc>>) -> Option<(i64, DateTime<Utc>)> {
    use std::collections::{BTreeSet, HashMap};
    let max = crate::store::MAX_ATTEMPTS.max(1);
    // Per channel: failed attempts since its last success, and the ticks at
    // which a run of them used up the budget.
    let mut attempts: HashMap<&str, i64> = HashMap::new();
    let mut exhausted: HashMap<&str, BTreeSet<DateTime<Utc>>> = HashMap::new();
    let mut conditions: Vec<DateTime<Utc>> = Vec::new();
    let mut last_success: Option<DateTime<Utc>> = None;
    for r in rows {
        match (r.channel.as_str(), r.success) {
            ("condition", false) => conditions.push(r.at),
            (ch, true) => {
                attempts.remove(ch);
                exhausted.remove(ch);
                last_success = Some(last_success.map_or(r.at, |l| l.max(r.at)));
            }
            (ch, false) => {
                let n = attempts.entry(ch).or_insert(0);
                *n += 1;
                if *n % max == 0 {
                    exhausted.entry(ch).or_default().insert(r.at);
                }
            }
        }
    }
    let cleared = last_success.max(checked_at);
    let mut failed: BTreeSet<DateTime<Utc>> = exhausted.into_values().flatten().collect();
    failed.extend(conditions.into_iter().filter(|t| cleared.is_none_or(|c| *t > c)));
    let latest = *failed.last()?;
    Some((failed.len() as i64, latest))
}

/// The failed-fire entries of `pool` as of `now`.
pub async fn failed_fires(pool: &SqlitePool, now: DateTime<Utc>) -> Result<Vec<Entry>> {
    let cutoff = now - chrono::Duration::days(FAILED_FIRE_DAYS);
    // A day more than the window, so a retry run that crosses its start is
    // read whole.
    let read_from = (cutoff - chrono::Duration::days(1)).to_rfc3339();
    let reminders = sqlx::query(
        "SELECT id, one_shot, status, condition_checked_at FROM reminders
          WHERE status <> 'cancelled'
            AND EXISTS (SELECT 1 FROM reminder_fires f WHERE f.reminder_id = reminders.id AND f.success = 0 AND f.fired_at >= ?1)
          ORDER BY id",
    )
    .bind(&read_from)
    .fetch_all(pool)
    .await?;
    let parse = |s: &str| DateTime::parse_from_rfc3339(s).ok().map(|t| t.with_timezone(&Utc));
    let mut out = Vec::new();
    for r in reminders {
        let id: i64 = r.try_get("id")?;
        let fires = sqlx::query(
            "SELECT fired_at, channel, success FROM reminder_fires
              WHERE reminder_id = ?1 AND fired_at >= ?2 ORDER BY fired_at, id",
        )
        .bind(id)
        .bind(&read_from)
        .fetch_all(pool)
        .await?;
        let mut rows = Vec::with_capacity(fires.len());
        for f in fires {
            let Some(at) = parse(&f.try_get::<String, _>("fired_at")?) else { continue };
            rows.push(FireRow { at, channel: f.try_get("channel")?, success: f.try_get::<i64, _>("success")? != 0 });
        }
        // Successes first within a tick: a channel that failed beside one
        // that delivered still counts.
        rows.sort_by(|a, b| a.at.cmp(&b.at).then(b.success.cmp(&a.success)));
        let checked: Option<String> = r.try_get("condition_checked_at")?;
        let Some((failures, latest)) = failed_occurrences(&rows, checked.as_deref().and_then(parse)) else {
            continue;
        };
        if latest < cutoff {
            continue;
        }
        let status: String = r.try_get("status")?;
        out.push(
            Entry::new(Pending::FailedFire {
                reminder: id,
                failures,
                paused: status == "paused",
                one_shot: r.try_get::<i64, _>("one_shot")? != 0,
            })
            .since(latest.to_rfc3339()),
        );
    }
    Ok(out)
}

#[async_trait::async_trait]
impl Source for FailedFires {
    fn name(&self) -> &'static str {
        "reminders"
    }
    async fn pending(&self) -> Result<Vec<Entry>> {
        failed_fires(&self.pool, Utc::now()).await
    }
}

/// Every source of the view: core's, plus the failed fires when the
/// reminders store is open (`None`: it could not be opened, which is
/// reported as unreadable).
pub fn sources(workspace_root: &Path, reminders: Option<SqlitePool>) -> Vec<Box<dyn Source>> {
    let mut all = needs_you::core_sources(workspace_root);
    match reminders {
        Some(pool) => {
            all.push(Box::new(FailedFires { pool: pool.clone() }));
            all.push(Box::new(ReminderAuthorization { pool, workspace_root: workspace_root.to_path_buf() }));
        }
        None => all.push(Box::new(Unopened)),
    }
    all
}

/// The reminders store could not be opened.
struct Unopened;

#[async_trait::async_trait]
impl Source for Unopened {
    fn name(&self) -> &'static str {
        "reminders"
    }
    async fn pending(&self) -> Result<Vec<Entry>> {
        anyhow::bail!("reminders.db is not open")
    }
}

/// The view as the dashboard shows it: source text filtered with the
/// workspace's credential rules.
pub async fn list(workspace_root: &Path, reminders: Option<SqlitePool>) -> List {
    let rules = nucleus_core::secret_filter::CredentialRules::from_workspace(workspace_root);
    needs_you::collect(&sources(workspace_root, reminders), &rules).await
}

/// The daily message's step of a reminders tick, in `NUCLEUS_TZ`. A
/// failure is logged; it never stops the reminder deliveries.
pub async fn daily_tick(settings: &Settings, workspace_root: &Path, pool: &SqlitePool) {
    daily_tick_at(
        &settings.needs_you,
        settings.public_urls.nucleus.as_deref(),
        workspace_root,
        pool,
        Utc::now(),
        crate::store::nucleus_tz(),
    )
    .await;
}

/// [`daily_tick`] at `now`, read in `tz`.
pub async fn daily_tick_at(
    cfg: &nucleus_core::config::NeedsYouConfig,
    public_url: Option<&str>,
    workspace_root: &Path,
    pool: &SqlitePool,
    now: DateTime<Utc>,
    tz: chrono_tz::Tz,
) -> Option<daily::Outcome> {
    let now = now.with_timezone(&tz);
    let all = sources(workspace_root, Some(pool.clone()));
    match daily::tick(workspace_root, cfg, public_url, &all, &now).await {
        Ok(o) => {
            match &o {
                daily::Outcome::Queued(rows) => tracing::info!(messages = rows.len(), "needs-you: queued the daily message"),
                daily::Outcome::Empty => tracing::info!("needs-you: nothing waits today; no message"),
                daily::Outcome::Retrying(s) => {
                    tracing::warn!(sources = ?s, "needs-you: a source could not be read; the daily message waits")
                }
                daily::Outcome::NotDue => {}
            }
            Some(o)
        }
        Err(e) => {
            tracing::warn!("needs-you: the daily message failed: {e:#}");
            None
        }
    }
}

#[derive(Parser)]
#[command(name = "nucleus needs-you", about = "What waits on the operator (ADR-046)")]
struct Cli {
    #[command(subcommand)]
    command: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Print the list: one code-written line per item.
    List {
        /// JSON, as the dashboard receives it.
        #[arg(long)]
        json: bool,
    },
    /// Print the daily message as it would be sent now, without queueing it.
    Preview,
}

/// `nucleus needs-you <list|preview>`. Read-only: the daily message is
/// queued by the reminders tick only.
pub async fn run(args: Vec<std::ffi::OsString>) -> Result<()> {
    nucleus_core::init_tracing();
    let cli = Cli::parse_from(args);
    let settings = Settings::load().context("loading settings")?;
    let ws = settings.workspace_root()?;
    let db = ws.join(crate::DB_PATH);
    let pool = if db.exists() { nucleus_core::db::open_read_only(&db).await.ok() } else { None };
    match cli.command {
        Cmd::List { json } => {
            let list = list(&ws, pool).await;
            if json {
                println!("{}", serde_json::to_string_pretty(&list)?);
            } else if list.is_empty() {
                println!("nothing waits on you");
            } else {
                for l in &list.lines {
                    if l.kind == needs_you::Kind::ReminderAuthorization {
                        if let Some(title) = &l.source_text {
                            println!("{} ({title})", l.text);
                            continue;
                        }
                    }
                    println!("{}", l.text);
                }
                for s in &list.unreadable {
                    println!("(could not read {s})");
                }
            }
        }
        Cmd::Preview => {
            let all = sources(&ws, pool);
            let list = needs_you::collect(&all, &nucleus_core::secret_filter::CredentialRules::default()).await;
            let bodies = daily::messages(&settings.needs_you.texts, &list, settings.public_urls.nucleus.as_deref());
            if bodies.is_empty() {
                println!("(the list is empty: no message would be sent)");
            }
            for (i, b) in bodies.iter().enumerate() {
                if i > 0 {
                    println!("──");
                }
                println!("{b}");
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store;

    async fn mk(pool: &SqlitePool, cron: &str, one_shot: bool, channels: &[&str]) -> i64 {
        store::insert_with_channels(
            pool,
            Some("FIXTURE-TITLE"),
            "MODEL-BODY-TEXT",
            cron,
            one_shot,
            Utc::now() + chrono::Duration::hours(1),
            &channels.iter().map(|c| c.to_string()).collect::<Vec<_>>(),
            "user",
            None,
            None,
            None,
            None,
        )
        .await
        .unwrap()
    }

    #[tokio::test]
    async fn commands_wait_in_one_line_per_reminder_until_authorized() {
        let root = tempfile::tempdir().unwrap();
        let pool = store::open(&root.path().join(crate::DB_PATH)).await.unwrap();
        let id = mk(&pool, "0 9 * * *", false, &["whatsapp-dm"]).await;
        sqlx::query("UPDATE reminders SET condition_cmd = 'true', fallback_cmd = 'printf fallback' WHERE id = ?")
            .bind(id).execute(&pool).await.unwrap();
        let source = ReminderAuthorization { pool, workspace_root: root.path().to_path_buf() };
        for _ in 0..2 {
            let entries = source.pending().await.unwrap();
            assert_eq!(entries.len(), 1);
            assert!(matches!(entries[0].pending, Pending::ReminderAuthorization { reminder } if reminder == id));
        }
        nucleus_core::approvals::seal::use_key_for_tests(b"reminders crate test key");
        // An older, unsigned store still contributes the same pending line.
        let legacy = nucleus_core::db::open(&root.path().join(crate::commands::DB_PATH)).await.unwrap();
        let nucleus_core::migrate::Step::Sql(create) = &crate::commands::MIGRATIONS[0].step else {
            panic!("the legacy schema is a SQL migration");
        };
        sqlx::query(create).execute(&legacy).await.unwrap();
        legacy.close().await;
        assert_eq!(source.pending().await.unwrap().len(), 1);

        let store = crate::commands::open(root.path()).await.unwrap();
        store.record(id, crate::commands::Kind::Condition, "true").await.unwrap();
        assert_eq!(source.pending().await.unwrap().len(), 1);
        store.record(id, crate::commands::Kind::Fallback, "printf fallback").await.unwrap();
        assert!(source.pending().await.unwrap().is_empty());
    }

    async fn fire(pool: &SqlitePool, id: i64, channel: &str, at: DateTime<Utc>, success: bool) {
        let outcome = if success {
            store::FireOutcome { success: true, msg_id: Some("m-1"), error: None }
        } else {
            store::FireOutcome { success: false, msg_id: None, error: Some("MODEL-ERROR-TEXT") }
        };
        store::record_channel_fire(pool, id, channel, at, outcome).await.unwrap();
    }

    /// The body path: a delivery attempt per channel, then the schedule
    /// step (no failure streak is touched).
    async fn body_tick(pool: &SqlitePool, id: i64, outcomes: &[(&str, bool)], at: DateTime<Utc>) {
        for (ch, ok) in outcomes {
            fire(pool, id, ch, at, *ok).await;
        }
        store::advance_after_fire(pool, id).await.unwrap();
    }

    /// The skill-fire failure path: the streak bump, a failed row per
    /// channel, then the schedule step.
    async fn skill_fail_tick(pool: &SqlitePool, id: i64, channels: &[&str], at: DateTime<Utc>) {
        store::bump_failure_streak(pool, id).await.unwrap();
        for ch in channels {
            fire(pool, id, ch, at, false).await;
        }
        store::advance_after_fire(pool, id).await.unwrap();
    }

    /// The broken-watcher path: a `condition` row and the streak bump.
    async fn broken_watcher(pool: &SqlitePool, id: i64, at: DateTime<Utc>) {
        fire(pool, id, "condition", at, false).await;
        store::bump_failure_streak(pool, id).await.unwrap();
    }

    async fn texts(pool: &SqlitePool, now: DateTime<Utc>) -> Vec<String> {
        let list = needs_you::collect(
            &[Box::new(Fixed(failed_fires(pool, now).await.unwrap())) as Box<dyn Source>],
            &nucleus_core::secret_filter::CredentialRules::default(),
        )
        .await;
        for l in &list.lines {
            for outside in ["FIXTURE-TITLE", "MODEL-BODY-TEXT", "MODEL-ERROR-TEXT"] {
                assert!(!l.text.contains(outside));
            }
        }
        list.lines.into_iter().map(|l| l.text).collect()
    }

    struct Fixed(Vec<Entry>);

    #[async_trait::async_trait]
    impl Source for Fixed {
        fn name(&self) -> &'static str {
            "reminders"
        }
        async fn pending(&self) -> Result<Vec<Entry>> {
            Ok(self.0.clone())
        }
    }

    fn mins(n: i64) -> chrono::Duration {
        chrono::Duration::minutes(n)
    }

    /// Review M2, scenario B: a body reminder whose delivery used up its
    /// retries is listed (the alert-ladder streak stays 0 on that path), and
    /// the next delivered occurrence clears it through the real success
    /// path, with no direct streak reset.
    #[tokio::test]
    async fn a_body_reminder_that_used_up_its_retries_is_listed_until_it_delivers() {
        let tmp = tempfile::tempdir().unwrap();
        let pool = store::open(&tmp.path().join("reminders.db")).await.unwrap();
        let id = mk(&pool, "0 9 * * *", false, &["whatsapp-dm"]).await;
        let t0 = Utc::now() - chrono::Duration::days(1);
        body_tick(&pool, id, &[("whatsapp-dm", false)], t0).await;
        body_tick(&pool, id, &[("whatsapp-dm", false)], t0 + mins(1)).await;
        assert!(texts(&pool, Utc::now()).await.is_empty(), "two attempts: a retry is still to come");
        body_tick(&pool, id, &[("whatsapp-dm", false)], t0 + mins(2)).await;
        assert_eq!(
            texts(&pool, Utc::now()).await,
            vec![format!("reminder #{id} · last fire failed (1 in a row) → check reminder #{id} before its next fire")]
        );
        let streak: i64 =
            sqlx::query_scalar("SELECT consecutive_failures FROM reminders WHERE id = ?1").bind(id).fetch_one(&pool).await.unwrap();
        assert_eq!(streak, 0, "the body path does not touch the streak");

        // The next occurrence fails too: two in a row.
        for k in 0..3 {
            body_tick(&pool, id, &[("whatsapp-dm", false)], t0 + mins(60 + k)).await;
        }
        assert!(texts(&pool, Utc::now()).await[0].contains("(2 in a row)"));

        // The next occurrence delivers: the line is gone.
        body_tick(&pool, id, &[("whatsapp-dm", true)], t0 + mins(120)).await;
        assert!(texts(&pool, Utc::now()).await.is_empty());
    }

    /// Review M2, scenario A: a watcher that broke once, then works (the
    /// reminder delivers, or is merely gated), no longer lists the reminder.
    #[tokio::test]
    async fn a_watcher_that_broke_once_and_recovered_is_not_listed() {
        let tmp = tempfile::tempdir().unwrap();
        let pool = store::open(&tmp.path().join("reminders.db")).await.unwrap();
        let delivers = mk(&pool, "0 9 * * *", false, &["discord-home"]).await;
        let gated = mk(&pool, "0 10 * * *", false, &["discord-home"]).await;
        let still_broken = mk(&pool, "0 11 * * *", false, &["discord-home"]).await;
        let monday = Utc::now() - chrono::Duration::days(2);
        for id in [delivers, gated, still_broken] {
            broken_watcher(&pool, id, monday).await;
        }
        assert_eq!(texts(&pool, Utc::now()).await.len(), 3);

        // Tuesday: the watcher of the first is healthy and it delivers; the
        // second's watcher is healthy and gates the tick.
        store::record_condition_eval(&pool, delivers, true).await.unwrap();
        body_tick(&pool, delivers, &[("discord-home", true)], Utc::now()).await;
        store::record_condition_eval(&pool, gated, false).await.unwrap();
        store::advance_after_gate(&pool, gated).await.unwrap();

        assert_eq!(
            texts(&pool, Utc::now() + mins(1)).await,
            vec![format!(
                "reminder #{still_broken} · last fire failed (1 in a row) → check reminder #{still_broken} before its next fire"
            )]
        );
        // It breaks again after the healthy evaluation: listed again.
        broken_watcher(&pool, gated, Utc::now() + mins(1)).await;
        assert_eq!(texts(&pool, Utc::now() + mins(2)).await.len(), 2);
    }

    /// Review M2, scenario C: a skill-fire attempt that will be retried is
    /// not a failed fire yet; once the budget is used it is.
    #[tokio::test]
    async fn a_skill_fire_is_listed_only_once_its_retries_are_used() {
        let tmp = tempfile::tempdir().unwrap();
        let pool = store::open(&tmp.path().join("reminders.db")).await.unwrap();
        let id = mk(&pool, "0 9 * * *", false, &["discord-home", "whatsapp-dm"]).await;
        let t0 = Utc::now() - mins(10);
        skill_fail_tick(&pool, id, &["discord-home", "whatsapp-dm"], t0).await;
        assert!(texts(&pool, Utc::now()).await.is_empty(), "the 08:59 attempt is retried at 09:00");
        skill_fail_tick(&pool, id, &["discord-home", "whatsapp-dm"], t0 + mins(1)).await;
        skill_fail_tick(&pool, id, &["discord-home", "whatsapp-dm"], t0 + mins(2)).await;
        assert_eq!(texts(&pool, Utc::now()).await.len(), 1);
        assert!(texts(&pool, Utc::now()).await[0].contains("(1 in a row)"), "two channels, one occurrence");
    }

    /// A channel that failed beside one that delivered still counts.
    #[tokio::test]
    async fn one_channel_failing_beside_a_delivered_one_is_listed() {
        let tmp = tempfile::tempdir().unwrap();
        let pool = store::open(&tmp.path().join("reminders.db")).await.unwrap();
        let id = mk(&pool, "0 9 * * *", false, &["discord-home", "whatsapp-dm"]).await;
        let t0 = Utc::now() - mins(10);
        body_tick(&pool, id, &[("discord-home", true), ("whatsapp-dm", false)], t0).await;
        body_tick(&pool, id, &[("whatsapp-dm", false)], t0 + mins(1)).await;
        body_tick(&pool, id, &[("whatsapp-dm", false)], t0 + mins(2)).await;
        assert_eq!(texts(&pool, Utc::now()).await.len(), 1);
    }

    #[tokio::test]
    async fn old_cancelled_and_paused_failures() {
        let tmp = tempfile::tempdir().unwrap();
        let pool = store::open(&tmp.path().join("reminders.db")).await.unwrap();
        let now = Utc::now();
        let old = mk(&pool, "0 11 * * *", false, &["discord-home"]).await;
        let cancelled = mk(&pool, "0 12 * * *", false, &["discord-home"]).await;
        let paused = mk(&pool, "0 13 1 1 *", true, &["discord-home"]).await;
        let one_shot = mk(&pool, "0 14 1 1 *", true, &["discord-home"]).await;
        broken_watcher(&pool, old, now - chrono::Duration::days(FAILED_FIRE_DAYS + 1)).await;
        broken_watcher(&pool, cancelled, now).await;
        store::cancel(&pool, cancelled).await.unwrap();
        // The broken-watcher path pauses a one-shot.
        broken_watcher(&pool, paused, now).await;
        store::pause(&pool, paused, None).await.unwrap();
        for k in 0..3 {
            body_tick(&pool, one_shot, &[("discord-home", false)], now + mins(k)).await;
        }
        assert_eq!(
            texts(&pool, now + mins(5)).await,
            vec![
                format!("reminder #{paused} · paused after 1 failed fire → fix reminder #{paused}, then resume or cancel it"),
                format!("reminder #{one_shot} · last fire failed (1 in a row) → check reminder #{one_shot}; it will not fire again on its own"),
            ]
        );
        let entries = failed_fires(&pool, now + mins(5)).await.unwrap();
        assert_eq!(entries[0].pending.line().route, format!("/reminders?reminder={paused}"));
    }

    /// Review T7: the daily step reads the time in the given zone
    /// (`NUCLEUS_TZ` in production, through `store::nucleus_tz`).
    #[tokio::test]
    async fn the_daily_step_reads_the_time_in_the_configured_zone() {
        let tmp = tempfile::tempdir().unwrap();
        let ws = tmp.path();
        let pool = store::open(&ws.join("reminders.db")).await.unwrap();
        let id = mk(&pool, "0 9 * * *", false, &["whatsapp-dm"]).await;
        for k in 0..3 {
            body_tick(&pool, id, &[("whatsapp-dm", false)], Utc::now() - mins(10 - k)).await;
        }
        let cfg = nucleus_core::config::NeedsYouConfig::default();
        // 00:30 UTC is 09:30 in Tokyo and 00:30 in UTC.
        let at: DateTime<Utc> = "2026-11-14T00:30:00Z".parse().unwrap();
        let utc = store::tz_from(Some("UTC"), None);
        let tokyo = store::tz_from(Some("Asia/Tokyo"), Some("UTC"));
        assert_eq!(daily_tick_at(&cfg, None, ws, &pool, at, utc).await, Some(daily::Outcome::NotDue));
        assert!(matches!(daily_tick_at(&cfg, None, ws, &pool, at, tokyo).await, Some(daily::Outcome::Queued(_))));
        assert_eq!(store::tz_from(None, Some("Asia/Tokyo")), tokyo, "TZ is the fallback");
        assert_eq!(store::tz_from(Some(""), Some("bogus")), chrono_tz::America::Sao_Paulo);
    }

    #[tokio::test]
    async fn an_unopened_reminders_store_is_reported_unreadable() {
        let tmp = tempfile::tempdir().unwrap();
        let list = list(tmp.path(), None).await;
        assert!(list.lines.is_empty());
        assert_eq!(list.unreadable, vec!["reminders".to_string()]);
    }
}
