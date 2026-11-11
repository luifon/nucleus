//! The broker's verbs, independent of the socket (ADR-045 §3, §4).

use super::allowlist::{Allowlist, check_protected};
use super::browser::LoginBrowser;
use super::peer::Chain;
use super::protocol::{BrokerState, Request, Response};
use super::store::{SecretStore, StoreError, UnlockedStore};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::Mutex;

/// Failed unlocks in a row before unlocks are refused for [`UNLOCK_BACKOFF`].
pub const MAX_FAILED_UNLOCKS: u32 = 5;
pub const UNLOCK_BACKOFF: Duration = Duration::from_secs(60);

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
    /// Owners a registered consumer executable must have (root, and the
    /// broker's own user), so the workspace user cannot replace it.
    exe_owners: Vec<u32>,
    inner: Mutex<Inner>,
}

#[derive(Default)]
struct Inner {
    /// The unlocked account. `None`: locked. Held only in memory.
    unlocked: Option<Arc<dyn UnlockedStore>>,
    refused_while_locked: u64,
    failed_unlocks: u32,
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
            Refusal::Store(StoreError::Other(e)) => Response::refuse("store_error", e),
        }
    }
}

impl Broker {
    /// A broker that starts locked.
    pub fn new(store: Arc<dyn SecretStore>, browser: Arc<dyn LoginBrowser>, allowlist: Allowlist, exe_owners: Vec<u32>) -> Self {
        Self { store, browser, allowlist, exe_owners, inner: Mutex::new(Inner::default()) }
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

    async fn dispatch(&self, caller: &Caller, req: Request) -> Response {
        if caller.uid != self.allowlist.operator_uid && !self.allowlist.client_uids.contains(&caller.uid) {
            return Refusal::NotAllowed(format!("uid {} may not use the broker", caller.uid)).response();
        }
        let out = match req {
            Request::Status => return self.status().await,
            Request::Unlock { master } => self.unlock(caller, &master).await,
            Request::Lock => self.lock(caller).await,
            Request::Login { reference } => self.login(&reference).await,
            Request::Value { reference } => self.value(caller, &reference).await,
        };
        out.unwrap_or_else(Refusal::response)
    }

    async fn status(&self) -> Response {
        let reachable = self.store.ping().await.is_ok();
        let inner = self.inner.lock().await;
        Response {
            state: Some(BrokerState {
                unlocked: inner.unlocked.is_some(),
                store_reachable: reachable,
                refused_while_locked: inner.refused_while_locked,
            }),
            ..Response::ok()
        }
    }

    /// Unlock and lock come only from the operator's user, from a process
    /// with no Claude session in its ancestry (his terminal).
    fn operator_only(&self, caller: &Caller) -> Result<(), Refusal> {
        if caller.uid != self.allowlist.operator_uid {
            return Err(Refusal::NotAllowed("only the operator may unlock or lock the broker".into()));
        }
        if let Some(why) = caller.chain.session_ancestor() {
            return Err(Refusal::NotAllowed(format!("unlock and lock are refused from a session: {why}")));
        }
        Ok(())
    }

    async fn unlock(&self, caller: &Caller, master: &super::secret::Secret) -> Result<Response, Refusal> {
        self.operator_only(caller)?;
        {
            let inner = self.inner.lock().await;
            if inner.unlock_blocked_until.is_some_and(|t| Instant::now() < t) {
                return Err(Refusal::NotAllowed("too many failed unlocks; wait a minute".into()));
            }
        }
        self.store.ping().await.map_err(|_| Refusal::Unreachable)?;
        let result = self.store.unlock(master).await;
        let mut inner = self.inner.lock().await;
        match result {
            Ok(u) => {
                inner.unlocked = Some(Arc::from(u));
                inner.failed_unlocks = 0;
                inner.unlock_blocked_until = None;
                Ok(Response::ok())
            }
            Err(e) => {
                if e == StoreError::BadUnlock {
                    inner.failed_unlocks += 1;
                    if inner.failed_unlocks >= MAX_FAILED_UNLOCKS {
                        inner.unlock_blocked_until = Some(Instant::now() + UNLOCK_BACKOFF);
                        inner.failed_unlocks = 0;
                    }
                }
                Err(Refusal::Store(e))
            }
        }
    }

    async fn lock(&self, caller: &Caller) -> Result<Response, Refusal> {
        self.operator_only(caller)?;
        self.inner.lock().await.unlocked = None;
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
            Err(f) => Ok(Response::refuse(f.code(), f.to_string())),
        }
    }

    /// Only a registered executable, protected from the workspace user,
    /// with no Claude session in its ancestry.
    async fn value(&self, caller: &Caller, reference: &str) -> Result<Response, Refusal> {
        let r = self.allowlist.value(reference).ok_or(Refusal::UnknownReference)?;
        if let Some(why) = caller.chain.session_ancestor() {
            return Err(Refusal::NotAllowed(format!("the value verb is refused to sessions: {why}")));
        }
        let Some(exe) = &caller.chain.caller.exe else {
            return Err(Refusal::NotAllowed("the caller's executable could not be read".into()));
        };
        if !r.consumers.iter().any(|c| c == exe) {
            return Err(Refusal::NotAllowed(format!("{} is not a registered consumer of this reference", exe.display())));
        }
        check_protected(exe, &self.exe_owners, false)
            .map_err(|e| Refusal::NotAllowed(format!("the registered executable is not protected: {e}")))?;
        let store = self.unlocked().await?;
        let v = store.field(&r.item, &r.field).await.map_err(Refusal::Store)?;
        Ok(Response { value: Some(v.expose().to_string()), ..Response::ok() })
    }
}
