//! What the sync gate reads from Syncthing's REST API (ADR-047 §5).
//!
//! Three calls, all read-only:
//!
//! - `GET /rest/system/connections` — which devices are connected now, and
//!   since when (`startedAt`);
//! - `GET /rest/db/status?folder=<id>` — the folder's local state (`idle`,
//!   `scanning`, `syncing`, …) and what this machine still needs;
//! - `GET /rest/db/completion?folder=<id>&device=<device>` — the **peer's**
//!   completion (what the peer still needs from the cluster) and
//!   `remoteState`: `valid` once the peer's cluster configuration says it
//!   shares the folder, `notSharing` or `paused` otherwise, `unknown` before
//!   it arrived.
//!
//! Nucleus never configures Syncthing through this API. The API key comes
//! from `NUCLEUS_SYNCTHING_API_KEY` (`.env`); the URL must be loopback and
//! the client uses no proxy, so the key is never sent off the machine.

use anyhow::{bail, Context, Result};
use serde::Deserialize;
use std::collections::HashMap;
use std::time::Duration;

pub const API_KEY_ENV: &str = "NUCLEUS_SYNCTHING_API_KEY";

/// The folder's local state, as `/rest/db/status` reports it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FolderStatus {
    pub state: String,
    /// Items this device still needs (from any peer).
    pub need_items: u64,
}

/// A peer's completion of the folder, as `/rest/db/completion` reports it.
/// This is what the **peer** still needs; it says nothing about whether
/// this machine is up to date, so the gate uses it only to describe the
/// sync and to skip a peer that does not share the folder.
#[derive(Debug, Clone, PartialEq)]
pub struct Completion {
    pub completion: f64,
    pub need_bytes: u64,
    pub need_deletes: u64,
    /// `valid`, `notSharing`, `paused`, `unknown`; `None` from a Syncthing
    /// that does not report it.
    pub remote_state: Option<String>,
}

/// A connected device.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Connected {
    pub device: String,
    /// When the connection was established, when Syncthing reports it.
    pub started_at: Option<chrono::DateTime<chrono::Utc>>,
}

impl Completion {
    /// In sync with that peer: 100% and nothing left to move.
    pub fn complete(&self) -> bool {
        self.completion >= 100.0 && self.need_bytes == 0 && self.need_deletes == 0
    }
}

#[async_trait::async_trait]
pub trait Api: Send + Sync {
    /// Devices that are connected now.
    async fn connected(&self) -> Result<Vec<Connected>>;
    async fn folder_status(&self, folder: &str) -> Result<FolderStatus>;
    async fn completion(&self, folder: &str, device: &str) -> Result<Completion>;
}

/// Syncthing's REST API over loopback HTTP.
pub struct Http {
    base: String,
    key: String,
    client: reqwest::Client,
}

impl Http {
    /// `url` must be `http://` on a loopback address (`127.0.0.1`, `::1` or
    /// `localhost`); the key is the operator's.
    pub fn new(url: &str, key: &str) -> Result<Self> {
        check_loopback(url)?;
        if key.trim().is_empty() {
            bail!("{API_KEY_ENV} is empty: the sync gate cannot read Syncthing's API");
        }
        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(10))
            .redirect(reqwest::redirect::Policy::none())
            // The key goes to loopback only: never through an HTTP proxy
            // from the environment (reqwest uses one by default, loopback
            // included).
            .no_proxy()
            .build()?;
        Ok(Self { base: url.trim_end_matches('/').to_string(), key: key.to_string(), client })
    }

    /// The API with the key from the environment.
    pub fn from_env(url: &str) -> Result<Self> {
        let key = std::env::var(API_KEY_ENV).unwrap_or_default();
        Self::new(url, &key)
    }

    async fn get<T: serde::de::DeserializeOwned>(&self, path: &str, query: &[(&str, &str)]) -> Result<T> {
        let resp = self
            .client
            .get(format!("{}{path}", self.base))
            .header("X-API-Key", &self.key)
            .query(query)
            .send()
            .await
            .with_context(|| format!("Syncthing API {path}"))?;
        let status = resp.status();
        if !status.is_success() {
            bail!("Syncthing API {path}: HTTP {status}");
        }
        let bytes = resp.bytes().await?;
        if bytes.len() > 4 << 20 {
            bail!("Syncthing API {path}: answer too large");
        }
        serde_json::from_slice(&bytes).with_context(|| format!("Syncthing API {path}: unexpected answer"))
    }
}

/// Refuse anything but plain HTTP to a loopback host.
pub fn check_loopback(url: &str) -> Result<()> {
    let u = url::Url::parse(url).with_context(|| format!("[vault_sync] syncthing_url {url:?}"))?;
    if u.scheme() != "http" {
        bail!("[vault_sync] syncthing_url must be http:// on this machine (loopback), got {url:?}");
    }
    let ok = match u.host() {
        Some(url::Host::Ipv4(a)) => a.is_loopback(),
        Some(url::Host::Ipv6(a)) => a.is_loopback(),
        Some(url::Host::Domain(d)) => d.eq_ignore_ascii_case("localhost"),
        None => false,
    };
    if !ok {
        bail!("[vault_sync] syncthing_url must point at this machine (127.0.0.1, ::1 or localhost), got {url:?}");
    }
    Ok(())
}

#[derive(Deserialize)]
struct Connections {
    #[serde(default)]
    connections: HashMap<String, Conn>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Conn {
    #[serde(default)]
    connected: bool,
    #[serde(default)]
    started_at: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct DbStatus {
    state: String,
    #[serde(default)]
    need_files: u64,
    #[serde(default)]
    need_deletes: u64,
    #[serde(default)]
    need_directories: u64,
    #[serde(default)]
    need_symlinks: u64,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct DbCompletion {
    completion: f64,
    #[serde(default)]
    need_bytes: u64,
    #[serde(default)]
    need_deletes: u64,
    #[serde(default)]
    remote_state: Option<String>,
}

#[async_trait::async_trait]
impl Api for Http {
    async fn connected(&self) -> Result<Vec<Connected>> {
        let c: Connections = self.get("/rest/system/connections", &[]).await?;
        let mut out: Vec<Connected> = c
            .connections
            .into_iter()
            .filter(|(_, v)| v.connected)
            .map(|(k, v)| Connected {
                device: k,
                started_at: v
                    .started_at
                    .as_deref()
                    .and_then(|s| chrono::DateTime::parse_from_rfc3339(s).ok())
                    .map(|t| t.with_timezone(&chrono::Utc))
                    // Syncthing reports year 1 for "not connected".
                    .filter(|t| chrono::Datelike::year(t) > 2000),
            })
            .collect();
        out.sort_by(|a, b| a.device.cmp(&b.device));
        Ok(out)
    }

    async fn folder_status(&self, folder: &str) -> Result<FolderStatus> {
        let s: DbStatus = self.get("/rest/db/status", &[("folder", folder)]).await?;
        Ok(FolderStatus {
            state: s.state,
            need_items: s.need_files + s.need_deletes + s.need_directories + s.need_symlinks,
        })
    }

    async fn completion(&self, folder: &str, device: &str) -> Result<Completion> {
        let c: DbCompletion = self.get("/rest/db/completion", &[("folder", folder), ("device", device)]).await?;
        Ok(Completion {
            completion: c.completion,
            need_bytes: c.need_bytes,
            need_deletes: c.need_deletes,
            remote_state: c.remote_state,
        })
    }
}

/// Device IDs compare without case and without the dashes Syncthing shows.
pub fn same_device(a: &str, b: &str) -> bool {
    let norm = |s: &str| s.chars().filter(|c| *c != '-').flat_map(char::to_uppercase).collect::<String>();
    norm(a) == norm(b)
}

#[cfg(test)]
pub mod fake {
    //! A fake Syncthing REST API on 127.0.0.1 for the gate tests: the same
    //! three routes, the same JSON shapes, the API key checked.

    use axum::extract::{Query, State};
    use axum::http::{HeaderMap, StatusCode};
    use axum::routing::get;
    use axum::{Json, Router};
    use serde_json::json;
    use std::collections::HashMap;
    use std::sync::{Arc, Mutex};

    pub const KEY: &str = "fake-api-key";

    #[derive(Default)]
    pub struct World {
        pub connected: Vec<String>,
        pub state: String,
        pub need_files: u64,
        /// device → completion percent
        pub completion: HashMap<String, f64>,
        /// device → `remoteState` (default `valid`)
        pub remote_state: HashMap<String, String>,
        /// device → seconds the connection has been up (default an hour)
        pub connected_for: HashMap<String, i64>,
        /// devices whose completion call fails (folder not shared, …)
        pub completion_fails: Vec<String>,
        /// Answer 500 on every route (Syncthing down or broken).
        pub broken: bool,
        pub calls: u64,
    }

    pub type Shared = Arc<Mutex<World>>;

    fn authorized(h: &HeaderMap) -> bool {
        h.get("x-api-key").and_then(|v| v.to_str().ok()) == Some(KEY)
    }

    async fn connections(State(w): State<Shared>, h: HeaderMap) -> Result<Json<serde_json::Value>, StatusCode> {
        if !authorized(&h) {
            return Err(StatusCode::FORBIDDEN);
        }
        let mut w = w.lock().unwrap();
        w.calls += 1;
        if w.broken {
            return Err(StatusCode::INTERNAL_SERVER_ERROR);
        }
        let mut m = serde_json::Map::new();
        for d in &w.connected {
            let age = w.connected_for.get(d).copied().unwrap_or(3600);
            let started = (chrono::Utc::now() - chrono::Duration::seconds(age)).to_rfc3339();
            m.insert(d.clone(), json!({"connected": true, "address": "100.64.0.9:22000", "startedAt": started}));
        }
        m.insert("OFFLINE-PEER".into(), json!({"connected": false, "startedAt": "0001-01-01T00:00:00Z"}));
        Ok(Json(json!({"total": {}, "connections": m})))
    }

    async fn status(
        State(w): State<Shared>,
        h: HeaderMap,
        Query(q): Query<HashMap<String, String>>,
    ) -> Result<Json<serde_json::Value>, StatusCode> {
        if !authorized(&h) || q.get("folder").map(String::as_str) != Some("vault") {
            return Err(StatusCode::NOT_FOUND);
        }
        let w = w.lock().unwrap();
        if w.broken {
            return Err(StatusCode::INTERNAL_SERVER_ERROR);
        }
        Ok(Json(json!({"state": w.state, "needFiles": w.need_files, "needDeletes": 0, "globalFiles": 10})))
    }

    async fn completion(
        State(w): State<Shared>,
        h: HeaderMap,
        Query(q): Query<HashMap<String, String>>,
    ) -> Result<Json<serde_json::Value>, StatusCode> {
        if !authorized(&h) {
            return Err(StatusCode::FORBIDDEN);
        }
        let w = w.lock().unwrap();
        if w.broken {
            return Err(StatusCode::INTERNAL_SERVER_ERROR);
        }
        let dev = q.get("device").cloned().unwrap_or_default();
        if w.completion_fails.contains(&dev) {
            return Err(StatusCode::NOT_FOUND);
        }
        let c = w.completion.get(&dev).copied().unwrap_or(0.0);
        let need = if c >= 100.0 { 0 } else { 4096 };
        let rs = w.remote_state.get(&dev).cloned().unwrap_or_else(|| "valid".into());
        Ok(Json(json!({"completion": c, "needBytes": need, "needDeletes": 0, "remoteState": rs})))
    }

    /// Start the fake on an ephemeral loopback port; returns its URL.
    pub async fn start(world: Shared) -> String {
        let app = Router::new()
            .route("/rest/system/connections", get(connections))
            .route("/rest/db/status", get(status))
            .route("/rest/db/completion", get(completion))
            .with_state(world);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        format!("http://{addr}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};

    #[test]
    fn only_loopback_http_is_accepted() {
        assert!(check_loopback("http://127.0.0.1:8384").is_ok());
        assert!(check_loopback("http://[::1]:8384").is_ok());
        assert!(check_loopback("http://localhost:8384/").is_ok());
        assert!(check_loopback("https://127.0.0.1:8384").is_err());
        assert!(check_loopback("http://100.64.0.2:8384").is_err());
        assert!(check_loopback("http://example.com:8384").is_err());
        assert!(Http::new("http://127.0.0.1:8384", " ").is_err());
    }

    #[test]
    fn device_ids_compare_without_dashes_or_case() {
        assert!(same_device("ABCDEFG-HIJKLMN", "abcdefghijklmn"));
        assert!(!same_device("ABC", "ABD"));
    }

    #[tokio::test]
    async fn reads_the_fake_api() {
        let world: fake::Shared = Arc::new(Mutex::new(fake::World {
            connected: vec!["DEV-A".into()],
            state: "idle".into(),
            completion: [("DEV-A".to_string(), 100.0)].into(),
            ..Default::default()
        }));
        let url = fake::start(world.clone()).await;
        let api = Http::new(&url, fake::KEY).unwrap();
        let conn = api.connected().await.unwrap();
        assert_eq!(conn.len(), 1);
        assert_eq!(conn[0].device, "DEV-A");
        assert!(conn[0].started_at.is_some_and(|t| (chrono::Utc::now() - t).num_seconds() >= 3599));
        let s = api.folder_status("vault").await.unwrap();
        assert_eq!(s.state, "idle");
        let c = api.completion("vault", "DEV-A").await.unwrap();
        assert!(c.complete());
        assert_eq!(c.remote_state.as_deref(), Some("valid"));
        assert!(!api.completion("vault", "DEV-B").await.unwrap().complete());
        // Review M6: a proxy in the environment is not used (the key would
        // go to it in plain HTTP; this one does not exist, so every call
        // through it would fail). reqwest reads the proxy variables when the
        // client is built, so they are set only around `Http::new`.
        let names = ["HTTP_PROXY", "http_proxy", "ALL_PROXY", "all_proxy", "NO_PROXY", "no_proxy"];
        let saved: Vec<_> = names.iter().map(|k| (*k, std::env::var_os(k))).collect();
        for k in &names[..4] {
            std::env::set_var(k, "http://127.0.0.1:9");
        }
        for k in &names[4..] {
            std::env::remove_var(k);
        }
        let proxied = Http::new(&url, fake::KEY);
        for (k, v) in saved {
            match v {
                Some(v) => std::env::set_var(k, v),
                None => std::env::remove_var(k),
            }
        }
        let r = proxied.unwrap().connected().await;
        assert!(r.is_ok(), "the API is reached directly, not through the proxy: {r:?}");
        // A wrong key is refused by the API and reported as an error.
        let bad = Http::new(&url, "wrong").unwrap();
        assert!(bad.connected().await.is_err());
    }
}
