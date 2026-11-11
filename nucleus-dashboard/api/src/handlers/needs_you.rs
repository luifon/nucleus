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

use axum::{extract::State, response::Json, routing::get, Router};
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

pub fn router(state: Arc<NeedsYouState>) -> Router {
    Router::new().route("/list", get(list)).with_state(state)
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
        reminders::store::record_channel_fire(
            &pool,
            id,
            "discord-home",
            chrono::Utc::now(),
            reminders::store::FireOutcome { success: false, msg_id: None, error: Some("boom") },
        )
        .await
        .unwrap();
        reminders::store::bump_failure_streak(&pool, id).await.unwrap();

        let s = Arc::new(NeedsYouState { workspace_root: ws.clone(), reminders: Some(pool) });
        let Json(l) = list(State(s)).await;
        assert!(l.unreadable.is_empty(), "missing stores are empty, not unreadable: {:?}", l.unreadable);
        assert_eq!(l.lines.len(), 1);
        assert_eq!(l.lines[0].kind, Kind::FailedFire);
        assert_eq!(l.lines[0].route, format!("/reminders?reminder={id}"));

        // Reading needs no store to exist, and creates none.
        let s = Arc::new(NeedsYouState { workspace_root: ws.join("empty"), reminders: None });
        let Json(l) = list(State(s)).await;
        assert!(l.lines.is_empty());
        assert_eq!(l.unreadable, vec!["reminders".to_string()]);
    }
}
