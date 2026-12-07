//! "What needs you" (ADR-046): the code-built list of everything that waits
//! on the operator.
//!
//!   GET /needs-you/api/list — the list (`NeedsYouList`)
//!
//! Read-only. The list is built by `nucleus_core::needs_you` from each
//! source's store; every line and recommendation is code-written per item
//! kind, and each line links to the page where the operator acts on the
//! item. This route takes no action.

use axum::{extract::State, response::Json, Router};
use nucleus_core::needs_you::List;
use std::path::PathBuf;
use std::sync::Arc;

pub struct NeedsYouState {
    pub workspace_root: PathBuf,
}

/// Where this router is mounted.
pub const PREFIX: &str = "/needs-you/api";

/// The routes, each with its class (`crate::route_policy`).
pub fn router(state: Arc<NeedsYouState>, gate: Arc<super::operator_gate::OperatorGate>) -> Router {
    use crate::route_policy::{Method::Get, Routes};
    Routes::new(PREFIX, gate)
        .read(Get, "/list", list)
        .finish()
        .with_state(state)
}

async fn list(State(s): State<Arc<NeedsYouState>>) -> Json<List> {
    Json(nucleus_core::cmd::needs_you::list(&s.workspace_root).await)
}

#[cfg(test)]
mod tests {
    use super::*;
    use nucleus_core::needs_you::Kind;

    #[tokio::test]
    async fn the_list_reads_every_source_and_links_each_line() {
        let dir = tempfile::tempdir().unwrap();
        let ws = dir.path().to_path_buf();
        // A failed off-site run.
        use nucleus_core::backup_offsite::{self as offsite, Failure, KeyRefusal, Status, STATUS_VERSION};
        let pool = offsite::open(&ws).await.unwrap();
        let run = "2026-11-11T03:30:00+00:00";
        let status = Status {
            version: STATUS_VERSION,
            run_id: run.into(),
            finished_at: run.into(),
            failures: vec![Failure::KeyUnavailable { reason: KeyRefusal::Missing }],
            size: None,
            repositories: 1,
            copied: 0,
        };
        let now = chrono::DateTime::parse_from_rfc3339("2026-11-11T04:00:00Z").unwrap().with_timezone(&chrono::Utc);
        offsite::observe(&pool, Some(&status), now, chrono::Duration::hours(30)).await.unwrap();
        pool.close().await;
        let opened = offsite::open_items(&ws).await.unwrap()[0].id;

        let s = Arc::new(NeedsYouState { workspace_root: ws.clone() });
        let Json(l) = list(State(s)).await;
        assert!(l.unreadable.is_empty(), "missing stores are empty, not unreadable: {:?}", l.unreadable);
        assert_eq!(l.lines.len(), 1);
        assert_eq!(l.lines[0].kind, Kind::Backup);
        assert_eq!(l.lines[0].number, opened);

        // Reading needs no store to exist, and creates none.
        let empty = ws.join("empty");
        std::fs::create_dir_all(&empty).unwrap();
        let s = Arc::new(NeedsYouState { workspace_root: empty.clone() });
        let Json(l) = list(State(s)).await;
        assert!(l.lines.is_empty());
        assert!(l.unreadable.is_empty());
        let created: Vec<_> = walk(&empty);
        assert!(created.is_empty(), "a read created {created:?}");
    }


    /// Every file and directory under `dir`.
    fn walk(dir: &std::path::Path) -> Vec<std::path::PathBuf> {
        let mut out = Vec::new();
        for e in std::fs::read_dir(dir).unwrap() {
            let p = e.unwrap().path();
            if p.is_dir() {
                out.extend(walk(&p));
            }
            out.push(p);
        }
        out
    }
}
