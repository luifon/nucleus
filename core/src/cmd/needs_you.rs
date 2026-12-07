//! `nucleus needs-you` (ADR-046): print the Blocked list, preview its daily
//! WhatsApp message, and run the minute tick that sends it.
//!
//! The tick (`nucleus needs-you tick`, the `needs-you-tick` job, every
//! minute) does three things, each logged on failure and never stopping the
//! next:
//!
//! 1. the locked-broker check (ADR-045 §4, [`crate::broker::alert::check`]),
//!    which keeps `memory/broker_waits.db` current and queues one WhatsApp
//!    alert per locked period with a waiting consumer;
//! 2. the login-step notices (ADR-045 §6, [`crate::broker::steps::tick`]);
//! 3. the daily message ([`crate::needs_you::daily::tick`]) at the
//!    configured time in `NUCLEUS_TZ`.
//!
//! Until ADR-052's fourth round the reminders tick ran these steps; the
//! reminders were removed and the steps moved here unchanged.

use crate::config::Settings;
use crate::needs_you::{self, daily, List, Source};
use anyhow::{Context, Result};
use chrono::{DateTime, Utc};
use clap::{Parser, Subcommand};
use std::path::Path;
use std::time::Duration;

/// Longest wait for the broker's answer in one tick.
const BROKER_CHECK_TIMEOUT: Duration = Duration::from_secs(10);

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
    /// The minute tick: the locked-broker check, the login-step notices and
    /// the daily message when it is due.
    Tick,
}

/// Every source of the list.
pub fn sources(workspace_root: &Path) -> Vec<Box<dyn Source>> {
    needs_you::core_sources(workspace_root)
}

/// The list as the dashboard shows it.
pub async fn list(workspace_root: &Path) -> List {
    needs_you::collect(&sources(workspace_root)).await
}

/// One minute tick. Each step's failure is logged; none stops the others.
pub async fn tick(settings: &Settings, workspace_root: &Path) {
    let socket = crate::instance::broker_socket_of_this_process();
    match tokio::time::timeout(BROKER_CHECK_TIMEOUT, crate::broker::alert::check(workspace_root, &socket)).await {
        Ok(Err(e)) => tracing::warn!("locked-broker check: {e:#}"),
        Err(_) => tracing::warn!("locked-broker check: no answer within {} s", BROKER_CHECK_TIMEOUT.as_secs()),
        Ok(Ok(_)) => {}
    }
    if let Err(e) = crate::broker::steps::tick(
        workspace_root,
        crate::broker::steps::WHATSAPP_AFTER_MINUTES,
        crate::config::logins_url_of(workspace_root).as_deref(),
    )
    .await
    {
        tracing::warn!("login-step notices: {e:#}");
    }
    daily_tick_at(
        &settings.needs_you,
        settings.public_urls.nucleus.as_deref(),
        workspace_root,
        &sources(workspace_root),
        Utc::now(),
        crate::claude_session::nucleus_tz(),
    )
    .await;
}

/// The daily message's step at `now`, read in `tz`. A failure is logged.
pub async fn daily_tick_at(
    cfg: &crate::config::NeedsYouConfig,
    public_url: Option<&str>,
    workspace_root: &Path,
    sources: &[Box<dyn Source>],
    now: DateTime<Utc>,
    tz: chrono_tz::Tz,
) -> Option<daily::Outcome> {
    let now = now.with_timezone(&tz);
    match daily::tick(workspace_root, cfg, public_url, sources, &now).await {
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

/// `nucleus needs-you <list|preview|tick>`.
pub async fn run(args: Vec<std::ffi::OsString>) -> Result<()> {
    let cli = Cli::parse_from(args);
    let settings = Settings::load().context("loading settings")?;
    let ws = settings.workspace_root()?;
    match cli.command {
        Cmd::List { json } => {
            let list = list(&ws).await;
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
            let list = needs_you::collect(&sources(&ws)).await;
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
        Cmd::Tick => tick(&settings, &ws).await,
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::needs_you::{Entry, Pending};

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

    /// Review T7: the daily step reads the time in the given zone
    /// (`NUCLEUS_TZ` in production).
    #[tokio::test]
    async fn the_daily_step_reads_the_time_in_the_configured_zone() {
        let tmp = tempfile::tempdir().unwrap();
        let ws = tmp.path();
        let item = || -> Vec<Box<dyn Source>> {
            vec![Box::new(Fixed(vec![Entry::new(Pending::JobApplication { id: 7 })]))]
        };
        let cfg = crate::config::NeedsYouConfig::default();
        // 00:30 UTC is 09:30 in Tokyo and 00:30 in UTC.
        let at: DateTime<Utc> = "2026-11-14T00:30:00Z".parse().unwrap();
        assert_eq!(daily_tick_at(&cfg, None, ws, &item(), at, chrono_tz::UTC).await, Some(daily::Outcome::NotDue));
        assert!(matches!(
            daily_tick_at(&cfg, None, ws, &item(), at, chrono_tz::Asia::Tokyo).await,
            Some(daily::Outcome::Queued(_))
        ));
    }
}
