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

pub const PROBLEM_KINDS: &[&str] = &[
    "link-device",
    "renew-tailnet-key",
    "backup",
    "offsite-backup",
    "generations",
    "disk",
    "jobs",
    "ticks",
    "whatsapp",
    "approvals",
    "blocked",
    "first-down",
    "no-primary",
];
/// A condition ends only after fresh evidence has kept it clear for its hold.
/// Producer episode IDs deliberately do not enter this identity.
fn problem(
    s: &mut StateFile,
    node: &str,
    kind: &str,
    active: bool,
    seq: u64,
    now: i64,
    since: i64,
    hold: Duration,
    max_clear_gap: Duration,
) -> Option<crate::state::NoticeProblem> {
    let index = s
        .notice_problems
        .iter()
        .position(|p| p.node == node && p.kind == kind);
    if let Some(i) = index {
        let p = &mut s.notice_problems[i];
        let complete = p
            .clear_since_wall
            .zip(p.last_clear_wall)
            .is_some_and(|(start, last)| {
                last.saturating_sub(start) >= hold.as_millis() as i64
                    && now.saturating_sub(last) <= max_clear_gap.as_millis() as i64
            });
        if complete {
            s.notice_problems.remove(i);
        } else if active {
            p.clear_since_wall = None;
            p.last_clear_wall = None;
            return Some(p.clone());
        } else {
            if p.last_clear_wall
                .is_none_or(|last| now.saturating_sub(last) > max_clear_gap.as_millis() as i64)
            {
                p.clear_since_wall = Some(now);
            }
            p.last_clear_wall = Some(now);
            if p.clear_since_wall
                .is_some_and(|start| now.saturating_sub(start) >= hold.as_millis() as i64)
            {
                s.notice_problems.remove(i);
            }
            return None;
        }
    }
    if !active {
        return None;
    }
    let p = crate::state::NoticeProblem {
        node: node.into(),
        kind: kind.into(),
        seq,
        key: if node == "decider" && kind == "no-primary" {
            s.last_working_key
                .clone()
                .unwrap_or_else(|| format!("{node}:{seq}"))
        } else if kind == "approvals" {
            s.approval_review
                .as_ref()
                .filter(|r| r.primary == node)
                .map(|r| format!("{node}:takeover:{}", r.term))
                .unwrap_or_else(|| format!("{node}:{seq}"))
        } else {
            format!("{node}:{seq}")
        },
        since_wall: since,
        clear_since_wall: None,
        last_clear_wall: None,
    };
    s.notice_problems.push(p.clone());
    Some(p)
}
fn identity(p: &crate::state::NoticeProblem) -> String {
    p.key.clone()
}

/// Durable minimal identity, with the full report held only in memory.
pub fn observe(s: &mut StateFile, r: &Report, now: i64, cfg: &crate::config::Config) {
    if r.state.working {
        s.last_working_wall = Some(now);
        s.last_working_key = Some(format!("{}:{}", r.node, r.seq));
        problem(
            s,
            "decider",
            "no-primary",
            false,
            r.seq,
            now,
            now,
            cfg.clear_hold("no-primary"),
            cfg.timing.takeover_after,
        );
    }
    let mut problems = vec![];
    let review_needed = s
        .approval_review
        .as_ref()
        .is_some_and(|review| review.primary == r.node && review.pending != Some(0));
    for kind in swarm_proto::wire::ALERT_KINDS {
        let active = r.operator.alerts.contains(kind)
            && (*kind != swarm_proto::wire::AlertKind::Approvals || review_needed);
        if r.operator.unknown_alerts.contains(kind) && !active {
            if let Some(p) = s
                .notice_problems
                .iter_mut()
                .find(|p| p.node == r.node && p.kind == kind.word())
            {
                p.clear_since_wall = None;
                p.last_clear_wall = None;
            }
            continue;
        }
        if let Some(p) = problem(
            s,
            &r.node,
            kind.word(),
            active,
            r.seq,
            now,
            now,
            cfg.clear_hold(kind.word()),
            cfg.timing.takeover_after,
        ) {
            problems.push(Problem {
                kind: *kind,
                key: identity(&p),
                since_wall: p.since_wall,
            });
        }
    }
    let had_return = s
        .notice_problems
        .iter()
        .any(|p| p.node == r.node && p.kind == "blocked");
    if r.operator.return_unknown {
        if let Some(p) = s
            .notice_problems
            .iter_mut()
            .find(|p| p.node == r.node && p.kind == "blocked")
        {
            p.clear_since_wall = None;
            p.last_clear_wall = None;
        }
    }
    let mut returning = if r.operator.return_unknown {
        None
    } else {
        problem(
            s,
            &r.node,
            "blocked",
            r.operator.return_id.is_some(),
            r.seq,
            now,
            r.operator.return_started_wall.unwrap_or(now),
            cfg.clear_hold("blocked"),
            cfg.timing.takeover_after,
        )
    };
    if !had_return {
        if let (Some(p), Some(id)) = (&mut returning, &r.operator.return_id) {
            if id
                .split_once('-')
                .is_some_and(|(a, b)| a.parse::<u64>().is_ok() && b.parse::<i64>().is_ok())
            {
                p.key = id.clone();
                if let Some(saved) = s
                    .notice_problems
                    .iter_mut()
                    .find(|v| v.node == r.node && v.kind == "blocked")
                {
                    saved.key = id.clone();
                }
            }
        }
    }
    let mut report = r.clone();
    report
        .operator
        .alerts
        .retain(|kind| *kind != swarm_proto::wire::AlertKind::Approvals || review_needed);
    report.operator.return_id = returning.as_ref().map(identity);
    // This field is owned by the decider, never by the reporting node.
    report.operator.approval_review = s
        .approval_review
        .as_ref()
        .filter(|a| a.primary == r.node)
        .cloned();
    s.observations.retain(|o| o.report.node != r.node);
    s.observations.push(Observation {
        report,
        received_wall: now,
        problems,
        down_since_wall: None,
        return_since_wall: returning.map(|p| p.since_wall),
    });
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
    // Fresh working reports clear a down condition; silence never clears it.
    for i in 0..s.observations.len() {
        let o = &s.observations[i];
        let stale =
            now.saturating_sub(o.received_wall) >= cfg.timing.takeover_after.as_millis() as i64;
        let down = !o.report.state.working || stale;
        let node = o.report.node.clone();
        let seq = o.report.seq;
        if !down && node != r.node {
            s.observations[i].down_since_wall = None;
            continue;
        }
        let since = if stale {
            o.received_wall + cfg.timing.takeover_after.as_millis() as i64
        } else {
            now
        };
        let p = problem(
            s,
            &node,
            "first-down",
            down,
            seq,
            now,
            since,
            cfg.clear_hold("first-down"),
            cfg.timing.takeover_after,
        );
        s.observations[i].down_since_wall = p.map(|p| p.since_wall);
    }
    s.observations
        .retain(|o| s.list.iter().any(|n| n.name == o.report.node));
}
#[derive(Clone, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Target {
    subscription: swarm_proto::wire::PushSubscription,
    vapid_pkcs8: String,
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
                .pragma("secure_delete", "ON")
                .busy_timeout(Duration::from_secs(3)),
        )
        .await
        .map_err(|_| "push-store-open")?;
    sqlx::query("CREATE TABLE IF NOT EXISTS subscriptions(endpoint TEXT PRIMARY KEY, body TEXT NOT NULL);
        CREATE TABLE IF NOT EXISTS deliveries(outage_key TEXT NOT NULL, endpoint TEXT NOT NULL, state TEXT NOT NULL, at_wall INTEGER NOT NULL, PRIMARY KEY(outage_key,endpoint))").execute(&db).await.map_err(|_|"push-store-schema")?;
    let rows = sqlx::query("SELECT endpoint,body FROM subscriptions")
        .fetch_all(&db)
        .await
        .map_err(|_| "push-subscriptions-read")?;
    for row in rows {
        let endpoint: String = row.get("endpoint");
        let parsed=serde_json::from_str::<serde_json::Value>(row.get("body")).ok().and_then(|v| {
            serde_json::from_value::<Target>(serde_json::json!({"subscription":v.get("subscription")?,"vapid_pkcs8":v.get("vapid_pkcs8")?})).ok()
        });
        if let Some(q) = parsed {
            sqlx::query("UPDATE subscriptions SET body=? WHERE endpoint=?")
                .bind(serde_json::to_string(&q).map_err(|_| "push-subscription-damaged")?)
                .bind(endpoint)
                .execute(&db)
                .await
                .map_err(|_| "push-subscription-scrub")?;
        } else {
            eprintln!(
                "decider: push subscription damaged; removing this row, other phones continue"
            );
            sqlx::query("DELETE FROM subscriptions WHERE endpoint=?")
                .bind(endpoint)
                .execute(&db)
                .await
                .map_err(|_| "push-subscription-remove")?;
        }
    }
    Ok(db)
}
fn validate(q: &Subscribe) -> Result<(), Refusal> {
    let u = reqwest::Url::parse(&q.subscription.endpoint).map_err(|_| Refusal::Malformed)?;
    if u.scheme() != "https"
        || u.host_str().is_none()
        || !u.username().is_empty()
        || u.password().is_some()
        || q.subscription.endpoint.len() > 2048
        || push::decode(&q.subscription.p256dh)
            .map_err(|_| Refusal::Malformed)?
            .len()
            != 65
        || push::decode(&q.subscription.auth)
            .map_err(|_| Refusal::Malformed)?
            .len()
            != 16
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
        .bind(&q.subscription.endpoint).bind(serde_json::to_string(&Target {subscription:q.subscription.clone(),vapid_pkcs8:q.vapid_pkcs8.clone()}).map_err(|_|Refusal::Malformed)?).execute(&db).await;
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
    F: FnMut(Target, String, i64) -> Fut,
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
    // Never count time while this process was stopped. Even a same-boot
    // restart waits its stored validity + grace plus a full report window.
    if d.clock.now() < d.push_not_before {
        return Ok(());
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
    let (outage, text) = {
        let mut guard = d.inner.lock().unwrap_or_else(|p| p.into_inner());
        let Ok(state) = &mut guard.state else {
            return Ok(());
        };
        let p = problem(
            state,
            "decider",
            "no-primary",
            true,
            state.seqs.values().copied().max().unwrap_or(0),
            now,
            last,
            d.config().clear_hold("no-primary"),
            d.config().timing.takeover_after,
        )
        .expect("active condition");
        crate::state::store(&d.config().state_file, state).map_err(|_| "push-problem-store")?;
        (format!("swarm:no-primary:{}", identity(&p)), no_primary_text(state, now, d.config().no_primary_after))
    };
    let db = store(d).await?;
    let rows = sqlx::query("SELECT body FROM subscriptions")
        .fetch_all(&db)
        .await
        .map_err(|_| "push-subscriptions-read")?;
    for row in rows {
        let q: Target =
            serde_json::from_str(row.get("body")).map_err(|_| "push-subscription-damaged")?;
        let claim=sqlx::query("INSERT OR IGNORE INTO deliveries(outage_key,endpoint,state,at_wall) VALUES (?,?,'unknown',?)")
            .bind(&outage).bind(&q.subscription.endpoint).bind(now).execute(&db).await.map_err(|_|"push-claim")?;
        if claim.rows_affected() == 0 {
            continue;
        }
        let result = sender(q.clone(), text.clone(), now).await;
        if result.as_ref().err().map(String::as_str) == Some("push-gone") {
            sqlx::query("DELETE FROM subscriptions WHERE endpoint=?")
                .bind(&q.subscription.endpoint)
                .execute(&db)
                .await
                .map_err(|_| "push-subscription-remove")?;
        }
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
/// Use real reports from listed nodes to explain why the swarm cannot serve.
pub(crate) fn no_primary_text(state: &StateFile, now: i64, no_primary_after: Duration) -> String {
    use swarm_proto::wire::Reason;
    let reports: Vec<_> = state.observations.iter().filter(|o| {
        o.report.seq > 0 && state.list.iter().any(|n| n.name == o.report.node)
    }).collect();
    let recent: Vec<_> = reports.iter().copied().filter(|o| {
        now.saturating_sub(o.received_wall) < no_primary_after.as_millis() as i64
    }).collect();
    if !recent.iter().any(|o| o.report.state.copy_missing()) {
        return if recent.is_empty() {
            swarm_proto::wire::NO_REPORTS_NOTICE
        } else {
            swarm_proto::wire::NO_WORKING_REPORTS_NOTICE
        }.into();
    }
    let holders: Vec<_> = reports.iter().copied().filter(|o| !o.report.state.copy_missing()).collect();
    let mut details = Vec::new();
    for holder in holders {
        let name = &holder.report.node;
        if !recent.iter().any(|o| o.report.node == *name) {
            details.push(format!("{name} has a copy and is down. Bring it back."));
        } else {
            let reasons: Vec<_> = holder.report.state.why.iter().map(|why| match why {
                Reason::NoInternet => "internet unavailable",
                Reason::DiskLow => "disk space low",
                Reason::JobsNotRunning => "local jobs stopped",
                Reason::TicksNotRunning => "control jobs stopped",
                Reason::WhatsAppDown => "WhatsApp disconnected",
                Reason::NoWhatsAppDevice => "WhatsApp device unlinked",
                Reason::Reconciling => "return reconciliation in progress",
            }).collect();
            let cause = if reasons.is_empty() { "currently ineligible".to_string() } else { reasons.join(", ") };
            details.push(format!("{name} has a copy and reports {cause}. Check that node."));
        }
    }
    if details.is_empty() {
        if state.list.iter().all(|n| recent.iter().any(|o| o.report.node == n.name && o.report.state.copy_missing())) {
            details.push("Every listed node reports no confirmed copy. If the installation was never started or all copy records were lost, run 'nucleus swarm genesis' on the node that holds the original data.".into());
        } else {
            details.push("The reporting nodes lack a confirmed copy and other nodes have unknown copy status. Bring the other nodes back so their copies can be checked.".into());
        }
    }
    format!("Nucleus: no node serves. {} Open this dashboard to check the nodes.", details.join(" "))
}

async fn send(
    q: &Target,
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
        "https://nucleus.invalid/push",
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
    } else if matches!(r.status().as_u16(), 404 | 410) {
        Err("push-gone".into())
    } else {
        Err("push-refused".into())
    }
}
