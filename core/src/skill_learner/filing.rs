//! Local writes from the learner's transcript review.

use std::path::Path;

use anyhow::Result;
use sqlx::SqlitePool;

use super::candidates::{self, CandidateEvidence, Recorded};
use super::ledger::{self, Outcome, Source};
use super::suggestions::{self, NewEvidence, NewSuggestion};

#[derive(Clone, Copy)]
pub struct Writer<'a> {
    pub pool: &'a SqlitePool,
}

impl<'a> Writer<'a> {
    pub fn direct(pool: &'a SqlitePool) -> Self {
        Writer { pool }
    }

    pub async fn advance(&self, session_id: &str, source: Source, agent: Option<&str>, mark: &ledger::Mark<'_>, outcome: Outcome, signals: Option<&str>) -> Result<()> {
        ledger::advance(self.pool, session_id, source, agent, mark, outcome, signals).await
    }

    pub async fn record_failure(&self, session_id: &str, source: Source, agent: Option<&str>, position: i64) -> Result<i64> {
        ledger::record_failure(self.pool, session_id, source, agent, position).await
    }

    pub async fn record_size(&self, session_id: &str, position: i64, file_size: i64) -> Result<()> {
        ledger::record_size(self.pool, session_id, position, file_size).await
    }

    pub async fn mark_own(&self, session_id: &str) -> Result<()> {
        ledger::mark_own(self.pool, session_id).await
    }

    pub async fn start_run(&self, r: &ledger::RunStart<'_>) -> Result<i64> {
        ledger::start_run(self.pool, r).await
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn finish_run(&self, run: i64, outcome: &str, review_session_id: Option<&str>, created: i64, evidence_added: i64, detail: Option<&str>) -> Result<()> {
        ledger::finish_run(self.pool, run, outcome, review_session_id, created, evidence_added, detail).await
    }

    pub async fn create_suggestion(&self, ws: &Path, roots: &crate::skills::LibraryRoots, s: &NewSuggestion) -> Result<i64> {
        suggestions::create(self.pool, ws, roots, s).await
    }

    pub async fn add_evidence(&self, id: i64, ev: &NewEvidence) -> Result<()> {
        suggestions::add_evidence(self.pool, id, ev).await
    }

    pub async fn revise(&self, ws: &Path, roots: &crate::skills::LibraryRoots, id: i64, s: &NewSuggestion) -> Result<i64> {
        suggestions::revise(self.pool, ws, roots, id, s).await
    }

    pub async fn record_candidate(&self, name: &str, description: &str, skill: Option<&str>, ev: &CandidateEvidence) -> Result<Recorded> {
        candidates::record(self.pool, name, description, skill, ev).await
    }

    pub async fn candidate_evidence(&self, id: i64, ev: &CandidateEvidence) -> Result<Recorded> {
        candidates::add_evidence(self.pool, id, ev).await
    }

}
