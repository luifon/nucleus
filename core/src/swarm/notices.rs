//! Operator notices (S13). The queue's unique index is the authority,
//! including after a crash/restart; inputs are closed code-owned words.
use super::{
    role::{self, Local},
    wire::{self, AlertKind, CloneInfo, NodeState, OperatorStatus},
};
use anyhow::{bail, Context, Result};
use serde::Deserialize;
use std::{path::Path, time::Duration};
use swarm_proto::clock::Clock;

#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
#[serde(default, deny_unknown_fields)]
pub struct Texts {
    /// A return waits for the operator: `{count}` decisions of his.
    pub blocked: String,
    /// A return has waited longer than `[swarm] return_stall_notice_after`
    /// for the code or the other node (`{cause}`, `{bound}`).
    pub stalled: String,
    /// Every clone to a peer has failed longer than `[swarm]
    /// clone_failing_after` (`{peer}`, `{dbs}`, `{bound}`, `{cause}`,
    /// `{repair}`).
    pub clone_failing: String,
    pub action: String,
    pub first_down: String,
    pub decider_outage: String,
    /// The decider's certificate that this node's machine renews ends within
    /// `wire::DECIDER_CERT_WARN_DAYS` (`{when}`: "ends in N day(s)" or "has
    /// expired").
    pub decider_certificate: String,
}
impl Default for Texts {
    fn default() -> Self {
        Self {
            blocked: BLOCKED_TEXT.into(),
            stalled: STALLED_TEXT.into(),
            clone_failing: CLONE_FAILING_TEXT.into(),
            action: "Nucleus needs you: {node} needs you to {action}. {link}".into(),
            first_down: "Nucleus needs you: the first node, {node}, is still down. {link}".into(),
            decider_outage:
                "The decider cannot be reached from any node; Nucleus continues on {node}. {link}"
                    .into(),
            decider_certificate: DECIDER_CERT_TEXT.into(),
        }
    }
}
pub const BLOCKED_TEXT: &str = "Nucleus needs you: {node}'s return waits for {count} decision(s) of yours ('nucleus swarm return list' shows them). {link}";
pub const STALLED_TEXT: &str = "Nucleus needs you to look: {node}'s return has not finished after {bound}; it waits for {cause}, not for a decision of yours. {link}";
pub const CLONE_FAILING_TEXT: &str = "Nucleus needs you: every clone of {dbs} from {node} to {peer} has failed for more than {bound}: {cause}.{repair} {link}";
pub const DECIDER_CERT_TEXT: &str = "Nucleus needs you: the decider's certificate {when} (seen by {node}); its renewal or delivery has failed. Check the certificate job on the machine that renews it (tools/deploy/README.md, The decider). {link}";
const LOCAL_ALERTS: &str = "memory/swarm/operator-alerts.json";
/// Per-machine producers report only a kind. Success clears the problem;
/// recoveries stay in history. Unreadable state is an error.
pub fn record_local(ws: &Path, kind: AlertKind, active: bool) -> Result<bool> {
    let local = Local::load(ws)?;
    if !local.cfg.enabled {
        return Ok(false);
    }
    let _lock = super::state::role_lock(ws)?;
    let mut alerts = read_local(ws)?;
    if active == alerts.iter().any(|a| a.kind == kind) {
        return Ok(true);
    }
    alerts.retain(|a| a.kind != kind);
    if active {
        alerts.push(wire::AlertEpisode {
            kind,
            key: uuid::Uuid::new_v4().to_string(),
        })
    }
    role::write_private(&ws.join(LOCAL_ALERTS), &serde_json::to_vec(&alerts)?)?;
    Ok(true)
}
fn read_local(ws: &Path) -> Result<Vec<wire::AlertEpisode>> {
    use std::io::Read;
    match std::fs::File::open(ws.join(LOCAL_ALERTS)) {
        Ok(file) => {
            let mut bytes = Vec::new();
            file.take(16 * 1024 + 1).read_to_end(&mut bytes)?;
            if bytes.len() > 16 * 1024 {
                bail!("swarm-local-alerts-too-large");
            }
            let alerts: Vec<wire::AlertEpisode> = serde_json::from_slice(&bytes)?;
            if alerts.len() > wire::ALERT_KINDS.len()
                || alerts.iter().enumerate().any(|(i, a)| {
                    a.key.is_empty()
                        || a.key.len() > 64
                        || !a
                            .key
                            .bytes()
                            .all(|c| c.is_ascii_alphanumeric() || c == b'-')
                        || alerts[..i].iter().any(|b| b.kind == a.kind)
                })
            {
                bail!("swarm-local-alerts-malformed");
            }
            Ok(alerts)
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(vec![]),
        Err(e) => Err(e.into()),
    }
}
pub async fn clone_info(ws: &Path) -> Result<CloneInfo> {
    let rows = super::store::list(ws).await?;
    Ok(CloneInfo {
        last_sent_wall: rows
            .iter()
            .filter(|r| r.direction == "sent")
            .map(|r| r.at_wall)
            .min(),
        last_received_wall: rows
            .iter()
            .filter(|r| r.direction == "received")
            .map(|r| r.at_wall)
            .min(),
    })
}
pub fn parse_key_expiry(bytes: &[u8]) -> Option<i64> {
    let v: serde_json::Value = serde_json::from_slice(bytes).ok()?;
    let s = v.get("Self")?.get("KeyExpiry")?.as_str()?;
    let t = chrono::DateTime::parse_from_rfc3339(s).ok()?;
    (t.timestamp() > 0).then_some(t.timestamp_millis())
}
/// Local status only. Absent program, bad output or timeout: not determined.
fn tailnet_program(ws: &Path) -> Option<std::path::PathBuf> {
    let text = std::fs::read_to_string(ws.join("nucleus.toml")).ok()?;
    let settings: toml::Value = toml::from_str(&text).ok()?;
    let bin = settings
        .get("nodes")
        .and_then(|n| n.get("tailscale_bin"))
        .and_then(|v| v.as_str())
        .unwrap_or("tailscale");
    let expanded = crate::config::expand_home(bin);
    let path = if expanded.is_absolute() || bin.contains('/') {
        let path = if expanded.is_absolute() {
            expanded
        } else {
            ws.join(expanded)
        };
        path.is_file().then_some(path)
    } else {
        std::env::split_paths(&std::env::var_os("PATH")?)
            .map(|p| p.join(bin))
            .find(|p| p.is_file())
    }?;
    let path = path.canonicalize().ok()?;
    let workspace = ws.canonicalize().ok()?;
    (!path.starts_with(workspace)).then_some(path)
}
async fn key_expiry(ws: &Path, timeout: Duration) -> Option<i64> {
    let program = tailnet_program(ws)?;
    type Cache = std::collections::BTreeMap<std::path::PathBuf, (std::time::Instant, Option<i64>)>;
    static CACHE: std::sync::Mutex<Option<Cache>> = std::sync::Mutex::new(None);
    {
        let g = CACHE.lock().unwrap_or_else(|p| p.into_inner());
        if let Some((at, value)) = g.as_ref().and_then(|c| c.get(&program)) {
            if at.elapsed() < Duration::from_secs(3600) {
                return *value;
            }
        }
    }
    let mut cmd = tokio::process::Command::new(&program);
    cmd.args(["status", "--json"]).kill_on_drop(true);
    let value = match tokio::time::timeout(timeout, cmd.output()).await {
        Ok(Ok(out)) if out.status.success() => parse_key_expiry(&out.stdout),
        _ => None,
    };
    CACHE
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .get_or_insert_with(Default::default)
        .insert(program, (std::time::Instant::now(), value));
    value
}
// Unknown status cannot end a known problem or give it a new identity.
fn observe_key_expiry(ws: &Path, expiry: Option<i64>, now: i64) -> Result<()> {
    if let Some(expiry) = expiry {
        record_local(
            ws,
            AlertKind::RenewTailnetKey,
            expiry <= now + 14 * 86_400_000,
        )?;
    }
    Ok(())
}
/// Count and identify every failed notice input; an observer can never
/// prevent a liveness report. Callers retain independent successful kinds.
static INPUT_ERRORS: std::sync::Mutex<std::collections::BTreeMap<&'static str, u64>> =
    std::sync::Mutex::new(std::collections::BTreeMap::new());
pub fn input_error_count(kind: &str) -> u64 {
    INPUT_ERRORS
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .get(kind)
        .copied()
        .unwrap_or(0)
}
pub fn input_or_default<T: Default>(kind: &'static str, result: Result<T>) -> T {
    match result {
        Ok(value) => value,
        Err(error) => {
            let mut counts = INPUT_ERRORS.lock().unwrap_or_else(|p| p.into_inner());
            *counts.entry(kind).or_default() += 1;
            eprintln!(
                "swarm notice input {kind}: {error:#}; report continues (errors {})",
                counts[kind]
            );
            T::default()
        }
    }
}
pub async fn local_status(ws: &Path, local: &Local, state: &NodeState) -> Result<OperatorStatus> {
    let expiry = if local.instance == wire::InstanceKind::Test {
        None
    } else {
        key_expiry(
            ws,
            input_or_default(
                "renew-tailnet-key",
                crate::config::parse_duration(&local.cfg.tailnet_status_timeout),
            ),
        )
        .await
    };
    input_or_default(
        "renew-tailnet-key",
        observe_key_expiry(ws, expiry, chrono::Utc::now().timestamp_millis()),
    );
    let local_alerts = read_local(ws);
    let mut unknown_alerts = if local_alerts.is_err() {
        wire::ALERT_KINDS.to_vec()
    } else {
        vec![]
    };
    let episodes = input_or_default("local-alerts", local_alerts);
    let mut alerts: Vec<AlertKind> = episodes.iter().map(|a| a.kind).collect();
    for why in &state.why {
        let kind = match why {
            wire::Reason::NoWhatsAppDevice => AlertKind::LinkDevice,
            wire::Reason::DiskLow => AlertKind::Disk,
            wire::Reason::JobsNotRunning => AlertKind::Jobs,
            wire::Reason::TicksNotRunning => AlertKind::Ticks,
            wire::Reason::WhatsAppDown => AlertKind::WhatsApp,
            _ => continue,
        };
        if !alerts.contains(&kind) {
            alerts.push(kind);
        }
    }
    let returning = super::state::returning(ws);
    let return_unknown = returning.is_err();
    let returning = input_or_default("blocked", returning);
    let stored = role::load(ws).map_err(anyhow::Error::msg);
    let answer_unknown = stored.is_err();
    let stored = input_or_default("answer", stored);
    let verified = stored.as_ref().and_then(|s| {
        input_or_default(
            "approvals",
            role::verified(local, s)
                .map(Some)
                .map_err(anyhow::Error::msg),
        )
    });
    if (answer_unknown || (stored.is_some() && verified.is_none()))
        && !unknown_alerts.contains(&AlertKind::Approvals)
    {
        unknown_alerts.push(AlertKind::Approvals);
    }
    let answer_remaining_ms = stored.as_ref().zip(verified.as_ref()).and_then(|(s, a)| {
        use swarm_proto::clock::{Clock, SystemClock};
        (SystemClock.boot_id().as_deref() == Some(&s.boot_id)).then(|| {
            (s.sent_at_boot_ms + a.validity_ms).saturating_sub(SystemClock.now().as_millis() as u64)
        })
    });
    let count = approval_count(ws).await;
    let approval_count_error = count.is_err();
    let pending_approvals = input_or_default("approvals-count", count);
    if let Some(a) = verified {
        let review = approval_loss_pending(ws, local, &a);
        if review.is_err() && !unknown_alerts.contains(&AlertKind::Approvals) {
            unknown_alerts.push(AlertKind::Approvals);
        }
        if input_or_default("approvals-review", review) {
            alerts.push(AlertKind::Approvals);
        }
    }
    Ok(OperatorStatus {
        signer_inspector_episode: own_inspector_episode(ws, chrono::Utc::now().timestamp_millis()),
        unknown_alerts,
        return_unknown,
        sent_notices: input_or_default("sent-notices", sent_notices(ws).await),
        episodes,
        pending_approvals,
        approval_count_error,
        approval_review: None,
        answer_remaining_ms,
        alerts,
        tailnet_key_expiry_wall: expiry,
        return_id: returning
            .as_ref()
            .map(|r| {
                if r.generation == 0 {
                    format!("{}-{}", r.since_term, r.at_wall)
                } else {
                    format!("{}-{}-{}", r.since_term, r.at_wall, r.generation)
                }
            }),
        return_started_wall: returning.map(|r| r.at_wall),
        supervisor: supervisor_status(ws, local, state),
        whatsapp_role_problem: whatsapp_role_problem(ws),
        copy_problem: super::copy::problem(
            ws, local,
            role::load(ws).ok().flatten().and_then(|s| role::verified(local, &s).ok()).and_then(|a| a.primary).as_deref(),
            chrono::Utc::now().timestamp_millis(),
        ),
        decider_certificate: own_decider_cert(ws, chrono::Utc::now().timestamp_millis()),
        // M4: the notices this node owes for closed interrupted returns;
        // the primary sends them for it.
        superseded: input_or_default("superseded", super::agent::superseded::owed(ws).await).into_iter().take(8).collect(),
    })
}

/// The status file of the decider's certificate job on this machine
/// (`instance_names::Names::decider_cert_status`, by this instance's
/// prefix); none for a prefix the names rule refuses.
pub fn decider_cert_status_path(ws: &Path) -> Option<std::path::PathBuf> {
    use crate::instance_names as n;
    // The tests never read a machine's real status file.
    if cfg!(test) {
        return Some(ws.join("decider-cert-status.json"));
    }
    let prefix = crate::instance::instance_prefix(ws).filter(|p| p != n::DEFAULT_PREFIX);
    if prefix.as_deref().is_some_and(|p| n::pattern_problem(p).is_some()) {
        return None;
    }
    Some(n::names_for(prefix.as_deref(), n::Os::Linux).decider_cert_status.into())
}

/// This node's decider certificate problem (review M5): the certificate
/// the decider's front presented on this node's own connections
/// (`decider_tls::SERVED_FILE`, written by the reporter from every report's
/// connection and a daily bounded probe) decides whenever it ends within
/// `wire::DECIDER_CERT_WARN_DAYS`, whatever the certificate machine says;
/// otherwise the certificate job's status file on this machine counts
/// while no served certificate was seen in the last two days.
fn own_decider_cert(ws: &Path, now: i64) -> Option<wire::DeciderCertificate> {
    let served = super::decider_tls::served(ws);
    if let Some(s) = served.filter(|s| within_warning(s.not_after_wall, now)) {
        return Some(wire::DeciderCertificate { not_after_wall: s.not_after_wall });
    }
    if served.is_some_and(|s| now.saturating_sub(s.seen_wall) < 2 * 86_400_000) {
        return None;
    }
    decider_cert_problem(&decider_cert_status_path(ws)?, now)
}

fn within_warning(not_after_wall: i64, now: i64) -> bool {
    not_after_wall > 0 && not_after_wall <= now.saturating_add(wire::DECIDER_CERT_WARN_DAYS * 86_400_000)
}

/// A small file another user writes (review M4): opened without following
/// a link and without blocking (a FIFO answers at once), accepted only as a
/// regular file of at most `max` bytes that its group and others cannot
/// write, owned by root or by the owner of its folder; read on its own
/// thread within `limit` (a hung file system gives no answer, never a
/// stalled caller).
pub fn read_small_file(path: &Path, max: u64, limit: std::time::Duration) -> Option<Vec<u8>> {
    let p = path.to_path_buf();
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::Builder::new()
        .name("small-file-read".into())
        .spawn(move || {
            let _ = tx.send(read_small_file_now(&p, max));
        })
        .ok()?;
    rx.recv_timeout(limit).ok().flatten()
}

fn read_small_file_now(path: &Path, max: u64) -> Option<Vec<u8>> {
    use std::io::Read;
    use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
    let file = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC)
        .open(path)
        .ok()?;
    let meta = file.metadata().ok()?;
    if !meta.file_type().is_file() || meta.mode() & 0o022 != 0 || meta.len() > max {
        return None;
    }
    let folder_owner = std::fs::symlink_metadata(path.parent()?).ok()?.uid();
    if meta.uid() != 0 && meta.uid() != folder_owner {
        return None;
    }
    let mut bytes = Vec::new();
    file.take(max + 1).read_to_end(&mut bytes).ok()?;
    (bytes.len() as u64 <= max).then_some(bytes)
}

/// The decider's certificate problem of this machine: the certificate the
/// job last delivered ends within `wire::DECIDER_CERT_WARN_DAYS` (a failed
/// renewal or delivery). No status file (the job does not run here) or an
/// unreadable one gives none: `nucleus instance check` reads the served
/// certificate itself.
pub fn decider_cert_problem(path: &Path, now: i64) -> Option<wire::DeciderCertificate> {
    #[derive(Deserialize)]
    struct Status {
        format: u32,
        not_after_wall: i64,
    }
    let bytes = read_small_file(path, 4096, std::time::Duration::from_secs(2))?;
    let status: Status = serde_json::from_slice(&bytes).ok()?;
    (status.format == 1 && within_warning(status.not_after_wall, now))
        .then_some(wire::DeciderCertificate { not_after_wall: status.not_after_wall })
}

const DECIDER_CERT_BUCKET: i64 = 30 * 86_400_000;

/// One problem per certificate, whichever node reports it (review L4):
/// the key is the 30-day period of its end, and only ends from 30 days ago
/// to the warning bound count, so whoever writes a status file can raise at
/// most a few distinct notices, never one per value. A renewed certificate
/// ends the problem; a later failing one is a new problem.
fn add_decider_cert(out: &mut Vec<Pending>, node: &str, c: wire::DeciderCertificate, now: i64, template: &str, link: &str) {
    if !node_ok(node) || !within_warning(c.not_after_wall, now) || c.not_after_wall < now.saturating_sub(DECIDER_CERT_BUCKET) {
        return;
    }
    let key = format!("swarm:decider-cert:{}", c.not_after_wall.div_euclid(DECIDER_CERT_BUCKET));
    if out.iter().any(|p| p.key == key) {
        return;
    }
    let when = if c.not_after_wall <= now {
        "has expired".to_string()
    } else {
        let days = (c.not_after_wall - now) / 86_400_000;
        if days == 1 { "ends in 1 day".to_string() } else { format!("ends in {days} days") }
    };
    add_pending(out, key, node, "decider-cert", render_vars(template, node, &[("{when}", &when)], link));
}

fn whatsapp_role_problem(ws: &Path) -> Option<wire::WhatsAppRoleProblem> {
    #[derive(serde::Deserialize)]
    struct State {
        format: u32,
        cause: Option<String>,
        at_wall: i64,
    }
    let bytes = std::fs::read(ws.join("memory/swarm/whatsapp-role-problem.json")).ok()?;
    let state: State = serde_json::from_slice(&bytes).ok()?;
    if state.format != 1 || state.at_wall <= 0 {
        return None;
    }
    let cause = state.cause?;
    use wire::WhatsAppRoleCause::*;
    let cause = if cause.starts_with("NUCLEUS_DECIDER_URL in the process environment differs") {
        DeciderUrlOverride
    } else if cause.starts_with("clock subprocess exceeded") {
        ClockTimeout
    } else if cause.starts_with("clock ") {
        ClockReadFailed
    } else {
        SettingsRefused
    };
    Some(wire::WhatsAppRoleProblem { since_wall: state.at_wall, cause })
}

fn add_whatsapp_role_problem(out: &mut Vec<Pending>, node: &str, problem: wire::WhatsAppRoleProblem, link: &str) {
    if !node_ok(node) || problem.since_wall <= 0 {
        return;
    }
    let key = format!("swarm:whatsapp-role:{node}:{}", problem.since_wall);
    if out.iter().any(|p| p.key == key) {
        return;
    }
    let cause = match problem.cause {
        wire::WhatsAppRoleCause::DeciderUrlOverride => "its process decider URL differs from the workspace settings",
        wire::WhatsAppRoleCause::ClockTimeout => "the clock check timed out",
        wire::WhatsAppRoleCause::ClockReadFailed => "the clock check failed",
        wire::WhatsAppRoleCause::SettingsRefused => "the workspace settings check failed",
    };
    add_pending(out, key, node, "whatsapp-role", render_vars(
        "Nucleus needs you: the WhatsApp bot on {node} cannot read its role ({cause}). Check its log and restart the bot. {link}",
        node, &[("{cause}", cause)], link,
    ));
}

/// F-S: the window supervisor's problem this report carries: the cause the
/// node's own check found (settings refused, binary missing), or, while the
/// self-check finds "jobs not running", the job's own failure line.
fn supervisor_status(ws: &Path, local: &Local, state: &NodeState) -> Option<wire::SupervisorProblem> {
    if let Some(p) = super::supervisor_check::current(ws) {
        return Some(p);
    }
    if !state.why.contains(&wire::Reason::JobsNotRunning) {
        return None;
    }
    let within = local.cfg.timing().map(|t| t.jobs_within).unwrap_or(Duration::from_secs(180)).max(Duration::from_secs(120));
    super::supervisor_check::stale_cause(ws, within, chrono::Utc::now().timestamp_millis())
}

/// F-S: the one code-owned line of a node whose window supervisor refuses
/// the settings or is missing.
pub fn supervisor_text(node: &str, cause: &wire::SupervisorCause, link: &str) -> Result<String> {
    if !node_ok(node) {
        bail!("swarm-notice-invalid-node")
    }
    render_vars("Nucleus needs you: {line} {link}", node, &[("{line}", &super::supervisor_check::line(node, cause))], link)
}

/// F-S: one problem per node and episode (the time its cause was first
/// seen; L3: the episode is the cause's kind), key
/// `swarm:supervisor:<node>:<since>`. M1: a needs-you line; a notice only
/// once an install refused because of it or it has stood `[swarm]
/// supervisor_notice_after` ([`super::supervisor_check::notice_due`]).
fn add_supervisor(out: &mut Vec<Pending>, local: &Local, node: &str, p: &wire::SupervisorProblem, link: &str, now: i64) {
    if !p.cause.found_by_check() {
        return;
    }
    let key = format!("swarm:supervisor:{node}:{}", p.since_wall);
    if out.iter().any(|q| q.key == key) {
        return;
    }
    let after = input_or_default(
        "supervisor",
        crate::config::parse_duration(&local.cfg.supervisor_notice_after).map(|d| Some(d.as_millis() as i64)),
    );
    let line_only = !super::supervisor_check::notice_due(p, now, after);
    add_pending(out, key, node, "supervisor", supervisor_text(node, &p.cause, link));
    if let Some(last) = out.last_mut().filter(|q| q.kind == "supervisor") {
        last.line_only = line_only;
    }
}

/// F-7b and M3/M4 of the review after the acceptance: the notices owed
/// for returns closed because a later serving term interrupted them. This
/// node's own rows (`superseded_notices`), and, on the node that sends, the
/// rows another node carries in its report, keyed by that node's key.
pub async fn superseded_problems(ws: &Path, local: &Local, a: Option<&wire::Answer>, link: &str, out: &mut Vec<Pending>) {
    let own = input_or_default("superseded", super::agent::superseded::owed(ws).await);
    let mut add = |node: &str, o: &wire::SupersededOwed| {
        let prefix = format!("swarm:superseded:{node}:");
        let key_ok = o.key.starts_with(&prefix) && o.key.len() <= 160 && o.key.bytes().all(|c| c.is_ascii_alphanumeric() || matches!(c, b':' | b'-' | b'_'));
        if !key_ok || out.iter().any(|q| q.key == o.key) {
            return;
        }
        match super::agent::superseded::text(o) {
            Some(t) => add_pending(out, o.key.clone(), node, "superseded", render_vars(&t, node, &[], link)),
            None => input_or_default::<()>("superseded", Err(anyhow::anyhow!("swarm-notice-invalid-superseded"))),
        }
    };
    for o in &own {
        add(&local.node, o);
    }
    let Some(a) = a else { return };
    for o in &a.observations {
        let name = &o.report.node;
        if name == &local.node || !a.nodes.iter().any(|n| &n.name == name) || !node_ok(name) {
            continue;
        }
        for owed in o.report.operator.superseded.iter().take(8) {
            add(name, owed);
        }
    }
}

/// F-S: this node's own supervisor problem, from its own check (so the
/// line shows without waiting for the decider's next answer).
pub fn own_supervisor_problems(ws: &Path, local: &Local, link: &str, now: i64, out: &mut Vec<Pending>) {
    if let Some(p) = super::supervisor_check::current(ws) {
        add_supervisor(out, local, &local.node, &p, link, now);
    }
}

/// Reports carry only closed message kinds and times, never a queue body.
async fn sent_notices(ws: &Path) -> Result<Vec<wire::SentNotice>> {
    if !ws.join(super::store::DB_PATH).exists()
        || !ws.join(crate::whatsapp_queue::WHATSAPP_DB_PATH).exists()
    {
        return Ok(vec![]);
    }
    let db = crate::db::open_read_only(&ws.join(super::store::DB_PATH)).await?;
    let has: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE name='operator_notices')",
    )
    .fetch_one(&db)
    .await?;
    if !has {
        db.close().await;
        return Ok(vec![]);
    }
    let rows: Vec<(String, String, i64)> = sqlx::query_as(
        "SELECT problem_key,kind,queued_at FROM operator_notices ORDER BY queued_at DESC LIMIT 50",
    )
    .fetch_all(&db)
    .await?;
    db.close().await;
    let queue =
        crate::db::open_read_only(&ws.join(crate::whatsapp_queue::WHATSAPP_DB_PATH)).await?;
    let mut out = vec![];
    for (key, kind, at_wall) in rows {
        let status: Option<String> = sqlx::query_scalar(
            "SELECT status FROM outbound_queue WHERE dedup_key=? AND source='swarm'",
        )
        .bind(key)
        .fetch_optional(&queue)
        .await?;
        if status.as_deref() != Some("sent") {
            continue;
        }
        let kind = match kind.as_str() {
            "blocked" => wire::NoticeKind::Blocked,
            "action" => wire::NoticeKind::Action,
            "first-down" => wire::NoticeKind::FirstDown,
            "decider-outage" => wire::NoticeKind::DeciderOutage,
            // A node's own problem; the decider has no kind for it.
            "clone-failing" | "supervisor" | "superseded" | "whatsapp-role" | "copy-problem" | "before-genesis" | "decider-cert" => continue,
            _ => bail!("swarm-notice-kind-unknown"),
        };
        out.push(wire::SentNotice { kind, at_wall });
        if out.len() == 5 {
            break;
        }
    }
    queue.close().await;
    Ok(out)
}
async fn approval_count(ws: &Path) -> Result<u64> {
    use crate::approvals;
    let Some(db) = approvals::store::open_read_only(ws).await? else {
        return Ok(0);
    };
    let result = if let Some(epoch) = approvals::epoch::existing(ws) {
        approvals::store::open_requests(&db, &epoch.token)
            .await
            .map(|r| r.len() as u64)
    } else if ws.join(approvals::epoch::EPOCH_PATH).exists() {
        Err(anyhow::anyhow!("swarm-approval-epoch-unreadable"))
    } else {
        Ok(0)
    };
    db.close().await;
    result
}
/// A takeover needs an approvals review only with evidence in the previous
/// primary's report. It never transfers grants or claims knowledge of an
/// unreported request. One acknowledgement ends the per-term problem.

pub fn approval_review_term(ws: &Path, local: &Local, a: &wire::Answer) -> Result<Option<u64>> {
    if a.primary.as_deref() != Some(&local.node) {
        return Ok(None);
    }
    let Some(snapshot) = a
        .observations
        .iter()
        .find(|o| o.report.node == local.node)
        .and_then(|o| o.report.operator.approval_review.as_ref())
        .filter(|r| r.primary == local.node && r.pending != Some(0))
    else {
        return Ok(None);
    };
    let term = snapshot.term;
    let ack = match std::fs::read_to_string(ws.join("memory/swarm/approvals-reviewed")) {
        Ok(s) => Some(
            s.trim()
                .parse::<u64>()
                .context("swarm-approval-review-unreadable")?,
        ),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) => return Err(e.into()),
    };
    Ok((ack != Some(term)).then_some(term))
}
pub fn approval_loss_pending(ws: &Path, local: &Local, a: &wire::Answer) -> Result<bool> {
    Ok(approval_review_term(ws, local, a)?.is_some())
}
pub fn acknowledge_approvals(ws: &Path, term: u64) -> Result<()> {
    let _lock = super::state::role_lock(ws)?;
    let local = Local::load(ws)?;
    let stored = role::load(ws)
        .map_err(anyhow::Error::msg)?
        .context("swarm-answer-missing")?;
    let a = role::verified(&local, &stored).map_err(anyhow::Error::msg)?;
    if approval_review_term(ws, &local, &a)? != Some(term) {
        bail!("swarm-approval-review-stale")
    }
    role::write_private(
        &ws.join("memory/swarm/approvals-reviewed"),
        term.to_string().as_bytes(),
    )
}
#[derive(Debug, Clone)]
pub struct Pending {
    pub key: String,
    pub node: String,
    pub kind: &'static str,
    pub text: String,
    /// M1: a needs-you line that is not sent as a notice (it does not need
    /// the operator now).
    pub line_only: bool,
}
fn node_ok(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 64
        && name
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || c == b'-' || c == b'_')
}
pub fn dashboard_link(ws: &Path) -> Option<String> {
    let base = crate::instance::env_file_value(&ws.join(".env"), "NUCLEUS_PUBLIC_URL")
        .or_else(|| std::env::var("NUCLEUS_PUBLIC_URL").ok())?;
    let u = reqwest::Url::parse(base.trim()).ok()?;
    if !["https", "http"].contains(&u.scheme())
        || !u.username().is_empty()
        || u.password().is_some()
    {
        return None;
    }
    Some(format!("{}/swarm", base.trim().trim_end_matches('/')))
}
fn render(template: &str, node: &str, action: &str, link: &str) -> Result<String> {
    render_vars(template, node, &[("{action}", action)], link)
}
/// Every value is code-owned (a node name checked here, a number, a closed
/// cause word, a duration from the settings).
fn render_vars(template: &str, node: &str, vars: &[(&str, &str)], link: &str) -> Result<String> {
    if !node_ok(node) {
        bail!("swarm-notice-invalid-node")
    }
    let mut t = template.replace("{node}", node);
    for (name, value) in vars {
        t = t.replace(name, value);
    }
    let t = t.replace("{link}", link);
    // F-H: an empty link leaves no trailing space.
    let t = t.trim_end().to_string();
    if t.len() > 1000 || t.contains(['\n', '\r', '{', '}']) || !t.contains(link) {
        bail!("swarm-notice-invalid-text")
    }
    Ok(t)
}
fn add_pending(
    out: &mut Vec<Pending>,
    key: String,
    node: &str,
    kind: &'static str,
    rendered: Result<String>,
) {
    if let Some(text) = input_or_default(kind, rendered.map(Some)) {
        out.push(Pending {
            key,
            node: node.into(),
            kind,
            text,
            line_only: false,
        });
    }
}
/// What one node's return waits on, read from this node's held records
/// (the primary holds them; on any other node the map is empty).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ReturnWait {
    /// Records held for the operator (`state = 'operator'`).
    pub operator: u64,
    /// The time the oldest of them was held.
    pub operator_oldest: Option<i64>,
    /// Records the code or the agent still works on (pending, in a run,
    /// decided but not applied).
    pub code: u64,
}
/// Keyed by the returning node and the term its return began in (the
/// return's id `<term>-<time>` in its report).
pub type ReturnWaits = std::collections::BTreeMap<(String, u64), ReturnWait>;

/// Why a return that waits for nobody's decision has not finished: a closed
/// list, each with code-owned words.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StallCause {
    /// The primary still holds records the code or the agent works on.
    Code,
    /// Nothing is held here: the returning node's own steps (its comparison,
    /// its sends, its retries of records this node refused).
    OtherNode,
}
impl StallCause {
    pub fn text(self) -> &'static str {
        match self {
            StallCause::Code => "the code's own retries of the records the primary holds",
            StallCause::OtherNode => "the returning node's own steps (its comparison, its sends and its retries of refused records)",
        }
    }
}

/// The waits of the returns open on this node (empty without the store).
pub async fn return_waits(ws: &Path) -> Result<ReturnWaits> {
    let path = ws.join(super::store::DB_PATH);
    if !path.exists() {
        return Ok(ReturnWaits::new());
    }
    let db = crate::db::open_read_only(&path).await?;
    let has: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE name='held_records')
            AND EXISTS(SELECT 1 FROM pragma_table_info('returns') WHERE name='active_here')",
    )
    .fetch_one(&db)
    .await?;
    if !has {
        db.close().await;
        return Ok(ReturnWaits::new());
    }
    let projected: Option<i64> = sqlx::query_scalar("SELECT term FROM return_projection WHERE singleton = 1")
        .fetch_optional(&db).await?;
    if let Some(term) = projected {
        let current = role::Local::load(ws).ok().and_then(|local| {
            let stored = role::load(ws).ok()??;
            let answer = role::verified(&local, &stored).ok()?;
            (answer.primary.as_deref() == Some(local.node.as_str())).then_some(answer.term)
        });
        if u64::try_from(term).ok().zip(current).is_none_or(|(projected, current)| projected != current) {
            db.close().await;
            return Ok(ReturnWaits::new());
        }
    }
    let rows: Vec<(String, i64, i64, Option<i64>, i64)> = sqlx::query_as(
        "SELECT r.node, r.term,
                COALESCE(SUM(h.state = 'operator'), 0),
                MIN(CASE WHEN h.state = 'operator' THEN h.at_wall END),
                COALESCE(SUM(h.state IN ('pending', 'in_run', 'decided')), 0)
           FROM returns r LEFT JOIN held_records h ON h.return_id = r.id
          WHERE r.closed_at IS NULL AND r.active_here = 1 AND r.term IS NOT NULL
          GROUP BY r.id",
    )
    .fetch_all(&db)
    .await?;
    db.close().await;
    let mut out = ReturnWaits::new();
    for (node, term, operator, oldest, code) in rows {
        let term = super::changes::scope_term(term);
        let w = out.entry((node, term)).or_default();
        w.operator += operator.max(0) as u64;
        w.operator_oldest = match (w.operator_oldest, oldest) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        };
        w.code += code.max(0) as u64;
    }
    Ok(out)
}

/// The term a reported return id (`<term>-<time>`) began in.
fn return_term(id: &str) -> Option<u64> {
    id.split_once('-').and_then(|(t, _)| t.parse().ok())
}

/// Display/notice times never decide election or permission. Needs-you uses
/// the same computation as the WhatsApp producer.
///
/// A return's notice (finding 1 after the acceptance on the final build):
/// it goes only when the return waits for the OPERATOR, a record held for
/// him longer than `return_notice_after`, and says how many decisions wait
/// and where to see them. A return that waits for the code's retry or for
/// the other node sends nothing until `return_stall_notice_after` from its
/// start, and then one notice that names the cause.
pub fn problems(
    local: &Local,
    a: &wire::Answer,
    now: i64,
    link: &str,
    waits: &ReturnWaits,
) -> Result<Vec<Pending>> {
    let mut out = Vec::new();
    // Age thresholds advance only with a fresh signed report view, never
    // against an answer stranded by a decider outage.
    let now = now.min(a.as_of_wall);
    let cfg = &local.cfg;
    let blocked = input_or_default(
        "blocked",
        crate::config::parse_duration(&cfg.return_notice_after).map(|d| Some(d.as_millis() as i64)),
    );
    let stall = input_or_default(
        "blocked",
        crate::config::parse_duration(&cfg.return_stall_notice_after)
            .map(|d| Some(d.as_millis() as i64)),
    );
    let down = input_or_default(
        "first-down",
        crate::config::parse_duration(&cfg.first_down_notice_after)
            .map(|d| Some(d.as_millis() as i64)),
    );
    for o in &a.observations {
        let name = &o.report.node;
        if !a.nodes.iter().any(|n| &n.name == name) || !node_ok(name) {
            continue;
        }
        if name != &local.node {
            inspector_problem(&mut out, name, o.report.operator.signer_inspector_episode.filter(|at| *at <= now), link);
        }
        if let (Some(id), Some(since)) = (&o.report.operator.return_id, o.return_since_wall) {
            let wait = return_term(id)
                .and_then(|term| waits.get(&(name.clone(), term)))
                .cloned()
                .unwrap_or_default();
            let for_operator = wait.operator > 0
                && wait.operator_oldest.is_some_and(|oldest| {
                    blocked.is_some_and(|hold| now.saturating_sub(oldest) >= hold)
                });
            if for_operator {
                add_pending(
                    &mut out,
                    format!("swarm:blocked:{name}:{id}"),
                    name,
                    "blocked",
                    render_vars(&cfg.texts.blocked, name, &[("{count}", &wait.operator.to_string())], link),
                );
            } else if wait.operator == 0
                && stall.is_some_and(|hold| now.saturating_sub(since) >= hold)
            {
                let cause = if wait.code > 0 { StallCause::Code } else { StallCause::OtherNode };
                add_pending(
                    &mut out,
                    format!("swarm:return-stalled:{name}:{id}"),
                    name,
                    "blocked",
                    render_vars(
                        &cfg.texts.stalled,
                        name,
                        &[("{cause}", cause.text()), ("{bound}", cfg.return_stall_notice_after.trim())],
                        link,
                    ),
                );
            }
        }
        // F-S: a supervisor that refuses the settings or is missing is one
        // problem with its own line. H1 (review after the acceptance): "this
        // node's jobs do not run" is a different problem with its own key.
        // It exists only while the jobs beat is stale, and then it is sent
        // whatever the supervisor's cause says (outside a window that cause
        // does not stop the beat, so a stale beat has another cause, such
        // as a stopped scheduler).
        let supervisor = o.report.operator.supervisor.as_ref();
        if let Some(sp) = supervisor {
            add_supervisor(&mut out, local, name, sp, link, now);
        }
        let role_problem = o.report.operator.whatsapp_role_problem;
        if let Some(p) = role_problem.filter(|_| name.as_str() != local.node.as_str()) {
            add_whatsapp_role_problem(&mut out, name, p, link);
        }
        // The decider's certificate of another node's machine; this node's
        // own comes from its status file (`pending_at`, `step`), also while
        // the decider cannot be reached.
        if let Some(c) = o.report.operator.decider_certificate.filter(|_| name.as_str() != local.node.as_str()) {
            add_decider_cert(&mut out, name, c, now, &cfg.texts.decider_certificate, link);
        }
        if let Some(p) = &o.report.operator.copy_problem {
            let bound = crate::config::parse_duration(&cfg.first_copy_notice_after)?;
            if p.damaged || now.saturating_sub(p.since_wall) >= bound.as_millis() as i64 {
                let text = if p.damaged {
                    format!("{name} needs you to repair memory/swarm/copy.json. Check 'nucleus swarm status' on that node for the validation error. Restore the valid record for that node, or move the damaged record aside so it can receive a complete clone from the primary.")
                } else {
                    let missing = p.missing.iter().filter(|db| super::shared::shared_names().any(|name| name == db.as_str())).map(String::as_str).collect::<Vec<_>>().join(", ");
                    format!("{name} has waited {} for its first complete clone. Missing verified databases: {missing}. Check the primary's clones and take-over manifest.", cfg.first_copy_notice_after)
                };
                add_pending(&mut out, format!("swarm:copy-problem:{name}:{}:{}", p.damaged, p.since_wall), name, "copy-problem", Ok(text));
            }
        }
        let relevant = |p: &&wire::Problem| {
            if p.kind == AlertKind::WhatsApp && role_problem.is_some() {
                return false;
            }
            a.primary.as_deref().is_none_or(|primary| primary == name)
                || !matches!(p.kind, AlertKind::Ticks | AlertKind::WhatsApp)
        };
        for p in o.problems.iter().filter(relevant) {
            // Finding 3 after the third upgrade: the local-jobs notice names
            // the cause the report carries, in one code-owned clause.
            let action = match (p.kind, supervisor) {
                (AlertKind::Jobs, Some(sp)) => format!("{} (its window supervisor {})", p.kind.text(), sp.cause.text()),
                _ => p.kind.text().to_string(),
            };
            add_pending(
                &mut out,
                format!("swarm:action:{name}:{}:{}", p.kind.word(), p.key),
                name,
                "action",
                render(&cfg.texts.action, name, &action, link),
            );
        }
        let explained = o.problems.iter().filter(relevant).any(|p| {
            let reason = match p.kind {
                AlertKind::LinkDevice => wire::Reason::NoWhatsAppDevice,
                AlertKind::Disk => wire::Reason::DiskLow,
                AlertKind::Jobs => wire::Reason::JobsNotRunning,
                AlertKind::Ticks => wire::Reason::TicksNotRunning,
                AlertKind::WhatsApp => wire::Reason::WhatsAppDown,
                _ => return false,
            };
            o.report.state.why.contains(&reason)
        }) || o.report.state.copy_missing()
            || (role_problem.is_some() && o.report.state.why.contains(&wire::Reason::WhatsAppDown));
        // Rule A: a first node that has no confirmed copy yet is not down;
        // it gets one from the primary's clones (a failing clone is its
        // own notice, `clone-failing`).
        if !explained && a.nodes.first().is_some_and(|n| &n.name == name) {
            if let Some(since) = o
                .down_since_wall
                .filter(|s| down.is_some_and(|hold| now.saturating_sub(*s) >= hold))
            {
                add_pending(
                    &mut out,
                    format!("swarm:first-down:{name}:{since}"),
                    name,
                    "first-down",
                    render(&cfg.texts.first_down, name, "", link),
                );
            }
        }
    }
    Ok(out)
}
/// Finding 2 after the acceptance on the final build: a peer whose clones
/// have failed longer than `[swarm] clone_failing_after` (the sender's
/// record, [`super::clone_health`]). One problem per peer and failure
/// episode (its first failure's time), cleared by a confirmed clone.
pub fn clone_problems(ws: &Path, local: &Local, now: i64, link: &str) -> Vec<Pending> {
    let mut out = Vec::new();
    let Some(bound) = input_or_default(
        "clone-failing",
        crate::config::parse_duration(&local.cfg.clone_failing_after).map(|d| Some(d.as_millis() as i64)),
    ) else {
        return out;
    };
    for (peer, h) in super::clone_health::failing_past(ws, bound, now) {
        if !node_ok(&peer) {
            continue;
        }
        let repair = h.class.repair().map(|r| format!(" Repair: {r}.")).unwrap_or_default();
        add_pending(
            &mut out,
            format!("swarm:clone-failing:{peer}:{}", h.failing_since_wall),
            &local.node,
            "clone-failing",
            render_vars(
                &local.cfg.texts.clone_failing,
                &local.node,
                &[("{peer}", &peer), ("{dbs}", &h.databases()), ("{bound}", local.cfg.clone_failing_after.trim()), ("{cause}", h.class.text()), ("{repair}", &repair)],
                link,
            ),
        );
    }
    out
}

fn own_inspector_episode(ws: &Path, now: i64) -> Option<i64> {
    #[cfg(target_os = "macos")]
    {
        let (nodes, _) = crate::config::load_vault_sync(ws).ok()?;
        let socket = crate::config::expand_home(nodes.signer_socket.as_deref()?);
        return crate::node::signer_caller::active_episode(&socket, now);
    }
    #[cfg(not(target_os = "macos"))]
    { let _ = (ws, now); None }
}

fn inspector_problem(out: &mut Vec<Pending>, name: &str, episode: Option<i64>, link: &str) {
    let Some(episode) = episode.filter(|at| *at > 0) else { return };
    add_pending(out, format!("swarm:signer-inspector:{name}:{episode}"), name, "signer-inspector",
        Ok(format!("Nucleus needs you: {name}'s signer caller inspector stopped repeatedly. Check its signer service log. {link}")));
}

pub async fn pending(ws: &Path) -> Result<Vec<Pending>> {
    pending_at(ws, chrono::Utc::now().timestamp_millis()).await
}
async fn pending_at(ws: &Path, now: i64) -> Result<Vec<Pending>> {
    let local = Local::load(ws)?;
    if !local.cfg.enabled {
        return Ok(vec![]);
    }
    let mut local_role = Vec::new();
    inspector_problem(&mut local_role, &local.node, own_inspector_episode(ws, now), "/swarm");
    if super::copy::before_genesis(ws, &local, &swarm_proto::clock::SystemClock) {
        add_pending(&mut local_role, format!("swarm:before-genesis:{}", local.node), &local.node, "before-genesis", Ok(super::copy::BEFORE_GENESIS.into()));
    }
    if let Some(problem) = whatsapp_role_problem(ws) {
        add_whatsapp_role_problem(&mut local_role, &local.node, problem, "/swarm");
    }
    if let Some(c) = own_decider_cert(ws, now) {
        add_decider_cert(&mut local_role, &local.node, c, now, &local.cfg.texts.decider_certificate, "/swarm");
    }
    let Some(stored) = role::load(ws).map_err(anyhow::Error::msg)? else {
        return Ok(local_role);
    };
    let a = role::verified(&local, &stored).map_err(anyhow::Error::msg)?;
    let waits = input_or_default("blocked", return_waits(ws).await);
    let mut out = problems(&local, &a, now, "/swarm", &waits)?;
    out.extend(local_role);
    out.extend(clone_problems(ws, &local, now, "/swarm"));
    own_supervisor_problems(ws, &local, "/swarm", now, &mut out);
    superseded_problems(ws, &local, Some(&a), "/swarm", &mut out).await;
    Ok(out)
}
/// A crash between queue and ledger retries the same unique queue key.
/// Actual transport takes another permit in the bot drain/socket wrapper.
pub async fn step(ws: &Path, local: &Local, clock: &dyn Clock) -> Result<()> {
    use super::gate::{self, Action, ActionKind};
    if !local.cfg.enabled {
        return Ok(());
    }
    let Some(stored) = role::load(ws).map_err(anyhow::Error::msg)? else {
        return Ok(());
    };
    let a = role::verified(local, &stored).map_err(anyhow::Error::msg)?;
    // F-H: without NUCLEUS_PUBLIC_URL a notice goes without its link (as
    // the work notices); the instance check warns about the unset variable.
    let link = dashboard_link(ws).unwrap_or_default();
    let waits = input_or_default("blocked", return_waits(ws).await);
    let mut due = problems(local, &a, clock.wall_ms(), &link, &waits)?;
    inspector_problem(&mut due, &local.node, own_inspector_episode(ws, clock.wall_ms()), &link);
    if super::copy::before_genesis(ws, local, clock) {
        add_pending(&mut due, format!("swarm:before-genesis:{}", local.node), &local.node, "before-genesis", Ok(super::copy::BEFORE_GENESIS.into()));
    }
    due.extend(clone_problems(ws, local, clock.wall_ms(), &link));
    own_supervisor_problems(ws, local, &link, clock.wall_ms(), &mut due);
    if let Some(problem) = whatsapp_role_problem(ws) {
        add_whatsapp_role_problem(&mut due, &local.node, problem, &link);
    }
    if let Some(c) = own_decider_cert(ws, clock.wall_ms()) {
        add_decider_cert(&mut due, &local.node, c, clock.wall_ms(), &local.cfg.texts.decider_certificate, &link);
    }
    superseded_problems(ws, local, Some(&a), &link, &mut due).await;
    // M3/M4: an owed notice of a closed return is removed only once the
    // queue shows its message sent: on the primary its own queue, on a
    // worker its clone of the primary's. Checked before the send permit, so
    // a worker drops what the primary sent for it.
    if ws.join(crate::whatsapp_queue::WHATSAPP_DB_PATH).exists() {
        let keys = input_or_default("superseded", super::agent::superseded::owed_keys(ws).await);
        if !keys.is_empty() {
            let queue = crate::db::open_read_only(&ws.join(crate::whatsapp_queue::WHATSAPP_DB_PATH)).await?;
            let mut done = Vec::new();
            for k in keys {
                let status: Option<String> = sqlx::query_scalar("SELECT status FROM outbound_queue WHERE source='swarm' AND dedup_key=?")
                    .bind(&k).fetch_optional(&queue).await.unwrap_or(None);
                if status.as_deref() == Some("sent") {
                    done.push(k);
                }
            }
            queue.close().await;
            super::agent::superseded::sent(ws, &done).await?;
            due.retain(|p| !done.contains(&p.key));
        }
    }
    // M1: a line that does not need the operator now is not sent.
    due.retain(|p| !p.line_only);
    let outage = super::outage::load(ws);
    if outage.active {
        if let Some(n) = outage.notice {
            add_pending(
                &mut due,
                n.key,
                &local.node,
                "decider-outage",
                render(&local.cfg.texts.decider_outage, &local.node, "", &link),
            );
        }
    }
    let _permit = match {
        #[cfg(test)]
        let permit = gate::permit_with(ws, local, clock, &Action {
            kind: ActionKind::WhatsAppSend,
            max: Duration::from_secs(20),
        });
        #[cfg(not(test))]
        let permit = gate::permit_for(&Action {
            kind: ActionKind::WhatsAppSend,
            max: Duration::from_secs(20),
        });
        permit
    } {
        Ok(p) => p,
        Err(_) => return Ok(()),
    };
    if ws.join(crate::whatsapp_queue::WHATSAPP_DB_PATH).exists() {
        let queue = crate::whatsapp_queue::open(ws).await?;
        let rows: Vec<(i64, String)> = sqlx::query_as(
            "SELECT id,dedup_key FROM outbound_queue WHERE source='swarm' AND status='pending'",
        )
        .fetch_all(&queue)
        .await?;
        for (id, key) in rows {
            if !due.iter().any(|p| p.key == key) {
                sqlx::query("UPDATE outbound_queue SET status='failed',last_error='swarm-problem-ended' WHERE id=? AND status='pending'").bind(id).execute(&queue).await?;
            }
        }
        // M4: another node's owed notice whose message was sent is not
        // queued again; that node drops it from its report once its clone
        // of this queue shows it sent.
        let mut done = Vec::new();
        for p in due.iter().filter(|p| p.kind == "superseded") {
            let status: Option<String> = sqlx::query_scalar("SELECT status FROM outbound_queue WHERE source='swarm' AND dedup_key=?")
                .bind(&p.key).fetch_optional(&queue).await?;
            if status.as_deref() == Some("sent") {
                done.push(p.key.clone());
            }
        }
        queue.close().await;
        due.retain(|p| !done.contains(&p.key));
    }
    if due.is_empty() {
        return Ok(());
    }
    for p in due {
        let _permit = match {
        #[cfg(test)]
        let permit = gate::permit_with(ws, local, clock, &Action {
                kind: ActionKind::WhatsAppSend,
                max: Duration::from_secs(20),
            });
        #[cfg(not(test))]
        let permit = gate::permit_for(&Action {
                kind: ActionKind::WhatsAppSend,
                max: Duration::from_secs(20),
            });
        permit
    } {
            Ok(p) => p,
            Err(_) => return Ok(()),
        };
        let queue = crate::whatsapp_queue::open(ws).await?;
        let id = crate::whatsapp_queue::enqueue_text_once(
            &queue,
            crate::whatsapp_queue::INBOX_CHAT_OPERATOR_DM,
            &p.text,
            "swarm",
            &p.key,
        )
        .await?;
        sqlx::query("UPDATE outbound_queue SET status='pending',last_error=NULL WHERE id=? AND source='swarm' AND dedup_key=? AND status='failed' AND last_error='swarm-problem-ended' AND attempts=0 AND sent_at IS NULL AND msg_id IS NULL AND in_flight_at IS NULL")
            .bind(id).bind(&p.key).execute(&queue).await?;
        queue.close().await;
        let db = super::store::open(ws).await?;
        sqlx::query("INSERT OR IGNORE INTO operator_notices(problem_key,node,kind,body,queued_at,outbound_id) VALUES (?,?,?,?,?,?)")
            .bind(&p.key).bind(&p.node).bind(p.kind).bind(&p.text).bind(clock.wall_ms()).bind(id).execute(&db).await?;
        db.close().await;
    }
    Ok(())
}

/// Dashboard-only history. No branch here queues or delivers a message.
pub async fn record_events(ws: &Path, local: &Local, clock: &dyn Clock) -> Result<()> {
    if !local.cfg.enabled {
        return Ok(());
    }
    let db = super::store::open(ws).await?;
    let outage = super::outage::load(ws);
    if outage.round > 0 {
        let key = format!(
            "promise:{}:{}:{}",
            local.node, outage.started_wall, outage.round
        );
        let body = format!(
            "{}: promise round {}, path {}, renewals {}",
            local.node,
            outage.round,
            if outage.active { "active" } else { "ended" },
            if outage.renewals_ended {
                "ended"
            } else {
                "continuing"
            }
        );
        sqlx::query("INSERT OR IGNORE INTO operator_events VALUES (?,?,?)")
            .bind(key)
            .bind(body)
            .bind(clock.wall_ms())
            .execute(&db)
            .await?;
    }
    if let Some(r) = super::state::returning(ws)? {
        sqlx::query("INSERT OR IGNORE INTO operator_events VALUES (?,?,?)")
            .bind(format!("return:{}:{}", local.node, r.at_wall))
            .bind(format!(
                "{}: return began in term {}",
                local.node, r.since_term
            ))
            .bind(r.at_wall)
            .execute(&db)
            .await?;
    }
    let returns:Vec<(i64,String,i64)>=sqlx::query_as("SELECT id,node,closed_at FROM returns WHERE closed_at IS NOT NULL ORDER BY closed_at DESC LIMIT 100").fetch_all(&db).await?;
    for (id, node, at) in returns {
        if node_ok(&node) {
            sqlx::query("INSERT OR IGNORE INTO operator_events VALUES (?,?,?)")
                .bind(format!("return-done:{id}"))
                .bind(format!("{node}: return finished"))
                .bind(at)
                .execute(&db)
                .await?;
        }
    }
    db.close().await;
    Ok(())
}
#[cfg(test)]
mod tests {
    use super::*;
    use swarm_proto::{
        clock::{Clock, FakeClock},
        keys::SigningKey,
        wire::*,
    };

    #[test]
    fn inspector_losses_reuse_one_key_in_the_notice_queue() {
        let mut first = vec![];
        let mut later = vec![];
        inspector_problem(&mut first, "node-a", Some(123), "/swarm");
        inspector_problem(&mut later, "node-a", Some(123), "/swarm");
        assert_eq!(first[0].key, "swarm:signer-inspector:node-a:123");
        assert_eq!(first[0].key, later[0].key);
        assert!(first[0].text.contains("caller inspector stopped repeatedly"));
    }
    pub(super) fn setup() -> (tempfile::TempDir, SigningKey, Local, FakeClock, Answer) {
        let ws = tempfile::tempdir().unwrap();
        let key = SigningKey::from_pkcs8(&SigningKey::generate().unwrap()).unwrap();
        std::fs::write(ws.path().join("nucleus.toml"),format!("[swarm]\nenabled=true\ndecider_key=\"{}\"\n[nodes]\nname=\"node-a\"\n[instance]\ntest=true\n",key.public_key_b64())).unwrap();
        std::fs::write(
            ws.path().join(".env"),
            "NUCLEUS_PUBLIC_URL=https://dash.example.test\n",
        )
        .unwrap();
        let local = Local::load(ws.path()).unwrap();
        let clock = FakeClock::new(Duration::from_secs(1000), 1_800_000_000_000);
        let report = Report {
            operator: OperatorStatus {
                alerts: vec![AlertKind::LinkDevice],
                return_id: Some("1-1800000000000".into()),
                ..Default::default()
            },
            node: "node-a".into(),
            instance_kind: InstanceKind::Test,
            seq: 1,
            sent_at_wall: clock.wall_ms(),
            self_check: SelfCheck {
                internet: Check::Ok,
                disk: Check::Ok,
                jobs: Check::Ok,
                ticks: Check::Ok,
                whatsapp: Check::Ok,
            },
            state: NodeState {
                working: false,
                may_be_primary: true,
                why: vec![Reason::NoWhatsAppDevice],
                copy: None,
            },
            term_seen: 1,
            list_version: None,
            clone: Default::default(),
            want_validity_ms: None,
            reconciling: Some(Default::default()),
            broker_nonce: None,
        };
        let a = Answer {
            push_receipts: vec![],
            history: vec![],
            to: "node-a".into(),
            seq: 1,
            instance_kind: InstanceKind::Test,
            primary: Some("node-a".into()),
            term: 1,
            validity_ms: 60000,
            list_version: "v".into(),
            nodes: vec![NodeKey {
                name: "node-a".into(),
                public_key: key.public_key_b64(),
            }],
            as_of_wall: clock.wall_ms(),
            note: None,
            observations: vec![Observation {
                report,
                received_wall: clock.wall_ms(),
                problems: vec![Problem {
                    kind: AlertKind::LinkDevice,
                    key: "problem-1".into(),
                    since_wall: clock.wall_ms(),
                }],
                down_since_wall: Some(clock.wall_ms() - 3_600_000),
                return_since_wall: Some(clock.wall_ms() - 3_600_000),
            }],
            broker_nonce: None,
        };
        (ws, key, local, clock, a)
    }
    /// The operator waits the old rule assumed: every reported return holds
    /// one record for the operator since the return began.
    pub(super) fn held(a: &Answer) -> ReturnWaits {
        let mut w = ReturnWaits::new();
        for o in &a.observations {
            if let (Some(id), Some(since)) = (&o.report.operator.return_id, o.return_since_wall) {
                if let Some(term) = return_term(id) {
                    w.insert((o.report.node.clone(), term), ReturnWait { operator: 1, operator_oldest: Some(since), code: 0 });
                }
            }
        }
        w
    }
    /// A return of `node` begun in `term` on this node (the primary), with
    /// one record held for the operator since `at`.
    pub(super) async fn hold_for_operator(ws: &Path, node: &str, term: i64, at: i64) {
        let pool = super::super::store::open(ws).await.unwrap();
        let id = super::super::agent::stable_return_id(node, term);
        sqlx::query("INSERT OR IGNORE INTO returns (id, node, opened_at, term) VALUES (?1, ?2, ?3, ?4)")
            .bind(id).bind(node).bind(at).bind(term).execute(&pool).await.unwrap();
        sqlx::query("INSERT INTO held_records (id, return_id, node, db, tbl, op, record, state, at_wall)
                     VALUES (?1, ?2, ?3, 'reminders.db', 'reminders', 'insert', '{}', 'operator', ?4)")
            .bind(uuid::Uuid::new_v4().to_string()).bind(id).bind(node).bind(at).execute(&pool).await.unwrap();
        pool.close().await;
    }
    pub(super) fn store(ws: &Path, k: &SigningKey, c: &FakeClock, a: &Answer) {
        role::store(
            ws,
            &role::StoredAnswer {
                format: role::ANSWER_FORMAT,
                answer: seal(k, a),
                sent_at_boot_ms: c.now().as_millis() as u64,
                boot_id: c.boot_id().unwrap(),
                sent_at_wall: c.wall_ms(),
                received_at_wall: c.wall_ms(),
                highest_term: a.term,
                named_since_boot_ms: None,
                named_term: Some(a.term),
            },
        )
        .unwrap();
    }

    #[test]
    fn an_outage_does_not_turn_a_workers_idle_control_beats_into_notices() {
        let (_, key, local, clock, mut answer) = setup();
        answer.nodes.insert(0, NodeKey { name: "node-b".into(), public_key: key.public_key_b64() });
        let worker = &mut answer.observations[0];
        worker.report.node = "node-b".into();
        worker.report.operator.return_id = None;
        worker.report.state.why = vec![Reason::TicksNotRunning, Reason::WhatsAppDown];
        worker.problems = [AlertKind::Ticks, AlertKind::WhatsApp].into_iter().map(|kind| Problem {
            kind, key: kind.word().to_string(), since_wall: clock.wall_ms(),
        }).collect();
        let notices = problems(&local, &answer, clock.wall_ms(), "", &ReturnWaits::new()).unwrap();
        assert_eq!(notices.iter().map(|p| p.kind).collect::<Vec<_>>(), ["first-down"]);

        let worker = &mut answer.observations[0];
        worker.report.state.why.push(Reason::JobsNotRunning);
        worker.problems.push(Problem {
            kind: AlertKind::Jobs, key: "jobs".into(), since_wall: clock.wall_ms(),
        });
        let notices = problems(&local, &answer, clock.wall_ms(), "", &ReturnWaits::new()).unwrap();
        assert_eq!(notices.len(), 1);
        assert!(notices[0].text.contains("check its local jobs"));
        answer.primary = None;
        let notices = problems(&local, &answer, clock.wall_ms(), "", &ReturnWaits::new()).unwrap();
        assert!(notices.iter().any(|p| p.text.contains("check its control jobs")));
        assert!(notices.iter().any(|p| p.text.contains("check its WhatsApp connection")));
    }

    #[test]
    fn a_missing_copy_has_a_deadline_and_a_damaged_record_is_immediate() {
        let (_, _, local, clock, mut answer) = setup();
        let now = clock.wall_ms();
        answer.observations[0].report.state.copy = Some(wire::CopyState::Missing);
        answer.observations[0].report.operator.copy_problem = Some(wire::CopyProblem {
            since_wall: now,
            damaged: false,
            missing: vec!["reminders.db".into()],
        });
        let copy_notices = |a: &wire::Answer, at| {
            let mut fresh = a.clone();
            fresh.as_of_wall = at;
            problems(&local, &fresh, at, "", &ReturnWaits::new()).unwrap().into_iter()
                .filter(|p| p.kind == "copy-problem").collect::<Vec<_>>()
        };
        assert!(copy_notices(&answer, now + 1_799_999).is_empty());
        let due = copy_notices(&answer, now + 1_800_000);
        assert_eq!(due.len(), 1);
        assert!(due[0].text.contains("reminders.db"));
        answer.observations[0].report.operator.copy_problem.as_mut().unwrap().damaged = true;
        let due = copy_notices(&answer, now);
        assert_eq!(due.len(), 1);
        assert!(due[0].text.contains("repair memory/swarm/copy.json"));
        answer.observations[0].report.operator.copy_problem = None;
        answer.observations[0].report.state.copy = Some(wire::CopyState::Confirmed);
        assert!(copy_notices(&answer, now + 1_800_000).is_empty());
    }

    #[tokio::test]
    async fn the_real_decider_groups_an_action_and_its_nodes_later_down_notice() {
        tokio::time::timeout(Duration::from_secs(20),async {
            let (ws,decider_key,mut local,clock,fixture)=setup();
            local.cfg.return_notice_after="1s".into();local.cfg.first_down_notice_after="1s".into();
            let a_key=SigningKey::from_pkcs8(&SigningKey::generate().unwrap()).unwrap();
            let b_key=SigningKey::from_pkcs8(&SigningKey::generate().unwrap()).unwrap();
            let cfg=nucleus_decider::config::Config::parse(&format!("instance='test'\nstate_file='{}'\nkey_file='{}'\norder=['node-b','node-a']\n[[node]]\nname='node-a'\npublic_key='{}'\n[[node]]\nname='node-b'\npublic_key='{}'\n",ws.path().join("decider.json").display(),ws.path().join("decider.key").display(),a_key.public_key_b64(),b_key.public_key_b64())).unwrap();
            nucleus_decider::state::init(&cfg.state_file,&cfg.list,0,clock.wall_ms()).unwrap();
            let decider=nucleus_decider::server::Decider::new(cfg,decider_key,std::sync::Arc::new(clock.clone()));
            clock.advance(Duration::from_secs(302));
            let mut a=fixture.observations[0].report.clone();a.state.working=true;a.state.why.clear();a.operator=Default::default();a.seq=1;a.sent_at_wall=clock.wall_ms();
            decider.report(&seal(&a_key,&a)).unwrap();
            let mut b=a.clone();b.node="node-b".into();b.state.working=false;b.state.why=vec![Reason::NoWhatsAppDevice];b.state.may_be_primary=false;b.operator.alerts=vec![AlertKind::LinkDevice];b.operator.return_id=Some(format!("1-{}",clock.wall_ms()));b.operator.return_started_wall=Some(clock.wall_ms());hold_for_operator(ws.path(),"node-b",1,clock.wall_ms()-10_000).await;b.reconciling=Some(ReconcileCounts {waiting:1,..Default::default()});
            decider.report(&seal(&b_key,&b)).unwrap();
            clock.advance(Duration::from_secs(2));a.seq+=1;a.sent_at_wall=clock.wall_ms();
            let signed=decider.report(&seal(&a_key,&a)).unwrap();
            let answer:Answer=open(&local.cfg.decider_key,InstanceKind::Test,&signed).unwrap();assert_eq!(answer.primary.as_deref(),Some("node-a"));
            // A fresh, verified answer gives the sender its actual permit.
            role::store(ws.path(),&role::StoredAnswer {format:role::ANSWER_FORMAT,answer:signed,sent_at_boot_ms:clock.now().as_millis() as u64,boot_id:clock.boot_id().unwrap(),sent_at_wall:clock.wall_ms(),received_at_wall:clock.wall_ms(),highest_term:answer.term,named_since_boot_ms:None,named_term:Some(answer.term)}).unwrap();
            step(ws.path(),&local,&clock).await.unwrap();step(ws.path(),&local,&clock).await.unwrap();
            let queue=crate::whatsapp_queue::open(ws.path()).await.unwrap();
            assert_eq!(sqlx::query_scalar::<_,i64>("SELECT count(*) FROM outbound_queue WHERE source='swarm'").fetch_one(&queue).await.unwrap(),2);
            sqlx::query("UPDATE outbound_queue SET status='sent' WHERE source='swarm'").execute(&queue).await.unwrap();queue.close().await;
            assert_eq!(sent_notices(ws.path()).await.unwrap().len(),2);
        }).await.unwrap();
    }

    #[tokio::test]
    async fn the_configured_tailnet_program_is_used_and_absence_is_not_guessed() {
        use std::os::unix::fs::PermissionsExt;
        tokio::time::timeout(Duration::from_secs(5),async {
            let d=tempfile::tempdir().unwrap();let program=d.path().join("tailnet");let workspace=d.path().join("ws");std::fs::create_dir(&workspace).unwrap();
            std::fs::write(&program,"#!/bin/sh\n[ \"$1\" = status ] && [ \"$2\" = --json ] || exit 4\nprintf '%s' '{\"Self\":{\"KeyExpiry\":\"1970-01-02T00:00:00Z\"}}'\n").unwrap();
            std::fs::set_permissions(&program,std::fs::Permissions::from_mode(0o700)).unwrap();
            std::fs::write(workspace.join("nucleus.toml"),format!("[nodes]\ntailscale_bin='{}'\n",program.display())).unwrap();
            assert_eq!(key_expiry(&workspace,Duration::from_secs(1)).await,Some(86_400_000));
            std::fs::write(workspace.join("nucleus.toml"),"[nodes]\ntailscale_bin='missing/program'\n").unwrap();
            assert_eq!(key_expiry(&workspace,Duration::from_secs(1)).await,None);
        }).await.unwrap();
    }
    #[test]
    fn an_unknown_key_status_never_clears_a_known_renewal_problem() {
        let (ws, _, _, _, _) = setup();
        observe_key_expiry(ws.path(), Some(1), 0).unwrap();
        let first = read_local(ws.path()).unwrap();
        observe_key_expiry(ws.path(), None, 0).unwrap();
        observe_key_expiry(ws.path(), Some(1), 0).unwrap();
        assert_eq!(read_local(ws.path()).unwrap(), first);
        observe_key_expiry(ws.path(), Some(30 * 86_400_000), 0).unwrap();
        assert!(read_local(ws.path()).unwrap().is_empty());
    }
    #[test]
    fn a_local_recurrence_between_reports_retains_a_new_episode() {
        let (ws, _, _, _, _) = setup();
        record_local(ws.path(), AlertKind::Backup, true).unwrap();
        let first = read_local(ws.path()).unwrap();
        record_local(ws.path(), AlertKind::Backup, true).unwrap();
        assert_eq!(read_local(ws.path()).unwrap(), first);
        record_local(ws.path(), AlertKind::Backup, false).unwrap();
        record_local(ws.path(), AlertKind::Backup, true).unwrap();
        assert_ne!(read_local(ws.path()).unwrap(), first);
    }
    #[test]
    fn lost_approvals_are_one_review_bound_to_the_promotion_term() {
        let (ws, key, local, clock, mut a) = setup();
        a.history.push(HistoryEntry {
            term: 0,
            primary: Some("node-b".into()),
            at_wall: 0,
            change: Change::First,
            restart: false,
        });
        a.history.push(HistoryEntry {
            term: 1,
            primary: Some("node-a".into()),
            at_wall: 1,
            change: Change::Takeover,
            restart: false,
        });
        let mut previous = a.observations[0].clone();
        previous.report.node = "node-b".into();
        previous.report.operator.pending_approvals = 5;
        a.observations.push(previous);
        a.observations[0].report.operator.approval_review = Some(ApprovalReview {
            term: 1,
            primary: "node-a".into(),
            previous: "node-b".into(),
            pending: Some(5),
        });
        store(ws.path(), &key, &clock, &a);
        assert!(approval_loss_pending(ws.path(), &local, &a).unwrap());
        assert!(acknowledge_approvals(ws.path(), 0).is_err());
        acknowledge_approvals(ws.path(), 1).unwrap();
        assert!(!approval_loss_pending(ws.path(), &local, &a).unwrap());
        a.term = 2;
        a.history.push(HistoryEntry {
            term: 2,
            primary: Some("node-a".into()),
            at_wall: 2,
            change: Change::Reinstated,
            restart: false,
        });
        store(ws.path(), &key, &clock, &a);
        assert!(
            !approval_loss_pending(ws.path(), &local, &a).unwrap(),
            "a role reinstatement is history only"
        );
        a.history.push(HistoryEntry {
            term: 3,
            primary: Some("node-b".into()),
            at_wall: 3,
            change: Change::Takeover,
            restart: false,
        });
        a.history.push(HistoryEntry {
            term: 4,
            primary: Some("node-a".into()),
            at_wall: 4,
            change: Change::Takeover,
            restart: false,
        });
        a.term = 4;
        a.observations[0]
            .report
            .operator
            .approval_review
            .as_mut()
            .unwrap()
            .term = 4;
        store(ws.path(), &key, &clock, &a);
        assert_eq!(
            approval_review_term(ws.path(), &local, &a).unwrap(),
            Some(4)
        );
    }
    #[tokio::test]
    async fn notices_are_once_across_restarts_and_recurring_problems_get_new_keys() {
        tokio::time::timeout(Duration::from_secs(20),async {
            let (ws,key,local,clock,mut a)=setup();store(ws.path(),&key,&clock,&a);
            hold_for_operator(ws.path(),"node-a",1,clock.wall_ms()-3_600_000).await;
            for _ in 0..3 {step(ws.path(),&Local::load(ws.path()).unwrap(),&clock).await.unwrap()}
            let db=crate::whatsapp_queue::open(ws.path()).await.unwrap();
            assert_eq!(sqlx::query_scalar::<_,i64>("SELECT count(*) FROM outbound_queue").fetch_one(&db).await.unwrap(),2);
            let rows:Vec<String>=sqlx::query_scalar("SELECT body FROM outbound_queue").fetch_all(&db).await.unwrap();
            assert!(rows.iter().all(|t|t.contains("https://dash.example.test/swarm")&&!t.contains("problem-1")));
            a.observations[0].problems.clear();store(ws.path(),&key,&clock,&a);
            assert_eq!(problems(&local,&a,clock.wall_ms(),"/swarm", &crate::swarm::notices::tests::held(&a)).unwrap().len(),2);
            a.observations[0].problems.push(Problem {kind:AlertKind::LinkDevice,key:"problem-2".into(),since_wall:clock.wall_ms()});store(ws.path(),&key,&clock,&a);
            step(ws.path(),&local,&clock).await.unwrap();
            assert_eq!(sqlx::query_scalar::<_,i64>("SELECT count(*) FROM outbound_queue").fetch_one(&db).await.unwrap(),3);
            super::super::outage::save(ws.path(),&super::super::outage::OutageState {
                active:true,notice:Some(super::super::outage::OutageNotice {key:"swarm:decider-out:fixture".into(),text:"raw outside text must not be used".into(),due_at_wall:clock.wall_ms()}),..Default::default()
            }).unwrap();
            step(ws.path(),&local,&clock).await.unwrap();step(ws.path(),&local,&clock).await.unwrap();
            assert_eq!(sqlx::query_scalar::<_,i64>("SELECT count(*) FROM outbound_queue WHERE dedup_key='swarm:decider-out:fixture'").fetch_one(&db).await.unwrap(),1);
            assert!(!sqlx::query_scalar::<_,String>("SELECT body FROM outbound_queue WHERE dedup_key='swarm:decider-out:fixture'").fetch_one(&db).await.unwrap().contains("raw outside"));
            a.primary=None;store(ws.path(),&key,&clock,&a);
            a.observations[0].problems[0].key="problem-3".into();store(ws.path(),&key,&clock,&a);
            step(ws.path(),&local,&clock).await.unwrap();
            assert_eq!(sqlx::query_scalar::<_,i64>("SELECT count(*) FROM outbound_queue").fetch_one(&db).await.unwrap(),4,"a node without a permit cannot announce no primary or any other event");
            db.close().await;
        }).await.unwrap();
    }
    /// F-H (takeover acceptance preparation): with NUCLEUS_PUBLIC_URL
    /// unset, a notice still goes, without the link (as the work notices:
    /// "none when unset"); it never fails because a link cannot be built.
    #[tokio::test]
    async fn f_h_a_notice_goes_without_a_link_when_no_public_url_is_set() {
        tokio::time::timeout(Duration::from_secs(20), async {
            let (ws, key, local, clock, a) = setup();
            if std::env::var_os("NUCLEUS_PUBLIC_URL").is_some() {
                return;
            }
            std::fs::write(ws.path().join(".env"), "").unwrap();
            store(ws.path(), &key, &clock, &a);
            hold_for_operator(ws.path(), "node-a", 1, clock.wall_ms() - 3_600_000).await;
            step(ws.path(), &local, &clock).await.expect("no link is not a failure");
            let db = crate::whatsapp_queue::open(ws.path()).await.unwrap();
            let rows: Vec<String> = sqlx::query_scalar("SELECT body FROM outbound_queue").fetch_all(&db).await.unwrap();
            assert_eq!(rows.len(), 2, "{rows:?}");
            assert!(rows.iter().all(|t| t.starts_with("Nucleus needs you:") && !t.contains("{link}") && !t.contains("http") && t == t.trim_end()), "{rows:?}");
            db.close().await;
        })
        .await
        .unwrap();
    }

    #[test]
    fn thresholds_and_plain_code_owned_text_and_key_expiry() {
        let (_, _, local, clock, mut a) = setup();
        assert_eq!(
            problems(&local, &a, clock.wall_ms(), "/swarm", &crate::swarm::notices::tests::held(&a))
                .unwrap()
                .len(),
            2
        );
        a.observations[0].return_since_wall = Some(clock.wall_ms() - 3_599_999);
        a.observations[0].down_since_wall = Some(clock.wall_ms() - 3_599_999);
        assert_eq!(
            problems(&local, &a, clock.wall_ms(), "/swarm", &crate::swarm::notices::tests::held(&a))
                .unwrap()
                .len(),
            1
        );
        a.observations[0].report.node = "<script>".into();
        assert!(problems(&local, &a, clock.wall_ms(), "/swarm", &crate::swarm::notices::tests::held(&a))
            .unwrap()
            .is_empty());
        assert!(parse_key_expiry(br#"{"Self":{"KeyExpiry":"2026-01-01T00:00:00Z"}}"#).is_some());
        assert_eq!(
            parse_key_expiry(br#"{"Self":{"KeyExpiry":"0001-01-01T00:00:00Z"}}"#),
            None
        );
        assert_eq!(parse_key_expiry(b"not JSON"), None);
    }
    #[test]
    fn push_secrets_are_per_instance_and_denied_to_sessions() {
        let d = tempfile::tempdir().unwrap();
        let a = d.path().join("a");
        let b = d.path().join("b");
        std::fs::create_dir_all(&a).unwrap();
        std::fs::create_dir_all(&b).unwrap();
        let secret = d.path().join("secrets/totp").display().to_string();
        assert_ne!(
            super::super::push::prepare(&a, &secret).unwrap(),
            super::super::push::prepare(&b, &secret).unwrap()
        );
        let mut cfg = crate::config::ApprovalsConfig::default();
        cfg.dashboard.totp_secret_file = secret.clone();
        let protected = crate::approvals::seal::Protected::for_workspace(&a, &cfg);
        assert!(protected
            .read_hit(&super::super::push::secret_dir(&secret))
            .is_some());
    }
}

#[cfg(test)]
mod fix_regressions {
    use super::tests::{setup, store};
    use super::*;
    use swarm_proto::wire::*;
    #[test]
    fn f2_later_approvals_cannot_invent_a_takeover_loss() {
        let (ws, _, local, _, mut a) = setup();
        a.history = vec![
            HistoryEntry {
                term: 0,
                primary: Some("node-b".into()),
                at_wall: 0,
                change: Change::First,
                restart: false,
            },
            HistoryEntry {
                term: 1,
                primary: Some("node-a".into()),
                at_wall: 1,
                change: Change::Takeover,
                restart: false,
            },
        ];
        let mut prior = a.observations[0].clone();
        prior.report.node = "node-b".into();
        prior.report.operator.pending_approvals = 0;
        a.observations.push(prior);
        assert_eq!(approval_review_term(ws.path(), &local, &a).unwrap(), None);
        a.observations[1].report.operator.pending_approvals = 5;
        assert_eq!(
            approval_review_term(ws.path(), &local, &a).unwrap(),
            None,
            "current count is not takeover evidence"
        );
    }
    #[test]
    fn f5_an_action_suppresses_the_same_nodes_later_first_down_notice() {
        let (_, _, local, clock, a) = setup();
        let due = problems(&local, &a, clock.wall_ms(), "/swarm", &crate::swarm::notices::tests::held(&a)).unwrap();
        assert!(
            !due.iter().any(|p| p.kind == "first-down"),
            "an already open action accounts for this node's outage"
        );
    }
    #[tokio::test]
    async fn f20_all_notice_keys_are_stable_as_the_senders_clock_advances() {
        let (ws, key, local, clock, mut a) = setup();
        for mode in 0..3 {
            if mode == 1 {
                a.observations[0].problems.clear();
            }
            if mode == 2 {
                a.observations[0].report.operator.return_id = None;
            }
            store(ws.path(), &key, &clock, &a);
            step(ws.path(), &local, &clock).await.unwrap();
            let db = crate::whatsapp_queue::open(ws.path()).await.unwrap();
            let before: i64 = sqlx::query_scalar("SELECT count(*) FROM outbound_queue")
                .fetch_one(&db)
                .await
                .unwrap();
            clock.advance(Duration::from_secs(1));
            a.as_of_wall = clock.wall_ms();
            store(ws.path(), &key, &clock, &a);
            step(ws.path(), &local, &clock).await.unwrap();
            let after: i64 = sqlx::query_scalar("SELECT count(*) FROM outbound_queue")
                .fetch_one(&db)
                .await
                .unwrap();
            assert_eq!(
                after, before,
                "a sender time is never part of a problem key"
            );
            db.close().await;
        }
    }
    #[tokio::test]
    async fn f7_notice_inputs_fail_independently_and_keep_state_alerts() {
        let (ws, _, local, _, a) = setup();
        std::fs::create_dir_all(ws.path().join("memory/swarm")).unwrap();
        std::fs::write(ws.path().join("memory/swarm/answer.json"), "broken").unwrap();
        std::fs::write(ws.path().join(LOCAL_ALERTS), "broken").unwrap();
        let mut state = a.observations[0].report.state.clone();
        state.why = vec![Reason::DiskLow];
        let before = input_error_count("local-alerts");
        let status = local_status(ws.path(), &local, &state).await.unwrap();
        assert!(status.alerts.contains(&AlertKind::Disk));
        assert!(status.unknown_alerts.contains(&AlertKind::Backup));
        assert!(input_error_count("local-alerts") > before);
        assert!(input_error_count("answer") > 0);
    }
    #[test]
    fn f9_old_export_secrets_stay_denied_until_the_folder_is_gone() {
        let (ws, _, _, _, _) = setup();
        let path = ws.path().join("memory/moved-out/transfer-key");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        for p in [
            crate::approvals::seal::Protected::for_workspace(ws.path(), &Default::default()),
            crate::approvals::seal::Protected::while_disabled(ws.path()),
        ] {
            assert!(p.read_hit(&path).is_some());
            assert!(p.write_hit(&path).is_some());
        }
    }
    #[test]
    fn f10_newer_state_refusal_includes_the_explicit_rollback_procedure() {
        let text = Note::StateNewer.text();
        for step in ["stop", "aside", "init --term-floor", "term", "problem"] {
            assert!(text.contains(step), "missing rollback step {step}");
        }
    }
}

#[cfg(test)]
mod low_fix_tests {
    use super::tests::setup;
    use super::*;
    #[test]
    fn f11_a_stale_answer_cannot_age_into_a_new_return_or_first_down_notice() {
        let (_, _, local, clock, mut a) = setup();
        a.observations[0].problems.clear();
        a.observations[0].down_since_wall = Some(clock.wall_ms() - 1_800_000);
        a.observations[0].return_since_wall = Some(clock.wall_ms() - 1_800_000);
        clock.advance(Duration::from_secs(3600));
        assert!(problems(&local, &a, clock.wall_ms(), "/swarm", &crate::swarm::notices::tests::held(&a))
            .unwrap()
            .is_empty());
        a.as_of_wall = clock.wall_ms();
        assert_eq!(
            problems(&local, &a, clock.wall_ms(), "/swarm", &crate::swarm::notices::tests::held(&a))
                .unwrap()
                .len(),
            2
        );
    }
    #[tokio::test]
    async fn f16_local_tailnet_status_is_cached_and_workspace_programs_are_never_run() {
        use std::os::unix::fs::PermissionsExt;
        let d = tempfile::tempdir().unwrap();
        let ws = d.path().join("ws");
        std::fs::create_dir(&ws).unwrap();
        let program = d.path().join("tailnet");
        let calls = d.path().join("calls");
        std::fs::write(&program,format!("#!/bin/sh\necho call >> '{}'\nprintf '%s' '{{\"Self\":{{\"KeyExpiry\":\"1970-01-02T00:00:00Z\"}}}}'\n",calls.display())).unwrap();
        std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o700)).unwrap();
        std::fs::write(
            ws.join("nucleus.toml"),
            format!("[nodes]\ntailscale_bin='{}'\n", program.display()),
        )
        .unwrap();
        assert_eq!(
            key_expiry(&ws, Duration::from_secs(1)).await,
            Some(86_400_000)
        );
        assert_eq!(
            key_expiry(&ws, Duration::from_secs(1)).await,
            Some(86_400_000)
        );
        assert_eq!(std::fs::read_to_string(&calls).unwrap().lines().count(), 1);
        std::fs::copy(&program, ws.join("tailnet")).unwrap();
        std::fs::write(
            ws.join("nucleus.toml"),
            "[nodes]\ntailscale_bin='./tailnet'\n",
        )
        .unwrap();
        assert_eq!(key_expiry(&ws, Duration::from_secs(1)).await, None);
        assert_eq!(std::fs::read_to_string(&calls).unwrap().lines().count(), 1);
    }
}

#[cfg(test)]
mod cause_tests {
    use super::*;
    #[test]
    fn f5_a_different_cause_on_the_same_node_still_needs_its_own_notice() {
        let (_, _, local, clock, mut a) = super::tests::setup();
        a.observations[0].report.state.why = vec![wire::Reason::NoInternet];
        assert!(problems(&local, &a, clock.wall_ms(), "/swarm", &crate::swarm::notices::tests::held(&a))
            .unwrap()
            .iter()
            .any(|p| p.kind == "first-down"));
    }

    /// Rule A: a first node that reports no confirmed copy yet is not
    /// announced as down (it gets one from the clones).
    #[test]
    fn a_first_node_without_a_confirmed_copy_is_not_announced_as_down() {
        let (_, _, local, clock, mut a) = super::tests::setup();
        a.observations[0].report.state.why = vec![];
        a.observations[0].report.state.working = false;
        a.observations[0].report.state.copy = Some(wire::CopyState::Missing);
        assert!(!problems(&local, &a, clock.wall_ms(), "/swarm", &crate::swarm::notices::tests::held(&a))
            .unwrap()
            .iter()
            .any(|p| p.kind == "first-down"));
        a.observations[0].report.state.copy = None;
        assert!(problems(&local, &a, clock.wall_ms(), "/swarm", &crate::swarm::notices::tests::held(&a))
            .unwrap()
            .iter()
            .any(|p| p.kind == "first-down"), "the same report without the field is down");
    }
}

#[cfg(test)]
mod unknown_approval_tests {
    use super::*;
    #[test]
    fn f2_an_unknown_promotion_count_requires_review_instead_of_guessing_zero() {
        let (ws, _, local, _, mut a) = super::tests::setup();
        a.observations[0].report.operator.approval_review = Some(wire::ApprovalReview {
            term: 7,
            primary: local.node.clone(),
            previous: "node-b".into(),
            pending: None,
        });
        assert_eq!(
            approval_review_term(ws.path(), &local, &a).unwrap(),
            Some(7)
        );
        a.observations[0]
            .report
            .operator
            .approval_review
            .as_mut()
            .unwrap()
            .pending = Some(0);
        assert_eq!(approval_review_term(ws.path(), &local, &a).unwrap(), None);
    }
}

#[cfg(test)]
mod held_queue_tests {
    use super::*;
    #[tokio::test]
    async fn f1_a_brief_clear_can_resume_only_a_proven_unattempted_notice() {
        let (ws, key, local, clock, mut a) = super::tests::setup();
        a.observations[0].report.operator.return_id = None;
        a.observations[0].down_since_wall = None;
        let problem = a.observations[0].problems[0].clone();
        super::tests::store(ws.path(), &key, &clock, &a);
        step(ws.path(), &local, &clock).await.unwrap();
        let queue = crate::whatsapp_queue::open(ws.path()).await.unwrap();
        a.observations[0].problems.clear();
        a.observations[0].report.operator.alerts.clear();
        a.observations[0].report.state.working = true;
        a.observations[0].report.state.why.clear();
        super::tests::store(ws.path(), &key, &clock, &a);
        step(ws.path(), &local, &clock).await.unwrap();
        assert_eq!(
            sqlx::query_scalar::<_, String>("SELECT status FROM outbound_queue")
                .fetch_one(&queue)
                .await
                .unwrap(),
            "failed"
        );
        a.observations[0].problems.push(problem);
        a.observations[0]
            .report
            .operator
            .alerts
            .push(AlertKind::LinkDevice);
        a.observations[0].report.state.working = false;
        a.observations[0]
            .report
            .state
            .why
            .push(wire::Reason::NoWhatsAppDevice);
        super::tests::store(ws.path(), &key, &clock, &a);
        step(ws.path(), &local, &clock).await.unwrap();
        assert_eq!(
            sqlx::query_scalar::<_, String>("SELECT status FROM outbound_queue")
                .fetch_one(&queue)
                .await
                .unwrap(),
            "pending",
            "a brief clear must not silently lose an unattempted notice"
        );
        sqlx::query("UPDATE outbound_queue SET status='failed',last_error='swarm-problem-ended',msg_id='unknown-attempt',in_flight_at='claimed'").execute(&queue).await.unwrap();
        step(ws.path(), &local, &clock).await.unwrap();
        assert_eq!(
            sqlx::query_scalar::<_, String>("SELECT status FROM outbound_queue")
                .fetch_one(&queue)
                .await
                .unwrap(),
            "failed",
            "never retry an unknown attempt"
        );
        sqlx::query("UPDATE outbound_queue SET status='sent',sent_at='confirmed'")
            .execute(&queue)
            .await
            .unwrap();
        step(ws.path(), &local, &clock).await.unwrap();
        assert_eq!(
            sqlx::query_scalar::<_, String>("SELECT status FROM outbound_queue")
                .fetch_one(&queue)
                .await
                .unwrap(),
            "sent"
        );
        assert_eq!(
            sqlx::query_scalar::<_, i64>("SELECT count(*) FROM outbound_queue")
                .fetch_one(&queue)
                .await
                .unwrap(),
            1
        );
        queue.close().await;
    }
}

#[cfg(test)]
mod kind_isolation_tests {
    use super::*;
    #[test]
    fn f7_one_bad_notice_kind_does_not_hide_the_other_kinds() {
        let (_, _, mut local, clock, a) = super::tests::setup();
        local.cfg.texts.blocked = "invalid\n{link}".into();
        let before = input_error_count("blocked");
        let due = problems(&local, &a, clock.wall_ms(), "/swarm", &crate::swarm::notices::tests::held(&a)).unwrap();
        assert!(due.iter().any(|p| p.kind == "action"));
        assert!(!due.iter().any(|p| p.kind == "blocked"));
        assert!(input_error_count("blocked") > before);
        local.cfg.return_notice_after = "invalid duration".into();
        assert!(problems(&local, &a, clock.wall_ms(), "/swarm", &crate::swarm::notices::tests::held(&a))
            .unwrap()
            .iter()
            .any(|p| p.kind == "action"));
    }
}

#[cfg(test)]
mod malformed_input_tests {
    use super::*;
    #[tokio::test]
    async fn f7_a_malformed_episode_is_not_forwarded_as_a_report_rejection() {
        let (ws, _, local, _, a) = super::tests::setup();
        std::fs::create_dir_all(ws.path().join("memory/swarm")).unwrap();
        std::fs::write(
            ws.path().join(LOCAL_ALERTS),
            r#"[{"kind":"backup","key":"invalid:episode"}]"#,
        )
        .unwrap();
        let status = local_status(ws.path(), &local, &a.observations[0].report.state)
            .await
            .unwrap();
        assert!(status.episodes.is_empty());
        assert!(status.unknown_alerts.contains(&AlertKind::Backup));
        assert!(status.alerts.contains(&AlertKind::LinkDevice));
    }
}

/// Finding 1 after the acceptance on the final build: the return notice
/// went out while only the code's retry of a refused record was waiting.
#[cfg(test)]
mod return_notice_tests {
    use super::*;
    use swarm_proto::clock::Clock;
    fn wait(operator: u64, oldest: Option<i64>, code: u64) -> ReturnWaits {
        [(("node-a".to_string(), 1), ReturnWait { operator, operator_oldest: oldest, code })].into_iter().collect()
    }
    fn returns(due: &[Pending]) -> Vec<&Pending> {
        due.iter().filter(|p| p.kind == "blocked").collect()
    }
    #[test]
    fn a1_the_return_notice_goes_only_when_the_operator_is_waited_for() {
        let (_, _, local, clock, mut a) = super::tests::setup();
        let now = clock.wall_ms();
        // The return began 1 h ago (the fixture), past return_notice_after.
        assert!(returns(&problems(&local, &a, now, "/swarm", &wait(0, None, 1)).unwrap()).is_empty(),
            "a code retry alone sends no notice before the stall bound");
        assert!(returns(&problems(&local, &a, now, "/swarm", &ReturnWaits::new()).unwrap()).is_empty(),
            "a return that waits for the other node sends no notice before the stall bound");
        assert!(returns(&problems(&local, &a, now, "/swarm", &wait(2, Some(now - 60_000), 0)).unwrap()).is_empty(),
            "records held for the operator for less than the notice time send nothing yet");
        let due = problems(&local, &a, now, "/swarm", &wait(2, Some(now - 3_600_000), 1)).unwrap();
        let due = returns(&due);
        assert_eq!(due.len(), 1);
        assert_eq!(due[0].key, "swarm:blocked:node-a:1-1800000000000");
        assert!(due[0].text.contains("waits for 2 decision(s) of yours") && due[0].text.contains("'nucleus swarm return list'")
            && due[0].text.ends_with("/swarm"), "{}", due[0].text);
        // The stall bound: one notice, naming the cause, never "needs your decision".
        a.observations[0].return_since_wall = Some(now - 6 * 3_600_000);
        let code = problems(&local, &a, now, "/swarm", &wait(0, None, 1)).unwrap();
        let code = returns(&code);
        assert_eq!(code.len(), 1);
        assert_eq!(code[0].key, "swarm:return-stalled:node-a:1-1800000000000");
        assert!(code[0].text.contains("after 6h") && code[0].text.contains(StallCause::Code.text()), "{}", code[0].text);
        let other = problems(&local, &a, now, "/swarm", &ReturnWaits::new()).unwrap();
        assert!(returns(&other)[0].text.contains(StallCause::OtherNode.text()));
        let operator = problems(&local, &a, now, "/swarm", &wait(1, Some(now - 3_600_000), 0)).unwrap();
        assert_eq!(returns(&operator).len(), 1, "an operator wait is one notice, not two");
        assert!(returns(&operator)[0].key.starts_with("swarm:blocked:"));
    }
    #[tokio::test]
    async fn a1_the_waits_are_read_from_the_primarys_held_records() {
        let (ws, _, _, clock, _) = super::tests::setup();
        assert!(return_waits(ws.path()).await.unwrap().is_empty());
        super::tests::hold_for_operator(ws.path(), "node-a", 1, clock.wall_ms() - 5_000).await;
        super::tests::hold_for_operator(ws.path(), "node-a", 1, clock.wall_ms() - 9_000).await;
        let pool = super::super::store::open(ws.path()).await.unwrap();
        sqlx::query("UPDATE held_records SET state = 'pending' WHERE at_wall = ?1").bind(clock.wall_ms() - 5_000).execute(&pool).await.unwrap();
        pool.close().await;
        let w = return_waits(ws.path()).await.unwrap();
        assert_eq!(w.get(&("node-a".to_string(), 1)), Some(&ReturnWait { operator: 1, operator_oldest: Some(clock.wall_ms() - 9_000), code: 1 }));
        let pool = super::super::store::open(ws.path()).await.unwrap();
        sqlx::query("UPDATE returns SET closed_at = 1").execute(&pool).await.unwrap();
        pool.close().await;
        assert!(return_waits(ws.path()).await.unwrap().is_empty(), "a closed return waits for nothing");
    }
}

/// Finding 2 after the acceptance on the final build: every clone to the
/// peer failed for a whole check window and nothing said so.
#[cfg(test)]
mod clone_failing_tests {
    use super::*;
    use swarm_proto::clock::Clock;
    use super::super::clone::Outcome;
    #[test]
    fn a_database_without_a_receipt_is_reported_even_while_other_clones_succeed() {
        let (ws, _, local, clock, _) = super::tests::setup();
        let start = clock.wall_ms();
        let peers = ["node-b".to_owned()];
        let round = [
            Outcome::Failed { peer: peers[0].clone(), db: "chat.db", why: "the peer recorded no receipt for this transfer".into() },
            Outcome::Sent { peer: peers[0].clone(), db: "reminders.db", term: 1 },
        ];
        for now in [start, start + 600_000] {
            super::super::clone_health::record_cycle(ws.path(), &round, now, &peers).unwrap();
        }
        assert!(clone_problems(ws.path(), &local, start + 599_999, "").is_empty());
        let problems = clone_problems(ws.path(), &local, start + 600_000, "");
        assert_eq!(problems.len(), 1);
        assert!(problems[0].text.contains("chat.db"));
        assert!(problems[0].text.contains("receipt does not confirm"));
    }

    #[tokio::test]
    async fn f2_a_clone_failing_past_the_bound_is_one_line_and_one_notice() {
        tokio::time::timeout(Duration::from_secs(20), async {
            let (ws, key, local, clock, mut a) = super::tests::setup();
            a.observations[0].problems.clear();
            a.observations[0].report.operator.return_id = None;
            a.observations[0].down_since_wall = None;
            super::tests::store(ws.path(), &key, &clock, &a);
            let start = clock.wall_ms() - 9 * 60_000;
            let why = "the clone transfer ended with exit status: 1: Error: signing a clone request to node node-b\n\nCaused by:\n    the signer broker refused: the answer to report 9 echoes no nonce of this broker";
            let failed = || vec![Outcome::Failed { peer: "node-b".into(), db: "reminders.db", why: why.into() }];
            super::super::clone_health::record_cycle(ws.path(), &failed(), start, &["node-b".to_string()]).unwrap();
            assert!(clone_problems(ws.path(), &local, clock.wall_ms(), "/swarm").is_empty(), "9 minutes: not yet");
            clock.advance(Duration::from_secs(61));
            a.as_of_wall = clock.wall_ms();
            super::tests::store(ws.path(), &key, &clock, &a);
            super::super::clone_health::record_cycle(ws.path(), &failed(), clock.wall_ms(), &["node-b".to_string()]).unwrap();
            let due = clone_problems(ws.path(), &local, clock.wall_ms(), "/swarm");
            assert_eq!(due.len(), 1);
            assert_eq!(due[0].key, format!("swarm:clone-failing:node-b:{start}"));
            for part in ["node-b", "every clone of reminders.db from node-a", "more than 10m", "the signer broker issued no report nonce", "setup-signer-user.sh --apply"] {
                assert!(due[0].text.contains(part), "{part}: {}", due[0].text);
            }
            // The needs-you list carries it (one line) and the step sends it once.
            assert_eq!(pending_at(ws.path(), clock.wall_ms()).await.unwrap().iter().filter(|p| p.kind == "clone-failing").count(), 1);
            for _ in 0..3 {
                step(ws.path(), &local, &clock).await.unwrap();
            }
            let q = crate::whatsapp_queue::open(ws.path()).await.unwrap();
            let n: i64 = sqlx::query_scalar("SELECT count(*) FROM outbound_queue WHERE source='swarm' AND dedup_key LIKE 'swarm:clone-failing:%'").fetch_one(&q).await.unwrap();
            assert_eq!(n, 1);
            sqlx::query("UPDATE outbound_queue SET status='sent' WHERE source='swarm'").execute(&q).await.unwrap();
            q.close().await;
            assert!(sent_notices(ws.path()).await.is_ok(), "a node's own notice kind does not break the report");
            // The next confirmed clone clears it.
            super::super::clone_health::record_cycle(ws.path(), &[Outcome::Sent { peer: "node-b".into(), db: "reminders.db", term: 1 }], clock.wall_ms(), &["node-b".to_string()]).unwrap();
            assert!(clone_problems(ws.path(), &local, clock.wall_ms(), "/swarm").is_empty());
            assert!(!pending_at(ws.path(), clock.wall_ms()).await.unwrap().iter().any(|p| p.kind == "clone-failing"));
        })
        .await
        .unwrap();
    }
}

#[cfg(test)]
mod supervisor_tests {
    //! F-S and finding 3 after the third upgrade.
    use super::*;
    use crate::swarm::supervisor_check::tests::{set_supervisor, REFUSING};
    use swarm_proto::clock::Clock;
    use wire::{NodeKey, SupervisorCause, SupervisorProblem};

    fn with_worker(a: &mut wire::Answer, key: &swarm_proto::keys::SigningKey, supervisor: Option<SupervisorProblem>) {
        a.observations[0].problems.clear();
        a.observations[0].report.operator.return_id = None;
        a.observations[0].down_since_wall = None;
        a.nodes.push(NodeKey { name: "node-b".into(), public_key: key.public_key_b64() });
        let mut o = a.observations[0].clone();
        o.report.node = "node-b".into();
        o.report.state.why = vec![wire::Reason::JobsNotRunning];
        o.report.operator.supervisor = supervisor;
        o.problems = vec![wire::Problem { kind: AlertKind::Jobs, key: "jobs-1".into(), since_wall: a.as_of_wall }];
        a.observations.push(o);
    }

    async fn swarm_queued(ws: &Path) -> Vec<String> {
        let q = crate::whatsapp_queue::open(ws).await.unwrap();
        let keys: Vec<String> = sqlx::query_scalar("SELECT dedup_key FROM outbound_queue WHERE source='swarm' ORDER BY id").fetch_all(&q).await.unwrap();
        q.close().await;
        keys
    }

    /// H1 and M1 (review after the acceptance). A supervisor that refuses
    /// the settings is a needs-you line, not a message, while nothing needs
    /// the operator; a stale jobs beat of the same node is its own problem
    /// and is sent whatever the supervisor's cause says; an install that
    /// refused because of the cause, or the stated time, makes the line a
    /// notice. The text states the fact, the consequence and the choices.
    #[tokio::test]
    async fn h1_m1_a_refusing_supervisor_is_a_line_and_a_stale_beat_is_its_own_notice() {
        tokio::time::timeout(Duration::from_secs(30), async {
            let (ws, key, local, clock, mut a) = super::tests::setup();
            let since = clock.wall_ms() - 60_000;
            let refused = SupervisorProblem { cause: SupervisorCause::SettingsRefused { key: "clone_failing_after".into() }, since_wall: since, install_refused_wall: None };
            with_worker(&mut a, &key, Some(refused.clone()));
            // Outside a window the beat is fresh: no jobs problem.
            a.observations[1].problems.clear();
            a.observations[1].report.state.why.clear();
            let due = problems(&local, &a, clock.wall_ms(), "/swarm", &ReturnWaits::new()).unwrap();
            assert_eq!(due.len(), 1, "{due:?}");
            assert_eq!(due[0].key, format!("swarm:supervisor:node-b:{since}"));
            assert!(due[0].line_only, "it does not need the operator now: a line, not a notice");
            for part in ["node-b's window supervisor", "`clone_failing_after` (and possibly others of this build)", "not supervised until the supervisor is replaced", "Choices:", "supervisor-from-current", "remove the key from nucleus.toml"] {
                assert!(due[0].text.contains(part), "{part}: {}", due[0].text);
            }
            for advice in ["until the next upgrade", "Remove the key from nucleus.toml until"] {
                assert!(!due[0].text.contains(advice), "no advice to leave anything: {}", due[0].text);
            }
            super::tests::store(ws.path(), &key, &clock, &a);
            step(ws.path(), &local, &clock).await.unwrap();
            assert!(swarm_queued(ws.path()).await.is_empty(), "no message for a line");
            // Days later the node's scheduler stops: the beat goes stale. The
            // jobs notice goes, whatever the supervisor's cause says.
            a.observations[1].report.state.why = vec![wire::Reason::JobsNotRunning];
            a.observations[1].problems = vec![wire::Problem { kind: AlertKind::Jobs, key: "jobs-2".into(), since_wall: a.as_of_wall }];
            super::tests::store(ws.path(), &key, &clock, &a);
            for _ in 0..2 {
                step(ws.path(), &local, &clock).await.unwrap();
            }
            assert_eq!(swarm_queued(ws.path()).await, ["swarm:action:node-b:jobs:jobs-2"], "one jobs notice, and still no supervisor notice");
            // An install refused because of the cause: now it needs him.
            a.observations[1].report.operator.supervisor = Some(SupervisorProblem { install_refused_wall: Some(clock.wall_ms()), ..refused.clone() });
            super::tests::store(ws.path(), &key, &clock, &a);
            for _ in 0..2 {
                step(ws.path(), &local, &clock).await.unwrap();
            }
            assert_eq!(swarm_queued(ws.path()).await.len(), 2, "the supervisor notice, once");
            assert!(sent_notices(ws.path()).await.is_ok(), "a node's own notice kind does not break the report");
            // Or the cause has stood longer than supervisor_notice_after.
            let old = SupervisorProblem { since_wall: clock.wall_ms() - 168 * 3_600_000, ..refused.clone() };
            a.observations[1].report.operator.supervisor = Some(old);
            let due = problems(&local, &a, clock.wall_ms(), "/swarm", &ReturnWaits::new()).unwrap();
            assert!(due.iter().any(|p| p.kind == "supervisor" && !p.line_only), "{due:?}");
            let young = SupervisorProblem { since_wall: clock.wall_ms() - 167 * 3_600_000, ..refused };
            a.observations[1].report.operator.supervisor = Some(young);
            let due = problems(&local, &a, clock.wall_ms(), "/swarm", &ReturnWaits::new()).unwrap();
            assert!(due.iter().any(|p| p.kind == "supervisor" && p.line_only), "{due:?}");
            // Cleared when the worker's report no longer carries it.
            a.observations[1].report.operator.supervisor = None;
            a.observations[1].report.state.why.clear();
            a.observations[1].problems.clear();
            assert!(problems(&local, &a, clock.wall_ms(), "/swarm", &ReturnWaits::new()).unwrap().is_empty());
        })
        .await
        .unwrap();
    }

    /// Finding 3: the local-jobs notice names the cause the report carries.
    #[test]
    fn f3_the_local_jobs_notice_names_the_cause_the_report_carries() {
        let (_ws, key, local, clock, mut a) = super::tests::setup();
        with_worker(&mut a, &key, Some(SupervisorProblem { cause: SupervisorCause::StartFailed { status: Some(126) }, since_wall: 5, install_refused_wall: None }));
        let due = problems(&local, &a, clock.wall_ms(), "/swarm", &ReturnWaits::new()).unwrap();
        assert_eq!(due.len(), 1, "{due:?}");
        assert_eq!(due[0].key, "swarm:action:node-b:jobs:jobs-1");
        assert!(
            due[0].text.contains("node-b needs you to check its local jobs (its window supervisor did not start or ended at once with status 126)"),
            "{}",
            due[0].text
        );
        // Without a cause (an older node's report): the earlier text.
        a.observations[1].report.operator.supervisor = None;
        let due = problems(&local, &a, clock.wall_ms(), "/swarm", &ReturnWaits::new()).unwrap();
        assert!(due[0].text.contains("node-b needs you to check its local jobs. "), "{}", due[0].text);
    }

    /// The node's own line comes from its own check, before any report.
    #[tokio::test]
    async fn fs_the_nodes_own_check_raises_its_line_before_the_beat_is_stale() {
        tokio::time::timeout(Duration::from_secs(30), async {
            let (ws, key, local, clock, mut a) = super::tests::setup();
            a.observations[0].problems.clear();
            a.observations[0].report.operator.return_id = None;
            a.observations[0].down_since_wall = None;
            super::tests::store(ws.path(), &key, &clock, &a);
            let gens = ws.path().join("generations");
            std::fs::create_dir_all(gens.join("supervisor")).unwrap();
            std::fs::create_dir_all(ws.path().join("memory/swarm")).unwrap();
            std::fs::write(ws.path().join("memory/generations-location"), gens.to_str().unwrap()).unwrap();
            set_supervisor(ws.path(), REFUSING);
            assert!(pending_at(ws.path(), clock.wall_ms()).await.unwrap().is_empty(), "no check yet");
            let p = crate::swarm::supervisor_check::refresh(ws.path(), 4242).unwrap();
            let lines = pending_at(ws.path(), clock.wall_ms()).await.unwrap();
            assert_eq!(lines.iter().filter(|l| l.kind == "supervisor").count(), 1, "{lines:?}");
            assert_eq!(lines[0].key, "swarm:supervisor:node-a:4242");
            // The report carries it, so the primary names it for this node.
            let status = local_status(ws.path(), &local, &NodeState { working: true, may_be_primary: true, why: vec![], copy: None }).await.unwrap();
            assert_eq!(status.supervisor, Some(p));
            // The key removed: the supervisor reads the file; the line clears.
            set_supervisor(ws.path(), "#!/bin/sh\nexit 0\n");
            assert_eq!(crate::swarm::supervisor_check::refresh(ws.path(), 5000), None);
            assert!(!pending_at(ws.path(), clock.wall_ms()).await.unwrap().iter().any(|l| l.kind == "supervisor"));
        })
        .await
        .unwrap();
    }
}



#[cfg(test)]
mod whatsapp_role_problem_tests {
    use super::*;

    #[tokio::test]
    async fn a_role_failure_is_one_problem_until_the_bot_recovers() {
        let (root, key, local, clock, mut answer) = super::tests::setup();
        answer.observations.clear();
        let file = root.path().join("memory/swarm/whatsapp-role-problem.json");
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(&file, r#"{"format":1,"cause":"clock subprocess exceeded its 5 s timeout","at_wall":123}"#).unwrap();
        let pending = pending_at(root.path(), clock.wall_ms()).await.unwrap();
        assert_eq!(pending.len(), 1, "the local list works before the first report");
        assert!(pending[0].text.contains("timed out"));
        assert!(local_status(root.path(), &local, &wire::NodeState {
            working: true, may_be_primary: true, why: vec![], copy: None,
        }).await.unwrap().whatsapp_role_problem.is_some());
        super::tests::store(root.path(), &key, &clock, &answer);
        for _ in 0..2 {
            step(root.path(), &local, &clock).await.unwrap();
        }
        let db = crate::whatsapp_queue::open(root.path()).await.unwrap();
        let count: i64 = sqlx::query_scalar("SELECT count(*) FROM outbound_queue WHERE dedup_key = ?1")
            .bind(&pending[0].key).fetch_one(&db).await.unwrap();
        assert_eq!(count, 1);
        db.close().await;
        std::fs::write(&file, r#"{"format":1,"cause":null,"at_wall":124}"#).unwrap();
        assert!(pending_at(root.path(), clock.wall_ms()).await.unwrap().is_empty());
    }
}

#[cfg(test)]
mod decider_cert_tests {
    use super::*;
    const DAY: i64 = 86_400_000;

    fn status(ws: &Path, not_after: i64) {
        std::fs::write(
            ws.join("decider-cert-status.json"),
            format!(r#"{{"format":1,"name":"decider.example.com","not_after_wall":{not_after},"checked_wall":1,"result":"renew-failed"}}"#),
        )
        .unwrap();
    }

    #[test]
    fn the_status_file_gives_a_problem_only_within_fourteen_days() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("decider-cert-status.json");
        let now = 1_800_000_000_000;
        assert_eq!(decider_cert_problem(&p, now), None, "no job on this machine");
        status(d.path(), now + 15 * DAY);
        assert_eq!(decider_cert_problem(&p, now), None, "15 days left");
        status(d.path(), now + 14 * DAY);
        assert_eq!(decider_cert_problem(&p, now), Some(wire::DeciderCertificate { not_after_wall: now + 14 * DAY }));
        status(d.path(), now - DAY);
        assert!(decider_cert_problem(&p, now).is_some(), "expired");
        std::fs::write(&p, r#"{"format":2,"not_after_wall":1}"#).unwrap();
        assert_eq!(decider_cert_problem(&p, now), None, "an unknown format");
        std::fs::write(&p, "x".repeat(5000)).unwrap();
        assert_eq!(decider_cert_problem(&p, now), None, "too large");
    }

    /// One needs-you line and one notice per delivered certificate, from
    /// the local status file before any answer (the decider unreachable),
    /// and from another node's report on the primary.
    #[tokio::test]
    async fn a_failed_renewal_is_one_line_and_one_notice() {
        let (root, key, local, clock, mut answer) = super::tests::setup();
        answer.observations.clear();
        let now = clock.wall_ms();
        status(root.path(), now + 10 * DAY);
        let pending = pending_at(root.path(), now).await.unwrap();
        assert_eq!(pending.len(), 1, "the local list without a decider answer: {pending:?}");
        assert_eq!(pending[0].kind, "decider-cert");
        assert_eq!(pending[0].key, format!("swarm:decider-cert:{}", (now + 10 * DAY).div_euclid(30 * DAY)));
        assert!(pending[0].text.contains("ends in 10 days"), "{}", pending[0].text);
        // The needs-you list (its swarm source reads the same list now).
        let real_now = chrono::Utc::now().timestamp_millis();
        status(root.path(), real_now + 5 * DAY + 3_600_000);
        let source = crate::needs_you::sources::SwarmProblems { workspace_root: root.path().to_path_buf() };
        let lines = crate::needs_you::Source::pending(&source).await.unwrap();
        assert_eq!(lines.len(), 1, "one needs-you line");
        match &lines[0].pending {
            crate::needs_you::Pending::Swarm { state } => assert!(state.contains("ends in 5 days"), "{state}"),
            other => panic!("{other:?}"),
        }
        // The report carries it (to the primary, through the decider).
        let status_now = local_status(root.path(), &local, &wire::NodeState { working: true, may_be_primary: true, why: vec![], copy: None }).await.unwrap();
        assert_eq!(status_now.decider_certificate, Some(wire::DeciderCertificate { not_after_wall: real_now + 5 * DAY + 3_600_000 }));
        status(root.path(), now + 10 * DAY);
        super::tests::store(root.path(), &key, &clock, &answer);
        for _ in 0..3 {
            step(root.path(), &local, &clock).await.unwrap();
        }
        let db = crate::whatsapp_queue::open(root.path()).await.unwrap();
        let count: i64 = sqlx::query_scalar("SELECT count(*) FROM outbound_queue WHERE dedup_key = ?1")
            .bind(&pending[0].key).fetch_one(&db).await.unwrap();
        assert_eq!(count, 1, "one notice");
        db.close().await;
        // Renewed and delivered: the problem ends.
        status(root.path(), now + 80 * DAY);
        assert!(pending_at(root.path(), now).await.unwrap().is_empty());
    }

    /// Review M4: a FIFO, a link or a file others can write is no status
    /// (and never a stalled reader).
    #[test]
    fn a_fifo_a_link_or_a_writable_status_file_is_refused_at_once() {
        use std::os::unix::fs::PermissionsExt;
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("decider-cert-status.json");
        let now = 1_800_000_000_000;
        let fifo = std::ffi::CString::new(p.to_str().unwrap()).unwrap();
        // SAFETY: mkfifo on a path in a fresh temporary folder.
        assert_eq!(unsafe { libc::mkfifo(fifo.as_ptr(), 0o644) }, 0);
        let started = std::time::Instant::now();
        assert_eq!(decider_cert_problem(&p, now), None, "a FIFO");
        assert!(started.elapsed() < std::time::Duration::from_secs(1), "the FIFO stalled the reader");
        std::fs::remove_file(&p).unwrap();
        let real = d.path().join("real.json");
        std::fs::write(&real, format!(r#"{{"format":1,"not_after_wall":{}}}"#, now + DAY)).unwrap();
        std::fs::set_permissions(&real, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert!(decider_cert_problem(&real, now).is_some(), "the regular file itself");
        std::os::unix::fs::symlink(&real, &p).unwrap();
        assert_eq!(decider_cert_problem(&p, now), None, "a link");
        std::fs::set_permissions(&real, std::fs::Permissions::from_mode(0o666)).unwrap();
        assert_eq!(decider_cert_problem(&real, now), None, "writable by others");
        std::fs::set_permissions(&real, std::fs::Permissions::from_mode(0o664)).unwrap();
        assert_eq!(decider_cert_problem(&real, now), None, "writable by its group");
    }

    fn served(ws: &Path, not_after: i64, seen: i64) {
        let f = ws.join(super::super::decider_tls::SERVED_FILE);
        std::fs::create_dir_all(f.parent().unwrap()).unwrap();
        std::fs::write(f, format!(r#"{{"format":1,"not_after_wall":{not_after},"seen_wall":{seen}}}"#)).unwrap();
    }

    /// Review M5: what the decider's front really serves decides, whatever
    /// the certificate machine's status file says.
    #[tokio::test]
    async fn the_served_certificate_decides_whatever_the_status_file_says() {
        let (root, _key, _local, clock, _answer) = super::tests::setup();
        let now = clock.wall_ms();
        // The status file says renewed and delivered; the front serves one
        // that ends in 9 days (a rebuilt server, an old certificate).
        status(root.path(), now + 80 * DAY);
        served(root.path(), now + 9 * DAY, now - 60_000);
        let p = pending_at(root.path(), now).await.unwrap();
        assert_eq!(p.len(), 1, "{p:?}");
        assert!(p[0].text.contains("ends in 9 days"), "{}", p[0].text);
        // A node without any status file (not the certificate machine).
        std::fs::remove_file(root.path().join("decider-cert-status.json")).unwrap();
        assert_eq!(pending_at(root.path(), now).await.unwrap().len(), 1, "every node raises it");
        // A fresh served certificate with time left: no line, even with a
        // failing status file.
        status(root.path(), now + 3 * DAY);
        served(root.path(), now + 60 * DAY, now - 60_000);
        assert!(pending_at(root.path(), now).await.unwrap().is_empty());
        // Nothing seen for days: the status file counts again.
        served(root.path(), now + 60 * DAY, now - 3 * DAY);
        assert_eq!(pending_at(root.path(), now).await.unwrap().len(), 1);
    }

    /// Review L4: distinct values a status file writer chooses give one
    /// problem per 30-day period, and ends long past give none.
    #[test]
    fn distinct_ends_do_not_flood_notices() {
        let mut out = Vec::new();
        let now = 1_800_000_000_000;
        for i in 0..50 {
            let c = wire::DeciderCertificate { not_after_wall: now - 40 * DAY + i * DAY / 2 };
            add_decider_cert(&mut out, "node-a", c, now, DECIDER_CERT_TEXT, "/swarm");
            add_decider_cert(&mut out, "node-b", c, now, DECIDER_CERT_TEXT, "/swarm");
        }
        assert!(out.len() <= 2, "{}", out.len());
    }

    #[test]
    fn another_nodes_report_is_a_line_on_the_primary_and_its_own_is_not_counted_twice() {
        let (_root, _key, local, clock, mut a) = super::tests::setup();
        let now = clock.wall_ms();
        let mut other = a.observations[0].clone();
        other.report.node = "node-b".into();
        other.problems.clear();
        other.down_since_wall = None;
        other.report.operator.return_id = None;
        other.report.operator.decider_certificate = Some(wire::DeciderCertificate { not_after_wall: now - 1 });
        a.nodes.push(wire::NodeKey { name: "node-b".into(), public_key: a.nodes[0].public_key.clone() });
        a.observations[0].report.operator.decider_certificate = Some(wire::DeciderCertificate { not_after_wall: now + DAY });
        a.observations.push(other);
        let out = problems(&local, &a, now, "https://dash.example.test/swarm", &ReturnWaits::new()).unwrap();
        let certs: Vec<_> = out.iter().filter(|p| p.kind == "decider-cert").collect();
        assert_eq!(certs.len(), 1, "{certs:?}");
        assert_eq!(certs[0].node, "node-b");
        assert!(certs[0].text.contains("has expired") && certs[0].text.ends_with("https://dash.example.test/swarm"), "{}", certs[0].text);
    }
}
