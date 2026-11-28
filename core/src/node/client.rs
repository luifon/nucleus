//! The control plane's side of a node call (ADR-047 §1).
//!
//! Before every request the client checks who it is talking to: the peer
//! URL must be a tailnet address (an IP literal, so no DNS answer can
//! redirect it), and tailscaled must say that address belongs to the
//! configured `tailscale_node` (with its login or tag). Then it has the
//! request signed by the signer broker ([`super::signer`]): the control
//! plane never holds the key itself.
//!
//! The client trusts a node's answers only as far as it must (review L3):
//! answers are read up to [`MAX_RESPONSE_BYTES`], a started session's id
//! and window are checked before they are stored, and a node's claim to
//! hold the control plane's databases or a current vault is ignored.
//!
//! ADR-049 §6 step 2: a test instance works only with test nodes and a live
//! instance only with live nodes. Every request states this instance's mode
//! (header and signature, [`super::sign`]), and before the first request
//! that is not a capability or health read, the client reads the node's
//! capability report and refuses a node of the other kind; a report without
//! the field (an older build) counts as a live node.

use super::capabilities::{Capabilities, Health};
use super::identity::IdentityProvider;
use super::sign;
use super::signer::{RequestSigner, SignRequest};
use super::{AskRequest, Asked, ErrorBody, SpawnWorker, Spawned, Submitted, TranscriptChunk, TypeText};
use super::{BundleChunk, CloneCollect, CloneCollected, CloneCreate, CloneCreated, ClonePrepare, ClonePrepared, CloneRan, CloneRun, RunStatus};
use crate::config::NodePeer;
use std::path::PathBuf;
use anyhow::{bail, Context, Result};
use serde::de::DeserializeOwned;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

const CALL_TIMEOUT: Duration = Duration::from_secs(120);
/// One transcript poll: short, so a hung node does not hold back a cancel
/// (review L9).
pub const POLL_TIMEOUT: Duration = Duration::from_secs(15);
/// Largest answer read from a node: a transcript chunk
/// (`server::MAX_CHUNK_BYTES`) JSON-escaped, with room to spare.
pub const MAX_RESPONSE_BYTES: usize = 3 * super::server::MAX_CHUNK_BYTES as usize;

#[derive(Clone)]
pub struct NodeClient {
    peer: NodePeer,
    /// This machine's node name (the caller the node knows).
    caller: String,
    signer: Arc<dyn RequestSigner>,
    /// The task this client works for; the signer broker signs session
    /// requests only for that task's own worker.
    task: Option<String>,
    identity: Arc<dyn IdentityProvider>,
    http: reqwest::Client,
    /// Refuse a peer URL that is not a tailnet address. Only tests turn it
    /// off, to reach a daemon on 127.0.0.1.
    require_tailnet: bool,
    /// This instance is a test instance (`[instance] test`).
    test_instance: bool,
    /// Set once the node's report showed the same instance kind; shared by
    /// the clones of [`Self::for_task`].
    same_instance: Arc<tokio::sync::OnceCell<()>>,
    /// Package S3: the workspace root whose send gate a placement or a read
    /// of a session takes a permit from.
    gate_root: PathBuf,
}

/// Package S3: the routes a call takes no permit for: the capability and
/// health reads (reads of a tailnet peer for health, reason (d)), the
/// promise requests (the promise protocol's own messages, reason (a)), and
/// since the join of S4b and S10 a worker's forwarded command and a
/// returning node's change record (reason (e): the sender holds no permit
/// and changes nothing outside this machine; the primary acts on receipt
/// under its own permit, `ForwardedCommand`). Every route and its class:
/// `swarm::outward_sites::NODE_ROUTES`.
pub const UNGATED_ROUTES: &[&str] = &[
    "/v1/capabilities",
    "/v1/health",
    "/v1/swarm/promise",
    crate::swarm::forward::ROUTE,
    crate::swarm::changes::ROUTE,
    crate::swarm::changes::TAKE_OVER_ROUTE,
    crate::swarm::changes::COMPLETE_ROUTE,
];

impl std::fmt::Debug for NodeClient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("NodeClient").field("node", &self.peer.name).field("url", &self.peer.url).finish()
    }
}

impl NodeClient {
    pub fn new(
        gate_root: PathBuf,
        peer: NodePeer,
        caller: String,
        signer: Arc<dyn RequestSigner>,
        identity: Arc<dyn IdentityProvider>,
    ) -> Result<Self> {
        let http = reqwest::Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .context("building the node HTTP client")?;
        Ok(Self {
            peer,
            caller,
            signer,
            task: None,
            identity,
            http,
            require_tailnet: true,
            test_instance: false,
            same_instance: Arc::new(tokio::sync::OnceCell::new()),
            gate_root,
        })
    }

    /// A client of an instance that is (`true`) or is not a test instance.
    pub fn with_instance(mut self, test_instance: bool) -> Self {
        self.test_instance = test_instance;
        self.same_instance = Arc::new(tokio::sync::OnceCell::new());
        self
    }

    /// ADR-049 §6 step 2: the node's report must state the same instance
    /// kind as this one. Read once per client.
    async fn require_same_instance(&self) -> Result<()> {
        self.same_instance
            .get_or_try_init(|| async {
                // Boxed: `capabilities` goes through `call`, which calls this.
                let caps = Box::pin(self.capabilities()).await?;
                check_same_instance(&self.peer.name, self.test_instance, &caps)
            })
            .await
            .map(|_| ())
    }

    /// A client for the session requests of one task.
    pub fn for_task(&self, task_id: &str) -> Self {
        let mut c = self.clone();
        c.task = Some(task_id.to_string());
        c
    }

    #[cfg(test)]
    pub(crate) fn with_gate_root(mut self, ws: &std::path::Path) -> Self {
        self.gate_root = ws.to_path_buf();
        self
    }

    #[cfg(test)]
    pub(crate) fn allow_any_address(mut self) -> Self {
        self.require_tailnet = false;
        self
    }

    pub fn node(&self) -> &str {
        &self.peer.name
    }

    /// The peer's socket address from its URL (`http://<ip>:<port>`).
    fn addr(&self) -> Result<SocketAddr> {
        let url = url::Url::parse(&self.peer.url).with_context(|| format!("node {}: bad url", self.peer.name))?;
        if url.scheme() != "http" {
            bail!("node {}: the url must be http://<tailnet address>:<port> (the tailnet encrypts it)", self.peer.name);
        }
        let host = url.host().with_context(|| format!("node {}: the url has no host", self.peer.name))?;
        let ip: std::net::IpAddr = match host {
            url::Host::Ipv4(v4) => v4.into(),
            url::Host::Ipv6(v6) => v6.into(),
            url::Host::Domain(_) => bail!("node {}: the url must name an IP address, not a host name", self.peer.name),
        };
        if self.require_tailnet && !super::identity::is_tailnet_ip(ip) {
            bail!("node {}: {ip} is not a tailnet address", self.peer.name);
        }
        let port = url.port().with_context(|| format!("node {}: the url has no port", self.peer.name))?;
        Ok(SocketAddr::new(ip, port))
    }

    /// tailscaled must say the address belongs to the configured node.
    async fn verify_peer(&self, addr: SocketAddr) -> Result<()> {
        match self.identity.whois(addr).await? {
            Some(who) if who.matches(&self.peer.expected()) => Ok(()),
            Some(who) => bail!(
                "node {}: {} belongs to tailnet node {}, not {}; refusing to call it",
                self.peer.name,
                addr.ip(),
                who.node,
                self.peer.tailscale_node
            ),
            None => bail!("node {}: {} is not a tailnet peer; refusing to call it", self.peer.name, addr.ip()),
        }
    }

    async fn call<T: DeserializeOwned>(
        &self,
        method: reqwest::Method,
        path: &str,
        body: Option<serde_json::Value>,
        timeout: Duration,
    ) -> Result<Option<T>> {
        // Package S3: every call but the ungated routes takes a permit with
        // maximum 0 (this node is primary now) immediately before it and
        // keeps its own limit: the call places work on (or reads a session
        // of) a node whose daemon accepts it only from the node its own
        // stored answer names as primary; what the placed session does it
        // does in its own process on that node (reason (b)).
        let route = path.split('?').next().unwrap_or(path);
        // F-I: everything before the request leaves is "not sent": the node
        // received nothing (a refused permit, an unknown peer, the signer
        // broker unreachable or refusing).
        let not_sent = |e: anyhow::Error| e.context(NotSent { node: self.peer.name.clone() });
        let _permit = if UNGATED_ROUTES.contains(&route) {
            None
        } else {
            Some(crate::swarm::gate::act(&self.gate_root, &crate::swarm::gate::Action { kind: crate::swarm::gate::ActionKind::NodeCall, max: Duration::ZERO }).map_err(not_sent)?)
        };
        let (addr, bytes, signed) = async {
            let addr = self.addr()?;
            self.verify_peer(addr).await?;
            if path != "/v1/capabilities" && path != "/v1/health" {
                self.require_same_instance().await?;
            }
            let bytes = match &body {
                Some(b) => serde_json::to_vec(b)?,
                None => Vec::new(),
            };
            let signed = self
                .signer
                .sign(&SignRequest {
                    target: self.peer.name.clone(),
                    caller: self.caller.clone(),
                    method: method.as_str().to_string(),
                    path: path.to_string(),
                    body: String::from_utf8(bytes.clone()).context("a node request body is JSON")?,
                    task_id: self.task.clone(),
                    test_instance: self.test_instance,
                    role_proof: None,
                })
                .await
                .with_context(|| format!("signing a request to node {}", self.peer.name))?;
            anyhow::Ok((addr, bytes, signed))
        }
        .await
        .map_err(not_sent)?;
        let url = format!("http://{addr}{path}");
        let mut req = self
            .http
            .request(method, &url)
            .timeout(timeout)
            .header(sign::HEADER_CALLER, &self.caller)
            .header(sign::HEADER_TIMESTAMP, signed.ts.to_string())
            .header(sign::HEADER_NONCE, &signed.nonce)
            .header(sign::HEADER_SIGNATURE, &signed.signature);
        if self.test_instance {
            req = req.header(sign::HEADER_INSTANCE, sign::INSTANCE_TEST);
        }
        if body.is_some() {
            req = req.header("content-type", "application/json").body(bytes);
        }
        let mut resp = req.send().await.with_context(|| format!("calling node {}", self.peer.name))?;
        let status = resp.status();
        if status == reqwest::StatusCode::NO_CONTENT {
            return Ok(None);
        }
        // Bounded read: a broken or hostile node cannot fill memory.
        let mut buf: Vec<u8> = Vec::new();
        while let Some(chunk) = resp.chunk().await.with_context(|| format!("reading node {}'s answer", self.peer.name))? {
            if buf.len() + chunk.len() > MAX_RESPONSE_BYTES {
                bail!("node {}'s answer is larger than {MAX_RESPONSE_BYTES} bytes", self.peer.name);
            }
            buf.extend_from_slice(&chunk);
        }
        let text = String::from_utf8_lossy(&buf).into_owned();
        if !status.is_success() {
            let msg = serde_json::from_str::<ErrorBody>(&text).map(|e| e.error).unwrap_or(text);
            return Err(anyhow::Error::new(NodeAnswered { node: self.peer.name.clone(), status: status.as_u16(), message: msg }));
        }
        Ok(Some(serde_json::from_str(&text).with_context(|| format!("node {}: unexpected answer", self.peer.name))?))
    }

    /// ADR-049 S5: open the node's clone route for `db` in `term` and take
    /// over the connection: the bytes the tool's replica side exchanges.
    /// The request is signed like every call; the node answers 101 or a
    /// refusal with its reason.
    pub async fn clone_stream(&self, db: &str, term: u64, sha256: &str, nonce: &str) -> Result<reqwest::Upgraded> {
        use crate::swarm::receive::{CloneRequest, UPGRADE_PROTOCOL};
        let path = "/v1/swarm/clone";
        let addr = self.addr()?;
        self.verify_peer(addr).await?;
        self.require_same_instance().await?;
        let bytes = serde_json::to_vec(&CloneRequest { db: db.to_string(), term, sha256: sha256.to_string(), nonce: nonce.to_string() })?;
        let signed = self
            .signer
            .sign(&SignRequest {
                target: self.peer.name.clone(),
                caller: self.caller.clone(),
                method: "POST".into(),
                path: path.into(),
                body: String::from_utf8(bytes.clone()).context("a node request body is JSON")?,
                task_id: None,
                test_instance: self.test_instance,
                role_proof: None,
            })
            .await
            .with_context(|| format!("signing a clone request to node {}", self.peer.name))?;
        let mut req = self
            .http
            .post(format!("http://{addr}{path}"))
            .header(sign::HEADER_CALLER, &self.caller)
            .header(sign::HEADER_TIMESTAMP, signed.ts.to_string())
            .header(sign::HEADER_NONCE, &signed.nonce)
            .header(sign::HEADER_SIGNATURE, &signed.signature)
            .header(reqwest::header::CONNECTION, "upgrade")
            .header(reqwest::header::UPGRADE, UPGRADE_PROTOCOL)
            .header("content-type", "application/json")
            .body(bytes);
        if self.test_instance {
            req = req.header(sign::HEADER_INSTANCE, sign::INSTANCE_TEST);
        }
        let resp = tokio::time::timeout(Duration::from_secs(15), req.send())
            .await
            .with_context(|| format!("node {} did not answer the clone request", self.peer.name))?
            .with_context(|| format!("calling node {}", self.peer.name))?;
        if resp.status() != reqwest::StatusCode::SWITCHING_PROTOCOLS {
            let status = resp.status().as_u16();
            let text: String = resp.text().await.unwrap_or_default().chars().take(MAX_RESPONSE_BYTES.min(4096)).collect();
            let msg = serde_json::from_str::<ErrorBody>(&text).map(|e| e.error).unwrap_or(text);
            return Err(anyhow::Error::new(NodeAnswered { node: self.peer.name.clone(), status, message: msg }));
        }
        resp.upgrade().await.with_context(|| format!("taking over the connection to node {}", self.peer.name))
    }

    /// ADR-049 fix round of S10, H4: this node's signed take-over hashes.
    pub async fn swarm_take_over(&self) -> Result<crate::swarm::wire::Signed> {
        #[derive(serde::Deserialize)]
        struct Back {
            signed: crate::swarm::wire::Signed,
        }
        let back: Option<Back> = self.call(reqwest::Method::POST, crate::swarm::changes::TAKE_OVER_ROUTE, Some(serde_json::json!({})), Duration::from_secs(15)).await?;
        back.map(|b| b.signed).with_context(|| format!("node {} answered no take-over hashes", self.peer.name))
    }

    pub async fn swarm_return_complete(&self, completion: &crate::swarm::changes::Completion) -> Result<crate::swarm::wire::Signed> {
        self.swarm_return_request(serde_json::to_value(completion)?).await
    }

    pub async fn swarm_return_discard(&self, discard: &crate::swarm::changes::Discard) -> Result<crate::swarm::wire::Signed> {
        self.swarm_return_request(serde_json::to_value(discard)?).await
    }

    async fn swarm_return_request(&self, body: serde_json::Value) -> Result<crate::swarm::wire::Signed> {
        #[derive(serde::Deserialize)]
        struct Back {
            signed: crate::swarm::wire::Signed,
        }
        let back: Option<Back> = self.call(reqwest::Method::POST, crate::swarm::changes::COMPLETE_ROUTE, Some(body), Duration::from_secs(30)).await?;
        back.map(|b| b.signed).with_context(|| format!("node {} answered no return acknowledgement", self.peer.name))
    }

    /// ADR-049 S10: send one change record of our return to this node (the
    /// primary); its signed answer.
    pub async fn swarm_change(&self, rec: &crate::swarm::changes::ChangeRecord) -> Result<crate::swarm::wire::Signed> {
        #[derive(serde::Deserialize)]
        struct Back {
            signed: crate::swarm::wire::Signed,
        }
        let back: Option<Back> = self.call(reqwest::Method::POST, crate::swarm::changes::ROUTE, Some(serde_json::to_value(rec)?), Duration::from_secs(30)).await?;
        back.map(|b| b.signed).with_context(|| format!("node {} answered no change answer", self.peer.name))
    }

    /// ADR-049 S5, fix round of S4b F2: this node's signed result for our
    /// transfer of `db` with `sha256` (None when it recorded none).
    pub async fn clone_receipt(&self, db: &str, sha256: &str, nonce: &str) -> Result<Option<crate::swarm::wire::Signed>> {
        #[derive(serde::Deserialize)]
        struct Back {
            signed: Option<crate::swarm::wire::Signed>,
        }
        let r = crate::swarm::receive::ReceiptRequest { db: db.to_string(), sha256: sha256.to_string(), nonce: nonce.to_string() };
        let back: Option<Back> = self.call(reqwest::Method::POST, "/v1/swarm/clone/receipt", Some(serde_json::to_value(&r)?), Duration::from_secs(15)).await?;
        Ok(back.and_then(|b| b.signed))
    }

    /// ADR-049 S4b: forward a worker's command to this node (the primary).
    pub async fn forward(&self, r: &crate::swarm::forward::Request, timeout: Duration) -> Result<crate::swarm::forward::Answer> {
        self.call(reqwest::Method::POST, crate::swarm::forward::ROUTE, Some(serde_json::to_value(r)?), timeout)
            .await?
            .with_context(|| format!("node {} answered no outcome", self.peer.name))
    }

    async fn call_some<T: DeserializeOwned>(
        &self,
        method: reqwest::Method,
        path: &str,
        body: Option<serde_json::Value>,
        timeout: Duration,
    ) -> Result<T> {
        self.call(method, path, body, timeout).await?.with_context(|| format!("node {}: empty answer", self.peer.name))
    }

    pub async fn capabilities(&self) -> Result<Capabilities> {
        let c: Capabilities = self.call_some(reqwest::Method::GET, "/v1/capabilities", None, Duration::from_secs(15)).await?;
        let mut c = c;
        if c.node != self.peer.name {
            bail!("node {} reports itself as {}", self.peer.name, c.node);
        }
        // Only the control plane holds its databases and (until the §5 sync
        // gate) a current vault; a node's claim is not taken.
        c.control_plane = false;
        c.vault = false;
        Ok(c)
    }

    /// The peer's node name.
    pub fn peer_name(&self) -> &str {
        &self.peer.name
    }

    /// ADR-049 S2b: ask this node for a promise (the signed request of
    /// `swarm::promise::request`); the answer is the node's signed reply.
    pub async fn swarm_promise(&self, request: &crate::swarm::wire::Signed, timeout: Duration) -> Result<crate::swarm::wire::Signed> {
        self.call_some(reqwest::Method::POST, "/v1/swarm/promise", Some(serde_json::to_value(request)?), timeout).await
    }

    pub async fn health(&self) -> Result<Health> {
        self.call_some(reqwest::Method::GET, "/v1/health", None, Duration::from_secs(15)).await
    }

    pub(crate) async fn session_inventory(&self) -> Result<super::SessionInventory> {
        let mut all = super::SessionInventory { sessions: Vec::new(), owned: Vec::new(), after: None };
        loop {
            let path = all.after.as_ref().map_or_else(|| "/v1/sessions".to_string(),
                |after| format!("/v1/sessions?after={after}"));
            let page: super::SessionInventory = self.call_some(reqwest::Method::GET, &path, None, Duration::from_secs(30)).await?;
            all.sessions.extend(page.sessions);
            all.owned.extend(page.owned);
            let Some(after) = page.after else { return Ok(all) };
            anyhow::ensure!(super::is_task_id(&after) || super::is_session_id(&after), "invalid session inventory cursor");
            anyhow::ensure!(all.after.as_ref().is_none_or(|previous| &after > previous), "the node repeated a session inventory page");
            all.after = Some(after);
        }
    }

    pub(crate) async fn owned_result(&self, id: &str) -> Result<crate::tasks::OwnedTask> {
        self.for_task(id).call_some(reqwest::Method::GET, &format!("/v1/sessions/{id}/owned-result"),
            None, Duration::from_secs(30)).await
    }

    pub(crate) async fn receipt_owned_result(&self, id: &str, sha256: String) -> Result<()> {
        let receipt = super::ResultReceipt { sha256 };
        let _: Option<serde_json::Value> = self.for_task(id)
            .call(reqwest::Method::POST, &format!("/v1/sessions/{id}/owned-result"),
                Some(serde_json::to_value(receipt)?), Duration::from_secs(30)).await?;
        Ok(())
    }

    pub async fn spawn_worker(&self, req: &SpawnWorker) -> Result<Spawned> {
        self.spawn_worker_with_adoption(req, None).await
    }

    pub(crate) async fn spawn_worker_with_adoption(&self, req: &SpawnWorker, adoption: Option<super::AdoptionTask>) -> Result<Spawned> {
        let body = serde_json::to_value(super::SessionStart { worker: req.clone(), adoption })?;
        let s: Spawned = self
            .call_some(reqwest::Method::POST, "/v1/sessions", Some(body), Duration::from_secs(180))
            .await?;
        // A windowless run (ADR-049 C3) has no window: its target is empty.
        let windowless = req.runner.as_deref().and_then(crate::runner::RunnerId::parse).is_some_and(|r| !r.supports(crate::runner::Operation::Window));
        if windowless {
            if !super::is_session_id(&s.session_id) || !s.tmux_target.is_empty() {
                bail!("node {} answered a windowless run that is not one (a session id that is not a UUID, or a window)", self.peer.name);
            }
        } else {
            check_spawned(&self.peer.name, &s)?;
        }
        Ok(s)
    }

    pub(crate) async fn attach_session(&self, session: &str) -> Result<()> {
        let _: Option<serde_json::Value> = self.call(reqwest::Method::POST,
            &format!("/v1/sessions/{session}/attach"), None, Duration::from_secs(30)).await?;
        Ok(())
    }

    pub async fn submit(&self, session: &str, text: &str) -> Result<u64> {
        let r: Submitted = self
            .call_some(
                reqwest::Method::POST,
                &format!("/v1/sessions/{session}/submit"),
                Some(serde_json::to_value(TypeText { text: text.into() })?),
                CALL_TIMEOUT,
            )
            .await?;
        Ok(r.offset)
    }

    pub async fn ask(&self, session: &str, text: &str, max_wait: Duration) -> Result<String> {
        let r: Asked = self
            .call_some(
                reqwest::Method::POST,
                &format!("/v1/sessions/{session}/ask"),
                Some(serde_json::to_value(AskRequest { text: text.into(), max_wait_secs: max_wait.as_secs().max(1) })?),
                max_wait + Duration::from_secs(30),
            )
            .await?;
        Ok(r.reply)
    }

    /// The state of a windowless run (ADR-049 C3).
    pub async fn run_result(&self, session: &str) -> Result<super::RunResult> {
        self.call_some(reqwest::Method::GET, &format!("/v1/sessions/{session}/result"), None, Duration::from_secs(30)).await
    }

    pub async fn transcript(&self, session: &str, offset: u64) -> Result<TranscriptChunk> {
        self.call_some(
            reqwest::Method::GET,
            &format!("/v1/sessions/{session}/transcript?offset={offset}"),
            None,
            POLL_TIMEOUT,
        )
        .await
    }

    /// The approval asks of the session's hook waiting for this control
    /// plane (ADR-040 on ADR-047).
    pub async fn approvals(&self, session: &str) -> Result<Vec<crate::approvals::remote::ListedAsk>> {
        let v: Vec<crate::approvals::remote::ListedAsk> = self
            .call_some(reqwest::Method::GET, &format!("/v1/sessions/{session}/approvals"), None, POLL_TIMEOUT)
            .await?;
        if v.len() > super::server::MAX_ASKS_PER_SESSION || v.iter().any(|a| !crate::approvals::remote::is_ask_id(&a.id)) {
            bail!("node {} answered approval asks that are not well-formed", self.peer.name);
        }
        Ok(v)
    }

    /// Answer one approval ask of the session.
    pub async fn answer(&self, session: &str, ask: &str, answer: &crate::approvals::remote::RemoteAnswer) -> Result<()> {
        if !crate::approvals::remote::is_ask_id(ask) {
            bail!("not an approval ask id");
        }
        let _: Option<serde_json::Value> = self
            .call(
                reqwest::Method::POST,
                &format!("/v1/sessions/{session}/approvals/{ask}"),
                Some(serde_json::to_value(answer)?),
                POLL_TIMEOUT,
            )
            .await?;
        Ok(())
    }

    pub async fn close(&self, session: &str) -> Result<()> {
        let _: Option<serde_json::Value> =
            self.call(reqwest::Method::DELETE, &format!("/v1/sessions/{session}"), None, Duration::from_secs(30)).await?;
        Ok(())
    }

    pub(crate) async fn session_delivery(&self, session: &str) -> Result<Option<super::SessionDelivery>> {
        match self.call_some(reqwest::Method::GET, &format!("/v1/sessions/{session}/delivery"), None, POLL_TIMEOUT).await {
            Ok(record) => Ok(Some(record)),
            Err(e) if e.downcast_ref::<NodeAnswered>().is_some_and(|response| response.status == 404) => Ok(None),
            Err(e) => Err(e),
        }
    }

    pub(crate) async fn record_session_delivery(&self, session: &str, task: &str, status: &str, result: Option<&str>) -> Result<()> {
        let body = serde_json::to_value(super::SessionResultRecorded { task_id: task.to_owned(), status: status.to_owned(), result: result.map(str::to_owned) })?;
        let _: Option<serde_json::Value> = self
            .call(reqwest::Method::DELETE, &format!("/v1/sessions/{session}"), Some(body), POLL_TIMEOUT)
            .await?;
        Ok(())
    }

    // ── clones (ADR-049 §3.2, package P4) ──────────────────────────────

    fn clone_path(id: &str, rest: &str) -> Result<String> {
        if !super::is_clone_id(id) {
            bail!("not a clone id");
        }
        Ok(format!("/v1/clones/{id}{rest}"))
    }

    /// Reserve a clone (`POST /v1/clones`).
    pub async fn create_clone(&self, req: &CloneCreate) -> Result<CloneCreated> {
        let c: CloneCreated =
            self.call_some(reqwest::Method::POST, "/v1/clones", Some(serde_json::to_value(req)?), CALL_TIMEOUT).await?;
        check_clone_created(&self.peer.name, &c)?;
        Ok(c)
    }

    /// Send one part of the base bundle.
    pub async fn upload_chunk(&self, id: &str, offset: u64, data_b64: &str) -> Result<()> {
        let _: Option<serde_json::Value> = self
            .call(
                reqwest::Method::POST,
                &Self::clone_path(id, "/bundle")?,
                Some(serde_json::to_value(BundleChunk { offset, data: data_b64.to_string(), last: false })?),
                CALL_TIMEOUT,
            )
            .await?;
        Ok(())
    }

    /// Make the clone from the received bundle.
    pub async fn prepare_clone(&self, id: &str, req: &ClonePrepare) -> Result<ClonePrepared> {
        self.call_some(reqwest::Method::POST, &Self::clone_path(id, "/prepare")?, Some(serde_json::to_value(req)?), Duration::from_secs(900))
            .await
    }

    /// Import the clone into the node's mirror and keep its bundle.
    pub async fn collect_clone(&self, id: &str, req: &CloneCollect) -> Result<CloneCollected> {
        self.call_some(reqwest::Method::POST, &Self::clone_path(id, "/collect")?, Some(serde_json::to_value(req)?), Duration::from_secs(1800))
            .await
    }

    /// One part of the collected bundle, from `offset`.
    pub async fn download_chunk(&self, id: &str, offset: u64) -> Result<BundleChunk> {
        self.call_some(reqwest::Method::GET, &Self::clone_path(id, &format!("/bundle?offset={offset}"))?, None, CALL_TIMEOUT).await
    }

    /// Run the clone's configured command: start the node's background run,
    /// then read its state every 2 seconds until it ends (at most the time
    /// limit plus a minute).
    pub async fn run_in_clone(&self, id: &str, req: &CloneRun) -> Result<CloneRan> {
        let path = Self::clone_path(id, "/run")?;
        let _: RunStatus = self.call_some(reqwest::Method::POST, &path, Some(serde_json::to_value(req)?), CALL_TIMEOUT).await?;
        let deadline = tokio::time::Instant::now() + Duration::from_secs(req.timeout_secs.saturating_add(60));
        loop {
            let st: RunStatus = self.call_some(reqwest::Method::GET, &path, None, POLL_TIMEOUT).await?;
            if let (false, Some(r)) = (st.running, st.result) {
                return Ok(r);
            }
            if tokio::time::Instant::now() >= deadline {
                bail!("node {}: the run did not end within its time limit", self.peer.name);
            }
            tokio::time::sleep(Duration::from_secs(2)).await;
        }
    }

    /// A signed POST of any JSON body (tests: requests the typed methods
    /// cannot form).
    #[cfg(test)]
    pub(crate) async fn post_raw(&self, path: &str, body: serde_json::Value) -> Result<Option<serde_json::Value>> {
        self.call(reqwest::Method::POST, path, Some(body), CALL_TIMEOUT).await
    }

    /// Delete the clone (`DELETE /v1/clones/{id}`): `Deleted` on 204,
    /// `Absent` on the node's 404 "no such clone" answer; every other
    /// answer or failure is an error.
    pub async fn delete_clone(&self, id: &str) -> Result<Deleted> {
        match self.call::<serde_json::Value>(reqwest::Method::DELETE, &Self::clone_path(id, "")?, None, Duration::from_secs(300)).await {
            Ok(_) => Ok(Deleted::Deleted),
            Err(e) => match node_answer(&e) {
                Some(a) if a.status == 404 && a.message == NO_SUCH_CLONE => Ok(Deleted::Absent),
                _ => Err(e),
            },
        }
    }
}

/// A node answered a request with an error status (ADR-049 P8 fix round,
/// M2): callers decide from `status` and the typed answer, never from the
/// text of an error.
/// F-I: a call that failed before its request left this machine (a refused
/// permit, an unknown peer, the signer broker unreachable or refusing): the
/// node received nothing. Found with `anyhow::Error::downcast_ref`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NotSent {
    pub node: String,
}

impl std::fmt::Display for NotSent {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "the request to node {} was not sent", self.node)
    }
}

/// Whether `e` is a call that never left this machine ([`NotSent`]).
pub fn not_sent(e: &anyhow::Error) -> bool {
    e.downcast_ref::<NotSent>().is_some()
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NodeAnswered {
    pub node: String,
    pub status: u16,
    /// The node's error message (`ErrorBody::error`), or its raw answer.
    pub message: String,
}

impl std::fmt::Display for NodeAnswered {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "node {} answered {}: {}", self.node, self.status, self.message)
    }
}
impl std::error::Error for NodeAnswered {}

/// The node's typed answer in `e`, if `e` is one.
pub fn node_answer(e: &anyhow::Error) -> Option<&NodeAnswered> {
    e.downcast_ref::<NodeAnswered>()
}

/// What a node's delete answered.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Deleted {
    /// The node deleted the clone.
    Deleted,
    /// The node holds no such clone (404 with its "no such clone" answer).
    Absent,
}

/// The node's answer to an unknown clone id (`clones::load`).
pub const NO_SUCH_CLONE: &str = "no such clone";

/// ADR-049 §6 step 2: a node's report must state the instance kind of this
/// instance (`own_test`). Pure.
pub fn check_same_instance(node: &str, own_test: bool, caps: &Capabilities) -> Result<()> {
    if caps.test_instance == own_test {
        return Ok(());
    }
    let kind = |t: bool| if t { "a test instance" } else { "not a test instance" };
    bail!(
        "node {node} is {} and this instance is {}; a test instance and a live instance never work together (ADR-049)",
        kind(caps.test_instance),
        kind(own_test)
    )
}

/// What a node says it started must look like a session before it is
/// stored in tasks.db or put into a URL: a UUID and a tmux window id.
pub fn check_spawned(node: &str, s: &Spawned) -> Result<()> {
    if !super::is_session_id(&s.session_id) {
        bail!("node {node} answered a session id that is not a UUID");
    }
    let t = &s.tmux_target;
    if !(t.len() > 1 && t.len() <= 12 && t.starts_with('@') && t[1..].chars().all(|c| c.is_ascii_digit())) {
        bail!("node {node} answered a tmux window that is not a window id");
    }
    if s.transcript_path.len() > 4096 || s.transcript_path.chars().any(char::is_control) {
        bail!("node {node} answered an unusable transcript path");
    }
    Ok(())
}

/// What a node says it reserved must look like a clone before it is used
/// in a URL or as a working directory: a clone id and an absolute path
/// without `..` that ends in `clone-<id>`.
pub fn check_clone_created(node: &str, c: &CloneCreated) -> Result<()> {
    if !super::is_clone_id(&c.clone_id) {
        bail!("node {node} answered a clone id that is not one");
    }
    let p = std::path::Path::new(&c.path);
    let ok = p.is_absolute()
        && c.path.len() <= 4096
        && !c.path.chars().any(char::is_control)
        && p.components().all(|x| !matches!(x, std::path::Component::ParentDir))
        && p.file_name().is_some_and(|n| n.to_string_lossy() == format!("clone-{}", c.clone_id));
    if !ok {
        bail!("node {node} answered an unusable clone path");
    }
    Ok(())
}

/// A client for every configured peer, from settings: requests are signed
/// by the signer broker at `[nodes] signer_socket` (never by a key this
/// process reads), and peers are identified by full tailnet identity.
pub fn clients(settings: &crate::config::Settings) -> Result<Vec<NodeClient>> {
    let cfg = &settings.nodes;
    if cfg.peers.is_empty() {
        return Ok(vec![]);
    }
    cfg.check_identities()?;
    let Some(socket) = cfg.signer_socket.as_deref() else {
        bail!(
            "[nodes] signer_socket is not set: node requests are signed only by the signer broker \
             (`nucleus node signer`, run as its own OS user); tasks stay on this machine"
        );
    };
    let ws = settings.workspace_root()?;
    let signer: Arc<dyn RequestSigner> = Arc::new(super::signer::Broker {
        socket: crate::config::expand_home(socket),
        require_other_uid: true,
        workspace: Some(ws.clone()),
    });
    let identity: Arc<dyn IdentityProvider> = Arc::from(super::identity::from_config(cfg)?);
    cfg.peers
        .iter()
        .map(|p| NodeClient::new(ws.clone(), p.clone(), cfg.name.clone(), signer.clone(), identity.clone()).map(|c| c.with_instance(cfg.test_instance)))
        .collect()
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::node::identity::{Fixed, PeerIdentity};
    use crate::node::server::tests::{control_identity, test_node, FAKE_POSTURE, OPERATOR_LOGIN};
    use crate::node::sign::Signer;
    use crate::node::signer::LocalKey;

    pub(crate) async fn start(state: Arc<crate::node::server::NodeState>) -> SocketAddr {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(crate::node::server::serve(state, listener, std::future::pending()));
        addr
    }

    pub(crate) fn test_peer(addr: SocketAddr) -> NodePeer {
        NodePeer {
            dashboard_url: None,
            name: "homelab".into(),
            url: format!("http://{addr}"),
            tailscale_node: "homelab.example-tailnet.ts.net".into(),
            tailscale_stable_id: None,
            tailscale_login: Some(OPERATOR_LOGIN.into()),
            tailscale_tag: None,
        }
    }

    /// A client of the fake node at `addr`, signing with `signer` in
    /// process (tests only: the control plane signs through the broker).
    pub(crate) fn client(addr: SocketAddr, signer: Arc<Signer>, node_identity: &str, caller: &str) -> NodeClient {
        let mut ids = Fixed::default();
        ids.peers.insert(
            addr.ip(),
            PeerIdentity {
                node: node_identity.into(),
                stable_id: String::new(),
                host: node_identity.split('.').next().unwrap().into(),
                login: Some(OPERATOR_LOGIN.into()),
                tags: vec![],
            },
        );
        NodeClient::new(PathBuf::from("/nonexistent-ws"), test_peer(addr), caller.into(), Arc::new(LocalKey(signer)), Arc::new(ids)).unwrap().allow_any_address()
    }

    /// Package S3: a placement or a read of a session takes its permit
    /// (maximum 0) before the request leaves; the capability, health and
    /// promise routes take none (reasons (d) and (a)).
    #[tokio::test]
    async fn a_node_call_takes_its_permit_before_the_request_leaves() {
        use crate::swarm::test_support::{waits_code, ws, Gate, PRIMARY};
        tokio::time::timeout(Duration::from_secs(30), async {
            let signer = Arc::new(Signer::from_pkcs8(&Signer::generate().unwrap()).unwrap());
            let addr: SocketAddr = "127.0.0.1:9".parse().unwrap();
            let w = ws(Gate::NotPrimary);
            let c = client(addr, signer.clone(), "homelab.example-tailnet.ts.net", "mac").with_gate_root(w.path());
            assert_eq!(waits_code(&c.close("s1").await.unwrap_err()), Some("names-other"), "a placement");
            assert_eq!(waits_code(&c.transcript("s1", 0).await.unwrap_err()), Some("names-other"), "a read of a session");
            assert_eq!(waits_code(&c.capabilities().await.unwrap_err()), None, "reason (d): not gated");
            assert_eq!(waits_code(&c.health().await.unwrap_err()), None, "reason (d): not gated");
            for g in [Gate::Off, PRIMARY] {
                let w = ws(g);
                let c = client(addr, signer.clone(), "homelab.example-tailnet.ts.net", "mac").with_gate_root(w.path());
                assert_eq!(waits_code(&c.close("s1").await.unwrap_err()), None, "{g:?}: past the gate");
            }
        })
        .await
        .unwrap();
    }

    /// [`client`] for a node other than `homelab` (its peer name is the
    /// first label of `node_identity`).
    pub(crate) fn client_named(addr: SocketAddr, signer: Arc<Signer>, node_identity: &str, caller: &str) -> NodeClient {
        let mut ids = Fixed::default();
        let host: String = node_identity.split('.').next().unwrap().into();
        ids.peers.insert(addr.ip(), PeerIdentity { node: node_identity.into(), stable_id: String::new(), host: host.clone(), login: Some(OPERATOR_LOGIN.into()), tags: vec![] });
        let mut peer = test_peer(addr);
        peer.name = host;
        peer.tailscale_node = node_identity.into();
        NodeClient::new(std::path::PathBuf::new(), peer, caller.into(), Arc::new(LocalKey(signer)), Arc::new(ids)).unwrap().allow_any_address()
    }

    /// ADR-049 S5: the clone route through the signed client. A refused
    /// request gets the receiver's reason and starts nothing; an accepted
    /// one takes over the connection and carries the bytes both ways (a
    /// receiver that echoes them back here).
    #[tokio::test]
    async fn the_clone_route_takes_over_the_connection() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        struct Echo {
            started: std::sync::Mutex<Vec<(String, String, u64)>>,
        }
        impl crate::swarm::receive::CloneReceiver for Echo {
            fn check(&self, _ws: &std::path::Path, db: &str, sender: &str, term: u64) -> std::result::Result<&'static str, String> {
                if term < 4 {
                    return Err(format!("clone-refused: term {term} from {sender} is lower than 4"));
                }
                crate::swarm::shared::shared_name(db).ok_or_else(|| "clone-refused: not shared".to_string())
            }
            fn start(&self, _ws: &std::path::Path, db: &'static str, sender: &str, term: u64, _sha256: &str, _nonce: &str) -> Result<tokio::process::Child> {
                self.started.lock().unwrap().push((db.into(), sender.into(), term));
                Ok(tokio::process::Command::new("/bin/cat").stdin(std::process::Stdio::piped()).stdout(std::process::Stdio::piped()).kill_on_drop(true).spawn()?)
            }
            fn limit(&self, _ws: &std::path::Path) -> Duration {
                Duration::from_secs(10)
            }
        }
        tokio::time::timeout(Duration::from_secs(30), async {
            let dir = tempfile::tempdir().unwrap();
            let signer = Arc::new(Signer::from_pkcs8(&Signer::generate().unwrap()).unwrap());
            let (state, _host) = test_node(dir.path(), &signer, 2);
            let echo = Arc::new(Echo { started: std::sync::Mutex::new(vec![]) });
            let addr = start(state.with_clone_receiver(echo.clone())).await;
            let c = client(addr, signer.clone(), "homelab.example-tailnet.ts.net", "mac");
            // Refused: the reason, and nothing started.
            let e = c.clone_stream("tasks.db", 3, &"a".repeat(64), &"0".repeat(32)).await.unwrap_err();
            let answered = e.downcast_ref::<NodeAnswered>().unwrap();
            assert_eq!(answered.status, 403);
            assert!(answered.message.contains("lower than 4"), "{}", answered.message);
            assert!(c.clone_stream("approvals.db", 9, &"a".repeat(64), &"0".repeat(32)).await.is_err());
            assert!(echo.started.lock().unwrap().is_empty());
            // Accepted: the bytes go there and back.
            let mut up = c.clone_stream("tasks.db", 5, &"a".repeat(64), &"0".repeat(32)).await.unwrap();
            let payload: Vec<u8> = (0..200_000u32).map(|i| (i % 251) as u8).collect();
            let (mut r, mut w) = tokio::io::split(&mut up);
            let send = async {
                w.write_all(&payload).await.unwrap();
                w.shutdown().await.unwrap();
            };
            let mut back = Vec::new();
            let recv = async { r.read_to_end(&mut back).await.unwrap() };
            tokio::join!(send, recv);
            assert_eq!(back, payload);
            assert_eq!(echo.started.lock().unwrap().as_slice(), &[("tasks.db".to_string(), "mac".to_string(), 5)], "the sender is the authenticated caller");
        })
        .await
        .expect("time limit");
    }

    /// ADR-049 C3: the recorded choice reaches the node; a runner the node
    /// does not report is refused with the named reason and nothing starts;
    /// a windowless run takes its brief by submit and is read by result.
    #[tokio::test]
    async fn a_recorded_choice_and_a_windowless_run_through_the_daemon() {
        let dir = tempfile::tempdir().unwrap();
        let signer = Arc::new(Signer::from_pkcs8(&Signer::generate().unwrap()).unwrap());
        let (state, host) = test_node(dir.path(), &signer, 2);
        let addr = start(state).await;
        let c = client(addr, signer.clone(), "homelab.example-tailnet.ts.net", "mac");
        let task = "0123456789abcdef0123456789abcdef".to_string();
        let req = |r: &str, m: &str| SpawnWorker {
            provider: None,
            runner: Some(r.into()),
            model: Some(m.into()),
            task_id: task.clone(),
            profile: "code".into(),
            workdir: None,
            posture: FAKE_POSTURE.into(),
        };
        assert_eq!(c.capabilities().await.unwrap().runners, vec!["claude-code".to_string()]);
        let e = c.spawn_worker(&req("codex", "m-x")).await.unwrap_err();
        assert!(format!("{e:#}").contains(crate::models::CHOICE_ON_NODE), "{e:#}");
        assert_eq!(host.spawned.load(std::sync::atomic::Ordering::SeqCst), 0);
        // A pinned Claude Code model reaches the host as recorded.
        let s = c.spawn_worker(&req("claude-code", "m-cc")).await.unwrap();
        assert_eq!(host.choices.lock().unwrap().last().cloned(), Some((Some("claude-code".into()), Some("m-cc".into()))));
        c.close(&s.session_id).await.unwrap();
        // A node that reports Codex runs it without a window.
        *host.runners.lock().unwrap() = vec!["claude-code".into(), "codex".into()];
        assert!(c.capabilities().await.unwrap().runners.contains(&"codex".to_string()));
        let s = c.spawn_worker(&req("codex", "m-x")).await.unwrap();
        assert_eq!(c.run_result(&s.session_id).await.unwrap().state, "running");
        c.submit(&s.session_id, "the brief").await.unwrap();
        let r = c.run_result(&s.session_id).await.unwrap();
        assert_eq!((r.state.as_str(), r.text.as_deref()), ("done", Some("ran: the brief")));
        c.close(&s.session_id).await.unwrap();
    }

    /// Package S3, reason (b): the daemon accepts a placement only from the
    /// node its own stored answer names as primary; the capability read
    /// stays open.
    #[tokio::test]
    async fn the_daemon_places_work_only_for_the_named_primary() {
        use crate::swarm::test_support::{set_gate, Gate};
        let dir = tempfile::tempdir().unwrap();
        let signer = Arc::new(Signer::from_pkcs8(&Signer::generate().unwrap()).unwrap());
        let (state, host) = test_node(dir.path(), &signer, 2);
        set_gate(dir.path(), Gate::NotPrimary, "");
        let addr = start(state).await;
        let c = client(addr, signer.clone(), "homelab.example-tailnet.ts.net", "mac");
        let req = SpawnWorker {
            provider: None,
            runner: Some("claude-code".into()),
            model: Some("m-cc".into()),
            task_id: "0123456789abcdef0123456789abcdef".into(),
            profile: "code".into(),
            workdir: None,
            posture: FAKE_POSTURE.into(),
        };
        let e = c.spawn_worker(&req).await.unwrap_err();
        assert!(format!("{e:#}").contains("not the primary this node's answer names"), "{e:#}");
        assert_eq!(host.spawned.load(std::sync::atomic::Ordering::SeqCst), 0);
        assert!(c.capabilities().await.is_ok(), "the capability read is not a placement");
        set_gate(dir.path(), Gate::Names("mac"), "");
        let s = c.spawn_worker(&req).await.unwrap();
        c.close(&s.session_id).await.unwrap();
    }

    #[tokio::test]
    async fn a_session_round_trip_through_the_daemon() {
        let dir = tempfile::tempdir().unwrap();
        let signer = Arc::new(Signer::from_pkcs8(&Signer::generate().unwrap()).unwrap());
        let (state, host) = test_node(dir.path(), &signer, 1);
        let addr = start(state).await;
        let c = client(addr, signer.clone(), "homelab.example-tailnet.ts.net", "mac");

        let caps = c.capabilities().await.unwrap();
        assert_eq!(caps.node, "homelab");
        assert_eq!(caps.active_sessions, 0);
        assert!(c.health().await.unwrap().node == "homelab");

        let task = "0123456789abcdef0123456789abcdef".to_string();
        let s = c.spawn_worker(&SpawnWorker { runner: None, model: None, provider: None, task_id: task.clone(), profile: "code".into(), workdir: None, posture: FAKE_POSTURE.into() }).await.unwrap();
        assert_eq!(host.spawned.load(std::sync::atomic::Ordering::SeqCst), 1);
        // The node is full (max_sessions = 1).
        let full = c.spawn_worker(&SpawnWorker { runner: None, model: None, provider: None, task_id: task.clone(), profile: "code".into(), workdir: None, posture: FAKE_POSTURE.into() }).await;
        assert!(format!("{:#}", full.unwrap_err()).contains("503"));

        let off = c.submit(&s.session_id, "hello").await.unwrap();
        assert_eq!(off, 0);
        let t = c.transcript(&s.session_id, off).await.unwrap();
        assert!(t.alive && !t.replaced);
        assert!(t.chunk.contains("echo: hello") && t.chunk.ends_with('\n'));
        let again = c.transcript(&s.session_id, t.end).await.unwrap();
        assert_eq!((again.chunk.as_str(), again.end), ("", t.end));
        assert_eq!(c.ask(&s.session_id, "q", Duration::from_secs(5)).await.unwrap(), "echo: q");

        c.close(&s.session_id).await.unwrap();
        assert!(!host.alive.load(std::sync::atomic::Ordering::SeqCst));
        assert!(c.transcript(&s.session_id, 0).await.is_err());
        // Bad requests.
        assert!(c.spawn_worker(&SpawnWorker { runner: None, model: None, provider: None, task_id: "short".into(), profile: "code".into(), workdir: None, posture: FAKE_POSTURE.into() }).await.is_err());
        assert!(c.spawn_worker(&SpawnWorker { runner: None, model: None, provider: None, task_id: task.clone(), profile: "root".into(), workdir: None, posture: FAKE_POSTURE.into() }).await.is_err());
        assert!(c
            .spawn_worker(&SpawnWorker { runner: None, model: None, provider: None, task_id: task, profile: "code".into(), workdir: Some("/etc".into()), posture: FAKE_POSTURE.into() })
            .await
            .is_err());
    }

    fn spawn_req() -> SpawnWorker {
        SpawnWorker { runner: None, model: None, provider: None, task_id: "0123456789abcdef0123456789abcdef".into(), profile: "code".into(), workdir: None, posture: FAKE_POSTURE.into() }
    }

    /// ADR-049 §6 step 2: a control plane and a node of different instance
    /// kinds refuse each other in both directions; two test instances work.
    #[tokio::test]
    async fn test_instance_control_and_live_node_refuse_each_other() {
        let dir = tempfile::tempdir().unwrap();
        let signer = Arc::new(Signer::from_pkcs8(&Signer::generate().unwrap()).unwrap());
        let (state, host) = crate::node::server::tests::test_node_of(dir.path(), &signer, 2, false);
        let addr = start(state).await;
        let c = client(addr, signer.clone(), "homelab.example-tailnet.ts.net", "mac").with_instance(true);
        // The live node refuses the test control plane's every request …
        assert!(c.capabilities().await.is_err());
        assert!(c.health().await.is_err());
        let e = c.spawn_worker(&spawn_req()).await.unwrap_err();
        assert!(format!("{e:#}").contains("401"), "{e:#}");
        assert_eq!(host.spawned.load(std::sync::atomic::Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn live_control_and_test_node_refuse_each_other() {
        let dir = tempfile::tempdir().unwrap();
        let signer = Arc::new(Signer::from_pkcs8(&Signer::generate().unwrap()).unwrap());
        let (state, host) = crate::node::server::tests::test_node_of(dir.path(), &signer, 2, true);
        let addr = start(state).await;
        // A live control plane (or an older build: neither sends the header).
        let c = client(addr, signer.clone(), "homelab.example-tailnet.ts.net", "mac");
        assert!(c.capabilities().await.is_err());
        assert!(c.spawn_worker(&spawn_req()).await.is_err());
        assert_eq!(host.spawned.load(std::sync::atomic::Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn test_control_and_test_node_work_together() {
        let dir = tempfile::tempdir().unwrap();
        let signer = Arc::new(Signer::from_pkcs8(&Signer::generate().unwrap()).unwrap());
        let (state, host) = crate::node::server::tests::test_node_of(dir.path(), &signer, 2, true);
        let addr = start(state).await;
        let c = client(addr, signer.clone(), "homelab.example-tailnet.ts.net", "mac").with_instance(true);
        assert!(c.capabilities().await.unwrap().test_instance);
        let s = c.spawn_worker(&spawn_req()).await.unwrap();
        assert_eq!(host.spawned.load(std::sync::atomic::Ordering::SeqCst), 1);
        c.close(&s.session_id).await.unwrap();
    }

    /// The control side's own check of the node's report: a node of the
    /// other kind, or one whose report lacks the field (an older build: a
    /// live node), is refused by a test control plane; a live control plane
    /// refuses a test node.
    #[test]
    fn the_report_must_state_the_same_instance_kind() {
        let mut caps: Capabilities = serde_json::from_str(
            r#"{"node":"homelab","os":"linux","arch":"x86_64","cpus":4,"ram_total_mb":1,"ram_available_mb":1,
                "load_1m":0.0,"toolchains":[],"repos":[],"logins":[],"mac_apps":[],"max_sessions":1,
                "active_sessions":0,"version":"0"}"#,
        )
        .unwrap();
        assert!(!caps.test_instance, "missing field: not a test instance");
        assert!(check_same_instance("homelab", true, &caps).is_err(), "test control, older node");
        assert!(check_same_instance("homelab", false, &caps).is_ok(), "live with live");
        caps.test_instance = true;
        assert!(check_same_instance("homelab", true, &caps).is_ok(), "test with test");
        assert!(check_same_instance("homelab", false, &caps).is_err(), "live control, test node");
    }

    #[test]
    fn the_daemon_reads_the_callers_statement() {
        use crate::node::server::check_instance;
        use crate::node::sign::{Refusal, HEADER_INSTANCE};
        let none = axum::http::HeaderMap::new();
        let mut test = axum::http::HeaderMap::new();
        test.insert(HEADER_INSTANCE, "test".parse().unwrap());
        let mut other = axum::http::HeaderMap::new();
        other.insert(HEADER_INSTANCE, "yes".parse().unwrap());
        assert_eq!(check_instance(false, &none), Ok(()));
        assert_eq!(check_instance(true, &test), Ok(()));
        assert_eq!(check_instance(true, &none), Err(Refusal::InstanceMismatch), "missing header at a test node");
        assert_eq!(check_instance(false, &test), Err(Refusal::InstanceMismatch));
        assert_eq!(check_instance(true, &other), Err(Refusal::InstanceMismatch));
        assert_eq!(check_instance(false, &other), Err(Refusal::InstanceMismatch));
    }

    #[tokio::test]
    async fn refusals() {
        let dir = tempfile::tempdir().unwrap();
        let signer = Arc::new(Signer::from_pkcs8(&Signer::generate().unwrap()).unwrap());
        let (state, host) = test_node(dir.path(), &signer, 2);
        let addr = start(state.clone()).await;
        let spawn = SpawnWorker { runner: None, model: None, provider: None, task_id: "0123456789abcdef0123456789abcdef".into(), profile: "agentic".into(), workdir: None, posture: FAKE_POSTURE.into() };

        // A key the node does not know.
        let stranger = Arc::new(Signer::from_pkcs8(&Signer::generate().unwrap()).unwrap());
        let e = client(addr, stranger, "homelab.example-tailnet.ts.net", "mac").spawn_worker(&spawn).await.unwrap_err();
        assert!(format!("{e:#}").contains("401"), "{e:#}");
        // A caller name the node does not know.
        let e = client(addr, signer.clone(), "homelab.example-tailnet.ts.net", "laptop").capabilities().await.unwrap_err();
        assert!(format!("{e:#}").contains("401"), "{e:#}");
        // The client refuses a node whose tailnet identity is not the configured one.
        let e = client(addr, signer.clone(), "imposter.example-tailnet.ts.net", "mac").capabilities().await.unwrap_err();
        assert!(format!("{e:#}").contains("refusing"), "{e:#}");
        assert_eq!(host.spawned.load(std::sync::atomic::Ordering::SeqCst), 0);

        // A request from a tailnet device that is not the caller's machine:
        // same key, but the connection's peer is another node.
        let mut cfg2 = state.cfg.clone();
        cfg2.callers[0].tailscale_node = "other.example-tailnet.ts.net".into();
        let host2 = Arc::new(crate::node::server::tests::FakeHost::new(dir.path()));
        let state2 =
            crate::node::server::NodeState::new(cfg2, dir.path().to_path_buf(), host2.clone(), Arc::new(control_identity()))
                .allow_any_peer();
        let addr2 = start(state2).await;
        let e = client(addr2, signer.clone(), "homelab.example-tailnet.ts.net", "mac").spawn_worker(&spawn).await.unwrap_err();
        assert!(format!("{e:#}").contains("401"), "{e:#}");
        assert_eq!(host2.spawned.load(std::sync::atomic::Ordering::SeqCst), 0);

        // A peer tailscaled does not know at all.
        let state3 = crate::node::server::NodeState::new(
            state.cfg.clone(),
            dir.path().to_path_buf(),
            host2.clone(),
            Arc::new(Fixed::default()),
        )
        .allow_any_peer();
        let addr3 = start(state3).await;
        let e = client(addr3, signer.clone(), "homelab.example-tailnet.ts.net", "mac").capabilities().await.unwrap_err();
        assert!(format!("{e:#}").contains("401"), "{e:#}");
    }

    #[tokio::test]
    async fn tampered_and_replayed_requests_are_refused() {
        let dir = tempfile::tempdir().unwrap();
        let signer = Arc::new(Signer::from_pkcs8(&Signer::generate().unwrap()).unwrap());
        let (state, host) = test_node(dir.path(), &signer, 2);
        let addr = start(state).await;
        let http = reqwest::Client::builder().no_proxy().build().unwrap();
        let body = serde_json::to_vec(&SpawnWorker { runner: None, model: None, provider: None,
            task_id: "0123456789abcdef0123456789abcdef".into(),
            profile: "agentic".into(),
            workdir: None,
            posture: FAKE_POSTURE.into(),
        })
        .unwrap();
        let ts = chrono::Utc::now().timestamp();
        let nonce = sign::nonce();
        let sig = signer.sign(&sign::canonical("homelab", "mac", "POST", "/v1/sessions", ts, &nonce, &body));
        let send = |b: Vec<u8>, path: &str| {
            http.post(format!("http://{addr}{path}"))
                .header(sign::HEADER_CALLER, "mac")
                .header(sign::HEADER_TIMESTAMP, ts.to_string())
                .header(sign::HEADER_NONCE, &nonce)
                .header(sign::HEADER_SIGNATURE, &sig)
                .header("content-type", "application/json")
                .body(b)
                .send()
        };
        // A changed body or path breaks the signature.
        let mut tampered = body.clone();
        tampered[10] ^= 1;
        assert_eq!(send(tampered, "/v1/sessions").await.unwrap().status(), 401);
        assert_eq!(send(body.clone(), "/v1/sessions?x=1").await.unwrap().status(), 401);
        // The genuine request works once; the replay is refused.
        assert_eq!(send(body.clone(), "/v1/sessions").await.unwrap().status(), 200);
        assert_eq!(send(body.clone(), "/v1/sessions").await.unwrap().status(), 401);
        assert_eq!(host.spawned.load(std::sync::atomic::Ordering::SeqCst), 1);
        // No signature at all.
        let r = http.get(format!("http://{addr}/v1/capabilities")).send().await.unwrap();
        assert_eq!(r.status(), 401);
    }

    #[test]
    fn peer_urls() {
        let signer = Arc::new(Signer::from_pkcs8(&Signer::generate().unwrap()).unwrap());
        let mk = |url: &str| {
            NodeClient::new(
                PathBuf::from("/nonexistent-ws"),
                NodePeer {
                    dashboard_url: None,
                    name: "n".into(),
                    url: url.into(),
                    tailscale_node: "n.example-tailnet.ts.net".into(),
                    tailscale_stable_id: None,
                    tailscale_login: None,
                    tailscale_tag: None,
                },
                "c".into(),
                Arc::new(LocalKey(signer.clone())),
                Arc::new(Fixed::default()),
            )
            .unwrap()
        };
        assert!(mk("http://100.64.1.2:7787").addr().is_ok());
        assert!(mk("http://127.0.0.1:7787").addr().is_err());
        assert!(mk("http://node.example-tailnet.ts.net:7787").addr().is_err());
        assert!(mk("https://100.64.1.2:7787").addr().is_err());
        assert!(mk("http://100.64.1.2").addr().is_err());
    }

    /// Review L3: a node that answers a malformed session id or window is
    /// refused before anything is stored or put into a URL; an oversized
    /// answer is cut off.
    #[tokio::test]
    async fn node_answers_are_checked() {
        let dir = tempfile::tempdir().unwrap();
        let signer = Arc::new(Signer::from_pkcs8(&Signer::generate().unwrap()).unwrap());
        let (state, host) = test_node(dir.path(), &signer, 2);
        host.bad_ids.store(true, std::sync::atomic::Ordering::SeqCst);
        let addr = start(state).await;
        let c = client(addr, signer.clone(), "homelab.example-tailnet.ts.net", "mac");
        let e = c
            .spawn_worker(&SpawnWorker { runner: None, model: None, provider: None, task_id: "e".repeat(32), profile: "agentic".into(), workdir: None, posture: FAKE_POSTURE.into() })
            .await
            .unwrap_err();
        assert!(format!("{e:#}").contains("not a UUID"), "{e:#}");
        let ok = Spawned { session_id: uuid::Uuid::new_v4().to_string(), tmux_target: "@12".into(), transcript_path: "/x".into() };
        assert!(check_spawned("n", &ok).is_ok());
        assert!(check_spawned("n", &Spawned { tmux_target: "x:@1".into(), ..ok.clone() }).is_err());
        assert!(check_spawned("n", &Spawned { tmux_target: "@1;rm".into(), ..ok.clone() }).is_err());
        assert!(check_spawned("n", &Spawned { transcript_path: "a\nb".into(), ..ok.clone() }).is_err());

        // An answer larger than the cap.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let big_addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            use tokio::io::AsyncWriteExt;
            let (mut s, _) = listener.accept().await.unwrap();
            let mut buf = vec![0u8; 8192];
            let _ = tokio::io::AsyncReadExt::read(&mut s, &mut buf).await;
            let _ = s.write_all(b"HTTP/1.1 200 OK\r\ncontent-type: application/json\r\n\r\n").await;
            let chunk = vec![b' '; 1024 * 1024];
            for _ in 0..(MAX_RESPONSE_BYTES / chunk.len() + 2) {
                if s.write_all(&chunk).await.is_err() {
                    break;
                }
            }
        });
        let e = client(big_addr, signer, "homelab.example-tailnet.ts.net", "mac").health().await.unwrap_err();
        assert!(format!("{e:#}").contains("larger than"), "{e:#}");
    }

    /// Review M3 at the client: a node whose address belongs to a device with
    /// the right short name but another login is not called.
    #[tokio::test]
    async fn the_client_checks_the_full_identity() {
        let signer = Arc::new(Signer::from_pkcs8(&Signer::generate().unwrap()).unwrap());
        let addr: SocketAddr = "127.0.0.1:9".parse().unwrap();
        let mut ids = Fixed::default();
        ids.peers.insert(
            addr.ip(),
            PeerIdentity {
                node: "homelab.example-tailnet.ts.net".into(),
                stable_id: String::new(),
                host: "homelab".into(),
                login: Some("guest@example.com".into()),
                tags: vec![],
            },
        );
        let c = NodeClient::new(PathBuf::from("/nonexistent-ws"), test_peer(addr), "mac".into(), Arc::new(LocalKey(signer)), Arc::new(ids))
            .unwrap()
            .allow_any_address();
        let e = c.capabilities().await.unwrap_err();
        assert!(format!("{e:#}").contains("refusing"), "{e:#}");
    }
}
