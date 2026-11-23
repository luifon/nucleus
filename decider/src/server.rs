//! The decider's request handling and HTTP routes.
//!
//! `POST /v1/report`: a node's signed report; the answer is the decider's
//! signed [`Answer`]. `POST /v1/history`: a node's signed request for the
//! term history. `GET /v1/health`: the word `ok` (for the reverse proxy and
//! the operator; no state).
//!
//! Every report is checked in this order, and a refused one changes nothing:
//! the body size (`max_body_bytes`), the envelope, the claimed node (in the
//! list in effect or the configured list), the signature with that node's
//! key under this decider's instance kind, the wall-clock window
//! (`replay_window`), the report number (above the last accepted one of
//! that node, kept in the state file), the node's rate (`max_reports_per_minute`,
//! counted after the signature so that nobody else can use a node's
//! allowance). An accepted report is applied to the rule; the new state is
//! stored and flushed; only then is the answer signed and sent (A3). When the
//! state cannot be stored, no answer is sent.
//!
//! Logs (standard error, read by the service manager): a line per change of
//! the term or of whom answers name, and a line per refused request with the
//! refusal's code-owned word. Requests' addresses and bodies are not logged.

use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::extract::{DefaultBodyLimit, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use swarm_proto::clock::Clock;
use swarm_proto::keys::SigningKey;
use swarm_proto::wire::{
    self, Answer, HistoryAnswer, HistoryEntry, HistoryRequest, NodeKey, Note, OpenError, Report,
    Signed,
};

use crate::config::Config;
use crate::rule::{self, Live, Seen, Stored};
use crate::state::{self, Load, Stamp, StateFile, HISTORY_MAX};

/// Why a request was refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Refusal {
    Malformed,
    UnknownNode,
    Signature,
    InstanceKind,
    OutsideWindow,
    Replay,
    RateLimited,
    StateWrite,
}

impl Refusal {
    pub fn word(self) -> &'static str {
        match self {
            Self::Malformed => "malformed",
            Self::UnknownNode => "unknown-node",
            Self::Signature => "bad-signature",
            Self::InstanceKind => "other-instance-kind",
            Self::OutsideWindow => "outside-time-window",
            Self::Replay => "replayed",
            Self::RateLimited => "rate-limited",
            Self::StateWrite => "state-not-stored",
        }
    }
    fn status(self) -> StatusCode {
        match self {
            Self::Malformed => StatusCode::BAD_REQUEST,
            Self::UnknownNode | Self::Signature | Self::InstanceKind => StatusCode::FORBIDDEN,
            Self::OutsideWindow | Self::Replay => StatusCode::CONFLICT,
            Self::RateLimited => StatusCode::TOO_MANY_REQUESTS,
            Self::StateWrite => StatusCode::INTERNAL_SERVER_ERROR,
        }
    }
}

impl IntoResponse for Refusal {
    fn into_response(self) -> Response {
        (self.status(), self.word()).into_response()
    }
}

/// A per-node allowance: `per_minute` reports, refilled continuously.
#[derive(Debug, Clone, Copy)]
struct Bucket {
    tokens: f64,
    at: Duration,
}

pub(crate) struct Inner {
    /// The stored state, or why there is none.
    pub(crate) state: Result<StateFile, Note>,
    live: Live,
    seen: BTreeMap<String, Seen>,
    buckets: HashMap<String, Bucket>,
    pub(crate) push_receipts: Vec<wire::PushReceipt>,
}

/// The decider.
pub struct Decider {
    cfg: Config,
    key: SigningKey,
    pub(crate) clock: Arc<dyn Clock>,
    pub(crate) push_not_before: Duration,
    pub(crate) inner: Mutex<Inner>,
}

impl Decider {
    /// A decider over the state file of `cfg`, read now. A state file that
    /// is missing, damaged or newer leaves the decider naming nobody.
    pub fn new(cfg: Config, key: SigningKey, clock: Arc<dyn Clock>) -> Decider {
        let loaded = state::load(&cfg.state_file);
        let state = match loaded {
            Load::Ok(s) => {
                // Format 3 persisted complete reports. Scrub them before
                // this process serves or ticks, even if no new report arrives.
                if s.format == 3 {
                    if let Err(error) = state::store(&cfg.state_file, &s) {
                        eprintln!(
                            "decider: cannot minimise format-3 state: {error}; refusing start"
                        );
                        panic!("decider-state-minimisation-failed: stop and follow the documented state recovery procedure");
                    }
                }
                if s.held_validity_ms.is_none() {
                    eprintln!(
                        "decider: the state file does not record the validity of the last answer to the primary (written by an older build or by init); \
                         no node is named before {} s from this start",
                        (crate::rule::MAX_VALIDITY.max(cfg.timing.validity) + cfg.timing.grace).as_secs()
                    );
                }
                Ok(s)
            }
            other => {
                let note = other.note().expect("a failed load has a note");
                eprintln!("decider: {}", note.text());
                Err(note)
            }
        };
        // Review S1-02r: a stored T of this machine's boot is on this clock:
        // the hold after this start can count from it, and the stored
        // primary may be named again at once; any other T is unknown here.
        let t = state
            .as_ref()
            .ok()
            .and_then(|s| s.last_answer_to_primary.clone())
            .filter(|t| t.boot_id.is_some() && t.boot_id == clock.boot_id());
        let live = Live {
            started_at: clock.now(),
            last_answer_to_primary: t.as_ref().map(|t| Duration::from_millis(t.boot_ms)),
            t_this_boot: t.is_some(),
        };
        let push_hold = state
            .as_ref()
            .ok()
            .map(|s| {
                let (validity, grace) = match (s.held_validity_ms, s.held_grace_ms) {
                    (Some(v), Some(g)) => (Duration::from_millis(v), Duration::from_millis(g)),
                    _ => (rule::MAX_VALIDITY, cfg.timing.grace),
                };
                validity.max(cfg.timing.validity) + grace.max(cfg.timing.grace)
            })
            .unwrap_or(rule::MAX_VALIDITY + cfg.timing.grace);
        let push_not_before = clock.now() + push_hold + cfg.no_primary_after;
        Decider {
            cfg,
            key,
            clock,
            push_not_before,
            inner: Mutex::new(Inner {
                state,
                live,
                seen: BTreeMap::new(),
                buckets: HashMap::new(),
                push_receipts: Vec::new(),
            }),
        }
    }

    pub fn config(&self) -> &Config {
        &self.cfg
    }

    /// The key that verifies `node`'s messages: from the configured list,
    /// or from the list in effect while a change waits.
    fn key_of(&self, inner: &Inner, node: &str) -> Option<String> {
        let applied: &[NodeKey] = inner
            .state
            .as_ref()
            .map(|s| s.list.as_slice())
            .unwrap_or(&[]);
        self.cfg
            .list
            .iter()
            .chain(applied)
            .find(|k| k.name == node)
            .map(|k| k.public_key.clone())
    }

    /// Verify `signed` (review S1-04: the key is read under a short lock,
    /// the signature is checked outside the decider's lock, so a flood of
    /// bad requests does not hold up real reports).
    pub(crate) fn open<M: wire::Message>(&self, signed: &Signed) -> Result<M, Refusal> {
        let node = wire::claimed_node(signed).ok_or(Refusal::Malformed)?;
        let key = {
            let guard = self.inner.lock().unwrap_or_else(|p| p.into_inner());
            self.key_of(&guard, &node)
        }
        .ok_or(Refusal::UnknownNode)?;
        wire::open::<M>(&key, self.cfg.instance, signed).map_err(|e| match e {
            OpenError::Signature => Refusal::Signature,
            OpenError::Body => Refusal::Malformed,
            OpenError::InstanceKind => Refusal::InstanceKind,
        })
    }

    pub(crate) fn in_window(&self, sent_at_wall: i64) -> Result<(), Refusal> {
        let skew = (self.clock.wall_ms() - sent_at_wall).unsigned_abs();
        if skew > self.cfg.replay_window.as_millis() as u64 {
            return Err(Refusal::OutsideWindow);
        }
        Ok(())
    }

    fn take_token(&self, inner: &mut Inner, node: &str, now: Duration) -> Result<(), Refusal> {
        let per_minute = f64::from(self.cfg.max_reports_per_minute);
        let b = inner.buckets.entry(node.to_string()).or_insert(Bucket {
            tokens: per_minute,
            at: now,
        });
        let refill = now.saturating_sub(b.at).as_secs_f64() * per_minute / 60.0;
        b.tokens = (b.tokens + refill).min(per_minute);
        b.at = now;
        if b.tokens < 1.0 {
            return Err(Refusal::RateLimited);
        }
        b.tokens -= 1.0;
        Ok(())
    }

    /// Handle one report.
    pub fn report(&self, signed: &Signed) -> Result<Signed, Refusal> {
        let r: Report = self.open(signed)?;
        if r.operator.unknown_alerts.len() > 16
            || r.operator.episodes.len() > 16
            || r.operator.episodes.iter().any(|e| {
                e.key.len() > 64
                    || !e
                        .key
                        .bytes()
                        .all(|c| c.is_ascii_alphanumeric() || c == b'-')
                    || !r.operator.alerts.contains(&e.kind)
            })
            || r.operator.alerts.len() > 16
            || r.operator.return_id.as_ref().is_some_and(|s| {
                s.len() > 96 || !s.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'-')
            })
            || r.broker_nonce.as_deref().is_some_and(|n| !wire::valid_broker_nonce(n))
        {
            return Err(Refusal::Malformed);
        }
        let mut guard = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        let inner = &mut *guard;
        self.in_window(r.sent_at_wall)?;
        if let Ok(s) = &inner.state {
            if s.seqs.get(&r.node).is_some_and(|last| r.seq <= *last) {
                return Err(Refusal::Replay);
            }
        }
        let now = self.clock.now();
        self.take_token(inner, &r.node, now)?;
        let seen = rule::observe(
            inner.seen.get(&r.node),
            r.state.working,
            r.state.may_be_primary,
            r.list_version.clone(),
            now,
            &self.cfg.timing,
        );
        inner.seen.insert(r.node.clone(), seen);

        let Ok(current) = &inner.state else {
            // No usable state: name nobody, store nothing.
            let note = inner.state.as_ref().err().copied();
            return Ok(self.answer(
                &r,
                None,
                0,
                note,
                &[],
                self.cfg.timing.validity,
                &[],
                &[],
                &inner.push_receipts,
            ));
        };
        let held = match (current.held_validity_ms, current.held_grace_ms) {
            (Some(v), Some(g)) => Some(rule::Held {
                validity: Duration::from_millis(v),
                grace: Duration::from_millis(g),
            }),
            _ => None,
        };
        // Review S2b-01r: the new nodes' wait, on this clock; one stored on
        // another boot waits the whole bound from this process's start.
        let new_nodes = match (&current.new_nodes_prev_version, &current.new_nodes_until) {
            (Some(prev), Some(stamp)) if !current.new_nodes.is_empty() => {
                let until = if stamp.boot_id.is_some() && stamp.boot_id == self.clock.boot_id() {
                    Duration::from_millis(stamp.boot_ms)
                } else {
                    inner.live.started_at + rule::MAX_PROMISE + self.cfg.timing.grace
                };
                Some(rule::NewNodes {
                    names: current.new_nodes.clone(),
                    prev_version: prev.clone(),
                    until,
                })
            }
            _ => None,
        };
        let stored = Stored {
            term: current.term,
            primary: current.primary.clone(),
            withdrawn: current.withdrawn,
            list: current.list.clone(),
            held,
            new_nodes,
        };
        let d = rule::decide(
            &stored,
            &inner.live,
            &inner.seen,
            &self.cfg.list,
            now,
            &self.cfg.timing,
        );
        let mut next = current.clone();
        next.term = d.stored.term;
        next.primary = d.stored.primary.clone();
        next.withdrawn = d.stored.withdrawn;
        next.list = d.stored.list.clone();
        match &d.stored.new_nodes {
            Some(n) => {
                next.new_nodes = n.names.clone();
                next.new_nodes_prev_version = Some(n.prev_version.clone());
                next.new_nodes_until = Some(Stamp {
                    boot_id: self.clock.boot_id(),
                    boot_ms: n.until.as_millis() as u64,
                    wall_ms: wall_at(self.clock.wall_ms(), now, n.until),
                });
            }
            None => {
                next.new_nodes.clear();
                next.new_nodes_prev_version = None;
                next.new_nodes_until = None;
            }
        }
        next.seqs.insert(r.node.clone(), r.seq);
        let wall = self.clock.wall_ms();
        // Finding 4: the restart's own name (the decision is unchanged).
        let restart_wait = rule::is_restart_wait(&stored, &inner.live, &inner.seen, now, &self.cfg.timing);
        let mut entries = Vec::new();
        for c in &d.changes {
            let restart = match c {
                wire::Change::Withdrawn => restart_wait,
                // The end of a restart's wait: the last entry is that wait.
                wire::Change::Reinstated => next
                    .history
                    .last()
                    .is_some_and(|h| h.change == wire::Change::Withdrawn && h.restart),
                _ => false,
            };
            let entry = HistoryEntry {
                term: next.term,
                primary: d.names.clone(),
                at_wall: wall,
                change: *c,
                restart,
            };
            entries.push(entry.clone());
            next.history.push(entry);
        }
        if next.history.len() > HISTORY_MAX {
            let cut = next.history.len() - HISTORY_MAX;
            next.history.drain(..cut);
        }
        let names_reporter = d.names.as_deref() == Some(r.node.as_str());
        let validity = self.validity_for(&r, names_reporter);
        if names_reporter {
            next.last_answer_to_primary = Some(Stamp {
                boot_id: self.clock.boot_id(),
                boot_ms: now.as_millis() as u64,
                wall_ms: wall,
            });
            // S1-01: the values this answer is given with, stored with T.
            // Package S3: at least as far as the hold it was decided under
            // reaches, so a normal answer after a long one does not shorten
            // the hold while the primary's long act may still run.
            let reach = d
                .hold_until
                .saturating_sub(now)
                .saturating_sub(self.cfg.timing.grace);
            next.held_validity_ms = Some(validity.max(reach).as_millis() as u64);
            next.held_grace_ms = Some(self.cfg.timing.grace.as_millis() as u64);
        }
        // Snapshot only on a genuine promotion, before replacing the former
        // primary's report. A later report cannot create or change this loss.
        if d.changes.iter().any(|c| {
            matches!(
                c,
                wire::Change::Takeover | wire::Change::Return | wire::Change::NotAllowed
            )
        }) {
            if let (Some(previous), Some(primary)) = (&current.primary, &d.names) {
                if previous != primary {
                    let prior = if &r.node == previous {
                        Some(&r)
                    } else {
                        current
                            .observations
                            .iter()
                            .find(|o| &o.report.node == previous)
                            .map(|o| &o.report)
                    };
                    let pending = prior.and_then(|r| {
                        (!r.operator.approval_count_error).then_some(r.operator.pending_approvals)
                    });
                    // A different promotion is a different cause, even
                    // inside another episode's clear hold (specific F2 rule).
                    next.notice_problems
                        .retain(|p| !(p.node == *primary && p.kind == "approvals"));
                    next.approval_review = Some(wire::ApprovalReview {
                        term: next.term,
                        primary: primary.clone(),
                        previous: previous.clone(),
                        pending,
                    });
                }
            }
        }
        crate::push::observe(&mut next, &r, wall, &self.cfg);
        // A3: stored and flushed before the answer is sent.
        if let Err(e) = state::store(&self.cfg.state_file, &next) {
            eprintln!("decider: the state could not be stored ({e}); no answer sent");
            return Err(Refusal::StateWrite);
        }
        for e in &entries {
            eprintln!(
                "decider: term {} names {} ({})",
                next.term,
                next.primary
                    .as_deref()
                    .filter(|_| d.names.is_some())
                    .unwrap_or("nobody"),
                e.label()
            );
        }
        if names_reporter {
            inner.live.last_answer_to_primary = Some(now);
        }
        let applied = next.list.clone();
        let term = next.term;
        let history = next.history.clone();
        let observations = next.observations.clone();
        inner.state = Ok(next);
        Ok(self.answer(
            &r,
            d.names,
            term,
            d.note,
            &applied,
            validity,
            &observations,
            &history,
            &inner.push_receipts,
        ))
    }

    /// The validity an answer to `r` is given with (package S3): the
    /// configured one, or the longer one the report asks for when the answer
    /// names the reporter, at most [`rule::MAX_VALIDITY`]. A request from a
    /// node that is not named is ignored.
    fn validity_for(&self, r: &Report, names_reporter: bool) -> Duration {
        let normal = self.cfg.timing.validity;
        match r.want_validity_ms {
            Some(ms) if names_reporter => Duration::from_millis(ms)
                .min(rule::MAX_VALIDITY)
                .max(normal),
            _ => normal,
        }
    }

    fn answer(
        &self,
        r: &Report,
        primary: Option<String>,
        term: u64,
        note: Option<Note>,
        applied: &[NodeKey],
        validity: Duration,
        observations: &[wire::Observation],
        history: &[HistoryEntry],
        push_receipts: &[wire::PushReceipt],
    ) -> Signed {
        // The newest list, and while a change waits the nodes of both (a node
        // that continues on promises asks every node that could be named,
        // package S2b).
        let mut nodes = self.cfg.list.clone();
        for k in applied {
            if !nodes.iter().any(|n| n.name == k.name) {
                nodes.push(k.clone());
            }
        }
        let a = Answer {
            observations: observations.to_vec(),
            history: history
                .iter()
                .skip(history.len().saturating_sub(100))
                .cloned()
                .collect(),
            push_receipts: push_receipts.to_vec(),
            to: r.node.clone(),
            seq: r.seq,
            instance_kind: self.cfg.instance,
            primary,
            term,
            validity_ms: validity.as_millis() as u64,
            list_version: wire::list_version(&self.cfg.list),
            nodes,
            as_of_wall: self.clock.wall_ms(),
            note,
            // Review M1: the report's broker nonce, echoed, so the node's
            // broker can count the answer from the nonce's issue.
            broker_nonce: r.broker_nonce.clone(),
        };
        wire::seal(&self.key, &a)
    }

    /// Handle one history request.
    pub fn history(&self, signed: &Signed) -> Result<Signed, Refusal> {
        let q: HistoryRequest = self.open(signed)?;
        let mut guard = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        let inner = &mut *guard;
        self.in_window(q.sent_at_wall)?;
        let now = self.clock.now();
        self.take_token(inner, &q.node, now)?;
        let entries = match &inner.state {
            Ok(s) => s
                .history
                .iter()
                .filter(|e| e.term >= q.since_term)
                .cloned()
                .collect(),
            Err(_) => vec![],
        };
        let a = HistoryAnswer {
            to: q.node,
            instance_kind: self.cfg.instance,
            entries,
            as_of_wall: self.clock.wall_ms(),
        };
        Ok(wire::seal(&self.key, &a))
    }
}

/// The wall time of the clock reading `at`, from the pair (wall, now).
fn wall_at(wall: i64, now: Duration, at: Duration) -> i64 {
    wall + at.as_millis() as i64 - now.as_millis() as i64
}

/// Review S1-04: a refusal word is logged at most once a minute.
fn log_refusal(what: &str, r: Refusal) {
    static LAST: std::sync::Mutex<Option<HashMap<&'static str, std::time::Instant>>> =
        std::sync::Mutex::new(None);
    let mut g = LAST.lock().unwrap_or_else(|p| p.into_inner());
    let m = g.get_or_insert_with(HashMap::new);
    let now = std::time::Instant::now();
    if m.get(r.word())
        .is_none_or(|t| now.duration_since(*t) >= Duration::from_secs(60))
    {
        m.insert(r.word(), now);
        eprintln!(
            "decider: {what} refused: {} (logged at most once a minute)",
            r.word()
        );
    }
}

async fn report_route(
    State(d): State<Arc<Decider>>,
    Json(signed): Json<Signed>,
) -> Result<Json<Signed>, Refusal> {
    let res = tokio::task::spawn_blocking(move || d.report(&signed))
        .await
        .map_err(|_| Refusal::StateWrite)?;
    if let Err(r) = &res {
        log_refusal("report", *r);
    }
    res.map(Json)
}

async fn history_route(
    State(d): State<Arc<Decider>>,
    Json(signed): Json<Signed>,
) -> Result<Json<Signed>, Refusal> {
    let res = tokio::task::spawn_blocking(move || d.history(&signed))
        .await
        .map_err(|_| Refusal::StateWrite)?;
    if let Err(r) = &res {
        log_refusal("history request", *r);
    }
    res.map(Json)
}

/// The routes, with the body limit.
pub fn router(d: Arc<Decider>) -> Router {
    let limit = d.cfg.max_body_bytes;
    Router::new()
        .route("/v1/report", post(report_route))
        .route("/v1/history", post(history_route))
        .route("/v1/push-subscription", post(crate::push::subscribe_route))
        .route("/v1/health", get(|| async { "ok" }))
        .layer(DefaultBodyLimit::max(limit))
        .with_state(d)
}

#[cfg(test)]
mod tests;
