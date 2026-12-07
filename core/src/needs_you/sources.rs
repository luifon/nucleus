//! Read-only sources for the operator's Blocked list.

use super::{Entry, Pending, Source};
use anyhow::Result;
use std::path::PathBuf;

/// ADR-039 amendment: the off-site copy's open items
/// ([`crate::backup_offsite::open_items`], `memory/backup_offsite.db`),
/// numbered by their row. `nucleus backup offsite report` keeps that store
/// current from the homelab job's status file and queues the alerts.
pub struct OffsiteBackup {
    pub workspace_root: PathBuf,
}

#[async_trait::async_trait]
impl Source for OffsiteBackup {
    fn name(&self) -> &'static str {
        "off-site backup"
    }

    async fn pending(&self) -> Result<Vec<Entry>> {
        Ok(crate::backup_offsite::open_items(&self.workspace_root)
            .await?
            .into_iter()
            .map(|i| Entry::new(Pending::OffsiteBackup { id: i.id, problem: i.problem }).since(i.since))
            .collect())
    }
}

/// ADR-045 logins that need the operator:
///
/// - each open locked period with waiting consumers, from the locked-broker
///   store ([`crate::broker::alert::open_waits`], `memory/broker_waits.db`),
///   numbered by its row; the reminders minute tick keeps that store current
///   from the broker's `status` and sends one WhatsApp alert per period;
/// - a login that stopped at a step only the operator can do, recorded by
///   `nucleus broker login` (chore state
///   [`crate::cmd::broker::OPERATOR_STEP_KEY`]) until a login succeeds.
pub struct BrokerLogins {
    pub workspace_root: PathBuf,
}

#[async_trait::async_trait]
impl Source for BrokerLogins {
    fn name(&self) -> &'static str {
        "login steps"
    }

    async fn pending(&self) -> Result<Vec<Entry>> {
        use crate::needs_you::LoginNeed;
        let mut out: Vec<Entry> = crate::broker::alert::open_waits(&self.workspace_root)
            .await?
            .into_iter()
            .map(|w| Entry::new(Pending::Login { need: LoginNeed::BrokerLocked { wait: w.id, waiting: w.waiting, failed: w.failed } }).since(w.since))
            .collect();
        let step = crate::chore_state::watermark_read_only(&self.workspace_root, crate::cmd::broker::OPERATOR_STEP_KEY).await?;
        if let Some(at) = step.filter(|v| !v.is_empty()) {
            out.push(Entry::new(Pending::Login { need: LoginNeed::OperatorStep }).since(at));
        }
        Ok(out)
    }
}

/// The sources connected at the integration of ADR-040, ADR-042 and ADR-046.
#[cfg(test)]
mod connected_tests {
    use super::*;
    use crate::needs_you::{collect, Kind};

    fn ws() -> tempfile::TempDir {
        let d = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(d.path().join("memory")).unwrap();
        d
    }



    fn locked(episode: &str, waiting: u64) -> crate::broker::protocol::BrokerState {
        crate::broker::protocol::BrokerState {
            unlocked: false,
            store_reachable: true,
            refused_while_locked: waiting,
            failed_unlocks: 0,
            unlock_blocked_secs: 0,
            locked_episode: Some(episode.into()),
            waiting,
            ..Default::default()
        }
    }

    /// ADR-045 §4 and ADR-046: a locked period with a waiting consumer,
    /// recorded by the locked-broker check (`broker::alert::observe`), is
    /// one numbered line until the broker is unlocked; a login that stopped
    /// at the operator's step is listed until a login succeeds. No store, no
    /// record: nothing, and a read creates no store.
    #[tokio::test]
    async fn logins_that_need_the_operator_are_listed() {
        use crate::broker::alert;
        use crate::needs_you::LoginNeed;
        let d = ws();
        let src = || BrokerLogins { workspace_root: d.path().to_path_buf() };
        assert!(src().pending().await.unwrap().is_empty());
        assert!(!d.path().join(alert::DB_PATH).exists(), "a read creates no store");
        assert!(!d.path().join(crate::chore_state::DB_PATH).exists(), "a read creates no store");

        // The check sees a locked period nobody waits for: still nothing.
        let pool = alert::open(d.path()).await.unwrap();
        alert::observe(&pool, None, &locked("e1", 0), None).await.unwrap();
        assert!(src().pending().await.unwrap().is_empty(), "locked, nobody waiting");

        // A consumer waits, then two more: one line, the row's number.
        let opened = alert::observe(&pool, None, &locked("e1", 1), None).await.unwrap().opened.unwrap();
        alert::observe(&pool, None, &locked("e1", 3), None).await.unwrap();
        let since: String = sqlx::query_scalar("SELECT opened_at FROM broker_waits WHERE id = ?1").bind(opened).fetch_one(&pool).await.unwrap();
        let p = src().pending().await.unwrap();
        assert_eq!(p.len(), 1);
        assert_eq!(p[0].pending, Pending::Login { need: LoginNeed::BrokerLocked { wait: opened, waiting: 3, failed: 0 } });
        assert_eq!(p[0].since.as_deref(), Some(since.as_str()));

        // The login client's record of an operator step.
        let key = crate::cmd::broker::OPERATOR_STEP_KEY;
        crate::chore_state::set_watermark(d.path(), key, "2026-11-11T10:00:00.000Z").await.unwrap();
        let list = collect(&[Box::new(src()) as Box<dyn Source>]).await;
        let texts: Vec<&str> = list.lines.iter().map(|l| l.text.as_str()).collect();
        assert_eq!(
            texts,
            [
                format!("login #{opened} · the login broker is locked and refused 3 requests since it was locked → unlock it with `nucleus broker unlock` in a terminal of your account on this machine").as_str(),
                "login · a login stopped at a step only you can do → finish it in the live login view, or log in with tools/playwright-auth and run the waiting task again",
            ]
        );
        assert!(list.lines.iter().all(|l| l.kind == Kind::LoginStep));
        assert_eq!(list.lines[1].since.as_deref(), Some("2026-11-11T10:00:00.000Z"));

        // The unlock closes the period; a login success clears the step.
        let unlocked = crate::broker::protocol::BrokerState { unlocked: true, locked_episode: None, waiting: 0, ..locked("x", 0) };
        alert::observe(&pool, None, &unlocked, None).await.unwrap();
        crate::chore_state::set_watermark(d.path(), key, "").await.unwrap();
        assert!(src().pending().await.unwrap().is_empty());
        pool.close().await;
    }
}

/// Review of the first real run, M5: one line per standing session start
/// problem (`runner::start_problems`), until a start passes.
pub struct StartProblems {
    pub workspace_root: PathBuf,
}

#[async_trait::async_trait]
impl Source for StartProblems {
    fn name(&self) -> &'static str {
        "session start problems"
    }

    async fn pending(&self) -> Result<Vec<Entry>> {
        Ok(crate::runner::start_problems::list(&self.workspace_root)?
            .into_iter()
            .filter_map(|p| {
                let cause = crate::runner::start_problems::cause_of(&p.cause)?;
                Some(Entry::new(Pending::StartProblem { cause, count: p.count }).since(p.first_at))
            })
            .collect())
    }
}
