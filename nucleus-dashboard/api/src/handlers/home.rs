use axum::{
    extract::{rejection::JsonRejection, Path, Query, State},
    http::{header, HeaderMap, HeaderValue, StatusCode},
    response::{IntoResponse, Response},
    Extension, Json, Router,
};
use chrono::{NaiveDate, Utc};
use nucleus_core::{
    attention::{
        self,
        remote::{Added, NotConfirmed, NotMade, Offline, Remote},
    },
    claude_session::nucleus_tz,
    home,
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sqlx::SqlitePool;
use std::{path::PathBuf, sync::Arc};
use ts_rs::TS;

use super::operator_gate::{ConfirmedRead, OperatorGate};
use crate::route_policy::{Method, Routes};

const PREFIX: &str = "/api/home";

pub struct HomeState {
    pub config: home::HomeConfig,
    pub sources: home::Sources,
    pub workspace: PathBuf,
    pub vault: PathBuf,
}

#[derive(Serialize, TS)]
#[ts(export)]
struct HomeLayout {
    widgets: Vec<home::HomeWidget>,
    warnings: Vec<home::WidgetId>,
    timezone: String,
    attention_colors: std::collections::BTreeMap<String, String>,
    calendar_colors: std::collections::BTreeMap<String, String>,
    study_title: String,
    study_link_label: String,
}

#[derive(Deserialize, TS)]
#[ts(export)]
struct FileAttention {
    #[ts(type = "string")]
    request_id: uuid::Uuid,
    title: String,
    category: String,
    description: Option<String>,
    planned_at: Option<String>,
    due_at: Option<String>,
    urgent: bool,
}

type ApiResult<T> = Result<Json<T>, HomeError>;

struct HomeError(StatusCode, String);

impl IntoResponse for HomeError {
    fn into_response(self) -> Response {
        (self.0, Json(json!({"error": self.1}))).into_response()
    }
}

fn unavailable(error: anyhow::Error) -> HomeError {
    tracing::warn!("home source unavailable: {error:#}");
    HomeError(
        StatusCode::SERVICE_UNAVAILABLE,
        "Source unavailable. Check the Home configuration and try refreshing.".into(),
    )
}

/// An error of the list on the homelab, by its outcome: not made because
/// the homelab was not reachable or failed (503), not confirmed (504: the
/// list shows whether it was made), or refused by the list's rules. The
/// homelab's refusals arrive as text, so they are recognised by the texts
/// of the local errors.
fn remote_error(error: anyhow::Error) -> HomeError {
    if error.is::<Offline>() || error.is::<NotMade>() {
        return HomeError(StatusCode::SERVICE_UNAVAILABLE, error.to_string());
    }
    if error.is::<NotConfirmed>() {
        return HomeError(StatusCode::GATEWAY_TIMEOUT, error.to_string());
    }
    let text = format!("{error:#}");
    let conflict = [attention::Conflict.to_string(), attention::FilingConflict.to_string()];
    if conflict.iter().any(|c| text.contains(c.as_str())) {
        return HomeError(StatusCode::CONFLICT, text);
    }
    if text.contains("task not found") {
        return HomeError(StatusCode::NOT_FOUND, "Task not found.".into());
    }
    if text.contains("category not found") {
        return HomeError(StatusCode::BAD_REQUEST, "Choose a category from the attention ledger.".into());
    }
    if text.starts_with("The homelab is not reachable") {
        return HomeError(StatusCode::SERVICE_UNAVAILABLE, text);
    }
    HomeError(StatusCode::BAD_REQUEST, text)
}

fn ledger_error(error: anyhow::Error) -> HomeError {
    if error.is::<attention::UnknownCategory>() {
        return HomeError(StatusCode::BAD_REQUEST, "Choose a category from the attention ledger.".into());
    }
    if error.is::<attention::Conflict>() || error.is::<attention::FilingConflict>() {
        return HomeError(StatusCode::CONFLICT, error.to_string());
    }
    if let Some(error) = error.downcast_ref::<sqlx::Error>() {
        return match error {
            sqlx::Error::RowNotFound => HomeError(StatusCode::NOT_FOUND, "Task not found.".into()),
            sqlx::Error::Database(error) if error.is_foreign_key_violation() => HomeError(
                StatusCode::BAD_REQUEST,
                "Choose a category from the attention ledger.".into(),
            ),
            _ => unavailable(anyhow::anyhow!("{error}")),
        };
    }
    HomeError(StatusCode::BAD_REQUEST, error.to_string())
}

fn same_origin(headers: &HeaderMap) -> Result<(), HomeError> {
    match super::same_origin::cross_site_reason(headers) {
        Some(reason) => Err(HomeError(StatusCode::FORBIDDEN, reason)),
        None => Ok(()),
    }
}

impl HomeState {
    fn ensure_attention(&self) -> Result<(), HomeError> {
        if !self.config.has(home::WidgetId::Attention) {
            return Err(HomeError(
                StatusCode::SERVICE_UNAVAILABLE,
                "Attention ledger is unavailable.".into(),
            ));
        }
        Ok(())
    }

    /// The list on the homelab, when `[needs_me] mode = "remote"`. Read for
    /// each request, so a switch of the mode needs no restart.
    fn remote(&self) -> Result<Option<Remote>, HomeError> {
        self.ensure_attention()?;
        Remote::for_workspace(&self.workspace).map_err(unavailable)
    }

    async fn read_ledger(&self, confirmed: bool) -> Result<Option<SqlitePool>, HomeError> {
        if confirmed {
            return self.ledger().await.map(Some);
        }
        self.ensure_attention()?;
        attention::open_existing(&self.workspace).await.map_err(unavailable)
    }

    pub(crate) async fn prepare_ledger(&self) {
        // In remote mode the local file is not opened at all; nor when the
        // settings cannot be read, as the mode is then unknown.
        match Remote::for_workspace(&self.workspace) {
            Ok(None) => {}
            Ok(Some(_)) => return,
            Err(error) => {
                tracing::warn!("nucleus-dashboard: the needs_me settings cannot be read; the list is not opened: {error:#}");
                return;
            }
        }
        if self.config.has(home::WidgetId::Attention) {
            match attention::open_existing(&self.workspace).await {
                Ok(Some(ledger)) => ledger.close().await,
                Ok(None) => {}
                Err(error) => tracing::warn!("nucleus-dashboard: cannot open attention ledger: {error:#}"),
            }
        }
    }

    async fn ledger(&self) -> Result<SqlitePool, HomeError> {
        self.ensure_attention()?;
        // A clone can replace the local DB, and promotion can change how
        // it must be opened. Resolve the local store for each request.
        attention::open(&self.workspace).await.map_err(unavailable)
    }
}

pub fn mounted(state: Arc<HomeState>, gate: Arc<OperatorGate>) -> Router {
    Router::new().nest(PREFIX, router(state, gate))
}

pub fn router(state: Arc<HomeState>, gate: Arc<OperatorGate>) -> Router {
    Routes::new(PREFIX, gate)
        .read(Method::Get, "/layout", layout)
        .read(Method::Get, "/attention", queue)
        .act(Method::Post, "/attention", file)
        .act(Method::Post, "/attention/{id}", edit)
        .read(Method::Get, "/attention/{id}/history", history)
        .read(Method::Get, "/calendar", calendar)
        .read(Method::Get, "/study", study)
        .read(Method::Get, "/vault", vault)
        .finish_with_not_found("Home route not found.")
        .layer(tower_http::set_header::SetResponseHeaderLayer::overriding(
            header::CACHE_CONTROL,
            HeaderValue::from_static("no-store"),
        ))
        .with_state(state)
}

async fn layout(State(state): State<Arc<HomeState>>) -> Json<HomeLayout> {
    Json(HomeLayout {
        widgets: state.config.widgets.clone(),
        warnings: state.sources.warnings.clone(),
        timezone: nucleus_tz().to_string(),
        attention_colors: state.sources.attention_colors.clone(),
        calendar_colors: state.sources.calendar_colors.clone(),
        study_title: state
            .sources
            .study_title
            .as_deref()
            .unwrap_or("Study progress")
            .to_owned(),
        study_link_label: state
            .sources
            .study_link_label
            .as_deref()
            .unwrap_or("Open study overview")
            .to_owned(),
    })
}

async fn queue(
    State(state): State<Arc<HomeState>>,
    confirmed: Option<Extension<ConfirmedRead>>,
) -> ApiResult<home::AttentionHome> {
    if let Some(remote) = state.remote()? {
        let (listing, origin, notes) = remote.listing(true).await.map_err(remote_error)?;
        return Ok(Json(home::attention_home_from(listing, origin, notes, Utc::now(), nucleus_tz())));
    }
    let listing = match state.read_ledger(confirmed.is_some()).await? {
        Some(pool) => attention::listing(&pool, true).await.map_err(unavailable)?,
        None => attention::Listing { categories: Vec::new(), items: Vec::new() },
    };
    Ok(Json(home::attention_home(
        listing,
        Utc::now(),
        nucleus_tz(),
    )))
}

async fn file(
    State(state): State<Arc<HomeState>>,
    headers: HeaderMap,
    Json(fields): Json<FileAttention>,
) -> Result<Response, HomeError> {
    same_origin(&headers)?;
    state.ensure_attention()?;
    let input = attention::NewItem {
        title: fields.title,
        category: fields.category,
        description: fields.description,
        source: "dashboard".into(),
        source_key: Some(fields.request_id.to_string()),
        source_url: None,
        planned_at: fields.planned_at,
        due_at: fields.due_at,
        urgent: Some(fields.urgent),
    };
    if let Some(remote) = state.remote()? {
        // 202: the homelab is not reachable; the task was written as an
        // offline note and is added when the note reaches the homelab.
        return Ok(match remote.add(input).await.map_err(remote_error)? {
            Added::Filed(item) => Json(item).into_response(),
            noted => (StatusCode::ACCEPTED, Json(noted.into_output())).into_response(),
        });
    }
    Ok(Json(
        attention::add(&state.ledger().await?, input)
            .await
            .map_err(ledger_error)?,
    )
    .into_response())
}

async fn edit(
    State(state): State<Arc<HomeState>>,
    Path(id): Path<String>,
    headers: HeaderMap,
    payload: Result<Json<Value>, JsonRejection>,
) -> ApiResult<attention::Item> {
    same_origin(&headers)?;
    state.ensure_attention()?;
    let Json(fields) = payload.map_err(|error| HomeError(error.status(), error.body_text()))?;
    let input = attention::Edit::parse(&fields)
        .map_err(|error| HomeError(StatusCode::UNPROCESSABLE_ENTITY, error.to_string()))?;
    if let Some(remote) = state.remote()? {
        let args = ["edit".to_owned(), "--from-dashboard".into(), id];
        let value = remote.write(&args, &fields.to_string()).await.map_err(remote_error)?;
        drop(input);
        return serde_json::from_value(value).map(Json).map_err(|e| unavailable(e.into()));
    }
    Ok(Json(
        attention::edit(&state.ledger().await?, &id, input, &fields, "dashboard")
            .await
            .map_err(ledger_error)?,
    ))
}

async fn history(
    State(state): State<Arc<HomeState>>,
    Path(id): Path<String>,
    confirmed: Option<Extension<ConfirmedRead>>,
) -> ApiResult<attention::AttentionHistory> {
    if let Some(remote) = state.remote()? {
        // The history keeps its origin, so the page can say it is the copy.
        let (history, _) = remote.history(&id).await.map_err(remote_error)?;
        return Ok(Json(home::project_history(history, nucleus_tz())));
    }
    let pool = state.read_ledger(confirmed.is_some()).await?
        .ok_or_else(|| HomeError(StatusCode::NOT_FOUND, "Attention item not found.".into()))?;
    let history = attention::history(&pool, &id)
        .await
        .map_err(ledger_error)?;
    Ok(Json(home::project_history(history, nucleus_tz())))
}

#[derive(Deserialize)]
struct CalendarQuery {
    date: NaiveDate,
    period: home::CalendarPeriod,
}

async fn calendar(
    State(state): State<Arc<HomeState>>,
    Query(q): Query<CalendarQuery>,
) -> ApiResult<home::Calendar> {
    Ok(Json(
        home::calendar(&state.sources, q.date, q.period, nucleus_tz())
            .await
            .map_err(unavailable)?,
    ))
}

async fn study(State(state): State<Arc<HomeState>>) -> ApiResult<home::StudyProgress> {
    Ok(Json(
        home::study(&state.sources).await.map_err(unavailable)?,
    ))
}

async fn vault(State(state): State<Arc<HomeState>>) -> ApiResult<home::VaultHome> {
    let now = Utc::now();
    Ok(Json(
        home::vault_home(
            &state.vault,
            &state.workspace,
            &state.sources,
            &state.config,
            now,
            now.with_timezone(&nucleus_tz()).date_naive(),
        )
        .await
        .map_err(unavailable)?,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{
        body::{to_bytes, Body},
        http::Request,
    };
    use tower::ServiceExt;

    fn open_gate() -> Arc<OperatorGate> {
        Arc::new(OperatorGate::open_for_tests())
    }

    async fn request(app: &Router, path: &str, body: Option<Value>) -> (StatusCode, Value) {
        let request = Request::builder()
            .uri(path)
            .method(if body.is_some() { "POST" } else { "GET" })
            .header("content-type", "application/json")
            .body(body.map_or_else(Body::empty, |body| Body::from(body.to_string())))
            .unwrap();
        let response = app.clone().oneshot(request).await.unwrap();
        let status = response.status();
        let bytes = to_bytes(response.into_body(), 1024 * 1024).await.unwrap();
        (status, serde_json::from_slice(&bytes).unwrap())
    }

    #[tokio::test]
    async fn mounted_home_disables_caching_on_success_and_errors() {
        let root = tempfile::tempdir().unwrap();
        let app = mounted(
            Arc::new(HomeState {
                config: home::HomeConfig { widgets: vec![], recent_exclude_folders: vec![] },
                sources: home::Sources {
                    warnings: vec![home::WidgetId::Calendars],
                    ..Default::default()
                },
                workspace: root.path().to_owned(),
                vault: root.path().to_owned(),
            }),
            open_gate(),
        );
        for (path, status) in [
            ("/api/home/layout", StatusCode::OK),
            ("/api/home/attention", StatusCode::SERVICE_UNAVAILABLE),
            (
                "/api/home/calendar?date=unknown&period=week",
                StatusCode::BAD_REQUEST,
            ),
            ("/api/home/study", StatusCode::SERVICE_UNAVAILABLE),
            ("/api/home/missing", StatusCode::NOT_FOUND),
        ] {
            let response = app
                .clone()
                .oneshot(Request::get(path).body(Body::empty()).unwrap())
                .await
                .unwrap();
            assert_eq!(response.status(), status, "{path}");
            assert_eq!(
                response.headers()[header::CACHE_CONTROL],
                "no-store",
                "{path}"
            );
        }
        let (_, layout) = request(&app, "/api/home/layout", None).await;
        assert_eq!(layout["widgets"], json!([]));
        assert_eq!(layout["warnings"], json!(["calendars"]));
    }

    #[tokio::test]
    async fn open_attention_reads_leave_an_absent_database_absent() {
        let root = tempfile::tempdir().unwrap();
        let state = Arc::new(HomeState {
            config: home::HomeConfig::default(),
            sources: home::Sources::default(),
            workspace: root.path().to_owned(),
            vault: root.path().to_owned(),
        });
        let gate = Arc::new(OperatorGate::new(nucleus_core::config::OperatorAuthConfig {
            reads: nucleus_core::config::DashboardReads::Open,
            ..Default::default()
        }));
        let app = router(state, gate);
        let (status, _) = request(&app, "/attention", None).await;
        assert_eq!(status, StatusCode::OK);
        let (status, _) = request(&app, "/attention/scratch/history", None).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert!(!root.path().join("memory/attention.db").exists());
    }

    #[tokio::test]
    async fn first_open_home_requests_migrate_the_legacy_ledger() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("memory/attention.db");
        let legacy = nucleus_core::db::open(&path).await.unwrap();
        nucleus_core::migrate::migrate_steps(&legacy, &attention::SCHEMA.migrations[..2])
            .await
            .unwrap();
        sqlx::query("INSERT INTO categories (name) VALUES ('Legacy')")
            .execute(&legacy)
            .await
            .unwrap();
        legacy.close().await;

        let app = router(
            Arc::new(HomeState {
                config: home::HomeConfig::default(),
                sources: home::Sources::default(),
                workspace: root.path().to_owned(),
                vault: root.path().to_owned(),
            }),
            open_gate(),
        );
        let (first, second) = tokio::join!(
            request(&app, "/attention", None),
            request(&app, "/attention", None),
        );
        for (status, body) in [first, second] {
            assert_eq!(status, StatusCode::OK, "{body}");
            assert_eq!(body["categories"], json!(["Legacy"]));
        }
        let db = nucleus_core::db::open_read_only(&path).await.unwrap();
        let versions: Vec<i64> = sqlx::query_scalar("SELECT version FROM schema_migrations ORDER BY version")
            .fetch_all(&db)
            .await
            .unwrap();
        assert_eq!(versions, attention::SCHEMA.versions());
    }

    #[tokio::test]
    async fn queue_retries_filing_and_detects_stale_edits() {
        let root = tempfile::tempdir().unwrap();
        std::fs::write(root.path().join("nucleus.toml"), "[swarm]\nenabled = false").unwrap();
        let ledger = attention::open(root.path()).await.unwrap();
        attention::add_category(&ledger, "Example").await.unwrap();
        let app = router(
            Arc::new(HomeState {
                config: home::HomeConfig::default(),
                sources: home::Sources::default(),
                workspace: root.path().to_owned(),
                vault: root.path().to_owned(),
            }),
            open_gate(),
        );
        let (_, layout) = request(&app, "/layout", None).await;
        assert_eq!(layout["widgets"][0]["id"], "attention");
        assert_eq!(layout["study_title"], "Study progress");
        let file_body = json!({
            "request_id": uuid::Uuid::new_v4(), "title": "Review sample",
            "category": "Example", "due_at": "2000-01-01", "urgent": false
        });
        let cross_site = Request::post("/attention")
            .header("content-type", "application/json")
            .header("sec-fetch-site", "cross-site")
            .body(Body::from(file_body.to_string()))
            .unwrap();
        assert_eq!(
            app.clone().oneshot(cross_site).await.unwrap().status(),
            StatusCode::FORBIDDEN
        );
        let (status, filed) = request(&app, "/attention", Some(file_body.clone())).await;
        assert_eq!(status, StatusCode::OK, "{filed}");
        let mut retry_body = file_body.clone();
        retry_body["category"] = json!("example");
        let (retry_status, retry) = request(&app, "/attention", Some(retry_body)).await;
        assert_eq!(retry["category"], "Example");
        let mut revised = file_body.clone();
        revised["title"] = json!("Revised sample title");
        let (status, rejected) = request(&app, "/attention", Some(revised)).await;
        assert_eq!(status, StatusCode::CONFLICT);
        assert!(rejected["error"]
            .as_str()
            .unwrap()
            .contains("different details"));
        assert_eq!(retry_status, StatusCode::OK);
        assert_eq!(retry["id"], filed["id"]);
        let id = filed["id"].as_str().unwrap();
        let path = format!("/attention/{id}");
        let version = &filed["updated_at"];
        let (_, before) = request(&app, "/attention", None).await;
        assert_eq!(before["overdue"], 1);
        assert_eq!(before["categories"], json!(["Example"]));
        let (status, _) = request(&app, &path, Some(json!({"status":"completed"}))).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
        let (status, saved) = request(&app, &path, Some(json!({
            "expected_updated_at":version, "status":"completed", "due_at":null, "planned_at":"2030-01-01",
            "title":"Updated sample", "description":"Sample details", "source_url":"https://example.invalid"
        }))).await;
        assert_eq!(status, StatusCode::OK, "{saved}");
        assert_eq!(saved["planned_at"], "2030-01-01");
        assert!(saved["due_at"].is_null());
        assert_eq!(saved["title"], "Updated sample");
        assert_eq!(saved["description"], "Sample details");
        assert_eq!(saved["source_url"], "https://example.invalid");
        let (status, retry_after_edit) = request(&app, "/attention", Some(file_body)).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(retry_after_edit["id"], id);
        assert_eq!(retry_after_edit["status"], "completed");
        let (status, _) = request(
            &app,
            &path,
            Some(json!({
                "expected_updated_at":version, "status":"cancelled"
            })),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT);
        let (_, after) = request(&app, "/attention", None).await;
        assert_eq!(after["rows"][0]["item"]["status"], "completed");
        assert_eq!(after["overdue"], 0);
        assert_eq!(after["attention"], json!([]));
        let (_, history) = request(&app, &format!("{path}/history"), None).await;
        assert_eq!(history["events"].as_array().unwrap().len(), 2);
        assert_eq!(history["events"][1]["detail"]["actor"], "dashboard");
        assert_eq!(
            history["events"][1]["detail"]["changes"]["title"],
            json!({"old": "Review sample", "new": "Updated sample"})
        );
    }

    #[tokio::test]
    async fn vault_uses_widget_filters_and_excludes_private_notes() {
        let root = tempfile::tempdir().unwrap();
        let notes = root.path().join("0-Inbox");
        std::fs::create_dir_all(&notes).unwrap();
        std::fs::write(
            notes.join("sample.md"),
            "---\ntitle: Stable example\n---\nSummary.",
        )
        .unwrap();
        std::fs::write(notes.join("credentials.md"), "Excluded example.").unwrap();
        let other = root.path().join("1-Main-Notes");
        std::fs::create_dir_all(&other).unwrap();
        std::fs::write(other.join("other.md"), "Other example.").unwrap();
        let app = router(
            Arc::new(HomeState {
                config: home::HomeConfig {
                    widgets: vec![home::HomeWidget {
                        id: home::WidgetId::RecentNotes,
                        filters: vec!["0-Inbox".to_owned()],
                    }],
                    recent_exclude_folders: vec![],
                },
                sources: home::Sources {
                    study_title: Some("Course tracker".into()),
                    study_link_label: Some("Open course notes".into()),
                    ..Default::default()
                },
                workspace: root.path().to_owned(),
                vault: root.path().to_owned(),
            }),
            open_gate(),
        );
        let (_, layout) = request(&app, "/layout", None).await;
        assert_eq!(layout["study_title"], "Course tracker");
        assert_eq!(layout["study_link_label"], "Open course notes");
        let (status, data) = request(&app, "/vault", None).await;
        assert_eq!(status, StatusCode::OK, "{data}");
        assert_eq!(
            data["recent"],
            json!([{"title":"Stable example", "path":"0-Inbox/sample.md"}])
        );
    }

    /// ADR-051, "One list on the homelab": with the homelab unreachable the
    /// queue comes from the copy and says so, a filed task is written as an
    /// offline note (202) and shown apart from the list, and an edit is
    /// refused with the plain message. The local file is never created.
    #[tokio::test]
    async fn an_offline_homelab_shows_the_copy_writes_a_note_and_refuses_edits() {
        use std::os::unix::fs::PermissionsExt;
        let root = tempfile::tempdir().unwrap();
        let sync = root.path().join("vault/.needs-me");
        std::fs::create_dir_all(root.path().join("vault/0-Inbox")).unwrap();
        let ssh = root.path().join("ssh");
        std::fs::write(&ssh, "#!/bin/sh\necho 'ssh: Could not resolve hostname' >&2\nexit 255\n").unwrap();
        std::fs::set_permissions(&ssh, std::fs::Permissions::from_mode(0o755)).unwrap();
        std::fs::write(
            root.path().join("nucleus.toml"),
            format!(
                "[needs_me]\nmode = \"remote\"\nssh_host = \"h\"\nprogram = \"/needs-me\"\nsync_dir = \"{}\"\nssh_program = \"{}\"\ncall_timeout_secs = 2\nconnect_timeout_secs = 1\n",
                sync.display(),
                ssh.display()
            ),
        )
        .unwrap();
        let homelab = attention::open_file(&root.path().join("homelab/attention.db"), true).await.unwrap();
        attention::add_category(&homelab, "Example").await.unwrap();
        attention::add(&homelab, serde_json::from_value(json!({"category":"Example","title":"On the list","source":"cli"})).unwrap())
            .await
            .unwrap();
        let dir = attention::snapshot::SyncDir::new(&sync);
        attention::snapshot::publish(&homelab, &dir, Utc::now(), chrono::TimeDelta::hours(1)).await.unwrap();
        let state = Arc::new(HomeState {
            config: home::HomeConfig::default(),
            sources: home::Sources::default(),
            workspace: root.path().to_owned(),
            vault: root.path().to_owned(),
        });
        state.prepare_ledger().await;
        let app = router(state, open_gate());
        let file_body = json!({
            "request_id": uuid::Uuid::new_v4(), "title": "Filed offline",
            "category": "Example", "urgent": false
        });
        let (status, noted) = request(&app, "/attention", Some(file_body)).await;
        assert_eq!(status, StatusCode::ACCEPTED, "{noted}");
        let file = noted["offline_note"]["file"].as_str().unwrap();
        let text = std::fs::read_to_string(root.path().join("vault/0-Inbox/Needs-me").join(file)).unwrap();
        assert!(text.contains("# Filed offline") && text.contains("- Category: Example"), "{text}");
        let (status, queue) = request(&app, "/attention", None).await;
        assert_eq!(status, StatusCode::OK, "{queue}");
        assert_eq!(queue["origin"]["source"], "snapshot");
        assert!(queue["origin"]["taken_at"].is_string());
        assert_eq!(queue["rows"].as_array().unwrap().len(), 1, "the note is not in the list");
        assert_eq!(queue["notes"]["label"], "offline notes, not yet on the list");
        assert_eq!(queue["notes"]["notes"][0]["title"], "Filed offline");
        let id = queue["rows"][0]["item"]["id"].as_str().unwrap().to_owned();
        let edit = json!({"expected_updated_at": queue["rows"][0]["item"]["updated_at"], "status": "completed"});
        let (status, refused) = request(&app, &format!("/attention/{id}"), Some(edit)).await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
        let error = refused["error"].as_str().unwrap();
        assert!(error.contains("The change was not made") && error.contains("Do it again when the homelab is back."), "{error}");
        // The history read from the copy says so too.
        let (status, history) = request(&app, &format!("/attention/{id}/history"), None).await;
        assert_eq!(status, StatusCode::OK, "{history}");
        assert_eq!(history["origin"]["source"], "snapshot");
        assert!(!root.path().join("memory/attention.db").exists());
    }

    /// Settings that cannot be read leave the mode unknown: the dashboard
    /// does not open (or create, or migrate) the local list at start.
    #[tokio::test]
    async fn unreadable_needs_me_settings_never_open_the_local_list() {
        let root = tempfile::tempdir().unwrap();
        std::fs::write(root.path().join("nucleus.toml"), "[\"needs\\u005fme\"]\nmode = \"remote\"\n[broken\n").unwrap();
        let state = HomeState {
            config: home::HomeConfig::default(),
            sources: home::Sources::default(),
            workspace: root.path().to_owned(),
            vault: root.path().to_owned(),
        };
        state.prepare_ledger().await;
        assert!(!root.path().join("memory/attention.db").exists());
    }
}
