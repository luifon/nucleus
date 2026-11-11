//! The control plane's side of a node call (ADR-047 §1).
//!
//! Before every request the client checks who it is talking to: the peer
//! URL must be a tailnet address (an IP literal, so no DNS answer can
//! redirect it), and tailscaled must say that address belongs to the
//! configured `tailscale_node`. Then it signs the request with this
//! machine's key ([`super::sign`]).

use super::capabilities::{Capabilities, Health};
use super::identity::IdentityProvider;
use super::sign::{self, Signer};
use super::{AskRequest, Asked, ErrorBody, SpawnWorker, Spawned, Submitted, TranscriptChunk, TypeText};
use crate::config::NodePeer;
use anyhow::{bail, Context, Result};
use serde::de::DeserializeOwned;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

const CALL_TIMEOUT: Duration = Duration::from_secs(120);

pub struct NodeClient {
    peer: NodePeer,
    /// This machine's node name (the caller the node knows).
    caller: String,
    signer: Arc<Signer>,
    identity: Arc<dyn IdentityProvider>,
    http: reqwest::Client,
    /// Refuse a peer URL that is not a tailnet address. Only tests turn it
    /// off, to reach a daemon on 127.0.0.1.
    require_tailnet: bool,
}

impl std::fmt::Debug for NodeClient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("NodeClient").field("node", &self.peer.name).field("url", &self.peer.url).finish()
    }
}

impl NodeClient {
    pub fn new(peer: NodePeer, caller: String, signer: Arc<Signer>, identity: Arc<dyn IdentityProvider>) -> Result<Self> {
        let http = reqwest::Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .context("building the node HTTP client")?;
        Ok(Self { peer, caller, signer, identity, http, require_tailnet: true })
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
            Some(who) if who.is(&self.peer.tailscale_node) => Ok(()),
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
        let addr = self.addr()?;
        self.verify_peer(addr).await?;
        let bytes = match &body {
            Some(b) => serde_json::to_vec(b)?,
            None => Vec::new(),
        };
        let ts = chrono::Utc::now().timestamp();
        let nonce = sign::nonce();
        let canonical = sign::canonical(&self.peer.name, &self.caller, method.as_str(), path, ts, &nonce, &bytes);
        let url = format!("http://{addr}{path}");
        let mut req = self
            .http
            .request(method, &url)
            .timeout(timeout)
            .header(sign::HEADER_CALLER, &self.caller)
            .header(sign::HEADER_TIMESTAMP, ts.to_string())
            .header(sign::HEADER_NONCE, &nonce)
            .header(sign::HEADER_SIGNATURE, self.signer.sign(&canonical));
        if body.is_some() {
            req = req.header("content-type", "application/json").body(bytes);
        }
        let resp = req.send().await.with_context(|| format!("calling node {}", self.peer.name))?;
        let status = resp.status();
        if status == reqwest::StatusCode::NO_CONTENT {
            return Ok(None);
        }
        let text = resp.text().await.unwrap_or_default();
        if !status.is_success() {
            let msg = serde_json::from_str::<ErrorBody>(&text).map(|e| e.error).unwrap_or(text);
            bail!("node {} answered {}: {}", self.peer.name, status.as_u16(), msg);
        }
        Ok(Some(serde_json::from_str(&text).with_context(|| format!("node {}: unexpected answer", self.peer.name))?))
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
        if c.node != self.peer.name {
            bail!("node {} reports itself as {}", self.peer.name, c.node);
        }
        Ok(c)
    }

    pub async fn health(&self) -> Result<Health> {
        self.call_some(reqwest::Method::GET, "/v1/health", None, Duration::from_secs(15)).await
    }

    pub async fn spawn_worker(&self, req: &SpawnWorker) -> Result<Spawned> {
        self.call_some(reqwest::Method::POST, "/v1/sessions", Some(serde_json::to_value(req)?), Duration::from_secs(180))
            .await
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

    pub async fn transcript(&self, session: &str, offset: u64) -> Result<TranscriptChunk> {
        self.call_some(
            reqwest::Method::GET,
            &format!("/v1/sessions/{session}/transcript?offset={offset}"),
            None,
            CALL_TIMEOUT,
        )
        .await
    }

    pub async fn close(&self, session: &str) -> Result<()> {
        let _: Option<serde_json::Value> =
            self.call(reqwest::Method::DELETE, &format!("/v1/sessions/{session}"), None, Duration::from_secs(30)).await?;
        Ok(())
    }
}

/// A client for every configured peer, from settings: this machine's key
/// and identity provider.
pub fn clients(settings: &crate::config::Settings) -> Result<Vec<NodeClient>> {
    let cfg = &settings.nodes;
    if cfg.peers.is_empty() {
        return Ok(vec![]);
    }
    let signer = Arc::new(Signer::load(&cfg.key_path())?);
    let identity: Arc<dyn IdentityProvider> = Arc::from(super::identity::from_config(cfg)?);
    cfg.peers
        .iter()
        .map(|p| NodeClient::new(p.clone(), cfg.name.clone(), signer.clone(), identity.clone()))
        .collect()
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::node::identity::{Fixed, PeerIdentity};
    use crate::node::server::tests::{test_node, CONTROL_IP};

    pub(crate) async fn start(state: Arc<crate::node::server::NodeState>) -> SocketAddr {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(crate::node::server::serve(state, listener, std::future::pending()));
        addr
    }

    pub(crate) fn client(addr: SocketAddr, signer: Arc<Signer>, node_identity: &str, caller: &str) -> NodeClient {
        let mut ids = Fixed::default();
        ids.peers.insert(
            addr.ip(),
            PeerIdentity { node: node_identity.into(), host: node_identity.split('.').next().unwrap().into(), login: None, tags: vec![] },
        );
        let peer = NodePeer {
            name: "homelab".into(),
            url: format!("http://{addr}"),
            tailscale_node: "homelab.example-tailnet.ts.net".into(),
        };
        NodeClient::new(peer, caller.into(), signer, Arc::new(ids)).unwrap().allow_any_address()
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
        let s = c.spawn_worker(&SpawnWorker { task_id: task.clone(), profile: "code".into(), workdir: None }).await.unwrap();
        assert_eq!(host.spawned.load(std::sync::atomic::Ordering::SeqCst), 1);
        // The node is full (max_sessions = 1).
        let full = c.spawn_worker(&SpawnWorker { task_id: task.clone(), profile: "code".into(), workdir: None }).await;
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
        assert!(c.spawn_worker(&SpawnWorker { task_id: "short".into(), profile: "code".into(), workdir: None }).await.is_err());
        assert!(c.spawn_worker(&SpawnWorker { task_id: task.clone(), profile: "root".into(), workdir: None }).await.is_err());
        assert!(c
            .spawn_worker(&SpawnWorker { task_id: task, profile: "code".into(), workdir: Some("/etc".into()) })
            .await
            .is_err());
    }

    #[tokio::test]
    async fn refusals() {
        let dir = tempfile::tempdir().unwrap();
        let signer = Arc::new(Signer::from_pkcs8(&Signer::generate().unwrap()).unwrap());
        let (state, host) = test_node(dir.path(), &signer, 2);
        let addr = start(state.clone()).await;
        let spawn = SpawnWorker { task_id: "0123456789abcdef0123456789abcdef".into(), profile: "agentic".into(), workdir: None };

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
        let mut ids = Fixed::default();
        ids.peers.insert(
            CONTROL_IP.parse().unwrap(),
            PeerIdentity { node: "mac.example-tailnet.ts.net".into(), host: "mac".into(), login: None, tags: vec![] },
        );
        let host2 = Arc::new(crate::node::server::tests::FakeHost {
            dir: dir.path().to_path_buf(),
            spawned: std::sync::atomic::AtomicUsize::new(0),
            alive: Arc::new(std::sync::atomic::AtomicBool::new(true)),
        });
        let state2 = crate::node::server::NodeState::new(cfg2, dir.path().to_path_buf(), host2.clone(), Arc::new(ids));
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
        );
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
        let body = serde_json::to_vec(&SpawnWorker {
            task_id: "0123456789abcdef0123456789abcdef".into(),
            profile: "agentic".into(),
            workdir: None,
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
                NodePeer { name: "n".into(), url: url.into(), tailscale_node: "n".into() },
                "c".into(),
                signer.clone(),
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
}
