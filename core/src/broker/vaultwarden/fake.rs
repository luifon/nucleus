//! A fake Bitwarden-protocol server for the adapter's tests: the endpoints
//! the broker uses (`/alive`, prelogin, password and refresh-token grants,
//! the account profile, one cipher by id), with real cryptography, on a
//! loopback port. It records every request so a test can check what the
//! adapter sent.

use super::crypto::{SymKey, master_key, server_hash, stretch, testenc};
use super::crypto::Kdf;
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

pub const EMAIL: &str = "machine-a@example.com";
pub const PASSWORD: &str = "fake master password 1";
pub const ORG: &str = "11111111-1111-1111-1111-111111111111";
pub const OTHER_ORG: &str = "22222222-2222-2222-2222-222222222222";
/// The adapter's floor (review M2); `profile.dev.package.pbkdf2` keeps it fast.
pub const ITERATIONS: u32 = 600_000;

#[derive(Debug, Clone)]
pub struct Recorded {
    pub method: String,
    pub path: String,
    pub headers: String,
    pub body: String,
}

pub struct State {
    pub requests: Vec<Recorded>,
    pub access_tokens: Vec<String>,
    /// Ciphers by id, as the server stores them (JSON with cipher strings).
    pub ciphers: HashMap<String, serde_json::Value>,
    /// Ids the account may read (its collection). Others answer 404.
    pub visible: Vec<String>,
    /// Access tokens expire at once (forces a renewal on each fetch).
    pub short_tokens: bool,
    /// Answer prelogin with this instead of the account's KDF (a downgrade).
    pub prelogin: Option<serde_json::Value>,
}

pub struct FakeServer {
    pub port: u16,
    pub state: Arc<Mutex<State>>,
    pub org_key: Arc<SymKey>,
}

pub struct Item<'a> {
    pub id: &'a str,
    pub org: Option<&'a str>,
    pub username: &'a str,
    pub password: &'a str,
    pub fields: &'a [(&'a str, &'a str)],
    /// Encrypt the fields under an item key (itself under the org key).
    pub item_key: bool,
    pub visible: bool,
}

impl FakeServer {
    pub async fn start() -> Self {
        let mk = master_key(PASSWORD, EMAIL, Kdf::Pbkdf2 { iterations: ITERATIONS }).unwrap();
        let hash = server_hash(&mk, PASSWORD).to_string();
        let stretched = stretch(&mk);
        let user_key = testenc::random_key();
        let enc_user_key = testenc::encrypt(user_key.bytes(), &stretched);
        let mut rng = rsa::rand_core::OsRng;
        let private = rsa::RsaPrivateKey::new(&mut rng, 1024).unwrap();
        let public = rsa::RsaPublicKey::from(&private);
        let der = {
            use rsa::pkcs8::EncodePrivateKey;
            private.to_pkcs8_der().unwrap().as_bytes().to_vec()
        };
        let enc_private = testenc::encrypt(&der, &user_key);
        let org_key = Arc::new(testenc::random_key());
        let enc_org = testenc::encrypt_rsa(org_key.bytes(), &public);
        let state = Arc::new(Mutex::new(State {
            requests: Vec::new(),
            access_tokens: Vec::new(),
            ciphers: HashMap::new(),
            visible: Vec::new(),
            short_tokens: false,
            prelogin: None,
        }));
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let st = state.clone();
        tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else { return };
                let st = st.clone();
                let (hash, enc_user_key, enc_private, enc_org) = (hash.clone(), enc_user_key.clone(), enc_private.clone(), enc_org.clone());
                tokio::spawn(async move {
                    loop {
                        let Some(req) = read_request(&mut sock).await else { return };
                        let (status, body) = route(&st, &req, &hash, &enc_user_key, &enc_private, &enc_org);
                        st.lock().unwrap().requests.push(req);
                        let resp = format!(
                            "HTTP/1.1 {status}\r\ncontent-type: application/json\r\ncontent-length: {}\r\n\r\n{body}",
                            body.len()
                        );
                        if sock.write_all(resp.as_bytes()).await.is_err() {
                            return;
                        }
                    }
                });
            }
        });
        Self { port, state, org_key }
    }

    pub fn url(&self) -> url::Url {
        url::Url::parse(&format!("http://127.0.0.1:{}/", self.port)).unwrap()
    }

    pub fn add(&self, it: Item<'_>) {
        let item_key = it.item_key.then(testenc::random_key);
        let k: &SymKey = item_key.as_ref().unwrap_or(&self.org_key);
        let enc = |s: &str| testenc::encrypt(s.as_bytes(), k);
        let fields: Vec<_> =
            it.fields.iter().map(|(n, v)| serde_json::json!({ "type": 1, "name": enc(n), "value": enc(v) })).collect();
        let v = serde_json::json!({
            "id": it.id,
            "organizationId": it.org,
            "type": 1,
            "name": enc("item name"),
            "key": item_key.as_ref().map(|ik| testenc::encrypt(ik.bytes(), &self.org_key)),
            "login": { "username": enc(it.username), "password": enc(it.password) },
            "fields": fields,
            "notes": null,
        });
        let mut st = self.state.lock().unwrap();
        st.ciphers.insert(it.id.to_string(), v);
        if it.visible {
            st.visible.push(it.id.to_string());
        }
    }

    pub fn requests(&self) -> Vec<Recorded> {
        self.state.lock().unwrap().requests.clone()
    }
}

async fn read_request(sock: &mut tokio::net::TcpStream) -> Option<Recorded> {
    let mut buf = Vec::new();
    let mut one = [0u8; 1024];
    let head_end = loop {
        if let Some(p) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break p + 4;
        }
        let n = sock.read(&mut one).await.ok()?;
        if n == 0 {
            return None;
        }
        buf.extend_from_slice(&one[..n]);
    };
    let head = String::from_utf8_lossy(&buf[..head_end]).into_owned();
    let len: usize = head
        .lines()
        .find_map(|l| l.to_ascii_lowercase().strip_prefix("content-length:").map(|v| v.trim().parse().unwrap_or(0)))
        .unwrap_or(0);
    while buf.len() < head_end + len {
        let n = sock.read(&mut one).await.ok()?;
        if n == 0 {
            return None;
        }
        buf.extend_from_slice(&one[..n]);
    }
    let mut first = head.lines().next()?.split_whitespace();
    let method = first.next()?.to_string();
    let path = first.next()?.to_string();
    Some(Recorded { method, path, headers: head.clone(), body: String::from_utf8_lossy(&buf[head_end..head_end + len]).into_owned() })
}

fn form(body: &str) -> HashMap<String, String> {
    url::form_urlencoded::parse(body.as_bytes()).into_owned().collect()
}

fn bearer(st: &State, req: &Recorded) -> bool {
    req.headers.lines().any(|l| {
        l.to_ascii_lowercase().starts_with("authorization: bearer ")
            && st.access_tokens.iter().any(|t| l[22..].trim() == t)
    })
}

fn route(
    st: &Arc<Mutex<State>>,
    req: &Recorded,
    hash: &str,
    enc_user_key: &str,
    enc_private: &str,
    enc_org: &str,
) -> (&'static str, String) {
    let mut st = st.lock().unwrap();
    let new_token = |st: &mut State| {
        let t = uuid::Uuid::new_v4().to_string();
        st.access_tokens.push(t.clone());
        t
    };
    match (req.method.as_str(), req.path.as_str()) {
        ("GET", "/alive") => ("200 OK", "\"2026-11-11T00:00:00Z\"".into()),
        ("POST", "/identity/accounts/prelogin") => {
            let answer = st.prelogin.clone().unwrap_or_else(
                || serde_json::json!({ "kdf": 0, "kdfIterations": ITERATIONS, "kdfMemory": null, "kdfParallelism": null }),
            );
            ("200 OK", answer.to_string())
        }
        ("POST", "/identity/connect/token") => {
            let f = form(&req.body);
            let expires = if st.short_tokens { 1 } else { 3600 };
            match f.get("grant_type").map(String::as_str) {
                Some("password") if f.get("username").map(String::as_str) == Some(EMAIL) && f.get("password").map(String::as_str) == Some(hash) => {
                    let t = new_token(&mut st);
                    (
                        "200 OK",
                        serde_json::json!({
                            "access_token": t, "expires_in": expires, "token_type": "Bearer",
                            "refresh_token": "refresh-1", "Key": enc_user_key, "PrivateKey": enc_private,
                        })
                        .to_string(),
                    )
                }
                Some("refresh_token") if f.get("refresh_token").map(String::as_str) == Some("refresh-1") => {
                    let t = new_token(&mut st);
                    ("200 OK", serde_json::json!({ "access_token": t, "expires_in": expires, "refresh_token": "refresh-1" }).to_string())
                }
                _ => ("400 Bad Request", serde_json::json!({ "error": "invalid_grant" }).to_string()),
            }
        }
        ("GET", "/api/accounts/profile") if bearer(&st, req) => (
            "200 OK",
            serde_json::json!({ "organizations": [ { "id": ORG, "key": enc_org } ] }).to_string(),
        ),
        ("GET", p) if p.starts_with("/api/ciphers/") && bearer(&st, req) => {
            let id = &p["/api/ciphers/".len()..];
            match st.ciphers.get(id) {
                Some(c) if st.visible.iter().any(|v| v == id) => ("200 OK", c.to_string()),
                _ => ("404 Not Found", serde_json::json!({ "message": "Cipher doesn't exist" }).to_string()),
            }
        }
        _ => ("401 Unauthorized", "{}".into()),
    }
}
