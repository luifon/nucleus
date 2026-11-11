//! Fakes for the broker tests: a process table, a secret store with
//! per-machine collections, and a scripted browser. Compiled only for
//! tests.

use super::browser::{BrowserContext, BrowserError, Field, FieldHandle, LoginBrowser};
use super::peer::ProcessInfo;
use super::secret::Secret;
use super::storage_state::{Cookie, OriginState, StorageState};
use super::store::{LoginItem, SecretStore, StoreError, UnlockedStore};
use async_trait::async_trait;
use std::collections::{BTreeMap, HashMap};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use url::Url;

// ------------------------------------------------------------- processes

pub struct FakeProcs {
    procs: Mutex<HashMap<i32, (i32, Option<PathBuf>)>>,
    reads: AtomicUsize,
    change: Mutex<Option<(i32, usize, PathBuf)>>,
}

impl FakeProcs {
    /// `(pid, parent pid, executable)` rows.
    pub fn new(rows: &[(i32, i32, &str)]) -> Self {
        Self {
            procs: Mutex::new(rows.iter().map(|(p, pp, e)| (*p, (*pp, Some(PathBuf::from(e))))).collect()),
            reads: AtomicUsize::new(0),
            change: Mutex::new(None),
        }
    }

    pub fn hide_exe(&self, pid: i32) {
        self.procs.lock().unwrap().get_mut(&pid).unwrap().1 = None;
    }

    /// After `after` reads of `pid`'s executable, it reads as `exe`.
    pub fn change_exe_after_reads(&self, pid: i32, after: usize, exe: &str) {
        *self.change.lock().unwrap() = Some((pid, after, PathBuf::from(exe)));
    }
}

impl ProcessInfo for FakeProcs {
    fn parent(&self, pid: i32) -> Option<i32> {
        self.procs.lock().unwrap().get(&pid).map(|r| r.0)
    }
    fn exe(&self, pid: i32) -> Option<PathBuf> {
        if let Some((p, after, exe)) = self.change.lock().unwrap().clone() {
            if p == pid && self.reads.fetch_add(1, Ordering::SeqCst) >= after {
                return Some(exe);
            }
        }
        self.procs.lock().unwrap().get(&pid).and_then(|r| r.1.clone())
    }
}

// ----------------------------------------------------------------- store

/// One Vaultwarden organization: items, the collections each item is
/// shared to, and the machine account this store unlocks.
pub struct FakeStore {
    pub reachable: AtomicBool,
    pub master: String,
    /// This machine's collection.
    pub collection: String,
    /// item id → (collections, fields).
    pub items: BTreeMap<String, (Vec<String>, BTreeMap<String, String>)>,
    pub fetches: AtomicUsize,
}

impl FakeStore {
    pub fn new(master: &str, collection: &str) -> Self {
        Self {
            reachable: AtomicBool::new(true),
            master: master.into(),
            collection: collection.into(),
            items: BTreeMap::new(),
            fetches: AtomicUsize::new(0),
        }
    }

    pub fn item(mut self, id: &str, collections: &[&str], fields: &[(&str, &str)]) -> Self {
        self.items.insert(
            id.into(),
            (collections.iter().map(|c| c.to_string()).collect(), fields.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect()),
        );
        self
    }
}

struct FakeUnlocked(Arc<FakeStore>);

#[async_trait]
impl SecretStore for Arc<FakeStore> {
    async fn ping(&self) -> Result<(), StoreError> {
        if self.reachable.load(Ordering::SeqCst) { Ok(()) } else { Err(StoreError::Unreachable) }
    }
    async fn unlock(&self, master: &Secret) -> Result<Box<dyn UnlockedStore>, StoreError> {
        self.ping().await?;
        if master.expose() != self.master {
            return Err(StoreError::BadUnlock);
        }
        Ok(Box::new(FakeUnlocked(self.clone())))
    }
}

impl FakeUnlocked {
    fn get(&self, item: &str, field: &str) -> Result<Secret, StoreError> {
        let s = &self.0;
        if !s.reachable.load(Ordering::SeqCst) {
            return Err(StoreError::Unreachable);
        }
        s.fetches.fetch_add(1, Ordering::SeqCst);
        let (cols, fields) = s.items.get(item).ok_or(StoreError::NotFound)?;
        if !cols.contains(&s.collection) {
            return Err(StoreError::NotFound);
        }
        fields.get(field).map(|v| Secret::new(v.clone())).ok_or(StoreError::NotFound)
    }
}

#[async_trait]
impl UnlockedStore for FakeUnlocked {
    async fn login(&self, item: &str) -> Result<LoginItem, StoreError> {
        Ok(LoginItem { username: self.get(item, "username")?, password: self.get(item, "password")? })
    }
    async fn field(&self, item: &str, field: &str) -> Result<Secret, StoreError> {
        self.get(item, field)
    }
}

// --------------------------------------------------------------- browser

/// One page of the scripted web.
#[derive(Clone, Default)]
pub struct Page {
    /// Redirect on load.
    pub redirect: Option<String>,
    /// Fields on the page and the URL of the frame that holds each.
    pub fields: Vec<(Field, String)>,
    /// Where submitting a form goes.
    pub on_submit: Option<String>,
    /// A cookie set on load: (domain, name).
    pub cookie: Option<(String, String)>,
}

#[derive(Default)]
pub struct FakeBrowser {
    pub pages: HashMap<String, Page>,
    /// Every fill: (field, frame URL, value). Tests check where values went.
    pub fills: Arc<Mutex<Vec<(Field, String, String)>>>,
    pub contexts_closed: Arc<AtomicUsize>,
}

impl FakeBrowser {
    pub fn page(mut self, url: &str, p: Page) -> Self {
        self.pages.insert(url.into(), p);
        self
    }
}

struct FakeContext {
    pages: HashMap<String, Page>,
    current: Option<Url>,
    cookies: Vec<Cookie>,
    origins: Vec<OriginState>,
    fills: Arc<Mutex<Vec<(Field, String, String)>>>,
    closed: Arc<AtomicUsize>,
}

#[async_trait]
impl LoginBrowser for FakeBrowser {
    async fn new_context(&self) -> Result<Box<dyn BrowserContext>, BrowserError> {
        Ok(Box::new(FakeContext {
            pages: self.pages.clone(),
            current: None,
            cookies: Vec::new(),
            origins: Vec::new(),
            fills: self.fills.clone(),
            closed: self.contexts_closed.clone(),
        }))
    }
}

impl FakeContext {
    fn load(&mut self, url: &str) -> Vec<Url> {
        let mut chain = Vec::new();
        let mut next = Some(url.to_string());
        while let Some(u) = next.take() {
            let parsed = Url::parse(&u).unwrap();
            chain.push(parsed.clone());
            self.current = Some(parsed.clone());
            let page = self.pages.get(&u).cloned().unwrap_or_default();
            if let Some((domain, name)) = page.cookie {
                let rest = serde_json::json!({"expires": -1, "httpOnly": true, "secure": true, "sameSite": "Lax"});
                self.cookies.push(Cookie { name, value: "session".into(), domain, path: "/".into(), rest: rest.as_object().unwrap().clone() });
            }
            let origin = parsed.origin().ascii_serialization();
            if !self.origins.iter().any(|o| o.origin == origin) {
                let rest = serde_json::json!({"localStorage": [{"name": "seen", "value": "1"}]});
                self.origins.push(OriginState { origin, rest: rest.as_object().unwrap().clone() });
            }
            next = page.redirect;
        }
        chain
    }

    fn page(&self) -> Page {
        self.current.as_ref().and_then(|u| self.pages.get(u.as_str()).cloned()).unwrap_or_default()
    }
}

#[async_trait]
impl BrowserContext for FakeContext {
    async fn navigate(&mut self, url: &Url) -> Result<Vec<Url>, BrowserError> {
        Ok(self.load(url.as_str()))
    }
    async fn current_url(&mut self) -> Result<Url, BrowserError> {
        self.current.clone().ok_or_else(|| BrowserError("no page".into()))
    }
    async fn find(&mut self, field: Field) -> Result<Option<FieldHandle>, BrowserError> {
        Ok(self.page().fields.iter().find(|(f, _)| *f == field).map(|(f, frame)| FieldHandle {
            field: *f,
            frame_url: Url::parse(frame).unwrap(),
            id: format!("{f:?}"),
        }))
    }
    async fn fill(&mut self, h: &FieldHandle, value: &Secret) -> Result<(), BrowserError> {
        self.fills.lock().unwrap().push((h.field, h.frame_url.to_string(), value.expose().to_string()));
        Ok(())
    }
    async fn submit(&mut self, _: &FieldHandle) -> Result<Vec<Url>, BrowserError> {
        Ok(match self.page().on_submit {
            Some(u) => self.load(&u),
            None => Vec::new(),
        })
    }
    async fn storage_state(&mut self) -> Result<StorageState, BrowserError> {
        Ok(StorageState { cookies: self.cookies.clone(), origins: self.origins.clone() })
    }
    async fn close(self: Box<Self>) {
        self.closed.fetch_add(1, Ordering::SeqCst);
    }
}

// ----------------------------------------------------------------- tests

#[cfg(test)]
mod tests {
    use super::*;
    use crate::broker::allowlist::Allowlist;
    use crate::broker::peer::{Chain, Proc};
    use crate::broker::protocol::{OutRequest, Request, Response};
    use crate::broker::service::{Broker, Caller, MAX_FAILED_UNLOCKS};

    const OPERATOR: u32 = 501;
    const OTHER_USER: u32 = 502;
    const MASTER: &str = "op-master-Z7q";
    // Synthetic credentials for the scripted site.
    const USER: &str = "agent@example.com";
    const PASS: &str = "S1te-pass-Qx9";
    const BACKUP_VALUE: &str = "B2-key-Vv81Lp";

    const LOGIN: &str = "https://login.example.com/signin";
    const LOGIN_PW: &str = "https://login.example.com/password";
    const HOME: &str = "https://www.example.com/home";

    fn allowlist(consumer: &str) -> Allowlist {
        Allowlist::parse(&format!(
            r#"
client_uids = [{OPERATOR}]
operator_uid = {OPERATOR}
[[login]]
reference = "site"
item = "item-site"
origins = ["https://login.example.com", "https://www.example.com"]
login_url = "{LOGIN}"
[[login]]
reference = "redirecting"
item = "item-site"
origins = ["https://login.example.com"]
login_url = "https://login.example.com/redirect-out"
[[login]]
reference = "framed"
item = "item-site"
origins = ["https://login.example.com"]
login_url = "https://login.example.com/framed"
[[login]]
reference = "submit-out"
item = "item-site"
origins = ["https://login.example.com"]
login_url = "https://login.example.com/submit-out"
[[login]]
reference = "two-factor"
item = "item-site"
origins = ["https://login.example.com"]
login_url = "https://login.example.com/2fa"
[[login]]
reference = "other-machine"
item = "item-homelab-only"
origins = ["https://login.example.com"]
login_url = "{LOGIN}"
[[value]]
reference = "backup-key"
item = "item-backup"
field = "password"
consumers = ["{consumer}"]
"#
        ))
        .unwrap()
    }

    fn page(fields: &[(Field, &str)], on_submit: Option<&str>) -> Page {
        Page { fields: fields.iter().map(|(f, u)| (*f, u.to_string())).collect(), on_submit: on_submit.map(String::from), ..Page::default() }
    }

    fn browser() -> FakeBrowser {
        FakeBrowser::default()
            // Two-step login: username, then password, then home.
            .page(LOGIN, page(&[(Field::Username, LOGIN)], Some(LOGIN_PW)))
            .page(LOGIN_PW, page(&[(Field::Password, LOGIN_PW)], Some(HOME)))
            .page(
                HOME,
                Page { cookie: Some(("login.example.com".into(), "sid".into())), redirect: None, ..Page::default() },
            )
            .page(
                "https://tracker.test/pixel",
                Page { cookie: Some(("tracker.test".into(), "track".into())), ..Page::default() },
            )
            // Redirect at entry to another origin.
            .page("https://login.example.com/redirect-out", Page { redirect: Some("https://evil.test/login".into()), ..Page::default() })
            .page("https://evil.test/login", page(&[(Field::Username, "https://evil.test/login"), (Field::Password, "https://evil.test/login")], None))
            // Login form inside a frame of another origin.
            .page(
                "https://login.example.com/framed",
                page(&[(Field::Username, "https://evil.test/frame"), (Field::Password, "https://evil.test/frame")], Some(HOME)),
            )
            // Submit redirects to another origin.
            .page(
                "https://login.example.com/submit-out",
                page(&[(Field::Username, "https://login.example.com/submit-out"), (Field::Password, "https://login.example.com/submit-out")], Some("https://evil.test/after")),
            )
            // Second step after the password.
            .page(
                "https://login.example.com/2fa",
                page(&[(Field::Username, "https://login.example.com/2fa"), (Field::Password, "https://login.example.com/2fa")], Some("https://login.example.com/code")),
            )
            .page("https://login.example.com/code", page(&[(Field::OneTimeCode, "https://login.example.com/code")], None))
    }

    struct Setup {
        broker: Broker,
        store: Arc<FakeStore>,
        fills: Arc<Mutex<Vec<(Field, String, String)>>>,
        closed: Arc<AtomicUsize>,
        consumer: PathBuf,
        _dir: tempfile::TempDir,
    }

    fn setup() -> Setup {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let consumer = dir.path().join("backup");
        std::fs::write(&consumer, "#!/bin/sh\n").unwrap();
        std::fs::set_permissions(&consumer, std::fs::Permissions::from_mode(0o755)).unwrap();
        let store = Arc::new(
            FakeStore::new(MASTER, "mac")
                .item("item-site", &["mac", "homelab"], &[("username", USER), ("password", PASS)])
                .item("item-homelab-only", &["homelab"], &[("username", USER), ("password", PASS)])
                .item("item-backup", &["mac"], &[("password", BACKUP_VALUE)]),
        );
        let b = browser();
        let fills = b.fills.clone();
        let closed = b.contexts_closed.clone();
        let me = unsafe { libc::getuid() };
        let broker = Broker::new(Arc::new(store.clone()), Arc::new(b), allowlist(consumer.to_str().unwrap()), vec![0, me]);
        Setup { broker, store, fills, closed, consumer, _dir: dir }
    }

    fn proc(pid: i32, exe: &str) -> Proc {
        Proc { pid, exe: Some(PathBuf::from(exe)) }
    }

    /// The operator's terminal: zsh under Terminal.
    fn terminal() -> Caller {
        Caller {
            uid: OPERATOR,
            chain: Chain { caller: proc(300, "/usr/local/bin/nucleus"), ancestors: vec![proc(200, "/bin/zsh"), proc(100, "/usr/bin/login")], complete: true },
        }
    }

    /// A process a Claude session started.
    fn in_session(exe: &str) -> Caller {
        Caller {
            uid: OPERATOR,
            chain: Chain {
                caller: proc(400, exe),
                ancestors: vec![proc(350, "/bin/zsh"), proc(330, "/Users/u/.local/share/claude/versions/2.1.300"), proc(200, "/bin/zsh")],
                complete: true,
            },
        }
    }

    /// A registered executable started by launchd.
    fn launchd_job(exe: &std::path::Path) -> Caller {
        Caller { uid: OPERATOR, chain: Chain { caller: Proc { pid: 500, exe: Some(exe.to_path_buf()) }, ancestors: vec![], complete: true } }
    }

    fn req(json: &str) -> Request {
        serde_json::from_str(json).unwrap()
    }

    async fn unlock(s: &Setup) -> Response {
        s.broker.handle(&terminal(), req(&format!(r#"{{"verb":"unlock","master":"{MASTER}"}}"#))).await
    }

    fn assert_no_secret(r: &Response) {
        let json = serde_json::to_string(r).unwrap();
        for v in [PASS, MASTER, BACKUP_VALUE] {
            assert!(!json.contains(v), "response holds a secret: {json}");
        }
    }

    #[tokio::test]
    async fn starts_locked_and_the_operator_unlocks() {
        let s = setup();
        let st = s.broker.handle(&terminal(), Request::Status).await;
        assert_eq!(st.state.as_ref().unwrap().unlocked, false);
        let r = s.broker.handle(&in_session("/usr/local/bin/nucleus"), req(r#"{"verb":"login","reference":"site"}"#)).await;
        assert_eq!(r.error.as_deref(), Some("locked"));
        assert_eq!(s.store.fetches.load(Ordering::SeqCst), 0);
        // From a session: refused even with the right password.
        let r = s.broker.handle(&in_session("/usr/local/bin/nucleus"), req(&format!(r#"{{"verb":"unlock","master":"{MASTER}"}}"#))).await;
        assert_eq!(r.error.as_deref(), Some("not_allowed"));
        // Another user: refused.
        let mut other = terminal();
        other.uid = OTHER_USER;
        assert_eq!(s.broker.handle(&other, Request::Status).await.error.as_deref(), Some("not_allowed"));
        // Wrong password, then the right one.
        let r = s.broker.handle(&terminal(), req(r#"{"verb":"unlock","master":"wrong"}"#)).await;
        assert_eq!(r.error.as_deref(), Some("bad_unlock"));
        assert!(unlock(&s).await.ok);
        let st = s.broker.handle(&terminal(), Request::Status).await;
        assert!(st.state.as_ref().unwrap().unlocked);
        assert_eq!(st.state.as_ref().unwrap().refused_while_locked, 1);
        // Lock from a session is refused; from the terminal it locks.
        assert!(!s.broker.handle(&in_session("/bin/sh"), Request::Lock).await.ok);
        assert!(s.broker.handle(&terminal(), Request::Lock).await.ok);
        let r = s.broker.handle(&terminal(), req(r#"{"verb":"login","reference":"site"}"#)).await;
        assert_eq!(r.error.as_deref(), Some("locked"));
    }

    #[tokio::test]
    async fn failed_unlocks_back_off() {
        let s = setup();
        for _ in 0..MAX_FAILED_UNLOCKS {
            s.broker.handle(&terminal(), req(r#"{"verb":"unlock","master":"wrong"}"#)).await;
        }
        let r = unlock(&s).await;
        assert_eq!(r.error.as_deref(), Some("not_allowed"), "{r:?}");
    }

    #[tokio::test]
    async fn login_hands_back_only_storage_state_for_the_reference_origins() {
        let s = setup();
        assert!(unlock(&s).await.ok);
        let r = s.broker.handle(&in_session("/usr/local/bin/nucleus"), req(r#"{"verb":"login","reference":"site"}"#)).await;
        assert!(r.ok, "{r:?}");
        assert_no_secret(&r);
        let state = r.storage_state.clone().unwrap();
        assert_eq!(state.cookies.iter().map(|c| c.name.as_str()).collect::<Vec<_>>(), vec!["sid"]);
        assert!(state.origins.iter().all(|o| o.origin.ends_with("example.com")));
        assert_eq!(r.origins.as_ref().unwrap().len(), 2);
        // The values went only into the permitted frames of the broker's browser.
        let fills = s.fills.lock().unwrap().clone();
        assert_eq!(fills.len(), 2);
        assert_eq!(fills[0], (Field::Username, LOGIN.to_string(), USER.to_string()));
        assert_eq!(fills[1], (Field::Password, LOGIN_PW.to_string(), PASS.to_string()));
        assert_eq!(s.closed.load(Ordering::SeqCst), 1, "the context is closed");
    }

    #[tokio::test]
    async fn destination_binding_refuses_and_types_nothing() {
        let s = setup();
        assert!(unlock(&s).await.ok);
        for (reference, typed_before_refusal) in [("redirecting", 0), ("framed", 0), ("submit-out", 2)] {
            s.fills.lock().unwrap().clear();
            let r = s.broker.handle(&terminal(), req(&format!(r#"{{"verb":"login","reference":"{reference}"}}"#))).await;
            assert_eq!(r.error.as_deref(), Some("destination_refused"), "{reference}: {r:?}");
            assert!(r.storage_state.is_none());
            let fills = s.fills.lock().unwrap().clone();
            assert_eq!(fills.len(), typed_before_refusal, "{reference}: {fills:?}");
            // Nothing is ever typed into a frame outside the origins.
            assert!(fills.iter().all(|(_, frame, _)| frame.starts_with("https://login.example.com/")), "{reference}");
        }
        // A caller cannot name a destination.
        for bad in [
            r#"{"verb":"login","reference":"site","url":"https://evil.test/"}"#,
            r#"{"verb":"login","reference":"site","origin":"https://evil.test"}"#,
        ] {
            assert!(serde_json::from_str::<Request>(bad).is_err(), "{bad}");
        }
    }

    #[tokio::test]
    async fn second_step_and_unknown_references() {
        let s = setup();
        assert!(unlock(&s).await.ok);
        let r = s.broker.handle(&terminal(), req(r#"{"verb":"login","reference":"two-factor"}"#)).await;
        assert_eq!(r.error.as_deref(), Some("needs_operator"));
        assert!(r.storage_state.is_none());
        let r = s.broker.handle(&terminal(), req(r#"{"verb":"login","reference":"nope"}"#)).await;
        assert_eq!(r.error.as_deref(), Some("unknown_reference"));
        // A value reference is not a login reference, and the reverse.
        let r = s.broker.handle(&terminal(), req(r#"{"verb":"login","reference":"backup-key"}"#)).await;
        assert_eq!(r.error.as_deref(), Some("unknown_reference"));
        let r = s.broker.handle(&launchd_job(&s.consumer), req(r#"{"verb":"value","reference":"site"}"#)).await;
        assert_eq!(r.error.as_deref(), Some("unknown_reference"));
    }

    #[tokio::test]
    async fn collections_limit_what_a_machine_fetches() {
        let s = setup();
        assert!(unlock(&s).await.ok);
        let r = s.broker.handle(&terminal(), req(r#"{"verb":"login","reference":"other-machine"}"#)).await;
        assert_eq!(r.error.as_deref(), Some("not_found"));
        assert!(s.fills.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn value_verb_serves_only_registered_programs_outside_sessions() {
        let s = setup();
        assert!(unlock(&s).await.ok);
        let value = req(r#"{"verb":"value","reference":"backup-key"}"#);
        let r = s.broker.handle(&launchd_job(&s.consumer), value).await;
        assert!(r.ok, "{r:?}");
        assert_eq!(r.value.as_deref(), Some(BACKUP_VALUE));

        // The registered executable started by a session.
        let r = s.broker.handle(&in_session(s.consumer.to_str().unwrap()), req(r#"{"verb":"value","reference":"backup-key"}"#)).await;
        assert_eq!(r.error.as_deref(), Some("not_allowed"));
        assert_no_secret(&r);
        // A Claude process itself.
        let mut claude = launchd_job(std::path::Path::new("/Users/u/.local/bin/claude"));
        claude.chain.caller.exe = Some(PathBuf::from("/Users/u/.local/bin/claude"));
        assert_eq!(s.broker.handle(&claude, req(r#"{"verb":"value","reference":"backup-key"}"#)).await.error.as_deref(), Some("not_allowed"));
        // An unregistered executable outside a session.
        let r = s.broker.handle(&terminal(), req(r#"{"verb":"value","reference":"backup-key"}"#)).await;
        assert_eq!(r.error.as_deref(), Some("not_allowed"));
        // An incomplete chain.
        let mut cut = launchd_job(&s.consumer);
        cut.chain.complete = false;
        assert_eq!(s.broker.handle(&cut, req(r#"{"verb":"value","reference":"backup-key"}"#)).await.error.as_deref(), Some("not_allowed"));
        // The registered executable became writable by others.
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&s.consumer, std::fs::Permissions::from_mode(0o777)).unwrap();
        let r = s.broker.handle(&launchd_job(&s.consumer), req(r#"{"verb":"value","reference":"backup-key"}"#)).await;
        assert_eq!(r.error.as_deref(), Some("not_allowed"), "{r:?}");
    }

    #[tokio::test]
    async fn unreachable_store_refuses_everything() {
        let s = setup();
        s.store.reachable.store(false, Ordering::SeqCst);
        assert_eq!(unlock(&s).await.error.as_deref(), Some("store_unreachable"));
        s.store.reachable.store(true, Ordering::SeqCst);
        assert!(unlock(&s).await.ok);
        s.store.reachable.store(false, Ordering::SeqCst);
        let r = s.broker.handle(&terminal(), req(r#"{"verb":"login","reference":"site"}"#)).await;
        assert_eq!(r.error.as_deref(), Some("store_unreachable"));
        let r = s.broker.handle(&launchd_job(&s.consumer), req(r#"{"verb":"value","reference":"backup-key"}"#)).await;
        assert_eq!(r.error.as_deref(), Some("store_unreachable"));
        let st = s.broker.handle(&terminal(), Request::Status).await;
        assert!(!st.state.unwrap().store_reachable);
        assert!(s.fills.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn socket_round_trip_with_peer_credentials() {
        let s = setup();
        let me = unsafe { libc::getuid() };
        let dir = tempfile::tempdir().unwrap();
        let sock = dir.path().join("broker.sock");
        let listener = crate::broker::server::bind(&sock, 0o600).unwrap();
        // This test process is the operator; its real chain is read.
        let mut list = allowlist(s.consumer.to_str().unwrap());
        list.client_uids = vec![me];
        list.operator_uid = me;
        let broker = Arc::new(Broker::new(Arc::new(s.store.clone()), Arc::new(browser()), list, vec![0, me]));
        let server = tokio::spawn(crate::broker::server::serve(listener, broker, Arc::new(crate::broker::peer::SystemProcessInfo)));
        let st = crate::broker::client::request(&sock, &OutRequest::Status).await.unwrap();
        assert!(st.ok && !st.state.unwrap().unlocked);
        let r = crate::broker::client::request(&sock, &OutRequest::Login { reference: "site" }).await.unwrap();
        assert_eq!(r.error.as_deref(), Some("locked"));
        // Unknown fields are refused at the socket.
        let r = raw(&sock, r#"{"verb":"login","reference":"site","url":"https://evil.test/"}"#).await;
        assert_eq!(r.error.as_deref(), Some("bad_request"));
        assert!(!r.message.unwrap().contains("evil"));
        // The value verb from this process (a test binary, not registered).
        let r = crate::broker::client::request(&sock, &OutRequest::Value { reference: "backup-key" }).await.unwrap();
        assert_eq!(r.error.as_deref(), Some("not_allowed"));
        // Nothing but the socket was written.
        let names: Vec<_> = std::fs::read_dir(dir.path()).unwrap().flatten().map(|e| e.file_name()).collect();
        assert_eq!(names, vec![std::ffi::OsString::from("broker.sock")]);
        server.abort();
    }

    async fn raw(sock: &std::path::Path, line: &str) -> Response {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
        let mut st = tokio::net::UnixStream::connect(sock).await.unwrap();
        st.write_all(format!("{line}\n").as_bytes()).await.unwrap();
        let mut out = String::new();
        BufReader::new(st).read_line(&mut out).await.unwrap();
        serde_json::from_str(&out).unwrap()
    }

    #[test]
    fn hardening_sets_no_core_dumps() {
        // Only the rlimit part runs in the test process: PT_DENY_ATTACH
        // would stop debuggers for the rest of the test binary.
        let zero = libc::rlimit { rlim_cur: 0, rlim_max: libc::RLIM_INFINITY };
        unsafe { libc::setrlimit(libc::RLIMIT_CORE, &zero) };
        assert_eq!(crate::broker::harden::core_limit(), 0);
    }
}
