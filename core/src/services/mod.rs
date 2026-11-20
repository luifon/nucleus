//! The service watch (ADR-049 §3.7, package C13).
//!
//! The watch list is in the operator's private registry
//! (`.nucleus/agents/registry.toml`, `[[service]]` entries, ruling D13.1),
//! read through its recorded hash like the profiles. Per service: a name
//! that one profile lists under `services` (its owner), a check (`http` with
//! an expected status, or `tcp`), the interval and the failures before
//! "stopped answering" (ruling D13.3: 3 checks 60 s apart), the passes that
//! end an outage, and optionally the node that hosts it (D13.2).
//!
//! `nucleus services check` (the control job `services-check`) runs the due
//! checks ([`check`]), keeps each service's state in `memory/services.db`
//! ([`store`]), and when a service stops answering emits one `alert` event
//! (`source = watch`) into intake (C11), which gives the owner one task.
//! When that task ends, the service is checked again: still down, one
//! code-owned WhatsApp notice per outage through the outbound queue
//! (unique index); back, history only. An outage ends when `recover`
//! consecutive checks pass, so a service that goes up and down sends at
//! most one message per outage.

pub mod check;
pub mod store;
#[cfg(test)]
mod tests;

use anyhow::{bail, Context, Result};
use serde::Deserialize;
use std::path::Path;

/// The job's name (`tools/jobs.toml`, `caller::ALERT_JOBS`).
pub const JOB: &str = "services-check";
/// The event source of the watch's alerts.
pub const SOURCE: &str = "watch";
/// Longest service name.
pub const MAX_NAME_CHARS: usize = 64;

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
struct Entry {
    name: String,
    check: String,
    #[serde(default)]
    url: Option<String>,
    #[serde(default)]
    expect_status: Option<u16>,
    #[serde(default)]
    host: Option<String>,
    #[serde(default)]
    port: Option<u16>,
    #[serde(default)]
    interval_secs: Option<u64>,
    #[serde(default)]
    failures: Option<u32>,
    #[serde(default)]
    recover: Option<u32>,
    #[serde(default)]
    node: Option<String>,
}

/// What is checked.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Target {
    /// One GET of `url` (http or https), passing when the status is
    /// `expect`.
    Http { url: String, host: String, expect: u16 },
    /// One TCP connection to `host:port`, closed at once.
    Tcp { host: String, port: u16 },
}

impl Target {
    pub fn host(&self) -> &str {
        match self {
            Target::Http { host, .. } | Target::Tcp { host, .. } => host,
        }
    }
}

/// One watched service.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Service {
    pub name: String,
    /// The profile that lists it under `services`.
    pub owner: String,
    pub target: Target,
    pub interval_secs: u64,
    pub failures: u32,
    pub recover: u32,
    pub node: Option<String>,
}

/// Whether `host` is this machine (the only targets a test instance may
/// check).
pub fn is_local(host: &str) -> bool {
    let h = host.trim_start_matches('[').trim_end_matches(']');
    h.eq_ignore_ascii_case("localhost") || h.parse::<std::net::IpAddr>().is_ok_and(|ip| ip.is_loopback())
}

/// The watch list in the registry text `text`, checked against the
/// profiles: every name kebab-case, listed by exactly one profile; a check
/// of a known kind with its fields; http and https URLs only.
pub fn parse(text: &str, profiles: &[crate::agents::profiles::Profile]) -> Result<Vec<Service>> {
    #[derive(Deserialize)]
    struct Only {
        #[serde(default)]
        service: Vec<Entry>,
    }
    let v: toml::Value = toml::from_str(text).context("reading the registry")?;
    let only: Only = match v.get("service") {
        Some(s) => toml::Value::Table([("service".to_string(), s.clone())].into_iter().collect()).try_into().context("reading [[service]]")?,
        None => return Ok(Vec::new()),
    };
    let mut out: Vec<Service> = Vec::new();
    for e in only.service {
        let bad = |why: &str| anyhow::anyhow!("[[service]] {:?}: {why}", e.name.chars().take(MAX_NAME_CHARS).collect::<String>());
        if e.name.is_empty()
            || e.name.len() > MAX_NAME_CHARS
            || !e.name.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
        {
            return Err(bad("the name is not lowercase kebab-case"));
        }
        if out.iter().any(|s| s.name == e.name) {
            return Err(bad("listed twice"));
        }
        let owners: Vec<&str> = profiles.iter().filter(|p| p.services.iter().any(|s| *s == e.name)).map(|p| p.name.as_str()).collect();
        let [owner] = owners[..] else { return Err(bad("exactly one profile must list it under `services`")) };
        let target = match e.check.as_str() {
            "http" => {
                let raw = e.url.as_deref().ok_or_else(|| bad("an http check needs `url`"))?;
                let url = reqwest::Url::parse(raw).map_err(|_| bad("the url does not parse"))?;
                if !matches!(url.scheme(), "http" | "https") {
                    return Err(bad("only http and https URLs"));
                }
                if !url.username().is_empty() || url.password().is_some() {
                    return Err(bad("the url carries credentials"));
                }
                let host = url.host_str().ok_or_else(|| bad("the url has no host"))?.to_string();
                Target::Http { url: url.to_string(), host, expect: e.expect_status.unwrap_or(200) }
            }
            "tcp" => Target::Tcp {
                host: e.host.clone().filter(|h| !h.is_empty()).ok_or_else(|| bad("a tcp check needs `host`"))?,
                port: e.port.ok_or_else(|| bad("a tcp check needs `port`"))?,
            },
            _ => return Err(bad("check is http or tcp")),
        };
        out.push(Service {
            name: e.name.clone(),
            owner: owner.to_string(),
            target,
            interval_secs: e.interval_secs.unwrap_or(60).max(10),
            failures: e.failures.unwrap_or(3).max(1),
            recover: e.recover.unwrap_or(3).max(1),
            node: e.node.clone(),
        });
    }
    Ok(out)
}

/// The watch list of the workspace: the registry text whose hash the
/// operator recorded, and the trusted profiles.
pub async fn list(work: &crate::work::pipeline::Ctx) -> Result<Vec<Service>> {
    let learner = crate::skill_learner::open(&work.ws).await?;
    let text = crate::agents::trust::verified_registry_text(&learner, &work.ws).await;
    let profiles = crate::work::pipeline::trusted_agent_profiles(work, &learner).await;
    learner.close().await;
    let Some(text) = text? else { return Ok(Vec::new()) };
    parse(&text, &profiles?)
}

/// The number of watched services and of those not on this machine, from
/// the registry file as it is (for `nucleus instance check`; no trust
/// check, nothing is started from it).
pub fn count_targets(workspace_root: &Path) -> Result<(usize, usize)> {
    let path = crate::agents::profiles::registry_path(workspace_root);
    let Some(text) = crate::agents::profiles::read_regular(&path, 256 * 1024)? else { return Ok((0, 0)) };
    let v: toml::Value = toml::from_str(&text).context("reading the registry")?;
    let Some(list) = v.get("service").and_then(|s| s.as_array()) else { return Ok((0, 0)) };
    let mut non_local = 0;
    for s in list {
        let host = match (s.get("url").and_then(|u| u.as_str()), s.get("host").and_then(|h| h.as_str())) {
            (Some(u), _) => reqwest::Url::parse(u).ok().and_then(|u| u.host_str().map(str::to_string)).unwrap_or_default(),
            (None, Some(h)) => h.to_string(),
            _ => String::new(),
        };
        if !is_local(&host) {
            non_local += 1;
        }
    }
    Ok((list.len(), non_local))
}

/// A test instance checks only targets on this machine; anything else is
/// refused by code before any connection.
pub fn check_allowed(target: &Target, test_instance: bool) -> Result<()> {
    if test_instance && !is_local(target.host()) {
        bail!("services-not-local: a test instance checks only targets on localhost");
    }
    Ok(())
}

/// What one pass of the job did, for its log line.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Report {
    pub checked: Vec<String>,
    pub opened: Vec<String>,
    pub ended: Vec<String>,
    pub notices: Vec<String>,
    /// Outages whose lost event was recorded in this pass (review C13-02).
    pub repaired: Vec<String>,
}

/// The node that hosts service `name` (ruling D13.2), when the list names
/// one: its diagnosing task runs there.
pub async fn node_of(work: &crate::work::pipeline::Ctx, name: &str) -> Option<String> {
    list(work).await.ok()?.into_iter().find(|s| s.name == name).and_then(|s| s.node)
}

fn due(state: Option<&store::State>, interval_secs: u64) -> bool {
    let Some(last) = state.and_then(|s| s.last_check.as_deref()) else { return true };
    match chrono::DateTime::parse_from_rfc3339(last) {
        // A few seconds early counts: the job runs every interval.
        Ok(t) => (chrono::Utc::now() - t.with_timezone(&chrono::Utc)).num_seconds() + 5 >= interval_secs as i64,
        Err(_) => true,
    }
}

/// One pass of the job: the due checks, an alert for each outage that
/// opened, and for each outage whose diagnosing task ended a new check
/// (still down: one notice).
///
/// Review C13-01: an alert of source `watch` is created only here, from a
/// check this process ran itself and that failed; no caller identity is
/// read, and `nucleus events emit` refuses the source. A process that runs
/// `nucleus services check` by hand causes only real checks of the listed
/// services.
pub async fn run_once(work: &crate::work::pipeline::Ctx) -> Result<Report> {
    let services = list(work).await?;
    let db = store::open(&work.ws).await?;
    let mut r = Report::default();
    // ADR-049 S6: each unit (a check with its alert, a repaired event, a
    // notice) runs only while this node still holds a control permit.
    let unit = || crate::swarm::gate::unit_continues(&work.ws, "services check");
    let stopped = check_due(&work.ws, work.test_instance, &db, &services, &mut r, |name, event_ref, detail| {
        let ev = outage_event(name, event_ref, detail);
        async move { crate::work::pipeline::record_event_from(work, &ev, true).await.map(|_| ()) }
    })
    .await?;
    if stopped {
        db.close().await;
        return Ok(r);
    }
    // Review C13-02: an outage committed without its event (an error or a
    // crash between the two) gets it now. The event and the arrival are
    // unique by (source, external id), so this records them exactly once.
    let intake_db = crate::intake::store::open(&work.ws).await?;
    for o in store::unchecked(&db).await? {
        if !unit() {
            db.close().await;
            return Ok(r);
        }
        if crate::intake::store::arrival_by_ref(&intake_db, SOURCE, &o.event_ref).await?.is_none() {
            let detail = o.detail.clone().unwrap_or_default();
            crate::work::pipeline::record_event_from(work, &outage_event(&o.name, &o.event_ref, &detail), true).await?;
            r.repaired.push(o.name.clone());
        }
    }
    // The diagnosing task's end: the service is checked again; still down
    // gives the outage's one notice.
    for o in store::unchecked(&db).await? {
        let Some(s) = services.iter().find(|s| s.name == o.name) else { continue };
        if !unit() {
            break;
        }
        let Some(task) = diagnosis_ended(work, &intake_db, &o.event_ref).await? else { continue };
        let Some(c) = check::run(&work.ws, &s.target, work.test_instance).await else { continue };
        if !store::task_checked(&db, o.id, c.up).await? || c.up {
            continue;
        }
        if store::claim_notice(&db, o.id).await? {
            let link = match (&work.public_url, &task) {
                (Some(u), Some(t)) => format!("{}/tasks?task={t}", u.trim_end_matches('/')),
                (Some(u), None) => format!("{}/needs-you", u.trim_end_matches('/')),
                _ => String::new(),
            };
            let name: String = s.name.chars().take(MAX_NAME_CHARS).collect();
            let body = crate::work::fill(&work.cfg.texts.services_still_down, &[("service", &name), ("link", &link)]);
            crate::whatsapp_queue::enqueue_text_once(
                &work.wa,
                crate::whatsapp_queue::INBOX_CHAT_OPERATOR_DM,
                &body,
                "services",
                &format!("services:outage:{}", o.id),
            )
            .await?;
            r.notices.push(s.name.clone());
        }
    }
    db.close().await;
    Ok(r)
}

/// The due checks of one pass, one unit each (ADR-049 S6: each check with
/// its alert runs only while this node holds a control permit). `opened`
/// records the alert of an outage that opened. True when the permit ended
/// (nothing more of the pass runs).
async fn check_due<F, Fut>(ws: &std::path::Path, test_instance: bool, db: &sqlx::SqlitePool, services: &[Service], r: &mut Report, opened: F) -> Result<bool>
where
    F: Fn(&str, &str, &str) -> Fut,
    Fut: std::future::Future<Output = Result<()>>,
{
    for s in services {
        if !crate::swarm::gate::unit_continues(ws, "services check") {
            return Ok(true);
        }
        let st = store::state(db, &s.name).await?;
        if !due(st.as_ref(), s.interval_secs) {
            continue;
        }
        // Package S3: a check that waited at the send gate records nothing.
        let Some(c) = check::run(ws, &s.target, test_instance).await else { continue };
        r.checked.push(s.name.clone());
        match store::record(db, &s.name, c.up, &c.detail, s.failures, s.recover).await? {
            store::Change::Opened { event_ref, .. } => {
                opened(&s.name, &event_ref, &c.detail).await?;
                r.opened.push(s.name.clone());
            }
            store::Change::Ended { .. } => r.ended.push(s.name.clone()),
            store::Change::None => {}
        }
    }
    Ok(false)
}

/// The alert of an outage (code-owned title; the check's result is the
/// body, which the diagnosing task gets only inside the data fence).
fn outage_event(name: &str, event_ref: &str, detail: &str) -> crate::work::NewEvent {
    let now = crate::timestamp::now();
    crate::work::NewEvent {
        source: SOURCE.into(),
        external_id: event_ref.into(),
        project: Some(name.into()),
        kind: "alert".into(),
        title: format!("Service {name} stopped answering"),
        body: detail.into(),
        author: Some(JOB.into()),
        labels: vec![],
        url: None,
        state: "open".into(),
        created_at: Some(now.clone()),
        updated_at: Some(now),
        raw: serde_json::json!({ "emitted_by": JOB }),
        accepted: false,
    }
}

/// Whether the diagnosing work of outage event `event_ref` has ended:
/// `Some(Some(task))` when its task ended, `Some(None)` when no task will
/// come (the arrival was not assigned or failed), `None` while it waits or
/// runs.
async fn diagnosis_ended(work: &crate::work::pipeline::Ctx, intake_db: &sqlx::SqlitePool, event_ref: &str) -> Result<Option<Option<String>>> {
    let Some(a) = crate::intake::store::arrival_by_ref(intake_db, SOURCE, event_ref).await? else { return Ok(None) };
    match a.state.as_str() {
        "unassigned" | "unclear" | "failed" => return Ok(Some(None)),
        "started" => {}
        _ => return Ok(None),
    }
    let Some(task) = crate::intake::store::assignment(intake_db, a.id).await?.and_then(|s| s.started_ref).and_then(|r| r.strip_prefix("task:").map(str::to_string))
    else {
        return Ok(Some(None));
    };
    let status: Option<String> = sqlx::query_scalar("SELECT status FROM tasks WHERE id = ?1").bind(&task).fetch_optional(&work.tasks_db).await?;
    Ok(match status.as_deref() {
        Some("queued" | "running") => None,
        _ => Some(Some(task)),
    })
}
