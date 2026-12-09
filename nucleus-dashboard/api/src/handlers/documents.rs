//! Documents surface (ADR-018) — read-only viewer over the local document
//! library. The library is OWNED by the whatsapp package (TS writes
//! memory/documents.db + memory/documents/); this handler opens the DB
//! read-only (`db::open_read_only`, never `db::open` — create_if_missing
//! would conjure an empty foreign-owned DB) and exposes:
//!
//!   GET /documents/api/list   — active documents, newest first
//!   GET /documents/api/audit  — recent library events (LEFT JOIN names)
//!
//! No mutation endpoints — the docstore owns all writes. Deliberately,
//! dashboard views do NOT bump retrieve_count: only WhatsApp deliveries
//! count as retrievals (the manifest's "retrieved" column means "sent to
//! the operator", not "looked at").
//!
//! File delivery checks the active document row before reading its bytes.
//! `GET /documents/files/{file}` is a read route like the list (ADR-052,
//! ninth round): it no longer needs the browser's unlock.


use axum::{
    body::Body,
    extract::{Path, Request, State},
    http::{StatusCode, header},
    response::{IntoResponse, Json},
    Router,
};
use serde::Serialize;
use sqlx::SqlitePool;
use std::sync::Arc;
use tower::ServiceExt;
use tower_http::{services::ServeDir, set_header::SetResponseHeaderLayer};

pub struct DocumentsState {
    pub pool: SqlitePool,
    pub root: std::path::PathBuf,
}

/// Where this router is mounted.
pub const PREFIX: &str = "/documents/api";

/// The routes, each with its class (`crate::route_policy`).
pub fn router(state: Arc<DocumentsState>, gate: Arc<super::operator_gate::OperatorGate>) -> Router {
    use crate::route_policy::{Method::Get, Routes};
    Routes::new(PREFIX, gate)
        .read(Get, "/list", list)
        .read(Get, "/audit", audit)
        .finish()
        .with_state(state)
}

pub const FILES_PREFIX: &str = "/documents/files";

pub fn files_router(
    state: Option<Arc<DocumentsState>>,
    gate: Arc<super::operator_gate::OperatorGate>,
) -> Router {
    use crate::route_policy::{Method::Get, Routes};
    Routes::new(FILES_PREFIX, gate)
        .read(Get, "/{file}", file)
        .finish()
        .layer(SetResponseHeaderLayer::overriding(header::CACHE_CONTROL, axum::http::HeaderValue::from_static("no-store")))
        .layer(SetResponseHeaderLayer::overriding(header::X_CONTENT_TYPE_OPTIONS, axum::http::HeaderValue::from_static("nosniff")))
        .with_state(state)
}

async fn file(
    State(s): State<Option<Arc<DocumentsState>>>,
    Path(name): Path<String>,
    mut request: Request,
) -> Result<axum::response::Response, DocumentsError> {
    let Some(s) = s else { return Ok(StatusCode::NOT_FOUND.into_response()); };
    let Some((id, ext)) = name.split_once('.') else { return Ok(StatusCode::NOT_FOUND.into_response()) };
    if nucleus_core::whatsapp_queue::document_filename(id, ext).as_deref() != Some(&name) {
        return Ok(StatusCode::NOT_FOUND.into_response());
    }
    let size: Option<i64> = sqlx::query_scalar("SELECT bytes FROM documents WHERE id = ?1 AND ext = ?2 AND status = 'active'")
        .bind(id).bind(ext).fetch_optional(&s.pool).await?;
    let Some(size) = size else { return Ok(StatusCode::NOT_FOUND.into_response()) };
    *request.uri_mut() = format!("/{name}").parse().expect("a validated stored document name");
    let local = ServeDir::new(&s.root).oneshot(request).await.unwrap_or_else(|never| match never {});
    if local.status() != StatusCode::NOT_FOUND {
        return Ok(local.map(Body::new));
    }
    let has_parts: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE name = 'document_parts')")
        .fetch_one(&s.pool).await?;
    if !has_parts {
        return Ok(StatusCode::NOT_FOUND.into_response());
    }
    let parts: Vec<Vec<u8>> = sqlx::query_scalar("SELECT data FROM document_parts WHERE doc_id = ?1 ORDER BY part")
        .bind(id).fetch_all(&s.pool).await?;
    let bytes = parts.concat();
    if i64::try_from(bytes.len()).ok() != Some(size) {
        return Ok(StatusCode::NOT_FOUND.into_response());
    }
    let content_type = match ext {
        "pdf" => "application/pdf",
        "jpg" | "jpeg" => "image/jpeg",
        "png" => "image/png",
        "webp" => "image/webp",
        "gif" => "image/gif",
        _ => "application/octet-stream",
    };
    Ok(([(header::CONTENT_TYPE, content_type)], bytes).into_response())
}

#[derive(Serialize, sqlx::FromRow, ts_rs::TS)]
#[ts(export)]
struct DocumentRow {
    id: String,
    logical_name: String,
    /// JSON array string as stored; the UI parses tolerantly.
    tags: String,
    filename: String,
    ext: String,
    mimetype: String,
    // JSON numbers, not bigint — values fit f64 (ADR-020 typegen)
    #[ts(type = "number")]
    bytes: i64,
    source: String,
    added_at: String,
    last_retrieved_at: Option<String>,
    #[ts(type = "number")]
    retrieve_count: i64,
    /// ADR-013 enrichment (auto-generated; JSON array string like tags).
    keywords: String,
    summary: Option<String>,
    enriched_at: Option<String>,
    /// Vault-relative path of the imported 5-Resources note, when imported.
    imported_path: Option<String>,
}

#[derive(Serialize, sqlx::FromRow, ts_rs::TS)]
#[ts(export)]
struct DocumentAuditRow {
    doc_id: String,
    /// NULL when the document was hard-removed from the table (shouldn't
    /// happen — deletes are soft — but the LEFT JOIN is honest).
    logical_name: Option<String>,
    action: String,
    channel: String,
    detail: Option<String>,
    at: String,
}

async fn list(
    State(s): State<Arc<DocumentsState>>,
) -> Result<Json<Vec<DocumentRow>>, DocumentsError> {
    let rows: Vec<DocumentRow> = sqlx::query_as(
        "SELECT id, logical_name, tags, filename, ext, mimetype, bytes,
                source, added_at, last_retrieved_at, retrieve_count,
                keywords, summary, enriched_at, imported_path
           FROM documents
          WHERE status = 'active'
          ORDER BY added_at DESC
          LIMIT 500",
    )
    .fetch_all(&s.pool)
    .await?;
    Ok(Json(rows))
}

async fn audit(
    State(s): State<Arc<DocumentsState>>,
) -> Result<Json<Vec<DocumentAuditRow>>, DocumentsError> {
    let rows: Vec<DocumentAuditRow> = sqlx::query_as(
        "SELECT a.doc_id, d.logical_name, a.action, a.channel, a.detail, a.at
           FROM doc_audit a
           LEFT JOIN documents d ON d.id = a.doc_id
          WHERE d.id IS NULL OR d.status <> 'return transfer in progress'
          ORDER BY a.at DESC, a.id DESC
          LIMIT 200",
    )
    .fetch_all(&s.pool)
    .await?;
    Ok(Json(rows))
}

#[derive(Debug)]
pub enum DocumentsError {
    Sqlx(sqlx::Error),
}

impl From<sqlx::Error> for DocumentsError {
    fn from(e: sqlx::Error) -> Self {
        Self::Sqlx(e)
    }
}

impl IntoResponse for DocumentsError {
    fn into_response(self) -> axum::response::Response {
        let (code, msg) = match self {
            Self::Sqlx(e) => (StatusCode::INTERNAL_SERVER_ERROR, format!("db: {e}")),
        };
        (code, Json(serde_json::json!({ "error": msg }))).into_response()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::to_bytes;

    #[tokio::test]
    async fn raw_document_delivery_checks_visibility_before_opening_payload() {
        let dir = tempfile::tempdir().unwrap();
        let pool = nucleus_core::db::open(&dir.path().join("documents.db")).await.unwrap();
        sqlx::raw_sql("CREATE TABLE documents (id TEXT PRIMARY KEY, ext TEXT, bytes INTEGER, status TEXT);
            CREATE TABLE document_parts (doc_id TEXT, part INTEGER, data BLOB);
            INSERT INTO documents VALUES ('aaac0f33-02b7-4533-ae50-c873c0f9a4de', 'pdf', 4, 'return transfer in progress');")
            .execute(&pool).await.unwrap();
        let state = Arc::new(DocumentsState { pool: pool.clone(), root: dir.path().into() });
        let app = files_router(Some(state), Arc::new(super::super::operator_gate::OperatorGate::open_for_tests()));
        let file = "aaac0f33-02b7-4533-ae50-c873c0f9a4de.pdf";
        let request = || axum::http::Request::get(format!("/{file}")).body(Body::empty()).unwrap();
        std::fs::write(dir.path().join(file), b"abcd").unwrap();
        assert_eq!(app.clone().oneshot(request()).await.unwrap().status(), StatusCode::NOT_FOUND);
        std::fs::remove_file(dir.path().join(file)).unwrap();
        for (part, bytes) in [(0, b"ab"), (1, b"cd")] {
            sqlx::query("INSERT INTO document_parts VALUES ('aaac0f33-02b7-4533-ae50-c873c0f9a4de', ?1, ?2)")
                .bind(part).bind(bytes.as_slice()).execute(&pool).await.unwrap();
            assert_eq!(app.clone().oneshot(request()).await.unwrap().status(), StatusCode::NOT_FOUND);
        }
        sqlx::query("UPDATE documents SET status = 'active'").execute(&pool).await.unwrap();
        let response = app.oneshot(request()).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(response.headers()[header::CACHE_CONTROL], "no-store");
        assert_eq!(&to_bytes(response.into_body(), 16).await.unwrap()[..], b"abcd");
    }
}
