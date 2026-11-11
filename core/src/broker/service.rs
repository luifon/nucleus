//! The broker's verbs, independent of the socket (ADR-045 §3, §4).

use super::allowlist::{Allowlist, check_protected_path};
use super::browser::LoginBrowser;
use super::peer::Chain;
use super::protocol::{BrokerState, Request, Response};
use super::store::{SecretStore, StoreError, UnlockedStore};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::Mutex;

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
    inner: Mutex<Inner>,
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
    /// Failed unlocks since the last block (or success).
    failed_in_row: u32,
    /// Failed unlocks since start.
    failed_unlocks: u64,
    /// Blocks since the last successful unlock; sets the back-off.
    blocks: u32,
    unlock_blocked_until: Option<Instant>,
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
        Self { store, browser, allowlist, exe_owners, inner: Mutex::new(inner) }
    }

    /// Handle one request. Every outcome is written to the audit log
    /// (verb, caller, reference, result; never a value).
    pub async fn handle(&self, caller: &Caller, req: Request) -> Response {
        let verb = req.verb();
        let reference = match &req {
            Request::Login { reference } | Request::Value { reference } => Some(reference.clone()),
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
        let known = self.is_client(uid) || uid == self.allowlist.operator_uid || self.is_consumer(uid);
        if !known {
            return Refusal::NotAllowed(format!("uid {uid} may not use the broker")).response();
        }
        let out = match req {
            Request::Status if self.is_client(uid) || uid == self.allowlist.operator_uid => return self.status().await,
            Request::Status => Err(Refusal::NotAllowed("status is for the clients and the operator".into())),
            Request::Unlock { master } => self.unlock(caller, &master).await,
            Request::Lock => self.lock(caller).await,
            Request::Login { reference } if self.is_client(uid) => self.login(&reference).await,
            Request::Login { .. } => Err(Refusal::NotAllowed("login is for the client users".into())),
            Request::Value { reference } => self.value(caller, &reference).await,
        };
        out.unwrap_or_else(Refusal::response)
    }

    async fn status(&self) -> Response {
        let reachable = self.store.ping().await.is_ok();
        let inner = self.inner.lock().await;
        let blocked = inner.unlock_blocked_until.map(|t| t.saturating_duration_since(Instant::now()).as_secs()).unwrap_or(0);
        Response {
            state: Some(BrokerState {
                unlocked: inner.unlocked.is_some(),
                store_reachable: reachable,
                refused_while_locked: inner.refused_while_locked,
                failed_unlocks: inner.failed_unlocks,
                unlock_blocked_secs: blocked,
                locked_episode: inner.unlocked.is_none().then(|| inner.episode.clone()),
                waiting: if inner.unlocked.is_none() { inner.waiting } else { 0 },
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

    async fn unlock(&self, caller: &Caller, master: &super::secret::Secret) -> Result<Response, Refusal> {
        self.operator_only(caller)?;
        {
            let inner = self.inner.lock().await;
            if let Some(t) = inner.unlock_blocked_until.filter(|t| Instant::now() < *t) {
                let secs = t.saturating_duration_since(Instant::now()).as_secs() + 1;
                return Err(Refusal::NotAllowed(format!("too many failed unlocks; wait {secs} seconds")));
            }
        }
        self.store.ping().await.map_err(|_| Refusal::Unreachable)?;
        let result = self.store.unlock(master).await;
        let mut inner = self.inner.lock().await;
        match result {
            Ok(u) => {
                inner.unlocked = Some(Arc::from(u));
                inner.failed_in_row = 0;
                inner.blocks = 0;
                inner.unlock_blocked_until = None;
                Ok(Response::ok())
            }
            Err(e) => {
                if e == StoreError::BadUnlock {
                    inner.failed_in_row += 1;
                    inner.failed_unlocks += 1;
                    tracing::warn!(target: "nucleus::broker::audit", failed_unlocks = inner.failed_unlocks, "failed unlock");
                    if inner.failed_in_row >= MAX_FAILED_UNLOCKS {
                        let backoff = unlock_backoff(inner.blocks);
                        inner.blocks = inner.blocks.saturating_add(1);
                        inner.unlock_blocked_until = Some(Instant::now() + backoff);
                        inner.failed_in_row = 0;
                    }
                }
                Err(Refusal::Store(e))
            }
        }
    }

    async fn lock(&self, caller: &Caller) -> Result<Response, Refusal> {
        self.operator_only(caller)?;
        let mut inner = self.inner.lock().await;
        if inner.unlocked.take().is_some() {
            inner.episode = uuid::Uuid::new_v4().to_string();
            inner.waiting = 0;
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
        let r = self.allowlist.login(reference).ok_or(Refusal::UnknownReference)?;
        let store = self.unlocked().await?;
        let item = store.login(&r.item).await.map_err(Refusal::Store)?;
        let result = super::login::login(self.browser.as_ref(), r, &item).await;
        drop(item);
        match result {
            Ok(state) => Ok(Response {
                storage_state: Some(state),
                origins: Some(r.origins.iter().map(|o| o.serialize()).collect()),
                ..Response::ok()
            }),
            Err(f) => {
                if let super::login::LoginFailure::Browser(detail) = &f {
                    tracing::warn!(target: "nucleus::broker", reference, error = %redact_for_log(detail), "browser error");
                }
                Ok(Response::refuse(f.code(), f.to_string()))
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

/// The back-off after the `blocks`-th block (from 0): 60 s doubled each
/// time, at most a day.
pub fn unlock_backoff(blocks: u32) -> Duration {
    UNLOCK_BACKOFF.saturating_mul(1u32.checked_shl(blocks.min(20)).unwrap_or(u32::MAX)).min(MAX_UNLOCK_BACKOFF)
}
