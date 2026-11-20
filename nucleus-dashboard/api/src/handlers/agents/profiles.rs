//! Agent profiles on the agents page (ADR-042): every profile with its
//! track record and this month's review item, and the knowledge
//! suggestions.
//!
//!   GET  /agents/api/profiles                 → `ProfileView[]`
//!   GET  /agents/api/knowledge                → `KnowledgeSuggestion[]` (newest first, no evidence)
//!   GET  /agents/api/knowledge/detail?id=     → `KnowledgeReview`
//!   POST /agents/api/knowledge/reject {id, reason} → `KnowledgeReview`
//!   POST /agents/api/knowledge/accept {id, draft_hash} → `KnowledgeAccepted`
//!   POST /agents/api/knowledge/accept-auto {profile} → `AutoKnowledgeAccepted`
//!        (ADR-049 C10 fix round: the profile's automatic knowledge moves
//!        into its accepted knowledge)
//!
//! Every count comes from `nucleus_core::agents::track_record`; every
//! decision goes through `nucleus_core::skill_learner::knowledge`. Accept
//! is an operator-mutation route: it checks ADR-040's operator gate first
//! (a browser unlocked with a TOTP code; refused otherwise). Writes take a
//! JSON body and refuse a request a browser marks as cross-site.

use super::AgentsState;
use axum::{
    extract::{rejection::JsonRejection, Query, State},
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Json},
};
use nucleus_core::agents::{profiles::{self, Profile}, track_record::{self, ReviewItem, TrackRecord}};
use nucleus_core::skill_learner::{self, knowledge::{self, KnowledgeAccepted, KnowledgeReview, KnowledgeSuggestion}};
use serde::{Deserialize, Serialize};
use std::sync::Arc;

#[derive(Serialize, ts_rs::TS)]
#[ts(export)]
pub struct ProfileView {
    pub profile: Profile,
    pub track: TrackRecord,
    /// The newest review item of the profile (any status).
    pub review: Option<ReviewItem>,
    #[ts(type = "number | null")]
    pub pending_knowledge: Option<i64>,
}

#[derive(Debug, Deserialize, ts_rs::TS)]
#[ts(export)]
pub struct KnowledgeAcceptReq {
    #[ts(type = "number")]
    pub id: i64,
    pub draft_hash: String,
}

#[derive(Debug, Deserialize, ts_rs::TS)]
#[ts(export)]
pub struct AutoKnowledgeAcceptReq {
    pub profile: String,
}

#[derive(Debug, Serialize, ts_rs::TS)]
#[ts(export)]
pub struct AutoKnowledgeAccepted {
    pub profile: String,
    /// The commit in `.nucleus/`; `None` when there was no automatic
    /// knowledge.
    pub commit: Option<String>,
}

#[derive(Debug, Deserialize, ts_rs::TS)]
#[ts(export)]
pub struct KnowledgeRejectReq {
    #[ts(type = "number")]
    pub id: i64,
    pub reason: Option<String>,
}

#[derive(Deserialize)]
pub(super) struct IdQuery {
    id: i64,
}

#[derive(Debug)]
pub enum ProfilesError {
    NotFound(String),
    Forbidden(String),
    Conflict(String),
    Rejected(StatusCode, String),
    Io(String),
    /// The ADR-040 §6 operator confirmation is missing or not set up.
    Gate(crate::handlers::operator_gate::GateError),
}

impl IntoResponse for ProfilesError {
    fn into_response(self) -> axum::response::Response {
        let (code, msg) = match self {
            Self::NotFound(m) => (StatusCode::NOT_FOUND, m),
            Self::Forbidden(m) => (StatusCode::FORBIDDEN, m),
            Self::Conflict(m) => (StatusCode::CONFLICT, m),
            Self::Rejected(c, m) => (c, m),
            Self::Io(m) => (StatusCode::INTERNAL_SERVER_ERROR, m),
            Self::Gate(g) => match g {
                crate::handlers::operator_gate::GateError::Locked(m) => (StatusCode::UNAUTHORIZED, m),
                crate::handlers::operator_gate::GateError::Unavailable(m)
                | crate::handlers::operator_gate::GateError::CrossSite(m) => (StatusCode::FORBIDDEN, m),
            },
        };
        (code, Json(serde_json::json!({ "error": msg }))).into_response()
    }
}

impl From<JsonRejection> for ProfilesError {
    fn from(r: JsonRejection) -> Self {
        Self::Rejected(r.status(), r.body_text())
    }
}

fn io(e: anyhow::Error) -> ProfilesError {
    ProfilesError::Io(format!("{e:#}"))
}

fn load(s: &AgentsState) -> Result<Vec<Profile>, ProfilesError> {
    profiles::load(&s.workspace_root, &s.registry, &s.pipeline_repos).map_err(io)
}

pub(super) async fn list_profiles(State(s): State<Arc<AgentsState>>) -> Result<Json<Vec<ProfileView>>, ProfilesError> {
    let all = load(&s)?;
    let src = track_record::Sources::open(&s.workspace_root).await;
    let items = match &src.learner {
        Some(pool) => track_record::items(pool, false).await.unwrap_or_default(),
        None => vec![],
    };
    let mut out = Vec::new();
    for p in all {
        let track = track_record::compute(&s.workspace_root, &src, &s.agents, &p).await;
        let review = items.iter().find(|i| i.profile == p.name).cloned();
        let pending_knowledge = match &src.learner {
            Some(pool) => knowledge::pending_for(pool, &p.name).await.ok().flatten(),
            None => None,
        };
        out.push(ProfileView { profile: p, track, review, pending_knowledge });
    }
    Ok(Json(out))
}

pub(super) async fn list_knowledge(State(s): State<Arc<AgentsState>>) -> Result<Json<Vec<KnowledgeSuggestion>>, ProfilesError> {
    let Some(pool) = skill_learner::open_read_only(&s.workspace_root).await.map_err(io)? else { return Ok(Json(vec![])) };
    Ok(Json(knowledge::list(&pool, &[]).await.map_err(io)?))
}

/// How many automatic edits the agents page lists.
pub const AUTO_EDITS_LISTED: i64 = 50;

/// The newest automatic edits of ADR-042 §6 (read-only; the ADR-046 link
/// `/agents?auto_edit=N` points into this list).
pub(super) async fn list_auto_edits(
    State(s): State<Arc<AgentsState>>,
) -> Result<Json<Vec<skill_learner::auto_edit::AutoEdit>>, ProfilesError> {
    let Some(pool) = skill_learner::open_read_only(&s.workspace_root).await.map_err(io)? else { return Ok(Json(vec![])) };
    let out = skill_learner::auto_edit::list_edits(&pool, AUTO_EDITS_LISTED).await;
    pool.close().await;
    Ok(Json(out.map_err(io)?))
}

async fn review_of(s: &AgentsState, pool: &sqlx::SqlitePool, id: i64) -> Result<KnowledgeReview, ProfilesError> {
    let all = load(s)?;
    let profile = knowledge::get(pool, id).await.map_err(io)?.and_then(|k| all.iter().find(|p| p.name == k.profile).cloned());
    knowledge::review(pool, &s.workspace_root, s.agents.knowledge_max_chars, profile.as_ref(), id)
        .await
        .map_err(io)?
        .ok_or_else(|| ProfilesError::NotFound(format!("there is no knowledge suggestion #{id}")))
}

pub(super) async fn knowledge_detail(State(s): State<Arc<AgentsState>>, Query(q): Query<IdQuery>) -> Result<Json<KnowledgeReview>, ProfilesError> {
    let Some(pool) = skill_learner::open_read_only(&s.workspace_root).await.map_err(io)? else {
        return Err(ProfilesError::NotFound(format!("there is no knowledge suggestion #{}", q.id)));
    };
    Ok(Json(review_of(&s, &pool, q.id).await?))
}

fn same_origin(headers: &HeaderMap) -> Result<(), ProfilesError> {
    match crate::handlers::tasks::cross_site_reason(headers) {
        Some(why) => Err(ProfilesError::Forbidden(why)),
        None => Ok(()),
    }
}

async fn writable(s: &AgentsState, id: i64) -> Result<sqlx::SqlitePool, ProfilesError> {
    if skill_learner::open_read_only(&s.workspace_root).await.map_err(io)?.is_none() {
        return Err(ProfilesError::NotFound(format!("there is no knowledge suggestion #{id}")));
    }
    skill_learner::open(&s.workspace_root).await.map_err(io)
}

pub(super) async fn knowledge_reject(
    State(s): State<Arc<AgentsState>>,
    headers: HeaderMap,
    payload: Result<Json<KnowledgeRejectReq>, JsonRejection>,
) -> Result<Json<KnowledgeReview>, ProfilesError> {
    same_origin(&headers)?;
    let Json(req) = payload?;
    let pool = writable(&s, req.id).await?;
    let reason = req.reason.as_deref().map(str::trim).filter(|r| !r.is_empty());
    knowledge::reject(&pool, req.id, reason).await.map_err(|e| ProfilesError::Conflict(format!("{e:#}")))?;
    Ok(Json(review_of(&s, &pool, req.id).await?))
}

pub(super) async fn knowledge_accept(
    State(s): State<Arc<AgentsState>>,
    headers: HeaderMap,
    payload: Result<Json<KnowledgeAcceptReq>, JsonRejection>,
) -> Result<Json<KnowledgeAccepted>, ProfilesError> {
    same_origin(&headers)?;
    // Accepting changes what an agent knows: ADR-040 §6.
    s.gate.check(&headers).map_err(ProfilesError::Gate)?;
    let Json(req) = payload?;
    let pool = writable(&s, req.id).await?;
    let _guard = s.write_lock.lock().await;
    let all = load(&s)?;
    let k = knowledge::get(&pool, req.id).await.map_err(io)?.ok_or_else(|| ProfilesError::NotFound(format!("there is no knowledge suggestion #{}", req.id)))?;
    let p = all.iter().find(|p| p.name == k.profile).ok_or_else(|| ProfilesError::Conflict(format!("there is no profile `{}`", k.profile)))?;
    let accepted = knowledge::accept(&pool, &s.workspace_root, s.agents.knowledge_max_chars, p, req.id, &req.draft_hash, knowledge::DecidedBy::Operator)
        .await
        .map_err(|e| ProfilesError::Conflict(format!("{e:#}")))?;
    Ok(Json(accepted))
}

/// The operator accepts a profile's automatic knowledge as it is (ADR-049
/// C10 fix round): an operator-mutation route behind the ADR-040 §6 gate.
pub(super) async fn knowledge_accept_auto(
    State(s): State<Arc<AgentsState>>,
    headers: HeaderMap,
    payload: Result<Json<AutoKnowledgeAcceptReq>, JsonRejection>,
) -> Result<Json<AutoKnowledgeAccepted>, ProfilesError> {
    same_origin(&headers)?;
    s.gate.check(&headers).map_err(ProfilesError::Gate)?;
    let Json(req) = payload?;
    let _guard = s.write_lock.lock().await;
    let all = load(&s)?;
    let p = all.iter().find(|p| p.name == req.profile).ok_or_else(|| ProfilesError::NotFound(format!("there is no profile `{}`", req.profile)))?;
    let pool = skill_learner::open(&s.workspace_root).await.map_err(io)?;
    let commit = knowledge::accept_automatic(&pool, &s.workspace_root, s.agents.knowledge_max_chars, p)
        .await
        .map_err(|e| ProfilesError::Conflict(format!("{e:#}")))?;
    Ok(Json(AutoKnowledgeAccepted { profile: p.name.clone(), commit }))
}
