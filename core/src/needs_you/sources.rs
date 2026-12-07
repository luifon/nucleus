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
