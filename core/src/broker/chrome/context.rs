//! One login's browser context over CDP (ADR-045 §3): the
//! [`BrowserContext`] the login procedure ([`crate::broker::login`]) runs on.
//!
//! **The guard.** A task owns the event stream and acts on two events
//! without waiting for anything else:
//!
//! - `Target.attachedToTarget`: the browser auto-attaches every new target
//!   (pages, frames in other processes, workers, service workers) paused
//!   before it runs (`waitForDebuggerOnStart`). The guard enables request
//!   interception (`Fetch.enable`, every URL, request stage) in that target,
//!   asks it to auto-attach its own children the same way, and only then
//!   lets it run. No target runs a request before its interception is on: a
//!   target whose interception fails, and a target of a type that cannot be
//!   armed (worklets, `other`), stays paused. One exception, checked on
//!   Chrome on the Mac (`real_tests::real_browser_arms_and_runs_a_worker`):
//!   a dedicated worker has no `Fetch` domain, and its requests are paused
//!   by the interception of the frame that started it. A dedicated worker
//!   attached from an armed page or frame session therefore runs without
//!   its own `Fetch.enable`; one started by another worker (whose own
//!   interception could not be turned on) stays paused. The egress proxy
//!   ([`super::proxy`]) is a second layer under all of them.
//! - `Fetch.requestPaused`: every request of every attached target, every
//!   redirect hop included, stops here. A URL whose origin is not one of the
//!   reference's permitted origins is failed (`Fetch.failRequest`) before it
//!   is sent, and recorded. Before [`BrowserContext::restrict_requests`]
//!   the permitted list is empty, so everything is failed (fail closed).
//!
//! The guard also records every URL the top frame of the login page was at
//! (document requests of the top frame, blocked ones included, and every
//! committed top-frame navigation) and whether that frame is loading, which
//! is how navigations and submits are followed.
//!
//! **Frames and fields.** Every function the broker runs in a frame runs in
//! an isolated world of that frame ([`super::scripts`]). Fields are found in
//! every frame, those in other processes included, and reported with the
//! URL of every frame from the top frame to theirs.

use super::cdp::{Cdp, Event, SECRET_SLOT};
use super::scripts;
use crate::broker::browser::{BrowserContext, BrowserError, Field, FieldHandle, Submitted};
use crate::broker::origin::{HttpsOrigin, permitted};
use crate::broker::secret::Secret;
use crate::broker::storage_state::{Cookie, OriginState, StorageState};
use async_trait::async_trait;
use serde_json::{Value, json};
use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::sync::mpsc;
use url::Url;

/// A navigation has settled when the top frame is not loading and nothing
/// happened for this long.
pub const QUIET: Duration = Duration::from_millis(750);
/// Longest wait for a navigation or a submit to settle.
pub const SETTLE_TIMEOUT: Duration = Duration::from_secs(45);
const POLL: Duration = Duration::from_millis(50);
const WORLD: &str = "nucleus-broker";
/// The login page's viewport while the live view shows it (CSS pixels).
pub const LIVE_WIDTH: u32 = 1280;
pub const LIVE_HEIGHT: u32 = 800;
/// How often the live view checks the page between frames (review H2).
const LIVE_CHECK: Duration = Duration::from_millis(250);

#[derive(Default)]
struct Guard {
    permitted: Vec<HttpsOrigin>,
    /// session id → (target id, target type)
    sessions: HashMap<String, (String, String)>,
    /// Sessions whose interception is on and that were let run.
    ready: Vec<String>,
    main_target: Option<String>,
    blocked: Vec<Url>,
    /// Every URL the top frame of the main page was at, in order.
    nav: Vec<Url>,
    loading: bool,
    last_activity: Option<Instant>,
    /// The broker's own commands that failed in the guard (shown in errors).
    errors: Vec<String>,
    /// Types of targets kept paused because they cannot be armed.
    held: Vec<String>,
    /// The live view (ADR-045 §6): the newest screencast frame of the main
    /// page, and a wake-up for readers waiting for one.
    frame: Option<crate::broker::protocol::Frame>,
    frames: Arc<tokio::sync::Notify>,
}

impl Guard {
    fn activity(&mut self) {
        self.last_activity = Some(Instant::now());
    }
    fn push_nav(&mut self, u: Url) {
        if self.nav.last() != Some(&u) {
            self.nav.push(u);
        }
        self.activity();
    }
    fn main_session(&self) -> Option<String> {
        let main = self.main_target.as_ref()?;
        self.sessions.iter().find(|(_, (t, _))| t == main).map(|(s, _)| s.clone())
    }
}

/// The request patterns of the interception: every URL at the request
/// stage (redirect hops arrive as new requests).
fn fetch_patterns() -> Value {
    json!({ "patterns": [ { "urlPattern": "*", "requestStage": "Request" } ] })
}

/// Set up one auto-attached target: interception first, then its own
/// auto-attach, then let it run. A target of a type that cannot be armed
/// (worklets, `other`, anything not listed) is never let run (review L3):
/// it stays paused until the context closes.
///
/// `parent` is the session the target was attached from (`None` for a
/// browser-level attach).
async fn arm(cdp: Arc<Cdp>, guard: Arc<Mutex<Guard>>, session: String, ty: String, waiting: bool, parent: Option<String>) {
    let frame = matches!(ty.as_str(), "page" | "iframe");
    let worker = matches!(ty.as_str(), "worker" | "shared_worker" | "service_worker");
    if !frame && !worker {
        guard.lock().unwrap().held.push(ty);
        return;
    }
    let mut errs = Vec::new();
    if let Err(e) = cdp.send("Fetch.enable", fetch_patterns(), Some(&session)).await {
        if !(ty == "worker" && armed_frame(&guard, parent.as_deref())) {
            errs.push(format!("Fetch.enable on a {ty}: {e}"));
        }
    }
    let mut steps = Vec::new();
    if frame {
        steps.push(("Page.enable", json!({})));
        steps.push(("Page.setLifecycleEventsEnabled", json!({ "enabled": true })));
    }
    // Workers start nested workers too: those are attached paused the same way.
    steps.push(("Target.setAutoAttach", json!({ "autoAttach": true, "waitForDebuggerOnStart": true, "flatten": true })));
    if errs.is_empty() {
        for (m, p) in steps {
            if let Err(e) = cdp.send(m, p, Some(&session)).await {
                errs.push(format!("{m} on a {ty}: {e}"));
            }
        }
    }
    let ok = errs.is_empty();
    {
        let mut g = guard.lock().unwrap();
        g.errors.extend(errs);
        if ok {
            g.ready.push(session.clone());
        }
    }
    // A target whose interception could not be turned on never runs; the
    // login fails when the page does not load.
    if ok && waiting {
        let _ = cdp.send("Runtime.runIfWaitingForDebugger", json!({}), Some(&session)).await;
    }
}

/// `session` is a page or frame session whose interception is on.
fn armed_frame(guard: &Mutex<Guard>, session: Option<&str>) -> bool {
    let Some(s) = session else { return false };
    let g = guard.lock().unwrap();
    g.ready.iter().any(|r| r == s) && g.sessions.get(s).is_some_and(|(_, t)| t == "page" || t == "iframe")
}

fn handle_event(cdp: &Arc<Cdp>, guard: &Arc<Mutex<Guard>>, ev: Event) {
    let p = &ev.params;
    match ev.method.as_str() {
        "Target.attachedToTarget" => {
            let Some(session) = p["sessionId"].as_str().map(str::to_string) else { return };
            let target = p["targetInfo"]["targetId"].as_str().unwrap_or_default().to_string();
            let ty = p["targetInfo"]["type"].as_str().unwrap_or_default().to_string();
            let waiting = p["waitingForDebugger"].as_bool().unwrap_or(false);
            guard.lock().unwrap().sessions.insert(session.clone(), (target, ty.clone()));
            tokio::spawn(arm(cdp.clone(), guard.clone(), session, ty, waiting, ev.session.clone()));
        }
        "Target.detachedFromTarget" => {
            if let Some(s) = p["sessionId"].as_str() {
                let mut g = guard.lock().unwrap();
                g.sessions.remove(s);
                g.ready.retain(|r| r != s);
            }
        }
        "Fetch.requestPaused" => {
            let id = p["requestId"].as_str().unwrap_or_default().to_string();
            let url = Url::parse(p["request"]["url"].as_str().unwrap_or_default()).ok();
            let mut g = guard.lock().unwrap();
            let allowed = url.as_ref().is_some_and(|u| permitted(u, &g.permitted));
            // A top-frame document request of the main page is a navigation
            // step, allowed or not.
            let main = g.main_target.clone();
            let is_main_session = ev.session.as_ref().and_then(|s| g.sessions.get(s)).is_some_and(|(t, _)| Some(t) == main.as_ref());
            if is_main_session && p["resourceType"] == "Document" && p["frameId"].as_str() == main.as_deref() {
                if let Some(u) = url.clone() {
                    g.push_nav(u);
                }
            }
            if allowed {
                cdp.send_nowait("Fetch.continueRequest", json!({ "requestId": id }), ev.session.as_deref());
            } else {
                if let Some(u) = url {
                    g.blocked.push(u);
                }
                cdp.send_nowait("Fetch.failRequest", json!({ "requestId": id, "errorReason": "BlockedByClient" }), ev.session.as_deref());
            }
        }
        "Page.frameNavigated" => {
            let mut g = guard.lock().unwrap();
            if p["frame"]["parentId"].is_null() && ev.session.is_some() && ev.session == g.main_session() {
                if let Ok(u) = Url::parse(p["frame"]["url"].as_str().unwrap_or_default()) {
                    g.push_nav(u);
                }
            }
        }
        "Page.screencastFrame" => {
            // Frames of the main page only; each is acknowledged, or the
            // browser stops sending.
            let mut g = guard.lock().unwrap();
            if ev.session.is_none() || ev.session != g.main_session() {
                return;
            }
            cdp.send_nowait("Page.screencastFrameAck", json!({ "sessionId": p["sessionId"].clone() }), ev.session.as_deref());
            let Some(data) = p["data"].as_str() else { return };
            let seq = g.frame.as_ref().map(|f| f.seq).unwrap_or(0) + 1;
            let dim = |k: &str| p["metadata"][k].as_f64().filter(|v| v.is_finite() && *v > 0.0).map(|v| v.round() as u32);
            g.frame = Some(crate::broker::protocol::Frame {
                seq,
                jpeg: data.to_string(),
                width: dim("deviceWidth").unwrap_or(LIVE_WIDTH),
                height: dim("deviceHeight").unwrap_or(LIVE_HEIGHT),
            });
            g.frames.notify_waiters();
        }
        "Page.frameStartedLoading" | "Page.frameStoppedLoading" | "Page.loadEventFired" | "Page.lifecycleEvent" => {
            let mut g = guard.lock().unwrap();
            if ev.session != g.main_session() {
                return;
            }
            let main_frame = p["frameId"].as_str() == g.main_target.as_deref();
            match ev.method.as_str() {
                "Page.frameStartedLoading" if main_frame => g.loading = true,
                "Page.frameStoppedLoading" if main_frame => g.loading = false,
                _ => {}
            }
            g.activity();
        }
        _ => {}
    }
}

/// A field found in a frame.
struct Found {
    session: String,
    object: String,
}

/// The process behind a context: the real browser ([`super::ChromeBrowser`]);
/// the tests' scripted peer has none.
pub trait BrowserProcess: Send {
    /// The process has exited.
    fn exited(&mut self) -> bool;
    /// Kill the process if it is still there, wait for it, and remove what
    /// it leaves behind.
    fn finish(self: Box<Self>);
}

pub struct CdpContext {
    cdp: Arc<Cdp>,
    guard: Arc<Mutex<Guard>>,
    browser_context: String,
    main_target: String,
    handles: Vec<Found>,
    /// The browser process, the proxy and the profile directory of a real
    /// browser, ended when the context closes.
    process: Mutex<Option<Box<dyn BrowserProcess>>>,
    /// The egress proxy's permitted list, set with the interception's.
    proxy_permitted: Option<Arc<Mutex<Vec<HttpsOrigin>>>>,
}

fn err(e: impl std::fmt::Display) -> BrowserError {
    BrowserError(e.to_string())
}

/// Every frame: id → (url, parent id, session that owns it).
type Frames = BTreeMap<String, (String, Option<String>, String)>;

async fn frames_of(cdp: &Cdp, guard: &Mutex<Guard>) -> Result<Frames, BrowserError> {
    fn walk(node: &Value, session: &str, out: &mut Frames) {
        let f = &node["frame"];
        if let Some(id) = f["id"].as_str() {
            let parent = f["parentId"].as_str().map(str::to_string).or_else(|| out.get(id).and_then(|e| e.1.clone()));
            out.insert(id.to_string(), (f["url"].as_str().unwrap_or_default().to_string(), parent, session.to_string()));
        }
        for c in node["childFrames"].as_array().into_iter().flatten() {
            walk(c, session, out);
        }
    }
    let main = guard.lock().unwrap().main_session().ok_or_else(|| err("the login page is gone"))?;
    let mut out = BTreeMap::new();
    let tree = cdp.send("Page.getFrameTree", json!({}), Some(&main)).await.map_err(err)?;
    walk(&tree["frameTree"], &main, &mut out);
    let children: Vec<String> = {
        let g = guard.lock().unwrap();
        g.sessions.iter().filter(|(s, (_, ty))| ty == "iframe" && g.ready.contains(s)).map(|(s, _)| s.clone()).collect()
    };
    for s in children {
        // A frame in another process: its own tree overrides the entry
        // its parent process reported (URL), and keeps that parent.
        if let Ok(tree) = cdp.send("Page.getFrameTree", json!({}), Some(&s)).await {
            walk(&tree["frameTree"], &s, &mut out);
        }
    }
    Ok(out)
}

async fn world_of(cdp: &Cdp, session: &str, frame: &str) -> Result<i64, BrowserError> {
    let r = cdp
        .send("Page.createIsolatedWorld", json!({ "frameId": frame, "worldName": WORLD, "grantUniveralAccess": false }), Some(session))
        .await
        .map_err(err)?;
    r["executionContextId"].as_i64().ok_or_else(|| err("no isolated world"))
}

/// The closed shadow roots in the documents `session` owns, by frame id
/// (review H1: a script cannot reach them; the DOM domain can, with
/// `pierce`). `top` is the session's own frame. User-agent shadow roots
/// (the inside of an `input`) are left out: the field's value covers them.
async fn closed_roots(cdp: &Cdp, session: &str, top: &str) -> Result<HashMap<String, Vec<i64>>, BrowserError> {
    let doc = cdp.send("DOM.getDocument", json!({ "depth": -1, "pierce": true }), Some(session)).await.map_err(err)?;
    let mut out: HashMap<String, Vec<i64>> = HashMap::new();
    let mut stack: Vec<(&Value, String)> = vec![(&doc["root"], top.to_string())];
    while let Some((n, frame)) = stack.pop() {
        if n["shadowRootType"] == "closed" {
            let id = n["backendNodeId"].as_i64().ok_or_else(|| err("a closed shadow root without a node id"))?;
            out.entry(frame.clone()).or_default().push(id);
        }
        for c in n["children"].as_array().into_iter().flatten().chain(n["shadowRoots"].as_array().into_iter().flatten()) {
            stack.push((c, frame.clone()));
        }
        if n["contentDocument"].is_object() {
            let inner = n["frameId"].as_str().ok_or_else(|| err("a frame document without a frame id"))?;
            stack.push((&n["contentDocument"], inner.to_string()));
        }
    }
    Ok(out)
}

/// Run the live view's guard ([`scripts::CLEAR_PASSWORDS`]) in every frame
/// with `mode` (`start` or `check`); returns the sum of what the frames
/// report (above 0: the password showed). A frame or a closed shadow root
/// that cannot be reached is an error: the caller fails closed.
async fn guard_frames(cdp: &Cdp, guard: &Mutex<Guard>, secret: &str, mode: &str) -> Result<i64, BrowserError> {
    const GROUP: &str = "nucleus-live-guard";
    let frames = frames_of(cdp, guard).await?;
    let mut roots: HashMap<String, Vec<i64>> = HashMap::new();
    let sessions: std::collections::BTreeSet<&String> = frames.values().map(|(_, _, s)| s).collect();
    for session in sessions {
        let top = guard.lock().unwrap().sessions.get(session).map(|(t, _)| t.clone()).ok_or_else(|| err("a frame's session is gone"))?;
        for (frame, ids) in closed_roots(cdp, session, &top).await? {
            if !frames.contains_key(&frame) {
                return Err(err("a closed shadow root in a frame the broker does not know"));
            }
            roots.entry(frame).or_default().extend(ids);
        }
    }
    let mut total = 0i64;
    for (id, (_, _, session)) in &frames {
        let ctx = world_of(cdp, session, id).await?;
        let mut args = vec![json!({ "value": SECRET_SLOT }), json!({ "value": mode })];
        for backend in roots.get(id).into_iter().flatten() {
            let r = cdp
                .send("DOM.resolveNode", json!({ "backendNodeId": backend, "executionContextId": ctx, "objectGroup": GROUP }), Some(session))
                .await
                .map_err(err)?;
            let obj = r["object"]["objectId"].as_str().ok_or_else(|| err("a closed shadow root could not be resolved"))?;
            args.push(json!({ "objectId": obj }));
        }
        let r = cdp
            .send_secret(
                "Runtime.callFunctionOn",
                json!({ "functionDeclaration": scripts::CLEAR_PASSWORDS, "executionContextId": ctx, "arguments": args, "returnByValue": true }),
                Some(session),
                secret,
            )
            .await;
        let _ = cdp.send("Runtime.releaseObjectGroup", json!({ "objectGroup": GROUP }), Some(session)).await;
        match r.ok().filter(|r| r.get("exceptionDetails").is_none()).and_then(|r| r["result"]["value"].as_i64()) {
            Some(n) => total += n,
            None => return Err(err("the password fields could not be checked")),
        }
    }
    Ok(total)
}

impl CdpContext {
    /// Open a new browser context with one page on `cdp`. The browser-level
    /// auto-attach is set first, so the page (and everything after it) is
    /// armed before it runs.
    pub async fn open(
        cdp: Arc<Cdp>,
        mut events: mpsc::UnboundedReceiver<Event>,
        proxy_permitted: Option<Arc<Mutex<Vec<HttpsOrigin>>>>,
        process: Option<Box<dyn BrowserProcess>>,
    ) -> Result<Self, BrowserError> {
        let guard = Arc::new(Mutex::new(Guard::default()));
        {
            let (cdp, guard) = (cdp.clone(), guard.clone());
            tokio::spawn(async move {
                while let Some(ev) = events.recv().await {
                    handle_event(&cdp, &guard, ev);
                }
            });
        }
        let mut ctx = Self {
            cdp: cdp.clone(),
            guard: guard.clone(),
            browser_context: String::new(),
            main_target: String::new(),
            handles: Vec::new(),
            process: Mutex::new(process),
            proxy_permitted,
        };
        let r = async {
            cdp.send(
                "Target.setAutoAttach",
                json!({ "autoAttach": true, "waitForDebuggerOnStart": true, "flatten": true,
                        "filter": [ { "type": "page" }, { "type": "iframe" }, { "type": "worker" },
                                    { "type": "shared_worker" }, { "type": "service_worker" } ] }),
                None,
            )
            .await
            .map_err(err)?;
            let bc = cdp.send("Target.createBrowserContext", json!({ "disposeOnDetach": true }), None).await.map_err(err)?;
            ctx.browser_context = bc["browserContextId"].as_str().ok_or_else(|| err("no browser context id"))?.to_string();
            // No page of the login can save a file (review L4).
            cdp.send("Browser.setDownloadBehavior", json!({ "behavior": "deny", "browserContextId": ctx.browser_context }), None)
                .await
                .map_err(err)?;
            let t = cdp
                .send("Target.createTarget", json!({ "url": "about:blank", "browserContextId": ctx.browser_context }), None)
                .await
                .map_err(err)?;
            ctx.main_target = t["targetId"].as_str().ok_or_else(|| err("no target id"))?.to_string();
            guard.lock().unwrap().main_target = Some(ctx.main_target.clone());
            // Wait until the page is attached and armed.
            let deadline = Instant::now() + Duration::from_secs(10);
            loop {
                {
                    let g = guard.lock().unwrap();
                    if let Some(s) = g.main_session() {
                        if g.ready.contains(&s) {
                            break;
                        }
                    }
                    if !g.errors.is_empty() {
                        return Err(err(g.errors.join("; ")));
                    }
                }
                if Instant::now() > deadline {
                    return Err(err("the login page was not attached"));
                }
                tokio::time::sleep(POLL).await;
            }
            Ok(())
        }
        .await;
        match r {
            Ok(()) => Ok(ctx),
            Err(e) => {
                Box::new(ctx).close().await;
                Err(e)
            }
        }
    }

    fn main_session(&self) -> Result<String, BrowserError> {
        self.guard.lock().unwrap().main_session().ok_or_else(|| err("the login page is gone"))
    }

    fn nav_mark(&self) -> usize {
        self.guard.lock().unwrap().nav.len()
    }

    /// Wait until the top frame is not loading and quiet; return the
    /// top-frame URLs since `mark`. `grace`: how long to wait for a
    /// navigation to start at all (after a submit).
    async fn settle(&self, mark: usize, grace: Duration) -> Result<Vec<Url>, BrowserError> {
        let start = Instant::now();
        {
            self.guard.lock().unwrap().activity();
        }
        loop {
            tokio::time::sleep(POLL).await;
            let g = self.guard.lock().unwrap();
            let quiet = g.last_activity.map(|t| t.elapsed() >= QUIET).unwrap_or(true);
            if !g.loading && quiet && start.elapsed() >= grace {
                return Ok(g.nav[mark.min(g.nav.len())..].to_vec());
            }
            if start.elapsed() > SETTLE_TIMEOUT {
                return Err(err("the page did not settle in time"));
            }
        }
    }

    /// Every frame: id → (url, parent id, session that owns it).
    async fn frames(&self) -> Result<Frames, BrowserError> {
        frames_of(&self.cdp, &self.guard).await
    }

    /// The URLs from the top frame to `frame`.
    fn chain(frames: &Frames, frame: &str) -> Vec<Url> {
        let mut out = Vec::new();
        let mut cur = Some(frame.to_string());
        let mut seen = 0;
        while let Some(id) = cur {
            seen += 1;
            if seen > 64 {
                return Vec::new();
            }
            let Some((url, parent, _)) = frames.get(&id) else { return Vec::new() };
            // An unparsable URL (an empty one) makes the chain fail the check.
            out.push(Url::parse(url).unwrap_or_else(|_| Url::parse("about:invalid").unwrap()));
            cur = parent.clone();
        }
        out.reverse();
        out
    }

    async fn world(&self, session: &str, frame: &str) -> Result<i64, BrowserError> {
        world_of(&self.cdp, session, frame).await
    }

    async fn call(&self, h: &FieldHandle, function: &str, args: Value) -> Result<Value, BrowserError> {
        self.call_with(h, function, args, None).await
    }

    /// [`Self::call`] with `args` holding [`SECRET_SLOT`] once, replaced by
    /// `secret` only in the message bytes.
    async fn call_secret(&self, h: &FieldHandle, function: &str, args: Value, secret: &str) -> Result<Value, BrowserError> {
        self.call_with(h, function, args, Some(secret)).await
    }

    async fn call_with(&self, h: &FieldHandle, function: &str, args: Value, secret: Option<&str>) -> Result<Value, BrowserError> {
        let f = h.id.parse::<usize>().ok().and_then(|i| self.handles.get(i)).ok_or_else(|| err("unknown field handle"))?;
        let params = json!({ "objectId": f.object, "functionDeclaration": function, "arguments": args, "returnByValue": true, "awaitPromise": false });
        let r = match secret {
            Some(v) => self.cdp.send_secret("Runtime.callFunctionOn", params, Some(&f.session), v).await,
            None => self.cdp.send("Runtime.callFunctionOn", params, Some(&f.session)).await,
        }
        .map_err(err)?;
        if r.get("exceptionDetails").is_some() {
            return Err(err("a broker function threw in the page"));
        }
        Ok(r["result"]["value"].clone())
    }

    fn permitted_list(&self) -> Vec<HttpsOrigin> {
        self.guard.lock().unwrap().permitted.clone()
    }
}

#[async_trait]
impl BrowserContext for CdpContext {
    async fn restrict_requests(&mut self, permitted: &[HttpsOrigin]) -> Result<(), BrowserError> {
        if let Some(p) = &self.proxy_permitted {
            *p.lock().unwrap() = permitted.to_vec();
        }
        self.guard.lock().unwrap().permitted = permitted.to_vec();
        Ok(())
    }

    async fn blocked_requests(&mut self) -> Result<Vec<Url>, BrowserError> {
        Ok(self.guard.lock().unwrap().blocked.clone())
    }

    async fn navigate(&mut self, url: &Url) -> Result<Vec<Url>, BrowserError> {
        let main = self.main_session()?;
        let mark = self.nav_mark();
        {
            let mut g = self.guard.lock().unwrap();
            g.loading = true;
        }
        // A navigation the guard blocks answers with an error text; the
        // blocked URL is in the list already.
        let r = self.cdp.send("Page.navigate", json!({ "url": url.as_str() }), Some(&main)).await.map_err(err)?;
        if r["errorText"].is_string() {
            self.guard.lock().unwrap().loading = false;
        }
        let mut urls = self.settle(mark, QUIET).await?;
        if urls.first() != Some(url) {
            urls.insert(0, url.clone());
        }
        Ok(urls)
    }

    async fn current_url(&mut self) -> Result<Url, BrowserError> {
        let main = self.main_session()?;
        let tree = self.cdp.send("Page.getFrameTree", json!({}), Some(&main)).await.map_err(err)?;
        Url::parse(tree["frameTree"]["frame"]["url"].as_str().unwrap_or_default()).map_err(err)
    }

    async fn find(&mut self, field: Field) -> Result<Option<FieldHandle>, BrowserError> {
        let kind = match field {
            Field::Username => "username",
            Field::Password => "password",
            Field::OneTimeCode => "otp",
        };
        let frames = self.frames().await?;
        // Top frame first, then the others in tree order.
        let mut order: Vec<&String> = frames.keys().collect();
        order.sort_by_key(|id| Self::chain(&frames, id).len());
        for id in order {
            let (_, _, session) = &frames[id];
            let Ok(ctx) = self.world(session, id).await else { continue };
            let r = self
                .cdp
                .send(
                    "Runtime.evaluate",
                    json!({ "expression": scripts::FIND.replace("__KIND__", kind), "contextId": ctx, "returnByValue": false }),
                    Some(session),
                )
                .await
                .map_err(err)?;
            if let (Some("node"), Some(obj)) = (r["result"]["subtype"].as_str(), r["result"]["objectId"].as_str()) {
                self.handles.push(Found { session: session.clone(), object: obj.to_string() });
                return Ok(Some(FieldHandle { field, frames: Self::chain(&frames, id), id: (self.handles.len() - 1).to_string() }));
            }
        }
        Ok(None)
    }

    async fn fill(&mut self, h: &FieldHandle, value: &Secret) -> Result<(), BrowserError> {
        let origins: Vec<String> = self.permitted_list().iter().map(|o| o.serialize()).collect();
        // Review L5: the value reaches only the zeroed message bytes.
        let r = self.call_secret(h, scripts::FILL, json!([ { "value": SECRET_SLOT }, { "value": origins } ]), value.expose()).await;
        match r?.as_str() {
            Some("ok") => Ok(()),
            Some("origin") => Err(err("the field's frame is not on a permitted origin")),
            _ => Err(err("the field is gone")),
        }
    }

    async fn submit_target(&mut self, h: &FieldHandle) -> Result<Url, BrowserError> {
        let v = self.call(h, &scripts::submit_target(), json!([])).await?;
        Url::parse(v.as_str().unwrap_or_default()).map_err(err)
    }

    async fn submit(&mut self, h: &FieldHandle, expected: &Url) -> Result<Submitted, BrowserError> {
        let mark = self.nav_mark();
        let v = self.call(h, &scripts::submit(), json!([ { "value": expected.as_str() } ])).await?;
        if let Some(changed) = v["changed"].as_str() {
            return Ok(Submitted::TargetChanged { target: Url::parse(changed).map_err(err)? });
        }
        if v["invalid"] == json!(true) {
            return Err(err("the form's own validation refused the typed values; nothing was sent"));
        }
        if v["sent"] != json!(true) {
            return Err(err("there is no form or button to submit"));
        }
        Ok(Submitted::Navigated(self.settle(mark, Duration::from_secs(2)).await?))
    }

    async fn storage_state(&mut self) -> Result<StorageState, BrowserError> {
        let r = self
            .cdp
            .send("Storage.getCookies", json!({ "browserContextId": self.browser_context }), None)
            .await
            .map_err(err)?;
        let cookies = r["cookies"]
            .as_array()
            .into_iter()
            .flatten()
            .map(|c| {
                let session = c["session"].as_bool().unwrap_or(false);
                let rest = json!({
                    "expires": if session { json!(-1) } else { c["expires"].clone() },
                    "httpOnly": c["httpOnly"].as_bool().unwrap_or(false),
                    "secure": c["secure"].as_bool().unwrap_or(false),
                    "sameSite": c["sameSite"].as_str().unwrap_or("Lax"),
                });
                Cookie {
                    name: c["name"].as_str().unwrap_or_default().into(),
                    value: c["value"].as_str().unwrap_or_default().into(),
                    domain: c["domain"].as_str().unwrap_or_default().into(),
                    path: c["path"].as_str().unwrap_or("/").into(),
                    rest: rest.as_object().cloned().unwrap_or_default(),
                }
            })
            .collect();
        // localStorage of every frame on a permitted origin.
        let permitted_now = self.permitted_list();
        let mut by_origin: BTreeMap<String, Vec<Value>> = BTreeMap::new();
        for (id, (url, _, session)) in self.frames().await? {
            let Ok(u) = Url::parse(&url) else { continue };
            if !permitted(&u, &permitted_now) {
                continue;
            }
            let origin = u.origin().ascii_serialization();
            if by_origin.contains_key(&origin) {
                continue;
            }
            let Ok(ctx) = self.world(&session, &id).await else { continue };
            let r = self
                .cdp
                .send("Runtime.evaluate", json!({ "expression": scripts::LOCAL_STORAGE, "contextId": ctx, "returnByValue": true }), Some(&session))
                .await
                .map_err(err)?;
            let items: Vec<Value> = r["result"]["value"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|kv| Some(json!({ "name": kv.get(0)?.as_str()?, "value": kv.get(1)?.as_str()? })))
                .collect();
            by_origin.insert(origin, items);
        }
        let origins = by_origin
            .into_iter()
            .map(|(origin, items)| OriginState { origin, rest: json!({ "localStorage": items }).as_object().cloned().unwrap_or_default() })
            .collect();
        Ok(StorageState { cookies, origins })
    }

    async fn live_view(&mut self, password: &Secret) -> Result<Arc<dyn crate::broker::browser::LiveView>, BrowserError> {
        let main = self.main_session()?;
        // Review M3, H1, H2: no frame may show the store's password. Every
        // frame's guard empties what shows it (fields of any type, in the
        // document and in every shadow root, and their `value`
        // attributes) and stays installed; a frame that cannot be checked,
        // a field the page fills again at once, or text that shows the
        // password refuses the live view. Every frame sent later is checked
        // again first ([`CdpLiveView::frame`]).
        let still_shown = guard_frames(&self.cdp, &self.guard, password.expose(), "start").await?;
        if still_shown > 0 {
            return Err(err("the held page still shows the password (a field it fills again, or its text); the live view would show it"));
        }
        let held = self.current_url().await?;
        self.cdp
            .send(
                "Emulation.setDeviceMetricsOverride",
                json!({ "width": LIVE_WIDTH, "height": LIVE_HEIGHT, "deviceScaleFactor": 1, "mobile": false }),
                Some(&main),
            )
            .await
            .map_err(err)?;
        self.cdp
            .send(
                "Page.startScreencast",
                json!({ "format": "jpeg", "quality": 70, "maxWidth": LIVE_WIDTH, "maxHeight": LIVE_HEIGHT, "everyNthFrame": 1 }),
                Some(&main),
            )
            .await
            .map_err(err)?;
        let frames = self.guard.lock().unwrap().frames.clone();
        let live = Arc::new(CdpLiveView {
            cdp: self.cdp.clone(),
            guard: self.guard.clone(),
            frames,
            held,
            password: Mutex::new(Some(zeroize::Zeroizing::new(password.expose().to_string()))),
            failure: Mutex::new(None),
            checking: tokio::sync::Mutex::new(()),
        });
        // Review H2: a sighting ends the live view even when the page draws
        // no new frame (the guard emptied the field before the paint).
        let weak = Arc::downgrade(&live);
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(LIVE_CHECK).await;
                let Some(live) = weak.upgrade() else { return };
                if !live.running() {
                    return;
                }
                let _one = live.checking.lock().await;
                if !live.running() {
                    return;
                }
                if let Err(reason) = live.check().await {
                    live.fail(reason).await;
                    return;
                }
            }
        });
        Ok(live)
    }

    async fn close(self: Box<Self>) {
        if !self.browser_context.is_empty() {
            let _ = self.cdp.send("Target.disposeBrowserContext", json!({ "browserContextId": self.browser_context }), None).await;
        }
        let closed = matches!(tokio::time::timeout(Duration::from_secs(5), self.cdp.send("Browser.close", json!({}), None)).await, Ok(Ok(_)));
        let p = self.process.lock().unwrap_or_else(|p| p.into_inner()).take();
        if let Some(mut p) = p {
            // A browser that answered Browser.close exits on its own and so
            // runs its own cleanup; it is killed only after EXIT_LIMIT.
            if closed {
                let deadline = Instant::now() + super::EXIT_LIMIT;
                while !p.exited() && Instant::now() < deadline {
                    tokio::time::sleep(Duration::from_millis(50)).await;
                }
            }
            p.finish();
        }
    }
}

/// A context dropped without [`BrowserContext::close`] (a panic in the
/// login) still ends its browser, its proxy and its profile (review L1).
impl Drop for CdpContext {
    fn drop(&mut self) {
        let p = self.process.get_mut().ok().and_then(Option::take);
        if let Some(p) = p {
            p.finish();
        }
    }
}

/// The live view of a held login page (ADR-045 §6): the screencast frames
/// the guard keeps, and input dispatched on the main page's own session,
/// the only target it addresses.
pub struct CdpLiveView {
    cdp: Arc<Cdp>,
    guard: Arc<Mutex<Guard>>,
    frames: Arc<tokio::sync::Notify>,
    /// The page the step was held on.
    held: Url,
    /// The item's password for the check before each frame (review H2);
    /// wiped when the live view stops or fails. Never sent anywhere but to
    /// the broker's isolated world of this context's own page.
    password: Mutex<Option<zeroize::Zeroizing<String>>>,
    /// Why the live view ended early: the page showed the password, or it
    /// could not be checked. No frame or input after it.
    failure: Mutex<Option<String>>,
    /// One check at a time.
    checking: tokio::sync::Mutex<()>,
}

/// The same document path: origin and path, without query or fragment (a
/// wrong code that reloads the code page keeps the step's input open).
fn same_path(a: &Url, b: &Url) -> bool {
    a.origin() == b.origin() && a.path() == b.path()
}

impl CdpLiveView {
    /// The top frame's last URL (committed or requested) is still the held
    /// page's path, and the live view did not fail.
    fn on_held(&self) -> bool {
        self.failure.lock().unwrap().is_none() && self.guard.lock().unwrap().nav.last().is_some_and(|u| same_path(u, &self.held))
    }

    /// Not stopped and not failed.
    fn running(&self) -> bool {
        self.failure.lock().unwrap().is_none() && self.password.lock().unwrap().is_some()
    }

    /// Check every frame of the page before a screencast frame is sent
    /// (review H2): nothing shows the password now, and the guard saw it
    /// nowhere since the live view started. A frame tree that changed
    /// during the check is checked once more; any other error fails.
    async fn check(&self) -> Result<(), String> {
        let password = self.password.lock().unwrap().clone().ok_or_else(|| "the live view ended".to_string())?;
        let mut r = guard_frames(&self.cdp, &self.guard, password.as_str(), "check").await;
        if r.is_err() {
            r = guard_frames(&self.cdp, &self.guard, password.as_str(), "check").await;
        }
        match r {
            Ok(0) => Ok(()),
            Ok(_) => Err("the page showed the password; the live view stopped".into()),
            Err(e) => Err(format!("the page could not be checked for the password ({}); the live view stopped", e.0)),
        }
    }

    /// End the live view for good: no more frames or input, the frame kept
    /// is dropped, the screencast stops, the password is wiped.
    async fn fail(&self, reason: String) {
        {
            let mut f = self.failure.lock().unwrap();
            if f.is_none() {
                *f = Some(reason);
            }
        }
        self.password.lock().unwrap().take();
        let main = {
            let mut g = self.guard.lock().unwrap();
            g.frame = None;
            g.main_session()
        };
        self.frames.notify_waiters();
        if let Some(main) = main {
            let _ = tokio::time::timeout(Duration::from_secs(5), self.cdp.send("Page.stopScreencast", json!({}), Some(&main))).await;
        }
    }
}

/// The Windows virtual key code CDP needs for a key's default action
/// (Enter submits, Backspace deletes): named keys, letters and digits.
fn virtual_key(key: &str, code: &str) -> Option<i64> {
    let named = match key {
        "Backspace" => 8,
        "Tab" => 9,
        "Enter" => 13,
        "Shift" => 16,
        "Control" => 17,
        "Alt" => 18,
        "Escape" => 27,
        " " => 32,
        "PageUp" => 33,
        "PageDown" => 34,
        "End" => 35,
        "Home" => 36,
        "ArrowLeft" => 37,
        "ArrowUp" => 38,
        "ArrowRight" => 39,
        "ArrowDown" => 40,
        "Delete" => 46,
        "Meta" => 91,
        _ => 0,
    };
    if named != 0 {
        return Some(named);
    }
    if let Some(c) = code.strip_prefix("Key").filter(|c| c.len() == 1) {
        return c.chars().next().map(|c| c.to_ascii_uppercase() as i64);
    }
    if let Some(d) = code.strip_prefix("Digit").filter(|d| d.len() == 1) {
        return d.chars().next().map(|c| c as i64);
    }
    None
}

/// One checked input event as a CDP command on the page.
pub fn input_command(ev: &crate::broker::protocol::InputEvent) -> (&'static str, Value) {
    use crate::broker::protocol::InputEvent;
    match ev {
        InputEvent::Mouse { action, x, y, button, clicks, delta_x, delta_y, modifiers } => {
            let ty = match action.as_str() {
                "down" => "mousePressed",
                "up" => "mouseReleased",
                "wheel" => "mouseWheel",
                _ => "mouseMoved",
            };
            let mut p = json!({ "type": ty, "x": x, "y": y, "modifiers": modifiers, "button": button.as_deref().unwrap_or("none") });
            if matches!(ty, "mousePressed" | "mouseReleased") {
                p["clickCount"] = json!((*clicks).max(1));
            }
            if ty == "mouseWheel" {
                p["deltaX"] = json!(delta_x);
                p["deltaY"] = json!(delta_y);
            }
            ("Input.dispatchMouseEvent", p)
        }
        InputEvent::Key { action, key, code, text, modifiers } => {
            let down = action == "down";
            let text = text.clone().or_else(|| (down && key == "Enter").then(|| "\r".to_string()));
            let ty = if !down {
                "keyUp"
            } else if text.is_some() {
                "keyDown"
            } else {
                "rawKeyDown"
            };
            let mut p = json!({ "type": ty, "key": key, "code": code, "modifiers": modifiers });
            if let Some(vk) = virtual_key(key, code) {
                p["windowsVirtualKeyCode"] = json!(vk);
            }
            if let (true, Some(t)) = (down, text) {
                p["text"] = json!(t.clone());
                p["unmodifiedText"] = json!(t);
            }
            ("Input.dispatchKeyEvent", p)
        }
        InputEvent::Text { text } => ("Input.insertText", json!({ "text": text })),
    }
}

#[async_trait]
impl crate::broker::browser::LiveView for CdpLiveView {
    async fn frame(&self, after: u64, wait: Duration) -> Option<crate::broker::protocol::Frame> {
        let deadline = tokio::time::Instant::now() + wait;
        loop {
            // Registered before the check, so a frame between the check and
            // the wait is not missed.
            let notified = self.frames.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if self.failure.lock().unwrap().is_some() {
                return None;
            }
            let newest = self.guard.lock().unwrap().frame.as_ref().filter(|f| f.seq > after).cloned();
            if let Some(f) = newest {
                // Review H2: the frame was taken before this check; a page
                // that showed the password when it was taken still shows
                // it, or its guard counted the sighting.
                let _one = self.checking.lock().await;
                if self.failure.lock().unwrap().is_some() {
                    return None;
                }
                return match self.check().await {
                    Ok(()) => Some(f),
                    Err(reason) => {
                        self.fail(reason).await;
                        None
                    }
                };
            }
            if tokio::time::timeout_at(deadline, notified).await.is_err() {
                return None;
            }
        }
    }

    async fn input(&self, events: &[crate::broker::protocol::InputEvent]) -> Result<(), BrowserError> {
        use crate::broker::protocol::InputEvent;
        // One check per batch: a batch that starts on the held page is
        // sent whole (its Enter may navigate); the next one is refused. A
        // failed live view takes no input.
        if !self.on_held() {
            return Err(err("the page moved on from the login step"));
        }
        let (main, (w, h)) = {
            let g = self.guard.lock().unwrap();
            (
                g.main_session().ok_or_else(|| err("the login page is gone"))?,
                // Review L5: before the first frame, the viewport set by
                // live_view bounds the clicks.
                g.frame.as_ref().map(|f| (f.width as f64, f.height as f64)).unwrap_or((LIVE_WIDTH as f64, LIVE_HEIGHT as f64)),
            )
        };
        for ev in events {
            ev.check().map_err(err)?;
            // A click lands inside the page's viewport or nowhere.
            if let InputEvent::Mouse { x, y, .. } = ev {
                if *x > w || *y > h {
                    return Err(err("a mouse event outside the page"));
                }
            }
            let (method, params) = input_command(ev);
            self.cdp.send(method, params, Some(&main)).await.map_err(err)?;
        }
        Ok(())
    }

    fn on_held_page(&self) -> bool {
        self.on_held()
    }

    fn failure(&self) -> Option<String> {
        self.failure.lock().unwrap().clone()
    }

    async fn stop(&self) {
        self.password.lock().unwrap().take();
        let main = self.guard.lock().unwrap().main_session();
        if let Some(main) = main {
            let _ = tokio::time::timeout(Duration::from_secs(5), self.cdp.send("Page.stopScreencast", json!({}), Some(&main))).await;
        }
    }
}
