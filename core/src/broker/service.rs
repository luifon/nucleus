//! The broker's verbs, independent of the socket (ADR-045 §3, §4).

use super::allowlist::{Allowlist, LoginRef, check_protected_path};
use super::browser::{BrowserContext, LiveView, LoginBrowser};
use super::peer::Chain;
use super::protocol::{BrokerState, InputEvent, MAX_INPUT_EVENTS, Request, Response, StepInfo};
use super::storage_state::StorageState;
use super::store::{SecretStore, StoreError, UnlockedStore};
use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};
use tokio::sync::{Mutex, watch};

/// Operator steps held at once (each is a browser process).
pub const MAX_STEPS: usize = 2;
/// How long a login waits at the operator's step (ADR-045 §6).
pub const STEP_LIFETIME: Duration = Duration::from_secs(15 * 60);
/// How often a held page is checked for the end of the step.
pub const STEP_POLL: Duration = Duration::from_secs(2);
/// How long a `step_frame` waits for a new frame.
pub const FRAME_WAIT: Duration = Duration::from_secs(2);
/// How long a step's end waits for its `login_continue`.
pub const OUTCOME_KEEP: Duration = Duration::from_secs(5 * 60);

/// Failed unlocks in a row before unlocks are refused for a back-off.
pub const MAX_FAILED_UNLOCKS: u32 = 5;
/// The first back-off. Each further block doubles it, up to
/// [`MAX_UNLOCK_BACKOFF`]; only a successful unlock resets it.
pub const UNLOCK_BACKOFF: Duration = Duration::from_secs(60);
pub const MAX_UNLOCK_BACKOFF: Duration = Duration::from_secs(24 * 3600);

/// Who called, from the socket's peer credentials.
#[derive(Debug, Clone)]
pub struct Caller {
    pub uid: u32,
    pub chain: Chain,
}

pub struct Broker {
    store: Arc<dyn SecretStore>,
    browser: Arc<dyn LoginBrowser>,
    allowlist: Allowlist,
    /// Owners a registered consumer executable (and every directory above
    /// it) must have: root and the broker's own user, so the workspace user
    /// cannot replace it.
    exe_owners: Vec<u32>,
    inner: Arc<Mutex<Inner>>,
    /// Operator steps by id (ADR-045 §6): logins stopped at a second step
    /// with their page held for the live login view.
    steps: Arc<std::sync::Mutex<HashMap<String, Step>>>,
    /// Timing of the steps (tests shorten it).
    step_timing: StepTiming,
}

/// The step timings; [`StepTiming::default`] is production's.
#[derive(Debug, Clone, Copy)]
pub struct StepTiming {
    pub lifetime: Duration,
    pub poll: Duration,
    pub frame_wait: Duration,
    pub outcome_keep: Duration,
}

impl Default for StepTiming {
    fn default() -> Self {
        Self { lifetime: STEP_LIFETIME, poll: STEP_POLL, frame_wait: FRAME_WAIT, outcome_keep: OUTCOME_KEEP }
    }
}

/// How an operator step ended: the state to hand over and its origins, or
/// a refusal code and message.
type StepOutcome = Result<(StorageState, Vec<String>), (String, String)>;

struct Step {
    reference: String,
    started: Instant,
    deadline: Instant,
    live: Arc<dyn LiveView>,
    outcome: watch::Receiver<Option<StepOutcome>>,
    /// Ends the step early (a lock).
    cancel: Arc<tokio::sync::Notify>,
    /// Set the moment the step ends (a lock, the deadline, the page moving
    /// on or leaving the origins), before the browser is stopped: from then
    /// on no frame and no input reaches the page (review M4).
    ended: Arc<AtomicBool>,
}

/// The unlock back-off of one unlock path. The terminal and the dashboard
/// have their own, so failed unlocks from the dashboard cannot block the
/// operator's terminal (review H2).
#[derive(Default)]
struct Backoff {
    /// Failed unlocks since the last block (or success).
    failed_in_row: u32,
    /// Blocks since the last successful unlock; sets the back-off.
    blocks: u32,
    blocked_until: Option<Instant>,
}

impl Backoff {
    fn blocked_secs(&self) -> Option<u64> {
        self.blocked_until.filter(|t| Instant::now() < *t).map(|t| t.saturating_duration_since(Instant::now()).as_secs() + 1)
    }
    fn failed(&mut self) {
        self.failed_in_row += 1;
        if self.failed_in_row >= MAX_FAILED_UNLOCKS {
            let backoff = unlock_backoff(self.blocks);
            self.blocks = self.blocks.saturating_add(1);
            self.blocked_until = Some(Instant::now() + backoff);
            self.failed_in_row = 0;
        }
    }
}

/// Which path an unlock came through.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum UnlockPath {
    Terminal,
    Dashboard,
}

#[derive(Default)]
struct Inner {
    /// The unlocked account. `None`: locked. Held only in memory.
    unlocked: Option<Arc<dyn UnlockedStore>>,
    refused_while_locked: u64,
    /// The current locked period (new at start and at each lock) and the
    /// secret requests refused in it.
    episode: String,
    waiting: u64,
    /// The back-off of the operator's terminal and of the dashboard.
    terminal: Backoff,
    dashboard: Backoff,
    /// Failed unlocks since start.
    failed_unlocks: u64,
    /// Failed unlocks in the current locked period.
    failed_in_episode: u64,
}

enum Refusal {
    NotAllowed(String),
    Locked,
    Unreachable,
    UnknownReference,
    Store(StoreError),
}

impl Refusal {
    fn response(self) -> Response {
        match self {
            Refusal::NotAllowed(why) => Response::refuse("not_allowed", why),
            Refusal::Locked => Response::refuse("locked", "the broker is locked; the operator unlocks it on this machine"),
            Refusal::Unreachable => Response::refuse("store_unreachable", "the secret store is unreachable"),
            Refusal::UnknownReference => Response::refuse("unknown_reference", "no such reference for this verb"),
            Refusal::Store(StoreError::Unreachable) => Refusal::Unreachable.response(),
            Refusal::Store(StoreError::BadUnlock) => Response::refuse("bad_unlock", "the store refused the unlock"),
            Refusal::Store(StoreError::NotFound) => {
                Response::refuse("not_found", "the item is not shared to this machine's collection")
            }
            // Free text from the store can quote a URL or a token: it goes
            // to the broker's log, redacted, never to the caller (review L4).
            Refusal::Store(StoreError::Other(e)) => {
                tracing::warn!(target: "nucleus::broker", error = %redact_for_log(&e), "secret store error");
                Response::refuse("store_error", "the secret store returned an error (see the broker log)")
            }
        }
    }
}

/// Free text for the broker's own log: credential shapes redacted and the
/// query and fragment of every URL dropped (an OAuth `code=`, a magic link).
pub fn redact_for_log(text: &str) -> String {
    use std::sync::OnceLock;
    static URL_TAIL: OnceLock<regex::Regex> = OnceLock::new();
    let re = URL_TAIL.get_or_init(|| regex::Regex::new(r"(?i)(\b[a-z][a-z0-9+.-]*://[^\s?#\x22'<>]*)[?#][^\s\x22'<>]*").unwrap());
    let shapes = crate::secret_filter::CredentialRules::default().redact(text).text;
    re.replace_all(&shapes, "$1?…").into_owned()
}

impl Broker {
    /// A broker that starts locked.
    pub fn new(store: Arc<dyn SecretStore>, browser: Arc<dyn LoginBrowser>, allowlist: Allowlist, exe_owners: Vec<u32>) -> Self {
        let inner = Inner { episode: uuid::Uuid::new_v4().to_string(), ..Inner::default() };
        Self {
            store,
            browser,
            allowlist,
            exe_owners,
            inner: Arc::new(Mutex::new(inner)),
            steps: Arc::new(std::sync::Mutex::new(HashMap::new())),
            step_timing: StepTiming::default(),
        }
    }

    /// The same broker with other step timings (tests).
    pub fn with_step_timing(mut self, t: StepTiming) -> Self {
        self.step_timing = t;
        self
    }

    /// Handle one request. Every outcome is written to the audit log
    /// (verb, caller, reference, result; never a value).
    pub async fn handle(&self, caller: &Caller, req: Request) -> Response {
        let verb = req.verb();
        let reference = match &req {
            Request::Login { reference, .. } | Request::Value { reference } => Some(reference.clone()),
            Request::LoginContinue { step } | Request::StepFrame { step, .. } | Request::StepInput { step, .. } => {
                Some(format!("step:{step}"))
            }
            _ => None,
        };
        let resp = self.dispatch(caller, req).await;
        tracing::info!(
            target: "nucleus::broker::audit",
            verb,
            uid = caller.uid,
            pid = caller.chain.caller.pid,
            exe = %caller.chain.caller.exe.as_ref().map(|p| p.display().to_string()).unwrap_or_default(),
            reference = reference.as_deref().unwrap_or(""),
            ok = resp.ok,
            error = resp.error.as_deref().unwrap_or(""),
            "broker request"
        );
        resp
    }

    fn is_client(&self, uid: u32) -> bool {
        self.allowlist.client_uids.contains(&uid)
    }

    fn is_consumer(&self, uid: u32) -> bool {
        self.allowlist.values.iter().any(|v| v.consumer_uid == uid)
    }

    async fn dispatch(&self, caller: &Caller, req: Request) -> Response {
        let uid = caller.uid;
        let dashboard_uid = self.allowlist.dashboard.as_ref().is_some_and(|d| d.uid == uid);
        let known = self.is_client(uid) || uid == self.allowlist.operator_uid || self.is_consumer(uid) || dashboard_uid;
        if !known {
            return Refusal::NotAllowed(format!("uid {uid} may not use the broker")).response();
        }
        let out = match req {
            Request::Status if self.is_client(uid) || uid == self.allowlist.operator_uid || dashboard_uid => {
                return self.status(caller).await;
            }
            Request::Status => Err(Refusal::NotAllowed("status is for the clients, the operator and the dashboard".into())),
            Request::Unlock { master } => self.unlock(caller, &master).await,
            Request::Lock => self.lock(caller).await,
            Request::Login { reference, limit_ms } if self.is_client(uid) => match limit_ms {
                // S3-07: the login ends at the act's maximum; the browser
                // work is dropped with it, and nothing of it is answered.
                Some(ms) => match tokio::time::timeout(std::time::Duration::from_millis(ms), self.login(&reference)).await {
                    Ok(r) => r,
                    Err(_) => Ok(Response::refuse("login-past-its-limit", format!("the login did not end within its limit of {} s; it was stopped", ms / 1000))),
                },
                None => self.login(&reference).await,
            },
            Request::Login { .. } => Err(Refusal::NotAllowed("login is for the client users".into())),
            Request::Value { reference } => self.value(caller, &reference).await,
            Request::LoginContinue { step } if self.is_client(uid) => self.login_continue(&step).await,
            Request::LoginContinue { .. } => Err(Refusal::NotAllowed("login_continue is for the client users".into())),
            Request::Steps => self.dashboard_only(caller).map(|()| self.list_steps()),
            Request::StepFrame { step, after } => match self.dashboard_only(caller) {
                Ok(()) => self.step_frame(&step, after).await,
                Err(e) => Err(e),
            },
            Request::StepInput { step, events } => match self.dashboard_only(caller) {
                Ok(()) => self.step_input(&step, &events).await,
                Err(e) => Err(e),
            },
        };
        out.unwrap_or_else(Refusal::response)
    }

    async fn status(&self, caller: &Caller) -> Response {
        let reachable = self.store.ping().await.is_ok();
        let dashboard = self.dashboard_only(caller).is_ok();
        let dashboard_unlock = dashboard && self.allowlist.dashboard.as_ref().is_some_and(|d| d.unlock);
        let inner = self.inner.lock().await;
        // The back-off of the caller's own unlock path.
        let backoff = if dashboard { &inner.dashboard } else { &inner.terminal };
        let blocked = backoff.blocked_secs().unwrap_or(0);
        Response {
            state: Some(BrokerState {
                unlocked: inner.unlocked.is_some(),
                store_reachable: reachable,
                refused_while_locked: inner.refused_while_locked,
                failed_unlocks: inner.failed_unlocks,
                unlock_blocked_secs: blocked,
                locked_episode: inner.unlocked.is_none().then(|| inner.episode.clone()),
                waiting: if inner.unlocked.is_none() { inner.waiting } else { 0 },
                failed_in_episode: if inner.unlocked.is_none() { inner.failed_in_episode } else { 0 },
                operator_steps: self.open_steps().len() as u64,
                dashboard,
                dashboard_unlock,
            }),
            ..Response::ok()
        }
    }

    /// Unlock and lock come only from the operator's OS user, which is not
    /// a client (the allowlist refuses that), from a process with no agent
    /// session in its ancestry.
    fn operator_only(&self, caller: &Caller) -> Result<(), Refusal> {
        if caller.uid != self.allowlist.operator_uid || self.is_client(caller.uid) {
            return Err(Refusal::NotAllowed("only the operator's OS user may unlock or lock the broker".into()));
        }
        if let Some(why) = caller.chain.session_ancestor(&self.allowlist.session_executables) {
            return Err(Refusal::NotAllowed(format!("unlock and lock are refused from a session: {why}")));
        }
        Ok(())
    }

    /// The dashboard of `[dashboard]`: its own OS user (never a client, the
    /// operator or a consumer: the allowlist refuses those, so no process of
    /// the workspace user passes, review H2), running its registered
    /// executable (protected: root or the broker's user own it and every
    /// directory above it), with no agent session in its ancestry.
    fn dashboard_only(&self, caller: &Caller) -> Result<(), Refusal> {
        let Some(d) = &self.allowlist.dashboard else {
            return Err(Refusal::NotAllowed("this broker does not accept the dashboard (no [dashboard] in its allowlist)".into()));
        };
        if caller.uid != d.uid {
            return Err(Refusal::NotAllowed("only the dashboard may use this verb".into()));
        }
        if let Some(why) = caller.chain.session_ancestor(&self.allowlist.session_executables) {
            return Err(Refusal::NotAllowed(format!("refused from a session: {why}")));
        }
        if caller.chain.caller.exe.as_ref() != Some(&d.executable) {
            return Err(Refusal::NotAllowed("only the dashboard's registered executable may use this verb".into()));
        }
        check_protected_path(&d.executable, &self.exe_owners)
            .map_err(|e| Refusal::NotAllowed(format!("the dashboard's executable is not protected: {e}")))?;
        Ok(())
    }

    /// The lock: the operator's own OS user, or the dashboard of
    /// `[dashboard]` (its own OS user).
    fn operator_or_dashboard(&self, caller: &Caller) -> Result<UnlockPath, Refusal> {
        match self.operator_only(caller) {
            Ok(()) => Ok(UnlockPath::Terminal),
            Err(_) if self.allowlist.dashboard.as_ref().is_some_and(|d| d.uid == caller.uid) => {
                self.dashboard_only(caller).map(|()| UnlockPath::Dashboard)
            }
            Err(op) => Err(op),
        }
    }

    /// The unlock: the operator's own OS user, or the dashboard when its
    /// unlock is on (`[dashboard] unlock = true`; off by default).
    fn unlock_path(&self, caller: &Caller) -> Result<UnlockPath, Refusal> {
        let path = self.operator_or_dashboard(caller)?;
        if path == UnlockPath::Dashboard && !self.allowlist.dashboard.as_ref().is_some_and(|d| d.unlock) {
            return Err(Refusal::NotAllowed(
                "the dashboard unlock is off ([dashboard] unlock = false); unlock in a terminal of the operator's OS user".into(),
            ));
        }
        Ok(path)
    }

    async fn unlock(&self, caller: &Caller, master: &super::secret::Secret) -> Result<Response, Refusal> {
        let path = self.unlock_path(caller)?;
        {
            let inner = self.inner.lock().await;
            // Review M6: no guesses while unlocked, where a failure would
            // never reach the failed-unlock item.
            if inner.unlocked.is_some() {
                return Ok(Response::refuse("already_unlocked", "the broker is already unlocked"));
            }
            let backoff = if path == UnlockPath::Dashboard { &inner.dashboard } else { &inner.terminal };
            if let Some(secs) = backoff.blocked_secs() {
                return Err(Refusal::NotAllowed(format!("too many failed unlocks; wait {secs} seconds")));
            }
        }
        self.store.ping().await.map_err(|_| Refusal::Unreachable)?;
        let result = self.store.unlock(master).await;
        let mut inner = self.inner.lock().await;
        match result {
            Ok(u) => {
                inner.unlocked = Some(Arc::from(u));
                inner.terminal = Backoff::default();
                inner.dashboard = Backoff::default();
                Ok(Response::ok())
            }
            Err(e) => {
                if e == StoreError::BadUnlock {
                    inner.failed_unlocks += 1;
                    inner.failed_in_episode += 1;
                    match path {
                        UnlockPath::Terminal => inner.terminal.failed(),
                        UnlockPath::Dashboard => inner.dashboard.failed(),
                    }
                    tracing::warn!(target: "nucleus::broker::audit", failed_unlocks = inner.failed_unlocks, path = ?path, "failed unlock");
                }
                Err(Refusal::Store(e))
            }
        }
    }

    async fn lock(&self, caller: &Caller) -> Result<Response, Refusal> {
        self.operator_or_dashboard(caller)?;
        {
            let mut inner = self.inner.lock().await;
            if inner.unlocked.take().is_some() {
                inner.episode = uuid::Uuid::new_v4().to_string();
                inner.waiting = 0;
                inner.failed_in_episode = 0;
            }
        }
        // A lock forgets everything: every open operator step ends, at once
        // for frames and input (review M4), then in its watch task.
        for s in self.steps.lock().unwrap().values() {
            s.ended.store(true, Ordering::SeqCst);
            s.cancel.notify_one();
        }
        Ok(Response::ok())
    }

    /// The unlocked store, after checking the server answers.
    async fn unlocked(&self) -> Result<Arc<dyn UnlockedStore>, Refusal> {
        let u = {
            let mut inner = self.inner.lock().await;
            match &inner.unlocked {
                Some(u) => u.clone(),
                None => {
                    inner.refused_while_locked += 1;
                    inner.waiting += 1;
                    return Err(Refusal::Locked);
                }
            }
        };
        self.store.ping().await.map_err(|_| Refusal::Unreachable)?;
        Ok(u)
    }

    async fn login(&self, reference: &str) -> Result<Response, Refusal> {
        use super::login::{LoginFailure, Outcome};
        let r = self.allowlist.login(reference).ok_or(Refusal::UnknownReference)?;
        let store = self.unlocked().await?;
        let item = store.login(&r.item).await.map_err(Refusal::Store)?;
        // A first look; hold_step checks again under the steps lock.
        let hold = self.open_steps().len() < MAX_STEPS;
        let result = super::login::login_or_hold(self.browser.as_ref(), r, &item, hold).await;
        // The item stays until a held page's live view has emptied every
        // field that holds its password (review M3); it is zeroed on drop.
        match result {
            Ok(Outcome::Done(state)) => Ok(Response {
                storage_state: Some(state),
                origins: Some(r.origins.iter().map(|o| o.serialize()).collect()),
                ..Response::ok()
            }),
            Ok(Outcome::Held(ctx)) => {
                let f = LoginFailure::NeedsOperator;
                let step = self.hold_step(r, ctx, &item.password).await;
                drop(item);
                Ok(Response { step, ..Response::refuse(f.code(), f.to_string()) })
            }
            Err(f) => {
                if let LoginFailure::Browser(detail) = &f {
                    tracing::warn!(target: "nucleus::broker", reference, error = %redact_for_log(detail), "browser error");
                }
                Ok(Response::refuse(f.code(), f.to_string()))
            }
        }
    }

    /// The steps still waiting for the operator (not ended).
    fn open_steps(&self) -> Vec<StepInfo> {
        let now = Instant::now();
        let steps = self.steps.lock().unwrap();
        let mut out: Vec<StepInfo> = steps
            .iter()
            .filter(|(_, s)| s.outcome.borrow().is_none() && !s.ended.load(Ordering::SeqCst))
            .map(|(id, s)| StepInfo {
                id: id.clone(),
                reference: s.reference.clone(),
                age_secs: now.saturating_duration_since(s.started).as_secs(),
                expires_in_secs: s.deadline.saturating_duration_since(now).as_secs(),
            })
            .collect();
        out.sort_by(|a, b| b.age_secs.cmp(&a.age_secs).then(a.id.cmp(&b.id)));
        out
    }

    /// Keep a login's page open at the operator's step: start its live
    /// view and a task that watches for the end of the step. Returns the
    /// step id, or `None` when the page cannot be shown (it is closed).
    async fn hold_step(&self, r: &LoginRef, mut ctx: Box<dyn BrowserContext>, password: &super::secret::Secret) -> Option<String> {
        // The page the step is held on: the step ends only when the page
        // moves away from it (review L2).
        let held = match ctx.current_url().await {
            Ok(u) => u,
            Err(e) => {
                tracing::warn!(target: "nucleus::broker", reference = %r.reference, error = %redact_for_log(&e.0), "held page unreadable");
                ctx.close().await;
                return None;
            }
        };
        let live = match ctx.live_view(password).await {
            Ok(l) => l,
            Err(e) => {
                tracing::warn!(target: "nucleus::broker", reference = %r.reference, error = %redact_for_log(&e.0), "live view unavailable");
                ctx.close().await;
                return None;
            }
        };
        let id = uuid::Uuid::new_v4().to_string();
        let (tx, rx) = watch::channel(None);
        let cancel = Arc::new(tokio::sync::Notify::new());
        let ended = Arc::new(AtomicBool::new(false));
        let t = self.step_timing;
        let now = Instant::now();
        let inserted = {
            // Review L1: the count and the insert under one lock, so
            // concurrent logins never hold more than MAX_STEPS pages.
            let mut steps = self.steps.lock().unwrap();
            let open = steps.values().filter(|s| s.outcome.borrow().is_none() && !s.ended.load(Ordering::SeqCst)).count();
            if open < MAX_STEPS {
                steps.insert(
                    id.clone(),
                    Step {
                        reference: r.reference.clone(),
                        started: now,
                        deadline: now + t.lifetime,
                        live: live.clone(),
                        outcome: rx,
                        cancel: cancel.clone(),
                        ended: ended.clone(),
                    },
                );
                true
            } else {
                false
            }
        };
        if !inserted {
            live.stop().await;
            ctx.close().await;
            return None;
        }
        tracing::info!(target: "nucleus::broker::audit", reference = %r.reference, step = %id, "login waits at the operator's step");
        let (store, inner, steps, r, step_id) = (self.store.clone(), self.inner.clone(), self.steps.clone(), r.clone(), id.clone());
        tokio::spawn(async move {
            let outcome = watch_step(ctx.as_mut(), live.as_ref(), &r, &held, &store, &inner, &cancel, &ended, now + t.lifetime, t.poll).await;
            ended.store(true, Ordering::SeqCst);
            live.stop().await;
            ctx.close().await;
            tracing::info!(
                target: "nucleus::broker::audit",
                reference = %r.reference,
                step = %step_id,
                ok = outcome.is_ok(),
                error = outcome.as_ref().err().map(|e| e.0.as_str()).unwrap_or(""),
                "operator step ended"
            );
            let _ = tx.send(Some(outcome));
            // The end waits a while for the login client to collect it.
            tokio::time::sleep(t.outcome_keep).await;
            steps.lock().unwrap().remove(&step_id);
        });
        Some(id)
    }

    /// Wait for the end of step `id` and hand over its state, once.
    async fn login_continue(&self, id: &str) -> Result<Response, Refusal> {
        let rx = self.steps.lock().unwrap().get(id).map(|s| s.outcome.clone());
        let Some(mut rx) = rx else {
            return Ok(Response::refuse("unknown_step", "no such operator step (it ended or was collected)"));
        };
        let limit = self.step_timing.lifetime + self.step_timing.poll * 2 + Duration::from_secs(30);
        let ended = tokio::time::timeout(limit, rx.wait_for(|o| o.is_some())).await;
        let outcome = match ended {
            Ok(Ok(o)) => o.clone(),
            _ => return Ok(Response::refuse("operator_step_expired", "the operator step did not end in time")),
        };
        self.steps.lock().unwrap().remove(id);
        Ok(match outcome {
            Some(Ok((state, origins))) => Response { storage_state: Some(state), origins: Some(origins), ..Response::ok() },
            Some(Err((code, message))) => Response::refuse(&code, message),
            None => Response::refuse("operator_step_expired", "the operator step did not end in time"),
        })
    }

    fn list_steps(&self) -> Response {
        Response { steps: Some(self.open_steps()), ..Response::ok() }
    }

    /// The live view of an open step: not ended (a lock, the page moving
    /// on, an outcome) and before its deadline (review M4).
    fn live_of(&self, id: &str) -> Result<Arc<dyn LiveView>, Refusal> {
        let steps = self.steps.lock().unwrap();
        match steps.get(id) {
            Some(s) if s.outcome.borrow().is_none() && !s.ended.load(Ordering::SeqCst) && Instant::now() < s.deadline => {
                Ok(s.live.clone())
            }
            _ => Err(Refusal::NotAllowed("no such open operator step".into())),
        }
    }

    async fn step_frame(&self, id: &str, after: u64) -> Result<Response, Refusal> {
        let live = match self.live_of(id) {
            Ok(l) => l,
            Err(_) => return Ok(Response::refuse("step_ended", "the operator step ended")),
        };
        let frame = live.frame(after, self.step_timing.frame_wait).await;
        Ok(Response { frame, ..Response::ok() })
    }

    async fn step_input(&self, id: &str, events: &[InputEvent]) -> Result<Response, Refusal> {
        if events.is_empty() || events.len() > MAX_INPUT_EVENTS {
            return Ok(Response::refuse("bad_request", format!("send 1 to {MAX_INPUT_EVENTS} input events")));
        }
        if let Some(e) = events.iter().find_map(|e| e.check().err()) {
            return Ok(Response::refuse("bad_request", e));
        }
        let live = match self.live_of(id) {
            Ok(l) => l,
            Err(_) => return Ok(Response::refuse("step_ended", "the operator step ended")),
        };
        // Review M4: input reaches only the page the step was held on; once
        // the top frame navigated elsewhere, the step is no longer a login
        // step the operator acts in.
        if !live.on_held_page() {
            return Ok(Response::refuse("step_ended", "the page moved on from the login step; input is closed"));
        }
        match live.input(events).await {
            Ok(()) => Ok(Response::ok()),
            Err(e) => {
                tracing::warn!(target: "nucleus::broker", step = id, error = %redact_for_log(&e.0), "live view input failed");
                Ok(Response::refuse("browser_error", "the input did not reach the page (see the broker log)"))
            }
        }
    }

    /// Only the reference's consumer OS user (never a client or the
    /// operator), from a registered executable that the workspace user
    /// cannot replace, with no agent session in its ancestry.
    async fn value(&self, caller: &Caller, reference: &str) -> Result<Response, Refusal> {
        if self.is_client(caller.uid) || caller.uid == self.allowlist.operator_uid {
            return Err(Refusal::NotAllowed(
                "the value verb never serves the workspace user or the operator; only a consumer that runs as its own OS user".into(),
            ));
        }
        let r = self.allowlist.value(reference).ok_or(Refusal::UnknownReference)?;
        if caller.uid != r.consumer_uid {
            return Err(Refusal::NotAllowed(format!("uid {} is not the consumer user of this reference", caller.uid)));
        }
        if let Some(why) = caller.chain.session_ancestor(&self.allowlist.session_executables) {
            return Err(Refusal::NotAllowed(format!("the value verb is refused to sessions: {why}")));
        }
        let Some(exe) = &caller.chain.caller.exe else {
            return Err(Refusal::NotAllowed("the caller's executable could not be read".into()));
        };
        if !r.consumers.iter().any(|c| c == exe) {
            return Err(Refusal::NotAllowed(format!("{} is not a registered consumer of this reference", exe.display())));
        }
        check_protected_path(exe, &self.exe_owners)
            .map_err(|e| Refusal::NotAllowed(format!("the registered executable is not protected: {e}")))?;
        let store = self.unlocked().await?;
        let v = store.field(&r.item, &r.field).await.map_err(Refusal::Store)?;
        Ok(Response { value: Some(v.expose().to_string()), ..Response::ok() })
    }
}

/// Watch a held page until the step ends: the page moved past the login
/// (its state is handed over, checked as a login's: the password, fetched
/// again for the check, must not be in it), the page left the reference's
/// origins, the deadline passed, or the broker was locked.
#[allow(clippy::too_many_arguments)]
async fn watch_step(
    ctx: &mut dyn BrowserContext,
    live: &dyn LiveView,
    r: &LoginRef,
    held: &url::Url,
    store: &Arc<dyn SecretStore>,
    inner: &Mutex<Inner>,
    cancel: &tokio::sync::Notify,
    ended: &AtomicBool,
    deadline: Instant,
    poll: Duration,
) -> StepOutcome {
    use super::login::{LoginFailure, StepCheck, hand_over, step_check};
    let fail = |f: LoginFailure| {
        if let LoginFailure::Browser(detail) = &f {
            tracing::warn!(target: "nucleus::broker", reference = %r.reference, error = %redact_for_log(detail), "browser error");
        }
        Err((f.code().to_string(), f.to_string()))
    };
    loop {
        tokio::select! {
            _ = tokio::time::sleep(poll) => {}
            _ = cancel.notified() => {
                return Err(("locked".into(), "the broker was locked; the operator step ended".into()));
            }
        }
        if Instant::now() >= deadline {
            return Err(("operator_step_expired".into(), "the operator step did not end in time".into()));
        }
        // Review H2: the page showed the password after the live view
        // started; the live view stopped, and the step ends with it.
        if let Some(reason) = live.failure() {
            ended.store(true, Ordering::SeqCst);
            return Err(("password_shown".into(), reason));
        }
        let checked = step_check(ctx, r, held).await;
        if !matches!(checked, Ok(StepCheck::Waiting)) {
            // The step is over: no more frames or input while the state is
            // checked and the browser closes (review M4).
            ended.store(true, Ordering::SeqCst);
        }
        let state = match checked {
            Ok(StepCheck::Waiting) => continue,
            Ok(StepCheck::Done(state)) => state,
            Err(f) => return fail(f),
        };
        // The password for the check, fetched again (nothing is kept while
        // the step waits).
        let unlocked = inner.lock().await.unlocked.clone();
        let Some(unlocked) = unlocked else {
            return Err(("locked".into(), "the broker was locked; the operator step ended".into()));
        };
        if store.ping().await.is_err() {
            return Err(("store_unreachable".into(), "the secret store is unreachable".into()));
        }
        let item = match unlocked.login(&r.item).await {
            Ok(i) => i,
            Err(e) => {
                let resp = Refusal::Store(e).response();
                return Err((resp.error.unwrap_or_default(), resp.message.unwrap_or_default()));
            }
        };
        let out = hand_over(state, r, &item.password);
        drop(item);
        return match out {
            Ok(state) => Ok((state, r.origins.iter().map(|o| o.serialize()).collect())),
            Err(f) => fail(f),
        };
    }
}

/// The back-off after the `blocks`-th block (from 0): 60 s doubled each
/// time, at most a day.
pub fn unlock_backoff(blocks: u32) -> Duration {
    UNLOCK_BACKOFF.saturating_mul(1u32.checked_shl(blocks.min(20)).unwrap_or(u32::MAX)).min(MAX_UNLOCK_BACKOFF)
}
