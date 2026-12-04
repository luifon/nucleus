use axum::{
    extract::{rejection::JsonRejection, Path, Query, State},
    http::{header, HeaderMap, HeaderValue, StatusCode},
    response::{IntoResponse, Response},
    Extension, Json, Router,
};
use chrono::{NaiveDate, Utc};
use nucleus_core::{
    attention,
    claude_session::nucleus_tz,
    home,
    swarm::{forward, role},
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

type ForwardResult = Result<forward::Outcome, forward::ForwardError>;
type ForwardFuture = std::pin::Pin<Box<dyn std::future::Future<Output = ForwardResult> + Send>>;

#[derive(Clone)]
struct LedgerForwarder(fn(PathBuf, forward::Command, Vec<String>, String) -> ForwardFuture);

impl Default for LedgerForwarder {
    fn default() -> Self {
        Self(|workspace, command, args, stdin| {
            Box::pin(async move {
                // Each HTTP attempt has its own forwarding ID. The primary's
                // filing receipt compares retries using the form's request ID.
                let id = uuid::Uuid::new_v4().simple().to_string();
                forward::send_typed(&workspace, &id, command, &args, Some(stdin))
                    .await
                    .map(|answer| answer.outcome)
            })
        })
    }
}

impl LedgerForwarder {
    async fn write(
        &self,
        workspace: &std::path::Path,
        command: forward::Command,
        args: Vec<String>,
        fields: &impl Serialize,
    ) -> ApiResult<attention::Item> {
        let stdin = serde_json::to_string(fields).map_err(|error| unavailable(error.into()))?;
        let outcome = (self.0)(workspace.to_owned(), command, args, stdin)
            .await
            .map_err(|error| {
                tracing::warn!("Home attention forwarding failed: {error}");
                let message = match error {
                    forward::ForwardError::UnknownCaller(_)
                    | forward::ForwardError::NotForwardable { .. }
                    | forward::ForwardError::Chained => {
                        "This dashboard process cannot forward attention writes. Open Home on the primary."
                    }
                    forward::ForwardError::InProgress(_)
                    | forward::ForwardError::OutcomeUnknown { .. } => {
                        "The primary may have saved this change. Check the ledger on the primary before retrying."
                    }
                    _ => "Could not reach the primary to save this change. Try again when the primary is available.",
                };
                HomeError(StatusCode::SERVICE_UNAVAILABLE, message.into())
            })?;
        if outcome.code == 0 && !outcome.cut {
            return serde_json::from_str(&outcome.stdout)
                .map(Json)
                .map_err(|error| unavailable(error.into()));
        }
        for message in [
            attention::Conflict.to_string(),
            attention::FilingConflict.to_string(),
        ] {
            if outcome
                .stderr
                .lines()
                .any(|line| line.trim().strip_prefix("Error: ") == Some(message.as_str()))
            {
                return Err(HomeError(StatusCode::CONFLICT, message));
            }
        }
        tracing::warn!(
            "Home attention write rejected by primary: {}",
            outcome.stderr.trim()
        );
        Err(HomeError(
            StatusCode::BAD_GATEWAY,
            "Could not confirm the change on the primary. Check the ledger on the primary before retrying.".into(),
        ))
    }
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
    fn ensure_attention(&self) -> Result<(), HomeError> {
        if !self.config.has(home::WidgetId::Attention) {
            return Err(HomeError(
                StatusCode::SERVICE_UNAVAILABLE,
                "Attention ledger is unavailable.".into(),
            ));
        }
        Ok(())
    }

    async fn read_ledger(&self, confirmed: bool) -> Result<Option<SqlitePool>, HomeError> {
        if confirmed {
            return self.ledger().await.map(Some);
        }
        self.ensure_attention()?;
        attention::open_existing(&self.workspace).await.map_err(unavailable)
    }

    pub(crate) async fn prepare_ledger(&self) {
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
    router_with_forwarder(state, gate, LedgerForwarder::default())
}

fn router_with_forwarder(
    state: Arc<HomeState>,
    gate: Arc<OperatorGate>,
    forwarder: LedgerForwarder,
) -> Router {
    Routes::new(PREFIX, gate)
        .read(Method::Get, "/layout", layout)
        .read(Method::Get, "/attention", queue)
        .forwarded_act(Method::Post, "/attention", file)
        .forwarded_act(Method::Post, "/attention/{id}", edit)
        .read(Method::Get, "/attention/{id}/history", history)
        .read(Method::Get, "/calendar", calendar)
        .read(Method::Get, "/study", study)
        .read(Method::Get, "/vault", vault)
        .finish_with_not_found("Home route not found.")
        .layer(tower_http::set_header::SetResponseHeaderLayer::overriding(
            header::CACHE_CONTROL,
            HeaderValue::from_static("no-store"),
        ))
        .layer(Extension(forwarder))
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
    Extension(forwarder): Extension<LedgerForwarder>,
    headers: HeaderMap,
    Json(fields): Json<FileAttention>,
) -> ApiResult<attention::Item> {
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
    if role::shared_writes(&state.workspace).is_err() {
        return forwarder
            .write(
                &state.workspace,
                forward::Command::AttentionAdd,
                vec![],
                &input,
            )
            .await;
    }
    Ok(Json(
        attention::add(&state.ledger().await?, input)
            .await
            .map_err(ledger_error)?,
    ))
}

async fn edit(
    State(state): State<Arc<HomeState>>,
    Extension(forwarder): Extension<LedgerForwarder>,
    Path(id): Path<String>,
    headers: HeaderMap,
    payload: Result<Json<Value>, JsonRejection>,
) -> ApiResult<attention::Item> {
    same_origin(&headers)?;
    state.ensure_attention()?;
    let Json(fields) = payload.map_err(|error| HomeError(error.status(), error.body_text()))?;
    let input = attention::Edit::parse(&fields)
        .map_err(|error| HomeError(StatusCode::UNPROCESSABLE_ENTITY, error.to_string()))?;
    if role::shared_writes(&state.workspace).is_err() {
        return forwarder
            .write(
                &state.workspace,
                forward::Command::AttentionEdit,
                vec!["--from-dashboard".into(), "--".into(), id],
                &fields,
            )
            .await;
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
        let gate = Arc::new(OperatorGate::new(nucleus_core::config::ApprovalsDashboardConfig {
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
    async fn worker_home_filing_and_edit_use_primary_without_writing_replica() {
        let root = tempfile::tempdir().unwrap();
        let primary_path = root.path().join("primary");
        let worker_path = root.path().join("worker");
        let primary = attention::open(&primary_path).await.unwrap();
        attention::add_category(&primary, "Example").await.unwrap();
        let replica_seed = root.path().join("seed");
        let seed = attention::open(&replica_seed).await.unwrap();
        attention::add_category(&seed, "Example").await.unwrap();
        let local = attention::add(
            &seed,
            serde_json::from_value(json!({
                "category": "Example", "title": "Replica fixture", "source": "fixture"
            }))
            .unwrap(),
        )
        .await
        .unwrap();
        std::fs::create_dir_all(worker_path.join("memory")).unwrap();
        // Snapshot the committed fixture, including pages still in its WAL.
        let replica_db = worker_path.join(attention::SCHEMA.db);
        sqlx::query("VACUUM INTO ?1")
            .bind(replica_db.to_str().unwrap())
            .execute(&seed)
            .await
            .unwrap();
        seed.close().await;
        let key = swarm_proto::keys::SigningKey::from_pkcs8(
            &swarm_proto::keys::SigningKey::generate().unwrap(),
        )
        .unwrap();
        std::fs::write(worker_path.join("nucleus.toml"), format!(
            "[swarm]\nenabled = true\ndecider_key = {:?}\n[nodes]\nname = \"worker\"\n[instance]\ntest = true\n",
            key.public_key_b64(),
        )).unwrap();
        let answer = swarm_proto::wire::Answer {
            push_receipts: vec![],
            history: vec![],
            observations: vec![],
            to: "worker".into(),
            seq: 1,
            instance_kind: swarm_proto::wire::InstanceKind::Test,
            primary: Some("primary".into()),
            term: 1,
            validity_ms: 10_000,
            list_version: "fixture".into(),
            nodes: vec![],
            as_of_wall: 0,
            note: None,
            broker_nonce: None,
        };
        role::store(
            &worker_path,
            &role::StoredAnswer {
                format: role::ANSWER_FORMAT,
                answer: swarm_proto::wire::seal(&key, &answer),
                sent_at_boot_ms: 0,
                boot_id: "fixture".into(),
                sent_at_wall: 0,
                received_at_wall: 0,
                highest_term: 1,
                named_since_boot_ms: None,
                named_term: None,
            },
        )
        .unwrap();
        assert_eq!(forward::named_primary(&worker_path).unwrap(), "primary");
        let replica = attention::open(&worker_path).await.unwrap();

        let state = Arc::new(HomeState {
            config: home::HomeConfig::default(),
            sources: home::Sources::default(),
            workspace: worker_path,
            vault: root.path().to_owned(),
        });
        // Substitute the network boundary and run the same ledger operations
        // as needs-me on a separate primary database.
        let reachable = LedgerForwarder(|workspace, command, args, stdin| {
            Box::pin(async move {
                let primary = attention::open(&workspace.with_file_name("primary"))
                    .await
                    .unwrap();
                let fields: Value = serde_json::from_str(&stdin).unwrap();
                let item = match command {
                    forward::Command::AttentionAdd => {
                        assert!(args.is_empty());
                        attention::add(&primary, serde_json::from_value(fields).unwrap()).await
                    }
                    forward::Command::AttentionEdit => {
                        assert_eq!(args.len(), 3);
                        assert_eq!(args[..2], ["--from-dashboard", "--"]);
                        attention::edit(
                            &primary,
                            &args[2],
                            attention::Edit::parse(&fields).unwrap(),
                            &fields,
                            "dashboard",
                        )
                        .await
                    }
                    other => panic!("unexpected forwarded command {other:?}"),
                }
                .unwrap();
                Ok(forward::Outcome {
                    code: 0,
                    stdout: serde_json::to_string(&item).unwrap(),
                    stderr: String::new(),
                    cut: false,
                })
            })
        });
        let filing = json!({
            "request_id": uuid::Uuid::new_v4(), "title": "Review sample",
            "category": "Example", "due_at": "2030-1-2", "urgent": false
        });
        let locked = router_with_forwarder(
            state.clone(),
            Arc::new(super::super::operator_gate::locked_for_tests(root.path())),
            reachable.clone(),
        );
        let (status, _) = request(&locked, "/attention", Some(filing.clone())).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        let app = router_with_forwarder(state.clone(), open_gate(), reachable);
        let (status, filed) = request(&app, "/attention", Some(filing.clone())).await;
        assert_eq!(status, StatusCode::OK, "{filed}");
        assert_eq!(filed["due_at"], "2030-01-02");
        let id = filed["id"].as_str().unwrap();
        let path = format!("/attention/{id}");
        let edit = json!({
            "expected_updated_at": filed["updated_at"], "status": "completed",
            "title": "Forwarded title", "description": "Forwarded description",
            "source_url": "https://example.invalid/forwarded"
        });
        let (status, edited) = request(&app, &path, Some(edit.clone())).await;
        assert_eq!(status, StatusCode::OK, "{edited}");
        let listing = attention::listing(&primary, true).await.unwrap();
        assert_eq!(listing.items.len(), 1);
        assert_eq!(listing.items[0].status, "completed");
        for field in ["title", "description", "source_url"] {
            assert_eq!(edited[field], edit[field]);
            assert_eq!(serde_json::to_value(&listing.items[0]).unwrap()[field], edit[field]);
        }
        let history = attention::history(&primary, id).await.unwrap();
        assert_eq!(history.events[1].detail["actor"], "dashboard");
        assert_eq!(history.events[1].occurred_at, edited["updated_at"]);
        assert_eq!(history.events[1].detail["changes"]["title"], json!({
            "old": "Review sample", "new": "Forwarded title"
        }));
        let listing = attention::listing(&replica, true).await.unwrap();
        assert_eq!(listing.items.len(), 1);
        assert_eq!(listing.items[0].id, local.id);
        assert_eq!(listing.items[0].status, "open");
        let (status, queue) = request(&app, "/attention", None).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(queue["rows"][0]["item"]["id"], local.id);

        let offline = LedgerForwarder(|_, _, _, _| {
            Box::pin(async {
                Err(forward::ForwardError::Unreachable {
                    primary: "primary".into(),
                    why: "connection refused".into(),
                })
            })
        });
        let app = router_with_forwarder(state, open_gate(), offline);
        let mut new_filing = filing;
        new_filing["request_id"] = json!(uuid::Uuid::new_v4());
        for (path, fields) in [
            ("/attention".to_owned(), new_filing),
            (
                format!("/attention/{}", local.id),
                json!({
                    "expected_updated_at": local.updated_at, "status": "completed"
                }),
            ),
        ] {
            let (status, body) = request(&app, &path, Some(fields)).await;
            assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{body}");
            assert!(body["error"]
                .as_str()
                .unwrap()
                .contains("Could not reach the primary"));
        }
        let listing = attention::listing(&replica, true).await.unwrap();
        assert_eq!(listing.items.len(), 1);
        assert_eq!(listing.items[0].status, "open");
        let history = attention::history(&replica, &local.id).await.unwrap();
        assert_eq!(history.events.len(), 1);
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
}
