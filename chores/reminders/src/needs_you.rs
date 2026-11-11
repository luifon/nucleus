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
/// failed fire is at most this many days old. After that it drops off (a
/// failed one-shot cannot be cancelled once it has fired).
pub const FAILED_FIRE_DAYS: i64 = 7;

/// ADR-006 reminders whose last occurrence failed (`consecutive_failures`
/// above 0, reset by the next success), cancelled ones excepted.
pub struct FailedFires {
    pub pool: SqlitePool,
}

/// The failed-fire entries of `pool` as of `now`.
pub async fn failed_fires(pool: &SqlitePool, now: DateTime<Utc>) -> Result<Vec<Entry>> {
    let rows = sqlx::query(
        "SELECT r.id, r.one_shot, r.status, r.consecutive_failures,
                (SELECT MAX(f.fired_at) FROM reminder_fires f WHERE f.reminder_id = r.id AND f.success = 0) AS last_failed
           FROM reminders r
          WHERE r.consecutive_failures > 0 AND r.status <> 'cancelled'
          ORDER BY r.id",
    )
    .fetch_all(pool)
    .await?;
    let cutoff = now - chrono::Duration::days(FAILED_FIRE_DAYS);
    let mut out = Vec::new();
    for r in rows {
        let last: Option<String> = r.try_get("last_failed")?;
        let Some(last) = last else { continue };
        let Ok(at) = DateTime::parse_from_rfc3339(&last) else { continue };
        if at.with_timezone(&Utc) < cutoff {
            continue;
        }
        let status: String = r.try_get("status")?;
        out.push(
            Entry::new(Pending::FailedFire {
                reminder: r.try_get("id")?,
                failures: r.try_get("consecutive_failures")?,
                paused: status == "paused",
                one_shot: r.try_get::<i64, _>("one_shot")? != 0,
            })
            .since(last),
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
        Some(pool) => all.push(Box::new(FailedFires { pool })),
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

/// The daily message's step of a reminders tick. A failure is logged; it
/// never stops the reminder deliveries.
pub async fn daily_tick(settings: &Settings, workspace_root: &Path, pool: &SqlitePool) {
    let now = Utc::now().with_timezone(&crate::store::nucleus_tz());
    let all = sources(workspace_root, Some(pool.clone()));
    match daily::tick(workspace_root, &settings.needs_you, settings.public_urls.nucleus.as_deref(), &all, &now).await {
        Ok(daily::Outcome::Queued(rows)) => {
            tracing::info!(messages = rows.len(), "needs-you: queued the daily message")
        }
        Ok(daily::Outcome::Empty) => tracing::info!("needs-you: nothing waits today; no message"),
        Ok(daily::Outcome::NotDue) => {}
        Err(e) => tracing::warn!("needs-you: the daily message failed: {e:#}"),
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

    #[tokio::test]
    async fn a_failed_fire_gives_one_line_and_a_success_clears_it() {
        let tmp = tempfile::tempdir().unwrap();
        let pool = store::open(&tmp.path().join("reminders.db")).await.unwrap();
        let mk = |cron: &'static str, one_shot: bool| {
            let pool = pool.clone();
            async move {
                store::insert_with_channels(
                    &pool,
                    Some("FIXTURE-TITLE"),
                    "MODEL-BODY-TEXT",
                    cron,
                    one_shot,
                    Utc::now() + chrono::Duration::hours(1),
                    &["discord-home".to_string()],
                    "user",
                    None,
                    None,
                    None,
                    None,
                )
                .await
                .unwrap()
            }
        };
        let recurring = mk("0 9 * * *", false).await;
        let ok = mk("0 10 * * *", false).await;
        let old = mk("0 11 * * *", false).await;
        let cancelled = mk("0 12 * * *", false).await;
        let paused = mk("0 13 1 1 *", true).await;
        let now = Utc::now();
        let fail = |id: i64, at: DateTime<Utc>| {
            let pool = pool.clone();
            async move {
                store::record_channel_fire(
                    &pool,
                    id,
                    "discord-home",
                    at,
                    store::FireOutcome { success: false, msg_id: None, error: Some("MODEL-ERROR-TEXT") },
                )
                .await
                .unwrap();
                store::bump_failure_streak(&pool, id).await.unwrap();
            }
        };
        fail(recurring, now).await;
        fail(recurring, now).await;
        fail(ok, now).await;
        store::clear_failure_streak(&pool, ok).await.unwrap();
        fail(old, now - chrono::Duration::days(FAILED_FIRE_DAYS + 1)).await;
        fail(cancelled, now).await;
        store::cancel(&pool, cancelled).await.unwrap();
        fail(paused, now).await;
        store::pause(&pool, paused, None).await.unwrap();

        let list = needs_you::collect(
            &[Box::new(FailedFires { pool: pool.clone() }) as Box<dyn Source>],
            &nucleus_core::secret_filter::CredentialRules::default(),
        )
        .await;
        let texts: Vec<&str> = list.lines.iter().map(|l| l.text.as_str()).collect();
        assert_eq!(
            texts,
            vec![
                format!("reminder #{recurring} · last fire failed (2 in a row) → check reminder #{recurring} before its next fire"),
                format!("reminder #{paused} · paused after 1 failed fire → fix reminder #{paused}, then resume or cancel it"),
            ]
        );
        assert_eq!(list.lines[0].route, format!("/reminders?reminder={recurring}"));
        for l in &list.lines {
            for outside in ["FIXTURE-TITLE", "MODEL-BODY-TEXT", "MODEL-ERROR-TEXT"] {
                assert!(!l.text.contains(outside));
            }
        }
    }

    #[tokio::test]
    async fn an_unopened_reminders_store_is_reported_unreadable() {
        let tmp = tempfile::tempdir().unwrap();
        let list = list(tmp.path(), None).await;
        assert!(list.lines.is_empty());
        assert_eq!(list.unreadable, vec!["reminders".to_string()]);
    }
}
