//! "What needs you" (ADR-046): the code-built list of everything that waits
//! on the operator.
//!
//!   GET /needs-you/api/list — the list (`NeedsYouList`)
//!
//! Read-only. The list is built by `nucleus_core::needs_you` from each
//! source's store; every line and recommendation is code-written per item
//! kind, and each line links to the page where the operator acts on the
//! item. A source's own recommendation text (a suggestion's rationale) is
//! shown labelled, after the secret filter and the length cap. This route
//! takes no action: approve, accept and unlock happen on the item's own
//! page, under that page's rules (ADR-040 §6 covers them once it lands).

use axum::{extract::State, response::Json, Router};
use nucleus_core::needs_you::List;
use sqlx::SqlitePool;
use std::path::PathBuf;
use std::sync::Arc;

pub struct NeedsYouState {
    pub workspace_root: PathBuf,
    /// The reminders store; `None` when it could not be opened (reported as
    /// an unreadable source).
    pub reminders: Option<SqlitePool>,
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
    Json(reminders::needs_you::list(&s.workspace_root, s.reminders.clone()).await)
}

#[cfg(test)]
mod tests {
    use super::*;
    use nucleus_core::needs_you::Kind;

    #[tokio::test]
    async fn the_list_reads_every_source_and_links_each_line() {
        let dir = tempfile::tempdir().unwrap();
        let ws = dir.path().to_path_buf();
        let pool = reminders::store::open(&ws.join("reminders.db")).await.unwrap();
        let id = reminders::store::insert_with_channels(
            &pool,
            None,
            "body",
            "0 9 * * *",
            false,
            chrono::Utc::now(),
            &["discord-home".to_string()],
            "user",
            None,
            None,
            None,
            None,
        )
        .await
        .unwrap();
        // A delivery that used up its retries.
        for k in 0..reminders::store::MAX_ATTEMPTS {
            reminders::store::record_channel_fire(
                &pool,
                id,
                "discord-home",
                chrono::Utc::now() - chrono::Duration::minutes(10 - k),
                reminders::store::FireOutcome { success: false, msg_id: None, error: Some("boom") },
            )
            .await
            .unwrap();
        }

        let s = Arc::new(NeedsYouState { workspace_root: ws.clone(), reminders: Some(pool) });
        let Json(l) = list(State(s)).await;
        assert!(l.unreadable.is_empty(), "missing stores are empty, not unreadable: {:?}", l.unreadable);
        assert_eq!(l.lines.len(), 1);
        assert_eq!(l.lines[0].kind, Kind::FailedFire);
        assert_eq!(l.lines[0].route, format!("/reminders?reminder={id}"));

        // Reading needs no store to exist, and creates none.
        let empty = ws.join("empty");
        std::fs::create_dir_all(&empty).unwrap();
        let s = Arc::new(NeedsYouState { workspace_root: empty.clone(), reminders: None });
        let Json(l) = list(State(s)).await;
        assert!(l.lines.is_empty());
        assert_eq!(l.unreadable, vec!["reminders".to_string()]);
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
