//! S13: the decider is the sole no-primary notifier. This protocol authority
//! is not a node and cannot take a node permit. No WhatsApp path exists here.
use crate::{
    server::{Decider, Refusal},
    state::StateFile,
};
use axum::{extract::State, Json};
use sqlx::Row;
use std::{path::PathBuf, sync::Arc, time::Duration};
use swarm_proto::{
    push,
    wire::{Observation, Problem, Report, Signed, Subscribe},
};

/// Persistent problem identity; absence closes it, a recurrence gets a new
/// sequence key. This does not participate in the election.
pub fn observe(s: &mut StateFile, r: &Report, now: i64, recent: Duration) {
    if r.state.working {
        s.last_working_wall = Some(now);
        s.last_working_key = Some(format!("{}:{}", r.node, r.seq));
    }
    let previous = s
        .observations
        .iter()
        .find(|o| o.report.node == r.node)
        .cloned();
    let problems = r
        .operator
        .alerts
        .iter()
        .take(16)
        .map(|kind| {
            previous
                .as_ref()
                .filter(|o| {
                    o.report.operator.episodes.iter().find(|e| &e.kind == kind)
                        == r.operator.episodes.iter().find(|e| &e.kind == kind)
                })
                .and_then(|o| o.problems.iter().find(|p| &p.kind == kind))
                .cloned()
                .unwrap_or_else(|| Problem {
                    kind: *kind,
                    key: format!("{}:{}", r.node, r.seq),
                    since_wall: now,
                })
        })
        .collect();
    let return_since_wall = r.operator.return_id.as_ref().map(|id| {
        previous
            .as_ref()
            .filter(|o| o.report.operator.return_id.as_ref() == Some(id))
            .and_then(|o| o.return_since_wall)
            .unwrap_or(r.operator.return_started_wall.unwrap_or(now))
    });
    let down_since_wall = if r.state.working {
        None
    } else {
        Some(
            previous
                .as_ref()
                .and_then(|o| o.down_since_wall)
                .unwrap_or(now),
        )
    };
    s.observations.retain(|o| o.report.node != r.node);
    s.observations.push(Observation {
        report: r.clone(),
        received_wall: now,
        problems,
        down_since_wall,
        return_since_wall,
    });
    for o in &mut s.observations {
        if now.saturating_sub(o.received_wall) >= recent.as_millis() as i64
            && o.down_since_wall.is_none()
        {
            o.down_since_wall = Some(o.received_wall + recent.as_millis() as i64);
        }
    }
    if s.history.iter().any(|h| h.primary.is_some()) {
        if let Some(first) = s
            .list
            .first()
            .filter(|n| !s.observations.iter().any(|o| o.report.node == n.name))
        {
            let mut missing = r.clone();
            missing.node = first.name.clone();
            missing.seq = 0;
            missing.term_seen = 0;
            missing.state.working = false;
            missing.state.may_be_primary = false;
            missing.state.why.clear();
            missing.operator = Default::default();
            missing.clone = Default::default();
            missing.reconciling = None;
            s.observations.push(Observation {
                report: missing,
                received_wall: now,
                problems: vec![],
                down_since_wall: Some(now),
                return_since_wall: None,
            });
        }
    }
    // Never emit for an unknown pre-election node. Once the swarm served,
    // the first configured node's missing report is an observable outage.
    s.observations
        .retain(|o| s.list.iter().any(|n| n.name == o.report.node));
}
fn path(d: &Decider) -> PathBuf {
    d.config().key_file.with_extension("push.db")
}
async fn store(d: &Decider) -> Result<sqlx::SqlitePool, String> {
    let p = path(d);
    use std::os::unix::fs::OpenOptionsExt;
    std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .mode(0o600)
        .open(&p)
        .map_err(|_| "push-store-create")?;
    let db = sqlx::sqlite::SqlitePoolOptions::new()
        .max_connections(1)
        .connect_with(
            sqlx::sqlite::SqliteConnectOptions::new()
                .filename(p)
                .busy_timeout(Duration::from_secs(3)),
        )
        .await
        .map_err(|_| "push-store-open")?;
    sqlx::query("CREATE TABLE IF NOT EXISTS subscriptions(endpoint TEXT PRIMARY KEY, body TEXT NOT NULL);
        CREATE TABLE IF NOT EXISTS deliveries(outage_key TEXT NOT NULL, endpoint TEXT NOT NULL, state TEXT NOT NULL, at_wall INTEGER NOT NULL, PRIMARY KEY(outage_key,endpoint))").execute(&db).await.map_err(|_|"push-store-schema")?;
    Ok(db)
}
fn validate(q: &Subscribe) -> Result<(), Refusal> {
    let u = reqwest::Url::parse(&q.subscription.endpoint).map_err(|_| Refusal::Malformed)?;
    let link = reqwest::Url::parse(&q.dashboard_link).map_err(|_| Refusal::Malformed)?;
    let secure_link = link.scheme() == "https"
        || (link.scheme() == "http"
            && link.host_str().is_some_and(|h| {
                h == "localhost"
                    || h.parse::<std::net::IpAddr>()
                        .is_ok_and(|ip| ip.is_loopback())
            }));
    if u.scheme() != "https"
        || u.host_str().is_none()
        || !u.username().is_empty()
        || u.password().is_some()
        || q.subscription.endpoint.len() > 2048
        || !secure_link
        || !link.username().is_empty()
        || link.password().is_some()
        || link.query().is_some()
        || link.fragment().is_some()
        || !link.path().ends_with("/swarm")
        || push::decode(&q.subscription.p256dh)
            .map_err(|_| Refusal::Malformed)?
            .len()
            != 65
        || push::decode(&q.subscription.auth)
            .map_err(|_| Refusal::Malformed)?
            .len()
            != 16
        || q.notice_text.len() > 1000
        || q.notice_text.contains(['\n', '\r', '{', '}'])
        || !q.notice_text.starts_with("Nucleus")
        || !q.notice_text.ends_with(&q.dashboard_link)
        || push::public_key(&q.vapid_pkcs8).is_err()
    {
        return Err(Refusal::Malformed);
    }
    Ok(())
}
pub async fn subscribe_route(
    State(d): State<Arc<Decider>>,
    Json(signed): Json<Signed>,
) -> Result<Json<serde_json::Value>, Refusal> {
    let q: Subscribe = d.open(&signed)?;
    d.in_window(q.sent_at_wall)?;
    validate(&q)?;
    {
        let guard = d.inner.lock().unwrap_or_else(|p| p.into_inner());
        // Only the currently named primary registers. The caller additionally
        // takes the send gate before this bounded signed request.
        if !guard
            .state
            .as_ref()
            .is_ok_and(|s| !s.withdrawn && s.primary.as_deref() == Some(&q.node))
        {
            return Err(Refusal::UnknownNode);
        }
    }
    let db = store(&d).await.map_err(|_| Refusal::StateWrite)?;
    let result=sqlx::query("INSERT INTO subscriptions(endpoint,body) VALUES (?,?) ON CONFLICT(endpoint) DO UPDATE SET body=excluded.body")
        .bind(&q.subscription.endpoint).bind(serde_json::to_string(&q).map_err(|_|Refusal::Malformed)?).execute(&db).await;
    db.close().await;
    result.map_err(|_| Refusal::StateWrite)?;
    Ok(Json(serde_json::json!({"ok":true})))
}
/// One bounded delivery attempt per phone/outage. The claim precedes the
/// HTTP call: a crash is explicitly 'unknown', never a duplicate retry.
pub async fn tick(d: &Decider) -> Result<(), String> {
    let timeout = d.config().push_timeout;
    let ttl = d.config().push_ttl;
    tick_with(d, |q, text, now| async move {
        send(&q, &text, now, timeout, ttl).await
    })
    .await
}
pub(crate) async fn tick_with<F, Fut>(d: &Decider, mut sender: F) -> Result<(), String>
where
    F: FnMut(Subscribe, String, i64) -> Fut,
    Fut: std::future::Future<Output = Result<(), String>>,
{
    if path(d).exists() {
        let db = store(d).await?;
        let rows =
            sqlx::query("SELECT at_wall,state FROM deliveries ORDER BY at_wall DESC LIMIT 50")
                .fetch_all(&db)
                .await
                .map_err(|_| "push-receipts-read")?;
        let receipts = rows
            .iter()
            .map(|r| swarm_proto::wire::PushReceipt {
                at_wall: r.get("at_wall"),
                state: r.get("state"),
            })
            .collect();
        db.close().await;
        d.inner
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .push_receipts = receipts;
    }
    let snapshot = {
        let g = d.inner.lock().unwrap_or_else(|p| p.into_inner());
        g.state.as_ref().ok().cloned()
    };
    let Some(s) = snapshot else { return Ok(()) };
    if !s.history.iter().any(|h| h.primary.is_some()) {
        return Ok(());
    }
    let last = s
        .last_working_wall
        .or_else(|| s.last_answer_to_primary.as_ref().map(|t| t.wall_ms));
    let Some(last) = last else { return Ok(()) };
    let now = d.clock.wall_ms();
    if now.saturating_sub(last) < d.config().no_primary_after.as_millis() as i64 {
        return Ok(());
    }
    let outage = format!(
        "swarm:no-primary:{}",
        s.last_working_key
            .as_deref()
            .map(String::from)
            .unwrap_or_else(|| last.to_string())
    );
    let db = store(d).await?;
    let rows = sqlx::query("SELECT body FROM subscriptions")
        .fetch_all(&db)
        .await
        .map_err(|_| "push-subscriptions-read")?;
    for row in rows {
        let q: Subscribe =
            serde_json::from_str(row.get("body")).map_err(|_| "push-subscription-damaged")?;
        let claim=sqlx::query("INSERT OR IGNORE INTO deliveries(outage_key,endpoint,state,at_wall) VALUES (?,?,'unknown',?)")
            .bind(&outage).bind(&q.subscription.endpoint).bind(now).execute(&db).await.map_err(|_|"push-claim")?;
        if claim.rows_affected() == 0 {
            continue;
        }
        let text = q.notice_text.clone();
        let result = sender(q.clone(), text, now).await;
        let state = if result.is_ok() {
            "sent"
        } else {
            "failed-or-unknown"
        };
        sqlx::query("UPDATE deliveries SET state=? WHERE outage_key=? AND endpoint=?")
            .bind(state)
            .bind(&outage)
            .bind(&q.subscription.endpoint)
            .execute(&db)
            .await
            .map_err(|_| "push-result")?;
        if let Err(word) = result {
            eprintln!(
                "decider: no-primary notification {word}; outcome recorded, no duplicate retry"
            )
        }
    }
    db.close().await;
    Ok(())
}
async fn send(
    q: &Subscribe,
    text: &str,
    now: i64,
    timeout: Duration,
    ttl: Duration,
) -> Result<(), String> {
    let url = reqwest::Url::parse(&q.subscription.endpoint).map_err(|_| "push-endpoint")?;
    let packet = push::encrypt(&q.subscription, text)?;
    let auth = push::authorization(
        &q.vapid_pkcs8,
        &url.origin().ascii_serialization(),
        &q.dashboard_link,
        now / 1000 + ttl.as_secs() as i64,
    )?;
    let client = reqwest::Client::builder()
        .timeout(timeout)
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .map_err(|_| "push-client")?;
    let r = client
        .post(url)
        .header("Authorization", auth)
        .header("TTL", ttl.as_secs().to_string())
        .header("Content-Encoding", "aes128gcm")
        .header("Content-Type", "application/octet-stream")
        .body(packet)
        .send()
        .await
        .map_err(|_| "push-transport")?;
    if r.status().is_success() {
        Ok(())
    } else {
        Err("push-refused".into())
    }
}
