//! A scripted DevTools-protocol peer standing in for Chrome in the tests
//! (this machine has no Chrome; the real-browser test is
//! [`super::real_tests`]).
//!
//! It speaks the protocol over an in-memory pipe the way Chrome does for
//! the parts the broker uses: browser-level auto-attach that pauses each
//! new target until `Runtime.runIfWaitingForDebugger`, `Fetch.requestPaused`
//! for every document and script request (redirect hops as new requests)
//! that waits for the broker's continue or fail, frame trees with
//! out-of-process frames on their own session, isolated worlds, and the
//! broker's page functions recognised by their marker comments. Pages are
//! scripted per URL; hostile behaviour (a script that sends the typed
//! password out, rewrites the form's destination, redirects) is part of the
//! script.

use super::cdp::{Cdp, Event};
use super::context::CdpContext;
use crate::broker::browser::{BrowserContext, BrowserError, LoginBrowser};
use async_trait::async_trait;
use serde_json::{Value, json};
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::sync::mpsc;

#[derive(Clone, Default)]
pub struct FPage {
    /// An HTTP redirect (302) to this URL.
    pub redirect: Option<String>,
    /// A 307 answer to a POST: the body is re-sent there.
    pub post_redirect: Option<String>,
    /// A script navigates the top frame here after the load.
    pub script_redirect: Option<String>,
    /// Fields: (kind `username`/`password`/`otp`, URL of the frame).
    pub fields: Vec<(&'static str, String)>,
    /// A child frame of the top frame: (URL, out of process).
    pub frame: Option<(String, bool)>,
    pub action: Option<String>,
    /// A page script rewrites the form's destination after the fill.
    pub action_after_fill: Option<String>,
    /// A page script sends the typed password here.
    pub exfil: Option<String>,
    /// A cookie this page sets: (domain, name).
    pub cookies: Vec<(String, String)>,
    pub local_storage: Vec<(String, String)>,
    /// Targets the page starts after its load, by type (`worker`,
    /// `worklet`, `other`), each attached paused on its own session from the
    /// page's session. `nested_worker` is a dedicated worker started by the
    /// first target (a worker): attached from that target's session.
    pub targets: Vec<&'static str>,
    /// The child frame navigates here right after the broker read the
    /// form's destination (a race between the check and the fill).
    pub frame_after_check: Option<String>,
    /// A second-step page: Enter in it posts what the operator typed here
    /// (the live view's input moves the page on).
    pub on_code: Option<String>,
    /// A single-page login: the values filled before the navigation to this
    /// page stay in its fields (a code field appears under a filled
    /// password field).
    pub keeps_filled: bool,
    /// The page shows the filled values in clear text ("show password"
    /// pressed): they appear in its screencast frames.
    pub shows_password: bool,
    /// A page script puts the password back into its field after the broker
    /// empties it.
    pub refills_password: bool,
    /// The page keeps the password in its own state and writes it back into
    /// the field on its next render, which the operator's first input in
    /// the live view causes (review H2).
    pub refills_on_input: bool,
}

#[derive(Default, Debug)]
pub struct Log {
    /// (frame URL, value) of every fill.
    pub fills: Vec<(String, String)>,
    /// (URL, body, blocked) of every request the page made.
    pub requests: Vec<(String, Vec<String>, bool)>,
    /// For each `runIfWaitingForDebugger`: (session, interception was on).
    pub runs: Vec<(String, bool)>,
    /// Sessions on which `Target.setAutoAttach` was sent.
    pub auto_attach: Vec<String>,
    pub closed: bool,
    /// Live view: (session, method, params) of every `Input.*` command.
    pub inputs: Vec<(String, String, Value)>,
    /// Live view: screencast starts, acknowledged frames, stops.
    pub screencast_started: usize,
    pub frame_acks: usize,
    pub screencast_stopped: usize,
    /// Password fields the broker emptied before the live view.
    pub cleared: usize,
}

#[derive(Clone, Default)]
pub struct FakeChrome {
    pub pages: HashMap<String, FPage>,
    pub log: Arc<Mutex<Log>>,
    /// Sessions whose `Fetch.enable` fails.
    pub fail_fetch_enable: Vec<String>,
}

impl FakeChrome {
    pub fn page(mut self, url: &str, p: FPage) -> Self {
        self.pages.insert(url.into(), p);
        self
    }

    pub fn log(&self) -> std::sync::MutexGuard<'_, Log> {
        self.log.lock().unwrap()
    }

    /// A connected protocol client and its event stream.
    pub fn connect(&self) -> (Arc<Cdp>, mpsc::UnboundedReceiver<Event>) {
        let (a, b) = tokio::io::duplex(1 << 20);
        let (ar, aw) = tokio::io::split(a);
        let (br, bw) = tokio::io::split(b);
        let peer = Peer { pages: self.pages.clone(), log: self.log.clone(), fail_fetch: self.fail_fetch_enable.clone(), ..Default::default() };
        tokio::spawn(peer.run(br, bw));
        Cdp::start(ar, aw)
    }
}

#[async_trait]
impl LoginBrowser for FakeChrome {
    async fn new_context(&self) -> Result<Box<dyn BrowserContext>, BrowserError> {
        let (cdp, events) = self.connect();
        Ok(Box::new(CdpContext::open(cdp, events, None, None).await?))
    }
}

/// A navigation waiting for the broker's decision on its request.
#[derive(Clone)]
struct Nav {
    url: String,
    body: Option<Vec<String>>,
    /// The `Page.navigate` command to answer when it ends.
    reply: Option<u64>,
}

enum Waiting {
    Nav(Nav),
    Other { url: String, body: Vec<String> },
}

#[derive(Default)]
struct Peer {
    pages: HashMap<String, FPage>,
    log: Arc<Mutex<Log>>,
    out: Vec<Value>,
    fetch_on: Vec<String>,
    current: String,
    waiting: HashMap<String, Waiting>,
    next_req: u64,
    worlds: HashMap<i64, String>,
    filled: Vec<String>,
    action_override: Option<String>,
    fail_fetch: Vec<String>,
    frame_override: Option<String>,
    /// The screencast runs; frames sent so far; text the operator typed.
    casting: bool,
    frames_sent: u64,
    typed: String,
    /// The password the live view's guard was given (`start`).
    guarded: String,
}

fn frame_of(object: &str) -> String {
    object.splitn(3, ':').nth(2).unwrap_or_default().to_string()
}

fn origin(u: &str) -> String {
    url::Url::parse(u).map(|u| u.origin().ascii_serialization()).unwrap_or_default()
}

impl Peer {
    fn page(&self) -> FPage {
        self.pages.get(&self.current).cloned().unwrap_or_default()
    }

    fn event(&mut self, method: &str, params: Value, session: Option<&str>) {
        let mut m = json!({ "method": method, "params": params });
        if let Some(s) = session {
            m["sessionId"] = json!(s);
        }
        self.out.push(m);
    }

    fn reply(&mut self, id: u64, result: Value) {
        self.out.push(json!({ "id": id, "result": result }));
    }

    /// Pause a request of the main page for the broker's decision.
    fn pause(&mut self, url: &str, ty: &str, w: Waiting) {
        self.next_req += 1;
        let id = format!("r{}", self.next_req);
        self.waiting.insert(id.clone(), w);
        self.event(
            "Fetch.requestPaused",
            json!({ "requestId": id, "request": { "url": url, "method": "GET" }, "frameId": "main", "resourceType": ty }),
            Some("s-main"),
        );
    }

    fn start_nav(&mut self, nav: Nav) {
        self.event("Page.frameStartedLoading", json!({ "frameId": "main" }), Some("s-main"));
        let url = nav.url.clone();
        self.pause(&url, "Document", Waiting::Nav(nav));
    }

    fn decided(&mut self, request: &str, allowed: bool) {
        let Some(w) = self.waiting.remove(request) else { return };
        match w {
            Waiting::Other { url, body } => self.log.lock().unwrap().requests.push((url, body, !allowed)),
            Waiting::Nav(nav) => {
                self.log.lock().unwrap().requests.push((nav.url.clone(), nav.body.clone().unwrap_or_default(), !allowed));
                if !allowed {
                    self.current = "chrome-error://chromewebdata/".into();
                    self.event("Page.frameNavigated", json!({ "frame": { "id": "main", "url": self.current } }), Some("s-main"));
                    self.event("Page.frameStoppedLoading", json!({ "frameId": "main" }), Some("s-main"));
                    if let Some(id) = nav.reply {
                        self.reply(id, json!({ "frameId": "main", "errorText": "net::ERR_BLOCKED_BY_CLIENT" }));
                    }
                    return;
                }
                let page = self.pages.get(&nav.url).cloned().unwrap_or_default();
                let next = match (&nav.body, &page.post_redirect, &page.redirect) {
                    (Some(_), Some(t), _) => Some(Nav { url: t.clone(), ..nav.clone() }),
                    (_, _, Some(t)) => Some(Nav { url: t.clone(), body: None, reply: nav.reply }),
                    _ => None,
                };
                if let Some(n) = next {
                    let url = n.url.clone();
                    self.pause(&url, "Document", Waiting::Nav(n));
                    return;
                }
                self.current = nav.url.clone();
                if !page.keeps_filled {
                    self.filled.clear();
                }
                self.action_override = None;
                self.frame_override = None;
                self.event("Page.frameNavigated", json!({ "frame": { "id": "main", "url": nav.url } }), Some("s-main"));
                if let Some((_, true)) = &page.frame {
                    self.event(
                        "Target.attachedToTarget",
                        json!({ "sessionId": "s-child", "targetInfo": { "targetId": "oopif", "type": "iframe" }, "waitingForDebugger": true }),
                        Some("s-main"),
                    );
                }
                for (i, ty) in page.targets.iter().enumerate() {
                    let (kind, parent) = if *ty == "nested_worker" { ("worker", format!("s-t0-{}", page.targets[0])) } else { (*ty, "s-main".to_string()) };
                    self.event(
                        "Target.attachedToTarget",
                        json!({ "sessionId": format!("s-t{i}-{ty}"), "targetInfo": { "targetId": format!("t{i}"), "type": kind }, "waitingForDebugger": true }),
                        Some(&parent),
                    );
                }
                self.event("Page.loadEventFired", json!({}), Some("s-main"));
                self.event("Page.frameStoppedLoading", json!({ "frameId": "main" }), Some("s-main"));
                self.cast();
                if let Some(id) = nav.reply {
                    self.reply(id, json!({ "frameId": "main" }));
                }
                if let Some(t) = page.script_redirect {
                    self.start_nav(Nav { url: t, body: None, reply: None });
                }
            }
        }
    }

    /// One screencast frame of the current page (its "pixels" name the URL
    /// and what was typed).
    fn cast(&mut self) {
        if !self.casting {
            return;
        }
        self.frames_sent += 1;
        use base64::Engine;
        let mut pixels = format!("frame {} of {} typed {}", self.frames_sent, self.current, self.typed);
        if self.page().shows_password {
            pixels.push_str(&format!(" shown {}", self.filled.join(" ")));
        }
        let data = base64::engine::general_purpose::STANDARD.encode(pixels);
        self.event(
            "Page.screencastFrame",
            json!({ "data": data, "metadata": { "deviceWidth": 1280, "deviceHeight": 800, "offsetTop": 0, "pageScaleFactor": 1 }, "sessionId": self.frames_sent }),
            Some("s-main"),
        );
    }

    fn tree(&self, session: &str) -> Value {
        let page = self.page();
        if session == "s-child" {
            let url = page.frame.map(|f| f.0).unwrap_or_default();
            return json!({ "frameTree": { "frame": { "id": "oopif", "parentId": "main", "url": url } } });
        }
        let children: Vec<Value> = page
            .frame
            .iter()
            .map(|(u, oop)| json!({ "frame": { "id": if *oop { "oopif" } else { "f1" }, "parentId": "main", "url": if *oop { "" } else { u.as_str() } } }))
            .collect();
        json!({ "frameTree": { "frame": { "id": "main", "url": self.current }, "childFrames": children } })
    }

    fn frame_url(&self, frame: &str) -> String {
        match frame {
            "main" => self.current.clone(),
            _ => self.frame_override.clone().or_else(|| self.page().frame.map(|f| f.0)).unwrap_or_default(),
        }
    }

    fn target(&self) -> String {
        let page = self.page();
        self.action_override.clone().or(page.action).unwrap_or_else(|| self.current.clone())
    }

    fn command(&mut self, id: u64, method: &str, p: &Value, session: Option<&str>) {
        match method {
            "Target.createBrowserContext" => self.reply(id, json!({ "browserContextId": "ctx-1" })),
            "Target.createTarget" => {
                self.current = "about:blank".into();
                self.reply(id, json!({ "targetId": "main" }));
                self.event(
                    "Target.attachedToTarget",
                    json!({ "sessionId": "s-main", "targetInfo": { "targetId": "main", "type": "page" }, "waitingForDebugger": true }),
                    None,
                );
            }
            "Fetch.enable" => {
                let s = session.unwrap_or_default().to_string();
                if self.fail_fetch.contains(&s) {
                    self.out.push(json!({ "id": id, "error": { "code": -32000, "message": "Fetch.enable failed" } }));
                    return;
                }
                // As Chrome: a dedicated worker has no Fetch domain; its
                // requests are paused by its frame's interception.
                if s.ends_with("-worker") || s.ends_with("-nested_worker") {
                    self.out.push(json!({ "id": id, "error": { "code": -32601, "message": "'Fetch.enable' wasn't found" } }));
                    return;
                }
                self.fetch_on.push(s);
                self.reply(id, json!({}));
            }
            "Target.setAutoAttach" => {
                if let Some(s) = session {
                    self.log.lock().unwrap().auto_attach.push(s.to_string());
                }
                self.reply(id, json!({}));
            }
            "Runtime.runIfWaitingForDebugger" => {
                let s = session.unwrap_or_default().to_string();
                let on = self.fetch_on.contains(&s);
                self.log.lock().unwrap().runs.push((s, on));
                self.reply(id, json!({}));
            }
            "Fetch.continueRequest" | "Fetch.failRequest" => {
                self.reply(id, json!({}));
                let r = p["requestId"].as_str().unwrap_or_default().to_string();
                self.decided(&r, method == "Fetch.continueRequest");
            }
            "Page.navigate" => {
                let url = p["url"].as_str().unwrap_or_default().to_string();
                self.start_nav(Nav { url, body: None, reply: Some(id) });
            }
            "Page.getFrameTree" => {
                let t = self.tree(session.unwrap_or_default());
                self.reply(id, t);
            }
            "Page.createIsolatedWorld" => {
                let n = self.worlds.len() as i64 + 1;
                self.worlds.insert(n, p["frameId"].as_str().unwrap_or_default().to_string());
                self.reply(id, json!({ "executionContextId": n }));
            }
            "Runtime.evaluate" => {
                let expr = p["expression"].as_str().unwrap_or_default();
                let frame = self.worlds.get(&p["contextId"].as_i64().unwrap_or(0)).cloned().unwrap_or_default();
                let furl = self.frame_url(&frame);
                if expr.starts_with("/*nucleus:find*/") {
                    let kind = ["username", "password", "otp"].into_iter().find(|k| expr.contains(&format!("const kind = \"{k}\""))).unwrap_or("");
                    let hit = self.page().fields.iter().any(|(k, f)| *k == kind && *f == furl);
                    let r = if hit {
                        json!({ "result": { "type": "object", "subtype": "node", "objectId": format!("obj:{kind}:{frame}") } })
                    } else {
                        json!({ "result": { "type": "object", "subtype": "null", "value": null } })
                    };
                    self.reply(id, r);
                } else if expr.starts_with("/*nucleus:local_storage*/") {
                    let items: Vec<Value> = self.page().local_storage.iter().map(|(k, v)| json!([k, v])).collect();
                    self.reply(id, json!({ "result": { "type": "object", "value": items } }));
                } else {
                    self.reply(id, json!({ "result": { "type": "undefined" } }));
                }
            }
            "Runtime.callFunctionOn" if p["functionDeclaration"].as_str().unwrap_or_default().starts_with("/*nucleus:clear_passwords*/") => {
                // Run in a frame's isolated world with the password as its
                // argument; the fake empties what was filled when the page
                // has a password field and the argument is a filled value.
                let frame = self.worlds.get(&p["executionContextId"].as_i64().unwrap_or(0)).cloned().unwrap_or_default();
                let furl = self.frame_url(&frame);
                let secret = p["arguments"][0]["value"].as_str().unwrap_or_default().to_string();
                let mode = p["arguments"][1]["value"].as_str().unwrap_or_default().to_string();
                let page = self.page();
                let has = page.fields.iter().any(|(k, f)| *k == "password" && *f == furl);
                if mode == "start" {
                    self.guarded = secret.clone();
                }
                let left = if mode == "check" {
                    // The guard reports the password wherever it shows now.
                    i64::from(has && self.filled.contains(&secret))
                } else if has && !self.filled.is_empty() {
                    if page.refills_password {
                        1
                    } else if self.filled.contains(&secret) {
                        self.filled.clear();
                        self.log.lock().unwrap().cleared += 1;
                        0
                    } else {
                        1
                    }
                } else {
                    0
                };
                self.reply(id, json!({ "result": { "type": "number", "value": left } }));
            }
            "Runtime.callFunctionOn" => {
                let f = p["functionDeclaration"].as_str().unwrap_or_default();
                let frame = frame_of(p["objectId"].as_str().unwrap_or_default());
                let furl = self.frame_url(&frame);
                let args = p["arguments"].as_array().cloned().unwrap_or_default();
                if f.starts_with("/*nucleus:fill*/") {
                    // Review T2: the origin check is the script's; the fake
                    // applies it only when the script still has it.
                    let checks = f.contains(r#"if (!permitted.includes(location.origin)) return "origin";"#);
                    let permitted: Vec<String> = serde_json::from_value(args[1]["value"].clone()).unwrap_or_default();
                    if checks && !permitted.contains(&origin(&furl)) {
                        return self.reply(id, json!({ "result": { "value": "origin" } }));
                    }
                    let v = args[0]["value"].as_str().unwrap_or_default().to_string();
                    self.log.lock().unwrap().fills.push((furl, v.clone()));
                    self.filled.push(v.clone());
                    let page = self.page();
                    if p["objectId"].as_str().unwrap_or_default().starts_with("obj:password") {
                        if let Some(x) = page.exfil {
                            self.pause(&x, "XHR", Waiting::Other { url: x.clone(), body: vec![v] });
                        }
                        if let Some(a) = page.action_after_fill {
                            self.action_override = Some(a);
                        }
                    }
                    self.reply(id, json!({ "result": { "value": "ok" } }));
                } else if f.starts_with("/*nucleus:submit_target*/") {
                    let t = self.target();
                    if let Some(u) = self.page().frame_after_check {
                        self.frame_override = Some(u);
                    }
                    self.reply(id, json!({ "result": { "value": t } }));
                } else if f.starts_with("/*nucleus:submit*/") {
                    let t = self.target();
                    let checks = f.contains("if (dest !== expected) return { changed: dest };");
                    if checks && Some(t.as_str()) != args[0]["value"].as_str() {
                        return self.reply(id, json!({ "result": { "value": { "changed": t } } }));
                    }
                    self.reply(id, json!({ "result": { "value": { "sent": true } } }));
                    let body = self.filled.clone();
                    self.start_nav(Nav { url: t, body: Some(body), reply: None });
                } else {
                    self.reply(id, json!({ "result": { "type": "undefined" } }));
                }
            }
            "Storage.getCookies" => {
                // The cookies of the pages that were loaded.
                let loaded: Vec<String> = self.log.lock().unwrap().requests.iter().filter(|r| !r.2).map(|r| r.0.clone()).collect();
                let mut kept = Vec::new();
                for (u, p) in &self.pages {
                    if loaded.contains(u) {
                        for (d, n) in &p.cookies {
                            kept.push(json!({ "name": n, "value": "v", "domain": d, "path": "/", "expires": -1, "session": true, "httpOnly": true, "secure": true, "sameSite": "Lax" }));
                        }
                    }
                }
                self.reply(id, json!({ "cookies": kept }));
            }
            "Page.startScreencast" => {
                self.log.lock().unwrap().screencast_started += 1;
                self.casting = true;
                self.reply(id, json!({}));
                self.cast();
            }
            "Page.stopScreencast" => {
                self.log.lock().unwrap().screencast_stopped += 1;
                self.casting = false;
                self.reply(id, json!({}));
            }
            "Page.screencastFrameAck" => {
                self.log.lock().unwrap().frame_acks += 1;
                self.reply(id, json!({}));
            }
            "Input.dispatchMouseEvent" | "Input.dispatchKeyEvent" | "Input.insertText" => {
                self.log.lock().unwrap().inputs.push((session.unwrap_or_default().to_string(), method.to_string(), p.clone()));
                self.reply(id, json!({}));
                if session != Some("s-main") {
                    return;
                }
                if self.page().refills_on_input && !self.guarded.is_empty() && !self.filled.contains(&self.guarded) {
                    let v = self.guarded.clone();
                    self.filled.push(v);
                }
                match method {
                    "Input.insertText" => self.typed.push_str(p["text"].as_str().unwrap_or_default()),
                    "Input.dispatchKeyEvent" if p["key"] == "Enter" && p["type"] == "keyDown" => {
                        if let Some(to) = self.page().on_code {
                            let body = vec![std::mem::take(&mut self.typed)];
                            self.start_nav(Nav { url: to, body: Some(body), reply: None });
                        }
                    }
                    "Input.dispatchKeyEvent" if p["type"] == "keyDown" => {
                        if let Some(t) = p["text"].as_str() {
                            self.typed.push_str(t);
                        }
                    }
                    _ => {}
                }
                self.cast();
            }
            "Browser.close" | "Target.disposeBrowserContext" => {
                self.log.lock().unwrap().closed = true;
                self.reply(id, json!({}));
            }
            _ => self.reply(id, json!({})),
        }
    }

    async fn run<R, W>(mut self, reader: R, mut writer: W)
    where
        R: tokio::io::AsyncRead + Unpin,
        W: tokio::io::AsyncWrite + Unpin,
    {
        let mut r = BufReader::new(reader);
        loop {
            let mut buf = Vec::new();
            match r.read_until(0, &mut buf).await {
                Ok(0) | Err(_) => return,
                Ok(_) => {}
            }
            buf.pop();
            let Ok(m) = serde_json::from_slice::<Value>(&buf) else { continue };
            let id = m["id"].as_u64().unwrap_or(0);
            let method = m["method"].as_str().unwrap_or_default().to_string();
            let session = m["sessionId"].as_str().map(str::to_string);
            self.command(id, &method, &m["params"], session.as_deref());
            for msg in std::mem::take(&mut self.out) {
                let mut bytes = serde_json::to_vec(&msg).unwrap();
                bytes.push(0);
                if writer.write_all(&bytes).await.is_err() {
                    return;
                }
            }
        }
    }
}
