//! Operator decisions for a returning node; all row values stay data.
use std::{path::PathBuf, sync::Arc};
use axum::{extract::State, http::StatusCode, response::Json, Router};
use nucleus_core::swarm::agent::{self, Action, OpenRecord};
use serde::{Deserialize, Serialize};

pub const PREFIX: &str = "/swarm/api";

pub fn router(ws: PathBuf, gate: Arc<super::operator_gate::OperatorGate>) -> Router {
    use crate::route_policy::{Method::{Get, Post}, Routes};
    Routes::new(PREFIX, gate)
        .read(Get, "/returns", list)
        .read(Get, "/whatsapp-backlog", whatsapp_backlog)
        .act(Post, "/returns/decide", decide)
        .act(Post, "/returns/undo", undo)
        .finish().with_state(Arc::new(ws))
}

#[derive(Serialize, ts_rs::TS)]
#[ts(export)]
struct ReturnBoard {
    records: Vec<OpenRecord>,
    history: Vec<agent::DecisionHistory>,
}

#[derive(Deserialize, ts_rs::TS)]
#[ts(export)]
struct ReturnDecisionReq { record: String, action: Action }
#[derive(Deserialize, ts_rs::TS)]
#[ts(export)]
struct ReturnUndoReq { record: String }

type Error = (StatusCode, Json<serde_json::Value>);
fn error(e: anyhow::Error) -> Error {
    (StatusCode::BAD_REQUEST, Json(serde_json::json!({"error": format!("{e:#}")})))
}
async fn list(State(ws): State<Arc<PathBuf>>) -> Result<Json<ReturnBoard>, Error> {
    Ok(Json(ReturnBoard { records: agent::open_records(&ws).await.map_err(error)?, history: agent::decision_history(&ws).await.map_err(error)? }))
}
async fn decide(State(ws): State<Arc<PathBuf>>, Json(req): Json<ReturnDecisionReq>) -> Result<Json<serde_json::Value>, Error> {
    agent::decide(&ws, &req.record, req.action).await.map_err(error)?;
    Ok(Json(serde_json::json!({"ok": true})))
}
async fn undo(State(ws): State<Arc<PathBuf>>, Json(req): Json<ReturnUndoReq>) -> Result<Json<serde_json::Value>, Error> {
    agent::undo(&ws, &req.record).await.map_err(error)?;
    Ok(Json(serde_json::json!({"ok": true})))
}

async fn whatsapp_backlog(State(ws):State<Arc<PathBuf>>)->Result<Json<Vec<nucleus_core::swarm::whatsapp::WhatsAppBacklogRow>>,Error> {
    Ok(Json(nucleus_core::swarm::whatsapp::backlog(&ws).await.map_err(error)?))
}
