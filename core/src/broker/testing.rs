//! Fakes for the broker tests: a process table, a secret store with
//! per-machine collections, and a scripted browser. Compiled only for
//! tests.

use super::browser::{BrowserContext, BrowserError, Field, FieldHandle, LoginBrowser, Submitted};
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
    uids: Mutex<HashMap<i32, u32>>,
}

impl FakeProcs {
    /// `(pid, parent pid, executable)` rows.
    pub fn new(rows: &[(i32, i32, &str)]) -> Self {
        Self {
            procs: Mutex::new(rows.iter().map(|(p, pp, e)| (*p, (*pp, Some(PathBuf::from(e))))).collect()),
            reads: AtomicUsize::new(0),
            change: Mutex::new(None),
            uids: Mutex::new(HashMap::new()),
        }
    }

    /// `pid` runs as `uid` (every other fake process runs as this test's).
    pub fn set_uid(&self, pid: i32, uid: u32) {
        self.uids.lock().unwrap().insert(pid, uid);
    }

    pub fn hide_exe(&self, pid: i32) {
        self.procs.lock().unwrap().get_mut(&pid).unwrap().1 = None;
    }

    /// After `after` reads of `pid`'s executable, it reads as `exe`.
    pub fn change_exe_after_reads(&self, pid: i32, after: usize, exe: &str) {
        *self.change.lock().unwrap() = Some((pid, after, PathBuf::from(exe)));
    }
}

/// This test process's uid: the uid every fake process has unless
/// [`FakeProcs::set_uid`] says otherwise.
pub fn current_uid() -> u32 {
    // SAFETY: getuid has no preconditions.
    unsafe { libc::getuid() }
}

impl ProcessInfo for FakeProcs {
    fn parent(&self, pid: i32) -> Option<i32> {
        self.procs.lock().unwrap().get(&pid).map(|r| r.0)
    }
    fn uid(&self, pid: i32) -> Option<u32> {
        if !self.procs.lock().unwrap().contains_key(&pid) {
            return None;
        }
        Some(self.uids.lock().unwrap().get(&pid).copied().unwrap_or_else(current_uid))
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
    /// Redirect on load (GET).
    pub redirect: Option<String>,
    /// A 307/308 answer to a POST: the browser re-sends the form body there.
    pub post_redirect: Option<String>,
    /// Fields on the page and the URL of the frame that holds each.
    pub fields: Vec<(Field, String)>,
    /// Frames between the top frame and each field's frame.
    pub frame_parents: Vec<String>,
    /// The form's action (where a submit posts); `None`: the document URL.
    pub action: Option<String>,
    /// A page script changes the form's action after the password is typed.
    pub action_after_fill: Option<String>,
    /// A page script sends the typed password to this URL.
    pub exfil: Option<String>,
    /// A cookie set on load: (domain, name).
    pub cookie: Option<(String, String)>,
    /// More cookies (domain, name) and origins the context holds after the
    /// load (third-party frames, other subdomains).
    pub extra_cookies: Vec<(String, String)>,
    pub extra_origins: Vec<String>,
}

/// A request the page or a submit made. `blocked`: failed before it was
/// sent by the context's request restriction.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Sent {
    pub url: String,
    pub body: Vec<String>,
    pub blocked: bool,
}

#[derive(Default)]
pub struct FakeBrowser {
    pub pages: HashMap<String, Page>,
    /// Every fill: (field, frame URL, value). Tests check where values went.
    pub fills: Arc<Mutex<Vec<(Field, String, String)>>>,
    /// Every request, sent or blocked.
    pub requests: Arc<Mutex<Vec<Sent>>>,
    pub contexts_closed: Arc<AtomicUsize>,
    /// A delay before each new context (a slow page; S3-07's test).
    pub delay: Arc<Mutex<Option<std::time::Duration>>>,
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
    /// Values typed into the current page's form.
    form: Vec<String>,
    action_override: Option<String>,
    guard: Option<Vec<super::origin::HttpsOrigin>>,
    fills: Arc<Mutex<Vec<(Field, String, String)>>>,
    requests: Arc<Mutex<Vec<Sent>>>,
    closed: Arc<AtomicUsize>,
}

#[async_trait]
impl LoginBrowser for FakeBrowser {
    async fn new_context(&self) -> Result<Box<dyn BrowserContext>, BrowserError> {
        let delay = *self.delay.lock().unwrap();
        if let Some(d) = delay {
            tokio::time::sleep(d).await;
        }
        Ok(Box::new(FakeContext {
            pages: self.pages.clone(),
            current: None,
            cookies: Vec::new(),
            origins: Vec::new(),
            form: Vec::new(),
            action_override: None,
            guard: None,
            fills: self.fills.clone(),
            requests: self.requests.clone(),
            closed: self.contexts_closed.clone(),
        }))
    }
}

fn cookie_of(domain: &str, name: &str) -> Cookie {
    let rest = serde_json::json!({"expires": -1, "httpOnly": true, "secure": true, "sameSite": "Lax"});
    Cookie { name: name.into(), value: "session".into(), domain: domain.into(), path: "/".into(), rest: rest.as_object().unwrap().clone() }
}

impl FakeContext {
    /// Send a request unless the restriction blocks it; true when sent.
    fn send(&mut self, url: &Url, body: Vec<String>) -> bool {
        let blocked = self.guard.as_ref().is_some_and(|g| !super::origin::permitted(url, g));
        self.requests.lock().unwrap().push(Sent { url: url.to_string(), body, blocked });
        !blocked
    }

    fn add_origin(&mut self, origin: String) {
        if !self.origins.iter().any(|o| o.origin == origin) {
            let rest = serde_json::json!({"localStorage": [{"name": "seen", "value": "1"}]});
            self.origins.push(OriginState { origin, rest: rest.as_object().unwrap().clone() });
        }
    }

    /// Load `url` (a POST with `body`, else a GET) and follow redirects. A
    /// blocked hop ends the navigation; it is listed in the chain.
    fn go(&mut self, url: &str, body: Option<Vec<String>>) -> Vec<Url> {
        let mut chain = Vec::new();
        let mut next = Some((url.to_string(), body));
        while let Some((u, body)) = next.take() {
            let parsed = Url::parse(&u).unwrap();
            chain.push(parsed.clone());
            if !self.send(&parsed, body.clone().unwrap_or_default()) {
                break;
            }
            self.current = Some(parsed.clone());
            self.form.clear();
            self.action_override = None;
            let page = self.pages.get(&u).cloned().unwrap_or_default();
            if let Some((domain, name)) = &page.cookie {
                self.cookies.push(cookie_of(domain, name));
            }
            for (domain, name) in &page.extra_cookies {
                self.cookies.push(cookie_of(domain, name));
            }
            self.add_origin(parsed.origin().ascii_serialization());
            for o in &page.extra_origins {
                self.add_origin(o.clone());
            }
            next = match (body, page.post_redirect) {
                (Some(b), Some(t)) => Some((t, Some(b))),
                _ => page.redirect.map(|r| (r, None)),
            };
        }
        chain
    }

    fn page(&self) -> Page {
        self.current.as_ref().and_then(|u| self.pages.get(u.as_str()).cloned()).unwrap_or_default()
    }
}

#[async_trait]
impl BrowserContext for FakeContext {
    async fn restrict_requests(&mut self, permitted: &[super::origin::HttpsOrigin]) -> Result<(), BrowserError> {
        self.guard = Some(permitted.to_vec());
        Ok(())
    }
    async fn blocked_requests(&mut self) -> Result<Vec<Url>, BrowserError> {
        Ok(self.requests.lock().unwrap().iter().filter(|s| s.blocked).map(|s| Url::parse(&s.url).unwrap()).collect())
    }
    async fn navigate(&mut self, url: &Url) -> Result<Vec<Url>, BrowserError> {
        Ok(self.go(url.as_str(), None))
    }
    async fn current_url(&mut self) -> Result<Url, BrowserError> {
        self.current.clone().ok_or_else(|| BrowserError("no page".into()))
    }
    async fn find(&mut self, field: Field) -> Result<Option<FieldHandle>, BrowserError> {
        let page = self.page();
        let top = self.current.clone();
        Ok(page.fields.iter().find(|(f, _)| *f == field).map(|(f, frame)| {
            let mut frames: Vec<Url> = top.into_iter().collect();
            frames.extend(page.frame_parents.iter().map(|p| Url::parse(p).unwrap()));
            let own = Url::parse(frame).unwrap();
            if frames.last() != Some(&own) {
                frames.push(own);
            }
            FieldHandle { field: *f, frames, id: format!("{f:?}") }
        }))
    }
    async fn fill(&mut self, h: &FieldHandle, value: &Secret) -> Result<(), BrowserError> {
        let frame = h.frames.last().map(|u| u.to_string()).unwrap_or_default();
        self.fills.lock().unwrap().push((h.field, frame, value.expose().to_string()));
        self.form.push(value.expose().to_string());
        if h.field == Field::Password {
            let page = self.page();
            if let Some(to) = page.exfil {
                self.send(&Url::parse(&to).unwrap(), vec![value.expose().to_string()]);
            }
            if let Some(a) = page.action_after_fill {
                self.action_override = Some(a);
            }
        }
        Ok(())
    }
    async fn submit_target(&mut self, _: &FieldHandle) -> Result<Url, BrowserError> {
        let page = self.page();
        let target = self.action_override.clone().or(page.action).map(|a| Url::parse(&a).unwrap());
        target.or_else(|| self.current.clone()).ok_or_else(|| BrowserError("no page".into()))
    }
    async fn submit(&mut self, h: &FieldHandle, expected: &Url) -> Result<Submitted, BrowserError> {
        let target = self.submit_target(h).await?;
        if &target != expected {
            return Ok(Submitted::TargetChanged { target });
        }
        let body = self.form.clone();
        Ok(Submitted::Navigated(self.go(target.as_str(), Some(body))))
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
    use crate::broker::service::{Broker, Caller, MAX_FAILED_UNLOCKS, unlock_backoff};

    /// The workspace user (sessions run as this user).
    const CLIENT: u32 = 501;
    /// The operator's own OS user (unlock and lock).
    const OPERATOR: u32 = 502;
    /// The OS user the value consumer runs as.
    const CONSUMER: u32 = 600;
    /// The broker's own OS user (owner of protected files besides root).
    const BROKER_UID: u32 = 650;
    const OTHER_USER: u32 = 777;
    const MASTER: &str = "op-master-Z7q";
    // Synthetic credentials for the scripted site.
    const USER: &str = "agent@example.com";
    const PASS: &str = "S1te-pass-Qx9";
    const BACKUP_VALUE: &str = "B2-key-Vv81Lp";

    const LOGIN: &str = "https://login.example.com/signin";
    const LOGIN_PW: &str = "https://login.example.com/password";
    const HOME: &str = "https://www.example.com/home";
    const PERMITTED: [&str; 2] = ["https://login.example.com/", "https://www.example.com/"];

    fn login_ref(reference: &str, path: &str) -> String {
        format!(
            "[[login]]\nreference = \"{reference}\"\nitem = \"item-site\"\norigins = [\"https://login.example.com\"]\nlogin_url = \"https://login.example.com/{path}\"\n"
        )
    }

    fn allowlist(consumer: &str, user_built: &str) -> Allowlist {
        let mut text = format!(
            r#"
client_uids = [{CLIENT}]
operator_uid = {OPERATOR}
[[login]]
reference = "site"
item = "item-site"
origins = ["https://login.example.com", "https://www.example.com"]
login_url = "{LOGIN}"
[[login]]
reference = "exfil"
item = "item-site"
origins = ["https://login.example.com", "https://www.example.com"]
login_url = "https://login.example.com/exfil"
[[login]]
reference = "other-machine"
item = "item-homelab-only"
origins = ["https://login.example.com"]
login_url = "{LOGIN}"
[[value]]
reference = "backup-key"
item = "item-backup"
field = "password"
consumer_uid = {CONSUMER}
consumers = ["{consumer}"]
[[value]]
reference = "user-built"
item = "item-backup"
field = "password"
consumer_uid = {CONSUMER}
consumers = ["{user_built}"]
"#
        );
        for (r, p) in [
            ("redirecting", "redirect-out"),
            ("framed", "framed"),
            ("nested-frame", "nested-frame"),
            ("submit-out", "submit-out"),
            ("action-changes", "action-changes"),
            ("post-307", "post-307"),
            ("two-factor", "2fa"),
        ] {
            text.push_str(&login_ref(r, p));
        }
        Allowlist::parse(&text).unwrap()
    }

    fn page(fields: &[(Field, &str)], action: Option<&str>) -> Page {
        Page { fields: fields.iter().map(|(f, u)| (*f, u.to_string())).collect(), action: action.map(String::from), ..Page::default() }
    }

    fn both(url: &str) -> Vec<(Field, &str)> {
        vec![(Field::Username, url), (Field::Password, url)]
    }

    fn browser() -> FakeBrowser {
        let lp = |p: &str| format!("https://login.example.com/{p}");
        FakeBrowser::default()
            // Two-step login: username, then password, then home. HOME also
            // leaves cookies and storage of other sites in the context.
            .page(LOGIN, page(&[(Field::Username, LOGIN)], Some(LOGIN_PW)))
            .page(LOGIN_PW, page(&[(Field::Password, LOGIN_PW)], Some(HOME)))
            .page(
                HOME,
                Page {
                    cookie: Some(("login.example.com".into(), "sid".into())),
                    extra_cookies: vec![
                        (".example.com".into(), "wide".into()),
                        ("other.example.com".into(), "other".into()),
                        (".evil.test".into(), "track".into()),
                    ],
                    extra_origins: vec!["https://other.example.com".into(), "https://evil.test".into()],
                    ..Page::default()
                },
            )
            // Redirect at entry to another origin.
            .page(&lp("redirect-out"), Page { redirect: Some("https://evil.test/login".into()), ..Page::default() })
            .page("https://evil.test/login", page(&both("https://evil.test/login"), None))
            // Login form inside a frame of another origin.
            .page(&lp("framed"), page(&both("https://evil.test/frame"), Some(HOME)))
            // A permitted frame inside a frame of another origin (review L9).
            .page(
                &lp("nested-frame"),
                Page { frame_parents: vec!["https://evil.test/outer".into()], ..page(&both(&lp("inner")), Some(HOME)) },
            )
            // The form posts to another origin (form action or formaction).
            .page(&lp("submit-out"), page(&both(&lp("submit-out")), Some("https://evil.test/collect")))
            // A script points the form elsewhere after the password is typed.
            .page(
                &lp("action-changes"),
                Page { action_after_fill: Some("https://evil.test/collect".into()), ..page(&both(&lp("action-changes")), Some(&lp("done"))) },
            )
            // The permitted endpoint answers 307: the body would go to evil.test.
            .page(&lp("post-307"), page(&both(&lp("post-307")), Some(&lp("session"))))
            .page(&lp("session"), Page { post_redirect: Some("https://evil.test/collect".into()), ..Page::default() })
            // A page script sends the typed password out; the login itself is fine.
            .page(&lp("exfil"), Page { exfil: Some("https://evil.test/collect".into()), ..page(&both(&lp("exfil")), Some(HOME)) })
            // Second step after the password.
            .page(&lp("2fa"), page(&both(&lp("2fa")), Some(&lp("code"))))
            .page(&lp("code"), page(&[(Field::OneTimeCode, &lp("code"))], None))
    }

    struct Setup {
        broker: Broker,
        store: Arc<FakeStore>,
        fills: Arc<Mutex<Vec<(Field, String, String)>>>,
        requests: Arc<Mutex<Vec<Sent>>>,
        closed: Arc<AtomicUsize>,
        /// The registered consumer: a root-owned system executable.
        consumer: PathBuf,
        /// A registered executable the test user (the workspace user) owns.
        user_built: PathBuf,
        _dir: tempfile::TempDir,
        delay: Arc<Mutex<Option<std::time::Duration>>>,
    }

    fn root_owned_exe() -> PathBuf {
        std::fs::canonicalize("/bin/sh").unwrap()
    }

    fn setup() -> Setup {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let user_built = dir.path().canonicalize().unwrap().join("backup");
        std::fs::write(&user_built, "#!/bin/sh\n").unwrap();
        std::fs::set_permissions(&user_built, std::fs::Permissions::from_mode(0o755)).unwrap();
        let consumer = root_owned_exe();
        let store = Arc::new(
            FakeStore::new(MASTER, "mac")
                .item("item-site", &["mac", "homelab"], &[("username", USER), ("password", PASS)])
                .item("item-homelab-only", &["homelab"], &[("username", USER), ("password", PASS)])
                .item("item-backup", &["mac"], &[("password", BACKUP_VALUE)]),
        );
        let b = browser();
        let fills = b.fills.clone();
        let requests = b.requests.clone();
        let closed = b.contexts_closed.clone();
        let delay = b.delay.clone();
        let list = allowlist(consumer.to_str().unwrap(), user_built.to_str().unwrap());
        // Protected means owned by root or the broker's user, never by the
        // workspace user (review T4).
        let broker = Broker::new(Arc::new(store.clone()), Arc::new(b), list, vec![0, BROKER_UID]);
        Setup { broker, store, fills, requests, closed, consumer, user_built, delay, _dir: dir }
    }

    fn proc(pid: i32, exe: &str) -> Proc {
        Proc { pid, exe: Some(PathBuf::from(exe)) }
    }

    fn chain(caller: Proc, ancestors: Vec<Proc>) -> Chain {
        Chain { caller, ancestors, complete: true }
    }

    /// The operator's terminal, as the operator's own OS user: zsh under login.
    fn terminal() -> Caller {
        Caller { uid: OPERATOR, chain: chain(proc(300, "/usr/local/libexec/nucleus/nucleus"), vec![proc(200, "/bin/zsh"), proc(100, "/usr/bin/login")]) }
    }

    /// A terminal of the workspace user (no session in its ancestry).
    fn workspace_terminal() -> Caller {
        Caller { uid: CLIENT, ..terminal() }
    }

    /// A process a Claude session started (workspace user).
    fn in_session(exe: &str) -> Caller {
        Caller {
            uid: CLIENT,
            chain: chain(proc(400, exe), vec![proc(350, "/bin/zsh"), proc(330, "/opt/u/.local/share/claude/versions/2.1.300"), proc(200, "/bin/zsh")]),
        }
    }

    /// A registered executable started by launchd as `uid`.
    fn launchd_job(uid: u32, exe: &std::path::Path) -> Caller {
        Caller { uid, chain: chain(Proc { pid: 500, exe: Some(exe.to_path_buf()) }, vec![]) }
    }

    fn req(json: &str) -> Request {
        serde_json::from_str(json).unwrap()
    }

    fn login_req(reference: &str) -> Request {
        req(&format!(r#"{{"verb":"login","reference":"{reference}"}}"#))
    }

    fn value_req(reference: &str) -> Request {
        req(&format!(r#"{{"verb":"value","reference":"{reference}"}}"#))
    }

    fn unlock_req(master: &str) -> Request {
        req(&format!(r#"{{"verb":"unlock","master":"{master}"}}"#))
    }

    async fn unlock(s: &Setup) -> Response {
        s.broker.handle(&terminal(), unlock_req(MASTER)).await
    }

    fn assert_no_secret(r: &Response) {
        let json = serde_json::to_string(r).unwrap();
        for v in [PASS, MASTER, BACKUP_VALUE] {
            assert!(!json.contains(v), "response holds a secret: {json}");
        }
    }

    /// Requests that left the broker's browser for an origin outside the
    /// reference's origins (blocked ones never left).
    fn sent_outside(s: &Setup) -> Vec<Sent> {
        s.requests.lock().unwrap().iter().filter(|r| !r.blocked && !PERMITTED.iter().any(|p| r.url.starts_with(p))).cloned().collect()
    }

    #[tokio::test]
    async fn starts_locked_and_the_operator_unlocks() {
        let s = setup();
        let st = s.broker.handle(&terminal(), Request::Status).await;
        assert_eq!(st.state.as_ref().unwrap().unlocked, false);
        let r = s.broker.handle(&in_session("/usr/local/bin/nucleus"), login_req("site")).await;
        assert_eq!(r.error.as_deref(), Some("locked"));
        assert_eq!(s.store.fetches.load(Ordering::SeqCst), 0);
        // The operator's user from a session (a node or claude ancestor): refused.
        let mut op_session = in_session("/usr/local/libexec/nucleus/nucleus");
        op_session.uid = OPERATOR;
        assert_eq!(s.broker.handle(&op_session, unlock_req(MASTER)).await.error.as_deref(), Some("not_allowed"));
        // The workspace user, even from a terminal with no session in its
        // ancestry (a tmux window or a reminder condition looks the same):
        // refused, so no workspace process can unlock, guess or lock
        // (review M2, M3).
        assert_eq!(s.broker.handle(&workspace_terminal(), unlock_req(MASTER)).await.error.as_deref(), Some("not_allowed"));
        // Another user: refused.
        let mut other = terminal();
        other.uid = OTHER_USER;
        assert_eq!(s.broker.handle(&other, Request::Status).await.error.as_deref(), Some("not_allowed"));
        // Wrong password, then the right one.
        let r = s.broker.handle(&terminal(), unlock_req("wrong")).await;
        assert_eq!(r.error.as_deref(), Some("bad_unlock"));
        assert!(unlock(&s).await.ok);
        let st = s.broker.handle(&terminal(), Request::Status).await;
        assert!(st.state.as_ref().unwrap().unlocked);
        assert_eq!(st.state.as_ref().unwrap().refused_while_locked, 1);
        assert_eq!(st.state.as_ref().unwrap().failed_unlocks, 1);
        // Lock from a session or from the workspace user is refused; from
        // the operator's terminal it locks.
        assert!(!s.broker.handle(&in_session("/bin/sh"), Request::Lock).await.ok);
        assert!(!s.broker.handle(&workspace_terminal(), Request::Lock).await.ok);
        assert!(s.broker.handle(&terminal(), Request::Lock).await.ok);
        let r = s.broker.handle(&workspace_terminal(), login_req("site")).await;
        assert_eq!(r.error.as_deref(), Some("locked"));
        // Login is for the client users only.
        assert!(unlock(&s).await.ok);
        assert_eq!(s.broker.handle(&terminal(), login_req("site")).await.error.as_deref(), Some("not_allowed"));
    }

    #[tokio::test]
    async fn failed_unlocks_back_off_and_the_back_off_grows() {
        let s = setup();
        for _ in 0..MAX_FAILED_UNLOCKS {
            s.broker.handle(&terminal(), unlock_req("wrong")).await;
        }
        let r = unlock(&s).await;
        assert_eq!(r.error.as_deref(), Some("not_allowed"), "{r:?}");
        let st = s.broker.handle(&terminal(), Request::Status).await.state.unwrap();
        assert_eq!(st.failed_unlocks, MAX_FAILED_UNLOCKS as u64);
        assert!((55..=60).contains(&st.unlock_blocked_secs), "{st:?}");
        // Each block doubles the back-off, up to a day (review M3).
        assert_eq!(unlock_backoff(0).as_secs(), 60);
        assert_eq!(unlock_backoff(1).as_secs(), 120);
        assert_eq!(unlock_backoff(5).as_secs(), 60 * 32);
        assert_eq!(unlock_backoff(40).as_secs(), 24 * 3600);
    }

    /// ADR-049 S3 fix round, S3-07: a login that carries its limit ends at
    /// it with a code-owned refusal; nothing of it is answered.
    #[tokio::test]
    async fn a_login_ends_at_its_limit() {
        let s = setup();
        assert!(unlock(&s).await.ok);
        *s.delay.lock().unwrap() = Some(std::time::Duration::from_secs(5));
        let started = std::time::Instant::now();
        let r = s.broker.handle(&in_session("/usr/local/bin/nucleus"), req(r#"{"verb":"login","reference":"site","limit_ms":300}"#)).await;
        assert!(started.elapsed() < std::time::Duration::from_secs(2), "it ended at its limit");
        assert!(!r.ok && r.storage_state.is_none(), "{r:?}");
        assert_eq!(r.error.as_deref(), Some("login-past-its-limit"), "{r:?}");
    }

    /// Review T3: the context holds cookies and storage of other sites and
    /// subdomains; only the reference's origins come back.
    #[tokio::test]
    async fn login_hands_back_only_storage_state_for_the_reference_origins() {
        let s = setup();
        assert!(unlock(&s).await.ok);
        let r = s.broker.handle(&in_session("/usr/local/bin/nucleus"), login_req("site")).await;
        assert!(r.ok, "{r:?}");
        assert_no_secret(&r);
        let state = r.storage_state.clone().unwrap();
        let mut cookies: Vec<(&str, &str)> = state.cookies.iter().map(|c| (c.name.as_str(), c.domain.as_str())).collect();
        cookies.sort();
        // `.example.com` is sent to login.example.com, so it is handed over.
        assert_eq!(cookies, vec![("sid", "login.example.com"), ("wide", ".example.com")]);
        let mut origins: Vec<&str> = state.origins.iter().map(|o| o.origin.as_str()).collect();
        origins.sort();
        assert_eq!(origins, vec!["https://login.example.com", "https://www.example.com"]);
        assert_eq!(r.origins.clone().unwrap(), vec!["https://login.example.com".to_string(), "https://www.example.com".to_string()]);
        // The values went only into the permitted frames of the broker's browser.
        let fills = s.fills.lock().unwrap().clone();
        assert_eq!(fills.len(), 2);
        assert_eq!(fills[0], (Field::Username, LOGIN.to_string(), USER.to_string()));
        assert_eq!(fills[1], (Field::Password, LOGIN_PW.to_string(), PASS.to_string()));
        assert!(sent_outside(&s).is_empty());
        assert_eq!(s.closed.load(Ordering::SeqCst), 1, "the context is closed");
    }

    /// Review H2 and T2: nothing typed into a form that posts elsewhere, and
    /// no request carries the password outside the reference's origins,
    /// whether the form's action, a script, a 307/308 redirect or a frame
    /// points there. With the old order (fill, submit, then check the URLs)
    /// `submit-out` and `post-307` send the password to evil.test.
    #[tokio::test]
    async fn destination_binding_refuses_and_sends_nothing_outside() {
        let s = setup();
        assert!(unlock(&s).await.ok);
        for (reference, typed) in
            [("redirecting", 0), ("framed", 0), ("nested-frame", 0), ("submit-out", 0), ("action-changes", 2), ("post-307", 2)]
        {
            s.fills.lock().unwrap().clear();
            s.requests.lock().unwrap().clear();
            let r = s.broker.handle(&workspace_terminal(), login_req(reference)).await;
            assert_eq!(r.error.as_deref(), Some("destination_refused"), "{reference}: {r:?}");
            assert!(r.storage_state.is_none());
            let fills = s.fills.lock().unwrap().clone();
            assert_eq!(fills.len(), typed, "{reference}: {fills:?}");
            // Nothing is ever typed into a frame outside the origins.
            assert!(fills.iter().all(|(_, frame, _)| frame.starts_with("https://login.example.com/")), "{reference}");
            // Nothing left for another origin, with or without the password.
            assert_eq!(sent_outside(&s), vec![], "{reference}");
            let reqs = s.requests.lock().unwrap().clone();
            assert!(reqs.iter().filter(|q| !q.blocked).all(|q| !q.url.starts_with("https://evil.test")), "{reference}: {reqs:?}");
        }
        // The 307 hop was attempted and blocked before it was sent.
        let reqs = s.requests.lock().unwrap().clone();
        assert!(reqs.iter().any(|q| q.blocked && q.url == "https://evil.test/collect" && q.body.contains(&PASS.to_string())), "{reqs:?}");
        // A caller cannot name a destination.
        for bad in [
            r#"{"verb":"login","reference":"site","url":"https://evil.test/"}"#,
            r#"{"verb":"login","reference":"site","origin":"https://evil.test"}"#,
        ] {
            assert!(serde_json::from_str::<Request>(bad).is_err(), "{bad}");
        }
    }

    /// A page script that sends the typed password out is blocked by the
    /// request restriction; the login itself succeeds.
    #[tokio::test]
    async fn a_page_script_cannot_send_the_password_out() {
        let s = setup();
        assert!(unlock(&s).await.ok);
        let r = s.broker.handle(&workspace_terminal(), login_req("exfil")).await;
        assert!(r.ok, "{r:?}");
        assert_eq!(sent_outside(&s), vec![]);
        let reqs = s.requests.lock().unwrap().clone();
        assert!(reqs.iter().any(|q| q.blocked && q.url.starts_with("https://evil.test/")), "{reqs:?}");
    }

    #[tokio::test]
    async fn second_step_and_unknown_references() {
        let s = setup();
        assert!(unlock(&s).await.ok);
        let r = s.broker.handle(&workspace_terminal(), login_req("two-factor")).await;
        assert_eq!(r.error.as_deref(), Some("needs_operator"));
        assert!(r.storage_state.is_none());
        let r = s.broker.handle(&workspace_terminal(), login_req("nope")).await;
        assert_eq!(r.error.as_deref(), Some("unknown_reference"));
        // A value reference is not a login reference, and the reverse.
        let r = s.broker.handle(&workspace_terminal(), login_req("backup-key")).await;
        assert_eq!(r.error.as_deref(), Some("unknown_reference"));
        let r = s.broker.handle(&launchd_job(CONSUMER, &s.consumer), value_req("site")).await;
        assert_eq!(r.error.as_deref(), Some("unknown_reference"));
    }

    #[tokio::test]
    async fn collections_limit_what_a_machine_fetches() {
        let s = setup();
        assert!(unlock(&s).await.ok);
        let r = s.broker.handle(&workspace_terminal(), login_req("other-machine")).await;
        assert_eq!(r.error.as_deref(), Some("not_found"));
        assert!(s.fills.lock().unwrap().is_empty());
    }

    /// Review H1 and T4.
    #[tokio::test]
    async fn value_verb_serves_only_the_consumer_user() {
        let s = setup();
        assert!(unlock(&s).await.ok);
        let refused = |r: Response| {
            assert_eq!(r.error.as_deref(), Some("not_allowed"), "{r:?}");
            assert_no_secret(&r);
        };
        // The consumer's own OS user, the root-owned registered executable,
        // started by launchd: served.
        let r = s.broker.handle(&launchd_job(CONSUMER, &s.consumer), value_req("backup-key")).await;
        assert!(r.ok, "{r:?}");
        assert_eq!(r.value.as_deref(), Some(BACKUP_VALUE));

        let exe = s.consumer.to_str().unwrap();
        // H1: the workspace user running the registered executable with no
        // agent in its ancestry: launchd-started, a `tmux new-window` (child
        // of the tmux server), a reminder condition (`sh` under the tick).
        refused(s.broker.handle(&launchd_job(CLIENT, &s.consumer), value_req("backup-key")).await);
        let tmux = Caller { uid: CLIENT, chain: chain(proc(610, exe), vec![proc(600, "/opt/homebrew/bin/tmux")]) };
        refused(s.broker.handle(&tmux, value_req("backup-key")).await);
        let condition = Caller {
            uid: CLIENT,
            chain: chain(proc(710, exe), vec![proc(700, "/bin/sh"), proc(690, "/opt/u/nucleus/target/release/nucleus")]),
        };
        refused(s.broker.handle(&condition, value_req("backup-key")).await);
        // The operator's user is not a consumer either.
        refused(s.broker.handle(&launchd_job(OPERATOR, &s.consumer), value_req("backup-key")).await);
        // Another uid that is no consumer of anything.
        refused(s.broker.handle(&launchd_job(OTHER_USER, &s.consumer), value_req("backup-key")).await);
        // The consumer user under an agent session (node / claude ancestor).
        let mut under_agent = in_session(exe);
        under_agent.uid = CONSUMER;
        refused(s.broker.handle(&under_agent, value_req("backup-key")).await);
        let node = Caller { uid: CONSUMER, chain: chain(proc(810, exe), vec![proc(800, "/usr/local/bin/node")]) };
        refused(s.broker.handle(&node, value_req("backup-key")).await);
        // The consumer user, an unregistered executable.
        refused(s.broker.handle(&launchd_job(CONSUMER, std::path::Path::new("/usr/bin/env")), value_req("backup-key")).await);
        // The consumer user, an incomplete chain.
        let mut cut = launchd_job(CONSUMER, &s.consumer);
        cut.chain.complete = false;
        refused(s.broker.handle(&cut, value_req("backup-key")).await);
        // A registered executable the workspace user owns (and could replace).
        let r = s.broker.handle(&launchd_job(CONSUMER, &s.user_built), value_req("user-built")).await;
        assert!(r.message.as_deref().unwrap_or("").contains("not protected"), "{r:?}");
        refused(r);
    }

    #[tokio::test]
    async fn unreachable_store_refuses_everything() {
        let s = setup();
        s.store.reachable.store(false, Ordering::SeqCst);
        assert_eq!(unlock(&s).await.error.as_deref(), Some("store_unreachable"));
        s.store.reachable.store(true, Ordering::SeqCst);
        assert!(unlock(&s).await.ok);
        s.store.reachable.store(false, Ordering::SeqCst);
        let r = s.broker.handle(&workspace_terminal(), login_req("site")).await;
        assert_eq!(r.error.as_deref(), Some("store_unreachable"));
        let r = s.broker.handle(&launchd_job(CONSUMER, &s.consumer), value_req("backup-key")).await;
        assert_eq!(r.error.as_deref(), Some("store_unreachable"));
        let st = s.broker.handle(&terminal(), Request::Status).await;
        assert!(!st.state.unwrap().store_reachable);
        assert!(s.fills.lock().unwrap().is_empty());
    }

    /// Review L4: free text from the store reaches only the broker's log,
    /// redacted; the caller gets a code.
    #[tokio::test]
    async fn store_and_browser_errors_reach_the_caller_as_codes_only() {
        let r = store_other_error().await;
        assert_eq!(r.error.as_deref(), Some("store_error"));
        assert!(!r.message.unwrap().contains("code="));
        let f = crate::broker::login::LoginFailure::Browser("net error at https://idp.test/cb?code=abc123".into());
        assert!(!f.to_string().contains("code="));
        let logged = crate::broker::service::redact_for_log(&format!("at https://idp.test/cb?code=abc123 token {}", format!("ghp_{}", "A1b2C3d4E5".repeat(4))));
        assert!(!logged.contains("abc123") && !logged.contains("A1b2C3d4E5"), "{logged}");
    }

    /// An unlock against a store that fails with free text.
    async fn store_other_error() -> Response {
        let s = setup();
        struct Failing;
        #[async_trait]
        impl SecretStore for Failing {
            async fn ping(&self) -> Result<(), StoreError> {
                Ok(())
            }
            async fn unlock(&self, _: &Secret) -> Result<Box<dyn UnlockedStore>, StoreError> {
                Err(StoreError::Other("bad gateway at https://vault.test/api?code=abc123".into()))
            }
        }
        let b = Broker::new(Arc::new(Failing), Arc::new(browser()), allowlist(s.consumer.to_str().unwrap(), s.user_built.to_str().unwrap()), vec![0]);
        b.handle(&terminal(), unlock_req(MASTER)).await
    }

    /// The socket, with this process's real peer credentials and chain.
    /// Only the socket file appears in the socket's directory; the fakes
    /// write nothing. The real store and browser are not built and need
    /// their own check (review T5).
    #[tokio::test]
    async fn socket_round_trip_with_peer_credentials() {
        let s = setup();
        let me = unsafe { libc::getuid() };
        let dir = tempfile::tempdir().unwrap();
        let sock = dir.path().join("broker.sock");
        let listener = crate::broker::server::bind(&sock, 0o600).unwrap();
        // This test process is the workspace user.
        let mut list = allowlist(s.consumer.to_str().unwrap(), s.user_built.to_str().unwrap());
        list.client_uids = vec![me];
        list.operator_uid = me.wrapping_add(1);
        let broker = Arc::new(Broker::new(Arc::new(s.store.clone()), Arc::new(browser()), list, vec![0]));
        let server = tokio::spawn(crate::broker::server::serve(listener, broker, Arc::new(crate::broker::peer::SystemProcessInfo)));
        let st = crate::broker::client::request(&sock, &OutRequest::Status).await.unwrap();
        assert!(st.ok && !st.state.unwrap().unlocked);
        let r = crate::broker::client::request(&sock, &OutRequest::Login { reference: "site", limit_ms: None }).await.unwrap();
        assert_eq!(r.error.as_deref(), Some("locked"));
        // Unknown fields are refused at the socket.
        let r = raw(&sock, r#"{"verb":"login","reference":"site","url":"https://evil.test/"}"#).await;
        assert_eq!(r.error.as_deref(), Some("bad_request"));
        assert!(!r.message.unwrap().contains("evil"));
        // The value verb and the unlock from the workspace user.
        let r = crate::broker::client::request(&sock, &OutRequest::Value { reference: "backup-key" }).await.unwrap();
        assert_eq!(r.error.as_deref(), Some("not_allowed"));
        let r = crate::broker::client::request(&sock, &OutRequest::Unlock { master: MASTER }).await.unwrap();
        assert_eq!(r.error.as_deref(), Some("not_allowed"));
        // An oversized request.
        let r = raw(&sock, &format!(r#"{{"verb":"login","reference":"{}"}}"#, "x".repeat(20_000))).await;
        assert_eq!(r.error.as_deref(), Some("bad_request"));
        let names: Vec<_> = std::fs::read_dir(dir.path()).unwrap().flatten().map(|e| e.file_name()).collect();
        assert_eq!(names, vec![std::ffi::OsString::from("broker.sock")]);
        server.abort();
    }

    /// Review M2: the unlock client checks whose socket it talks to before
    /// it sends the master password, and refuses to run from a binary or
    /// as a user the workspace user controls.
    #[tokio::test]
    async fn the_unlock_client_sends_nothing_to_a_socket_that_is_not_the_brokers() {
        use tokio::io::AsyncReadExt;
        let me = unsafe { libc::getuid() };
        let dir = tempfile::tempdir().unwrap();
        let sock = dir.path().join("broker.sock");
        let listener = tokio::net::UnixListener::bind(&sock).unwrap();
        // A socket the calling user owns is not the broker's.
        let err = crate::broker::client::broker_uid(&sock).unwrap_err().to_string();
        assert!(err.contains("its own OS user"), "{err}");
        // A peer that runs as another uid than expected gets nothing.
        let reader = tokio::spawn(async move {
            let (mut st, _) = listener.accept().await.unwrap();
            let mut got = Vec::new();
            st.read_to_end(&mut got).await.unwrap();
            got
        });
        let err = crate::broker::client::request_to_broker(&sock, me.wrapping_add(1), &OutRequest::Unlock { master: MASTER }).await.unwrap_err();
        assert!(err.to_string().contains("not as the broker's user"), "{err}");
        assert_eq!(reader.await.unwrap(), Vec::<u8>::new(), "bytes reached the socket");
        // The test binary is the workspace user's own build: refused before
        // the prompt.
        let exe = std::env::current_exe().unwrap();
        let err = crate::cmd::broker::unlock_preflight(&exe, me, std::path::Path::new("/nonexistent"), &sock).unwrap_err();
        assert!(format!("{err:#}").contains("root-owned copy"), "{err:#}");
        // A root-owned binary, but the socket is the caller's own.
        let err = crate::cmd::broker::unlock_preflight(&root_owned_exe(), me, std::path::Path::new("/nonexistent"), &sock).unwrap_err();
        assert!(format!("{err:#}").contains("its own OS user"), "{err:#}");
    }

    async fn raw(sock: &std::path::Path, line: &str) -> Response {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
        let mut st = tokio::net::UnixStream::connect(sock).await.unwrap();
        let _ = st.write_all(format!("{line}\n").as_bytes()).await;
        let mut out = String::new();
        BufReader::new(st).read_line(&mut out).await.unwrap();
        serde_json::from_str(&out).unwrap()
    }

    const HARDEN_CHILD: &str = "NUCLEUS_TEST_HARDEN_CHILD";

    /// Review T1: `harden()` itself, in a child process (it refuses
    /// debuggers for the rest of the process): core limit 0 soft and hard,
    /// and on Linux not dumpable.
    #[test]
    fn hardening_sets_no_core_dumps() {
        if std::env::var_os(HARDEN_CHILD).is_some() {
            crate::broker::harden::harden().unwrap();
            let mut r = libc::rlimit { rlim_cur: 1, rlim_max: 1 };
            unsafe { libc::getrlimit(libc::RLIMIT_CORE, &mut r) };
            assert_eq!((r.rlim_cur, r.rlim_max), (0, 0));
            #[cfg(target_os = "linux")]
            assert_eq!(unsafe { libc::prctl(libc::PR_GET_DUMPABLE, 0, 0, 0, 0) }, 0);
            return;
        }
        let out = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "broker::testing::tests::hardening_sets_no_core_dumps", "--nocapture", "--test-threads=1"])
            .env(HARDEN_CHILD, "1")
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert!(out.status.success(), "{stdout}\n{}", String::from_utf8_lossy(&out.stderr));
        assert!(stdout.contains("1 passed"), "the child did not run the check: {stdout}");
    }
}
