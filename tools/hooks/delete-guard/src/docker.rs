//! Docker listing through the Docker Engine API on its Unix socket (review
//! finding H3: the guard never runs the `docker` program the command names).
//!
//! Only `GET` requests are sent. The socket is the one the docker CLI would
//! use without options: `DOCKER_HOST` (unix:// only), else the endpoint of the
//! current context in `~/.docker/config.json`, else Docker Desktop's
//! `~/.docker/run/docker.sock`, else `/var/run/docker.sock`. A command that
//! picks another daemon (`-H`, `--context`, `--config`, a TCP or SSH host)
//! cannot be listed: it goes to the operator.

use crate::deadline;
use serde_json::Value;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};

pub trait Api {
    /// `GET path` → (status, JSON body).
    fn get(&self, path: &str) -> Result<(u16, Value), String>;
}

/// The real daemon.
pub struct Socket {
    pub path: PathBuf,
}

/// The socket the docker CLI would use, or why it is not a local socket.
pub fn socket_path(home: &Path) -> Result<PathBuf, String> {
    if let Some(h) = std::env::var_os("DOCKER_HOST") {
        let h = h.to_string_lossy().into_owned();
        return h
            .strip_prefix("unix://")
            .map(PathBuf::from)
            .ok_or_else(|| format!("DOCKER_HOST is {h}, not a local socket"));
    }
    if let Some(c) = std::env::var_os("DOCKER_CONTEXT") {
        if c != "default" {
            return Err(format!("DOCKER_CONTEXT is {}", c.to_string_lossy()));
        }
    }
    let config = home.join(".docker/config.json");
    if let Ok(text) = std::fs::read_to_string(&config) {
        let v: Value = serde_json::from_str(&text)
            .map_err(|e| format!("{}: {e}", config.display()))?;
        if let Some(ctx) = v.get("currentContext").and_then(Value::as_str) {
            if ctx != "default" && !ctx.is_empty() {
                return context_socket(home, ctx);
            }
        }
    }
    let desktop = home.join(".docker/run/docker.sock");
    if desktop.exists() {
        return Ok(desktop);
    }
    Ok(PathBuf::from("/var/run/docker.sock"))
}

fn context_socket(home: &Path, name: &str) -> Result<PathBuf, String> {
    let meta = home.join(".docker/contexts/meta");
    let rd = std::fs::read_dir(&meta).map_err(|e| format!("{}: {e}", meta.display()))?;
    for e in rd.flatten() {
        let f = e.path().join("meta.json");
        let Ok(text) = std::fs::read_to_string(&f) else { continue };
        let Ok(v) = serde_json::from_str::<Value>(&text) else { continue };
        if v.get("Name").and_then(Value::as_str) == Some(name) {
            let host = v
                .pointer("/Endpoints/docker/Host")
                .and_then(Value::as_str)
                .unwrap_or("");
            return host
                .strip_prefix("unix://")
                .map(PathBuf::from)
                .ok_or_else(|| format!("docker context {name} uses {host}, not a local socket"));
        }
    }
    Err(format!("docker context {name} is not found"))
}

fn decode_chunked(mut body: &[u8]) -> Result<Vec<u8>, String> {
    let mut out = Vec::new();
    loop {
        let line_end = body
            .windows(2)
            .position(|w| w == b"\r\n")
            .ok_or("bad chunked body")?;
        let size_text = String::from_utf8_lossy(&body[..line_end]);
        let size = usize::from_str_radix(size_text.split(';').next().unwrap_or("").trim(), 16)
            .map_err(|_| "bad chunk size")?;
        body = &body[line_end + 2..];
        if size == 0 {
            return Ok(out);
        }
        if body.len() < size + 2 {
            return Err("short chunk".into());
        }
        out.extend_from_slice(&body[..size]);
        body = &body[size + 2..];
    }
}

impl Api for Socket {
    fn get(&self, path: &str) -> Result<(u16, Value), String> {
        deadline::check()?;
        let mut s = std::os::unix::net::UnixStream::connect(&self.path)
            .map_err(|e| format!("the docker daemon at {} does not answer ({e})", self.path.display()))?;
        let t = deadline::remaining().max(std::time::Duration::from_millis(10));
        let _ = s.set_read_timeout(Some(t));
        let _ = s.set_write_timeout(Some(t));
        write!(s, "GET {path} HTTP/1.1\r\nHost: docker\r\nConnection: close\r\n\r\n")
            .map_err(|e| format!("docker API: {e}"))?;
        let mut raw = Vec::new();
        s.take(64 * 1024 * 1024)
            .read_to_end(&mut raw)
            .map_err(|e| format!("docker API: {e}"))?;
        let split = raw
            .windows(4)
            .position(|w| w == b"\r\n\r\n")
            .ok_or("docker API: no header end")?;
        let head = String::from_utf8_lossy(&raw[..split]).into_owned();
        let mut body = raw[split + 4..].to_vec();
        let status: u16 = head
            .split_whitespace()
            .nth(1)
            .and_then(|s| s.parse().ok())
            .ok_or("docker API: no status")?;
        if head
            .lines()
            .any(|l| l.to_ascii_lowercase().starts_with("transfer-encoding: chunked"))
        {
            body = decode_chunked(&body)?;
        }
        let v = if body.is_empty() {
            Value::Null
        } else {
            serde_json::from_slice(&body).map_err(|e| format!("docker API {path}: {e}"))?
        };
        Ok((status, v))
    }
}

/// Percent-encode a query value.
pub fn enc(s: &str) -> String {
    s.bytes()
        .map(|b| {
            if b.is_ascii_alphanumeric() || b"-_.~".contains(&b) {
                (b as char).to_string()
            } else {
                format!("%{b:02X}")
            }
        })
        .collect()
}

#[cfg(test)]
pub mod fake {
    use super::*;
    use std::collections::HashMap;

    /// Answers by exact path; anything else is a 404.
    #[derive(Default)]
    pub struct Fake {
        pub answers: HashMap<String, (u16, Value)>,
    }

    impl Fake {
        pub fn answer(mut self, path: &str, status: u16, body: Value) -> Self {
            self.answers.insert(path.to_string(), (status, body));
            self
        }
    }

    impl Api for Fake {
        fn get(&self, path: &str) -> Result<(u16, Value), String> {
            Ok(self
                .answers
                .get(path)
                .cloned()
                .unwrap_or((404, Value::Null)))
        }
    }
}
