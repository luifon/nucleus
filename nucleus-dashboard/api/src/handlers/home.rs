use axum::{
    extract::{rejection::JsonRejection, Path, Query, State},
    http::{header, HeaderMap, HeaderValue, StatusCode},
    response::{IntoResponse, Response},
    routing::{get, post},
    Json, Router,
};
use chrono::{NaiveDate, Utc};
use nucleus_core::{attention, claude_session::nucleus_tz, home};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sqlx::SqlitePool;
use std::{path::PathBuf, sync::Arc};
use ts_rs::TS;

pub struct HomeState {
    pub config: home::HomeConfig,
    pub sources: home::Sources,
    pub workspace: PathBuf,
    pub vault: PathBuf,
    pub ledger: Option<SqlitePool>,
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

fn ledger_error(error: anyhow::Error) -> HomeError {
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
    match super::tasks::cross_site_reason(headers) {
        Some(reason) => Err(HomeError(StatusCode::FORBIDDEN, reason)),
        None => Ok(()),
    }
}

impl HomeState {
    fn ledger(&self) -> Result<&SqlitePool, HomeError> {
        self.ledger.as_ref().ok_or_else(|| {
            HomeError(
                StatusCode::SERVICE_UNAVAILABLE,
                "Attention ledger is unavailable.".into(),
            )
        })
    }
}

pub fn mounted(state: Arc<HomeState>) -> Router {
    Router::new().nest("/api/home", router(state))
}

pub fn router(state: Arc<HomeState>) -> Router {
    Router::new()
        .route("/layout", get(layout))
        .route("/attention", get(queue).post(file))
        .route("/attention/{id}", post(edit))
        .route("/attention/{id}/history", get(history))
        .route("/calendar", get(calendar))
        .route("/calendar/accept", post(accept))
        .route("/study", get(study))
        .route("/vault", get(vault))
        .fallback(|| async { HomeError(StatusCode::NOT_FOUND, "Home route not found.".into()) })
        .layer(tower_http::set_header::SetResponseHeaderLayer::overriding(
            header::CACHE_CONTROL,
            HeaderValue::from_static("no-store"),
        ))
        .with_state(state)
}

async fn accept(
    State(state): State<Arc<HomeState>>,
    headers: HeaderMap,
    body: Result<Json<home::CalendarAccept>, JsonRejection>,
) -> ApiResult<Value> {
    same_origin(&headers)?;
    let Json(body) = body.map_err(|error| HomeError(error.status(), error.body_text()))?;
    match home::accept(&state.sources, body).await {
        Ok(reply) => Ok(Json(json!({"reply": reply}))),
        Err(error) if error.is::<home::AcceptRefused>() => {
            Err(HomeError(StatusCode::CONFLICT, error.to_string()))
        }
        Err(error) => Err(unavailable(error)),
    }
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

async fn queue(State(state): State<Arc<HomeState>>) -> ApiResult<home::AttentionHome> {
    let listing = attention::listing(state.ledger()?, true)
        .await
        .map_err(unavailable)?;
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
) -> ApiResult<attention::Item> {
    same_origin(&headers)?;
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
    Ok(Json(
        attention::add(state.ledger()?, input)
            .await
            .map_err(ledger_error)?,
    ))
}

async fn edit(
    State(state): State<Arc<HomeState>>,
    Path(id): Path<String>,
    headers: HeaderMap,
    payload: Result<Json<Value>, JsonRejection>,
) -> ApiResult<attention::Item> {
    same_origin(&headers)?;
    let Json(fields) = payload.map_err(|error| HomeError(error.status(), error.body_text()))?;
    let input = serde_json::from_value(fields.clone())
        .map_err(|error| HomeError(StatusCode::UNPROCESSABLE_ENTITY, error.to_string()))?;
    Ok(Json(
        attention::edit(state.ledger()?, &id, input, &fields)
            .await
            .map_err(ledger_error)?,
    ))
}

async fn history(
    State(state): State<Arc<HomeState>>,
    Path(id): Path<String>,
) -> ApiResult<attention::AttentionHistory> {
    let history = attention::history(state.ledger()?, &id)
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
        let app = mounted(Arc::new(HomeState {
            config: home::HomeConfig { widgets: vec![], recent_exclude_folders: vec![] },
            sources: home::Sources {
                warnings: vec![home::WidgetId::Calendars],
                ..Default::default()
            },
            workspace: root.path().to_owned(),
            vault: root.path().to_owned(),
            ledger: None,
        }));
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
    async fn queue_retries_filing_and_detects_stale_edits() {
        let root = tempfile::tempdir().unwrap();
        let ledger = attention::open(root.path()).await.unwrap();
        attention::add_category(&ledger, "Example").await.unwrap();
        let app = router(Arc::new(HomeState {
            config: home::HomeConfig::default(),
            sources: home::Sources::default(),
            workspace: root.path().to_owned(),
            vault: root.path().to_owned(),
            ledger: Some(ledger),
        }));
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
        let (retry_status, retry) = request(&app, "/attention", Some(file_body.clone())).await;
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
            "expected_updated_at":version, "status":"completed", "due_at":null, "planned_at":"2030-01-01"
        }))).await;
        assert_eq!(status, StatusCode::OK, "{saved}");
        assert_eq!(saved["planned_at"], "2030-01-01");
        assert!(saved["due_at"].is_null());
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
        let app = router(Arc::new(HomeState {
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
            ledger: None,
        }));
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
}
