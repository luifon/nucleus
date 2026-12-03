//! Operator decisions for a returning node; all row values stay data.
use axum::{extract::State, http::StatusCode, response::Json, Router};
use nucleus_core::swarm::agent::{self, Action, OpenRecord};
use serde::{Deserialize, Serialize};
use std::{path::PathBuf, sync::Arc};

pub const PREFIX: &str = "/swarm/api";

pub fn router(ws: PathBuf, totp: String, gate: Arc<super::operator_gate::OperatorGate>) -> Router {
    use crate::route_policy::{
        Method::{Get, Post},
        Routes,
    };
    Routes::new(PREFIX, gate)
        .read(Get, "/status", status)
        .act(Post, "/push/key", push_key)
        .act(Post, "/approvals-reviewed", approvals_reviewed)
        .act(Post, "/push-subscription", subscribe)
        .read(Get, "/returns", list)
        .read(Get, "/whatsapp-backlog", whatsapp_backlog)
        .act(Post, "/returns/decide", decide)
        .act(Post, "/returns/undo", undo)
        .finish()
        .with_state(Arc::new(SwarmState { ws, totp }))
}

#[derive(Serialize, ts_rs::TS)]
#[ts(export)]
struct ReturnBoard {
    records: Vec<OpenRecord>,
    history: Vec<agent::DecisionHistory>,
}

#[derive(Deserialize, ts_rs::TS)]
#[ts(export)]
struct ReturnDecisionReq {
    record: String,
    action: Action,
}
#[derive(Deserialize, ts_rs::TS)]
#[ts(export)]
struct ReturnUndoReq {
    record: String,
}

struct SwarmState {
    ws: PathBuf,
    totp: String,
}

type Error = (StatusCode, Json<serde_json::Value>);
fn error(e: anyhow::Error) -> Error {
    (
        StatusCode::BAD_REQUEST,
        Json(serde_json::json!({"error": format!("{e:#}")})),
    )
}
async fn list(State(ws): State<Arc<SwarmState>>) -> Result<Json<ReturnBoard>, Error> {
    Ok(Json(ReturnBoard {
        records: agent::open_records(&ws.ws).await.map_err(error)?,
        history: agent::decision_history(&ws.ws).await.map_err(error)?,
    }))
}
async fn decide(
    State(ws): State<Arc<SwarmState>>,
    Json(req): Json<ReturnDecisionReq>,
) -> Result<Json<serde_json::Value>, Error> {
    agent::decide(&ws.ws, &req.record, req.action)
        .await
        .map_err(error)?;
    Ok(Json(serde_json::json!({"ok": true})))
}
async fn undo(
    State(ws): State<Arc<SwarmState>>,
    Json(req): Json<ReturnUndoReq>,
) -> Result<Json<serde_json::Value>, Error> {
    agent::undo(&ws.ws, &req.record).await.map_err(error)?;
    Ok(Json(serde_json::json!({"ok": true})))
}

async fn whatsapp_backlog(
    State(ws): State<Arc<SwarmState>>,
) -> Result<Json<Vec<nucleus_core::swarm::whatsapp::WhatsAppBacklogRow>>, Error> {
    Ok(Json(
        nucleus_core::swarm::whatsapp::backlog(&ws.ws)
            .await
            .map_err(error)?,
    ))
}

#[derive(Serialize, ts_rs::TS)]
#[ts(export)]
struct PushKey {
    public_key: String,
}
#[derive(Deserialize, ts_rs::TS)]
#[ts(export)]
struct PushSubscriptionReq {
    endpoint: String,
    p256dh: String,
    auth: String,
}
async fn push_key(State(s): State<Arc<SwarmState>>) -> Result<Json<PushKey>, Error> {
    Ok(Json(PushKey {
        public_key: nucleus_core::swarm::push::prepare(&s.ws, &s.totp).map_err(error)?,
    }))
}
async fn subscribe(
    State(s): State<Arc<SwarmState>>,
    Json(q): Json<PushSubscriptionReq>,
) -> Result<Json<serde_json::Value>, Error> {
    nucleus_core::swarm::push::subscribe(
        &s.ws,
        &s.totp,
        nucleus_core::swarm::wire::PushSubscription {
            endpoint: q.endpoint,
            p256dh: q.p256dh,
            auth: q.auth,
        },
    )
    .await
    .map_err(error)?;
    Ok(Json(serde_json::json!({"ok":true})))
}
#[derive(Serialize, ts_rs::TS)]
#[ts(export)]
struct SwarmNode {
    name: String,
    role: String,
    #[ts(type = "number")]
    term: u64,
    #[ts(type = "number | null")]
    remaining_ms: Option<u64>,
    #[ts(type = "number | null")]
    clone_age_ms: Option<i64>,
    returning: bool,
    #[ts(type = "number")]
    open: u64,
    #[ts(type = "number")]
    waiting: u64,
    #[ts(type = "number")]
    closed: u64,
    #[ts(type = "number | null")]
    tailnet_key_expiry_wall: Option<i64>,
    problems: Vec<String>,
    last_messages: Vec<String>,
    /// Rule A (operator decision of 2026-11-23): the node's confirmed copy
    /// ("confirmed", "none: …", or "not reported" for an older build).
    copy: String,
}
#[derive(Serialize, ts_rs::TS)]
#[ts(export)]
struct SwarmNotice {
    node: String,
    body: String,
    state: String,
    #[ts(type = "number")]
    at_wall: i64,
}
#[derive(Serialize, ts_rs::TS)]
#[ts(export)]
struct SwarmSnapshot {
    #[ts(type = "number | null")]
    approval_review_term: Option<u64>,
    enabled: bool,
    state: String,
    nodes: Vec<SwarmNode>,
    messages: Vec<SwarmNotice>,
    history: Vec<String>,
}
/// Rule A: a node's confirmed copy for the node list.
fn copy_word(c: Option<swarm_proto::wire::CopyState>) -> String {
    match c {
        Some(swarm_proto::wire::CopyState::Confirmed) => "confirmed".into(),
        Some(swarm_proto::wire::CopyState::Missing) => {
            "none: may not be named primary until it receives a confirmed copy from the primary's clones".into()
        }
        None => "not reported (an older build)".into(),
    }
}

async fn status(State(s): State<Arc<SwarmState>>) -> Result<Json<SwarmSnapshot>, Error> {
    use nucleus_core::swarm::{
        role::{self, Local},
        store,
    };
    use swarm_proto::clock::{Clock, SystemClock};
    let local = Local::load(&s.ws).map_err(error)?;
    let mut result = SwarmSnapshot {
        approval_review_term: None,
        enabled: local.cfg.enabled,
        state: if local.cfg.enabled {
            "No primary permit is confirmed on this dashboard."
        } else {
            "Swarm is off."
        }
        .into(),
        nodes: vec![],
        messages: vec![],
        history: vec![],
    };
    if !local.cfg.enabled {
        return Ok(Json(result));
    }
    let stored = nucleus_core::swarm::notices::input_or_default(
        "dashboard-answer",
        role::load(&s.ws).map_err(anyhow::Error::msg),
    );
    let a = stored.as_ref().and_then(|stored| {
        nucleus_core::swarm::notices::input_or_default(
            "dashboard-answer",
            role::verified(&local, stored)
                .map(Some)
                .map_err(anyhow::Error::msg),
        )
    });
    let now = SystemClock.wall_ms();
    if let (Some(a), Some(stored)) = (a, stored) {
        let remaining = (SystemClock.boot_id().as_deref() == Some(&stored.boot_id)).then(|| {
            (stored.sent_at_boot_ms + a.validity_ms)
                .saturating_sub(SystemClock.now().as_millis() as u64)
        });
        result.state = if remaining.is_some_and(|r| r > 0) {
            a.primary
                .as_ref()
                .map(|n| format!("The decider names {n}. This dashboard reads its local copy."))
                .unwrap_or_else(|| {
                    "Nucleus has no primary. Nodes send no WhatsApp message without a permit."
                        .into()
                })
        } else {
            "The decider answer has expired. This dashboard shows the last known state; check every node. WhatsApp waits without a permit.".into()
        };
        result.approval_review_term = nucleus_core::swarm::notices::input_or_default(
            "dashboard-approvals-review",
            nucleus_core::swarm::notices::approval_review_term(&s.ws, &local, &a),
        );
        for receipt in &a.push_receipts {
            result.messages.push(SwarmNotice {
                node: "decider".into(),
                body: "The decider reported no current working report; check the nodes and WhatsApp.".into(),
                state: receipt.state.clone(),
                at_wall: receipt.at_wall,
            });
        }
        result.history = a
            .history
            .iter()
            .rev()
            .map(|h| format!("Term {}: {} at {}", h.term, h.label(), h.at_wall))
            .collect();
        if remaining.is_some_and(|r| r == 0)
            && matches!(
                nucleus_core::swarm::switch::role_now(&s.ws),
                nucleus_core::swarm::switch::NodeRole::Primary { .. }
            )
        {
            result.state="The decider answer expired. This node continues under a permit on its peers' promises; the dashboard retains the last known reports.".into();
        }
        // Rule A: nothing may serve because the reporting nodes never
        // received a confirmed copy.
        if let Some(line) = nucleus_core::swarm::copy::nobody_line(&a, &local.node, &nucleus_core::swarm::copy::state(&s.ws, &local.node)) {
            result.state = line;
        }
        let waits = nucleus_core::swarm::notices::input_or_default(
            "blocked",
            nucleus_core::swarm::notices::return_waits(&s.ws).await,
        );
        let all_problems =
            nucleus_core::swarm::notices::problems(&local, &a, now, "/swarm", &waits).map_err(error)?;
        for n in &a.nodes {
            let observation = a.observations.iter().find(|o| o.report.node == n.name);
            let report = observation.map(|o| &o.report);
            let counts = report.and_then(|r| r.reconciling).unwrap_or_default();
            let clone = report.and_then(|r| r.clone.last_received_wall.or(r.clone.last_sent_wall));
            result.nodes.push(SwarmNode {
                name: n.name.clone(),
                role: if a.primary.as_ref() == Some(&n.name) {
                    "primary (last answer)"
                } else {
                    "worker (last answer)"
                }
                .into(),
                term: report.map(|r| r.term_seen).unwrap_or(0),
                remaining_ms: if n.name == local.node {
                    remaining
                } else {
                    report.and_then(|r| {
                        r.operator.answer_remaining_ms.map(|ms| {
                            ms.saturating_sub(now.saturating_sub(r.sent_at_wall).max(0) as u64)
                        })
                    })
                },
                clone_age_ms: clone.map(|c| now.saturating_sub(c).max(0)),
                returning: report.is_some_and(|r| r.operator.return_id.is_some()),
                open: counts.open,
                waiting: counts.waiting,
                closed: counts.closed,
                tailnet_key_expiry_wall: report.and_then(|r| r.operator.tailnet_key_expiry_wall),
                last_messages: report
                    .map(|r| {
                        r.operator
                            .sent_notices
                            .iter()
                            .map(|m| format!("{:?} notice sent (queued at {})", m.kind, m.at_wall))
                            .collect()
                    })
                    .unwrap_or_default(),
                problems: all_problems
                    .iter()
                    .filter(|p| p.node == n.name)
                    .map(|p| p.text.clone())
                    .collect(),
                copy: if n.name == local.node {
                    copy_word(Some(nucleus_core::swarm::copy::state(&s.ws, &local.node).wire()))
                } else {
                    copy_word(report.and_then(|r| r.state.copy))
                },
            });
        }
    }
    if s.ws.join(store::DB_PATH).exists() {
        use sqlx::Row;
        let db = nucleus_core::db::open_read_only(&s.ws.join(store::DB_PATH))
            .await
            .map_err(error)?;
        let has: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE name='operator_notices')",
        )
        .fetch_one(&db)
        .await
        .map_err(anyhow::Error::from)
        .map_err(error)?;
        if has {
            let rows=sqlx::query("SELECT node,body,queued_at,problem_key FROM operator_notices ORDER BY queued_at DESC LIMIT 50").fetch_all(&db).await.map_err(anyhow::Error::from).map_err(error)?;
            let wa = if s.ws.join("memory/whatsapp.db").exists() {
                Some(
                    nucleus_core::db::open_read_only(&s.ws.join("memory/whatsapp.db"))
                        .await
                        .map_err(error)?,
                )
            } else {
                None
            };
            for r in rows {
                let state = if let Some(wa) = &wa {
                    sqlx::query_scalar::<_, String>(
                        "SELECT status FROM outbound_queue WHERE dedup_key=?",
                    )
                    .bind(r.get::<String, _>("problem_key"))
                    .fetch_optional(wa)
                    .await
                    .unwrap_or(None)
                    .unwrap_or_else(|| "not determined".into())
                } else {
                    "not determined".into()
                };
                result.messages.push(SwarmNotice {
                    node: r.get("node"),
                    body: r.get("body"),
                    at_wall: r.get("queued_at"),
                    state,
                });
            }
            if let Some(wa) = wa {
                wa.close().await
            }
        }
        if has {
            let rows: Vec<String> = sqlx::query_scalar(
                "SELECT body FROM operator_events ORDER BY at_wall DESC LIMIT 100",
            )
            .fetch_all(&db)
            .await
            .map_err(anyhow::Error::from)
            .map_err(error)?;
            result.history.extend(rows);
        }
        let rows = sqlx::query(
            "SELECT term,kind,at_wall FROM switch_history ORDER BY at_wall DESC LIMIT 100",
        )
        .fetch_all(&db)
        .await
        .unwrap_or_default();
        result.history.extend(rows.iter().map(|r| {
            format!(
                "Term {}: {} at {}",
                r.get::<i64, _>("term"),
                r.get::<String, _>("kind"),
                r.get::<i64, _>("at_wall")
            )
        }));
        db.close().await;
    }
    Ok(Json(result))
}

#[derive(Deserialize, ts_rs::TS)]
#[ts(export)]
struct ApprovalsReviewedReq {
    #[ts(type = "number")]
    term: u64,
}
async fn approvals_reviewed(
    State(s): State<Arc<SwarmState>>,
    Json(q): Json<ApprovalsReviewedReq>,
) -> Result<Json<serde_json::Value>, Error> {
    nucleus_core::swarm::notices::acknowledge_approvals(&s.ws, q.term).map_err(error)?;
    Ok(Json(serde_json::json!({"ok":true})))
}

#[cfg(test)]
mod s13_tests {
    use super::*;
    #[tokio::test]
    async fn sent_status_follows_the_unique_key_after_a_clone_remaps_integer_ids() {
        tokio::time::timeout(std::time::Duration::from_secs(20),async {
            let d=tempfile::tempdir().unwrap();let ws=d.path();
            let ledger=nucleus_core::swarm::store::open(ws).await.unwrap();
            let queue=nucleus_core::whatsapp_queue::open(ws).await.unwrap();
            let wrong=nucleus_core::whatsapp_queue::enqueue_text_once(&queue,"dm","Another notice","swarm","other").await.unwrap();
            nucleus_core::whatsapp_queue::enqueue_text_once(&queue,"dm","Nucleus needs you. /swarm","swarm","wanted").await.unwrap();
            sqlx::query("UPDATE outbound_queue SET status='sent' WHERE dedup_key='wanted'").execute(&queue).await.unwrap();
            sqlx::query("INSERT INTO operator_notices(problem_key,node,kind,body,queued_at,outbound_id) VALUES ('wanted','node-a','action','Nucleus needs you. /swarm',1,?)").bind(wrong).execute(&ledger).await.unwrap();
            ledger.close().await;queue.close().await;
            std::fs::write(ws.join("nucleus.toml"), "[instance]\ntest = true\n[swarm]\nenabled = true\n").unwrap();
            let Json(snapshot)=status(State(Arc::new(SwarmState {ws:ws.to_path_buf(),totp:ws.join("secret/totp").display().to_string()}))).await.unwrap();
            assert_eq!(snapshot.messages.len(),1);assert_eq!(snapshot.messages[0].state,"sent");
            std::fs::write(ws.join("nucleus.toml"), "[swarm]\nenabled = false\n").unwrap();
            let Json(snapshot) = status(State(Arc::new(SwarmState { ws: ws.to_path_buf(), totp: String::new() }))).await.unwrap();
            assert_eq!(snapshot.state, "Swarm is off.");
            assert!(snapshot.messages.is_empty());
        }).await.unwrap();
    }
}

#[cfg(test)]
mod fix_round_tests {
    use super::*;
    #[tokio::test]
    async fn f7_a_damaged_answer_keeps_the_dashboard_snapshot_available() {
        let d = tempfile::tempdir().unwrap();
        std::fs::write(d.path().join("nucleus.toml"), "[swarm]\nenabled=true\n[instance]\ntest=true\n").unwrap();
        std::fs::create_dir_all(d.path().join("memory/swarm")).unwrap();
        std::fs::write(d.path().join("memory/swarm/answer.json"), "broken").unwrap();
        let Json(snapshot) = status(State(Arc::new(SwarmState {
            ws: d.path().to_path_buf(),
            totp: String::new(),
        })))
        .await
        .unwrap();
        assert!(snapshot.enabled);
        assert!(snapshot.state.contains("No primary permit is confirmed"));
    }
}

#[cfg(test)]
mod copy_tests {
    use super::*;
    /// Rule A: each node's confirmed copy on the node list, including a
    /// node of an older build that does not report it.
    #[test]
    fn each_nodes_confirmed_copy_is_named() {
        use swarm_proto::wire::CopyState;
        assert_eq!(copy_word(Some(CopyState::Confirmed)), "confirmed");
        assert!(copy_word(Some(CopyState::Missing)).starts_with("none: may not be named primary"));
        assert_eq!(copy_word(None), "not reported (an older build)");
    }
}
