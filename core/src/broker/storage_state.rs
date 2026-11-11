//! Playwright storage state (ADR-022) as the `login` verb hands it over.
//!
//! The broker returns the state of its own browser context after a login,
//! limited to the reference's permitted origins ([`StorageState::limited_to`]).
//! The client (`nucleus broker login`, the workspace user) merges it into
//! the shared storage-state file the isolated session browsers load
//! ([`merge_into_file`]); the broker never writes that file.

use super::origin::HttpsOrigin;
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::path::Path;

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct StorageState {
    #[serde(default)]
    pub cookies: Vec<Cookie>,
    #[serde(default)]
    pub origins: Vec<OriginState>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Cookie {
    pub name: String,
    pub value: String,
    pub domain: String,
    pub path: String,
    /// `expires`, `httpOnly`, `secure`, `sameSite`, kept as they are.
    #[serde(flatten)]
    pub rest: serde_json::Map<String, serde_json::Value>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct OriginState {
    pub origin: String,
    /// `localStorage` (and any other per-origin storage), kept as it is.
    #[serde(flatten)]
    pub rest: serde_json::Map<String, serde_json::Value>,
}

/// A cookie of `domain` is sent to `host` when the host is the domain or a
/// subdomain of it (RFC 6265 §5.1.3; a leading dot is ignored).
pub fn cookie_applies(domain: &str, host: &str) -> bool {
    let d = domain.trim_start_matches('.').to_ascii_lowercase();
    !d.is_empty() && (host == d || host.ends_with(&format!(".{d}")))
}

impl StorageState {
    /// Only the cookies sent to one of `origins`' hosts, and only the
    /// per-origin storage of `origins`.
    pub fn limited_to(self, origins: &[HttpsOrigin]) -> Self {
        let cookies = self
            .cookies
            .into_iter()
            .filter(|c| origins.iter().any(|o| cookie_applies(&c.domain, &o.host)))
            .collect();
        let origins_state = self
            .origins
            .into_iter()
            .filter(|s| HttpsOrigin::parse(&s.origin).is_ok_and(|o| origins.contains(&o)))
            .collect();
        Self { cookies, origins: origins_state }
    }
}

/// Merge `new` (already limited to `origins`) into the storage-state file
/// at `path`: the file's cookies that apply to those origins' hosts and its
/// storage of those origins are replaced; everything else stays. Written
/// through a temporary file with mode 0600 and a rename.
pub fn merge_into_file(path: &Path, new: StorageState, origins: &[HttpsOrigin]) -> Result<()> {
    let mut cur: StorageState = match std::fs::read(path) {
        Ok(b) => serde_json::from_slice(&b).with_context(|| format!("{} is not a storage-state file", path.display()))?,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => StorageState::default(),
        Err(e) => return Err(e).with_context(|| format!("reading {}", path.display())),
    };
    let new = new.limited_to(origins);
    cur.cookies.retain(|c| !origins.iter().any(|o| cookie_applies(&c.domain, &o.host)));
    cur.origins.retain(|s| !HttpsOrigin::parse(&s.origin).is_ok_and(|o| origins.contains(&o)));
    cur.cookies.extend(new.cookies);
    cur.origins.extend(new.origins);
    crate::credential_scan::write_private(path, &serde_json::to_vec_pretty(&cur)?)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cookie(name: &str, domain: &str) -> Cookie {
        let rest = serde_json::json!({"expires": -1, "httpOnly": true, "secure": true, "sameSite": "Lax"});
        Cookie { name: name.into(), value: "v".into(), domain: domain.into(), path: "/".into(), rest: rest.as_object().unwrap().clone() }
    }

    fn origin_state(o: &str) -> OriginState {
        let rest = serde_json::json!({"localStorage": [{"name": "k", "value": "v"}]});
        OriginState { origin: o.into(), rest: rest.as_object().unwrap().clone() }
    }

    #[test]
    fn limited_to_permitted_origins() {
        let origins = vec![HttpsOrigin::parse("https://login.example.com").unwrap()];
        let s = StorageState {
            cookies: vec![cookie("a", ".example.com"), cookie("b", "login.example.com"), cookie("c", "tracker.test"), cookie("d", "other.example.com")],
            origins: vec![origin_state("https://login.example.com"), origin_state("https://tracker.test")],
        }
        .limited_to(&origins);
        let names: Vec<&str> = s.cookies.iter().map(|c| c.name.as_str()).collect();
        assert_eq!(names, vec!["a", "b"]);
        assert_eq!(s.origins.len(), 1);
    }

    #[test]
    fn merge_replaces_only_the_reference_origins() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("playwright-storage.json");
        let before = StorageState {
            cookies: vec![cookie("old", "login.example.com"), cookie("keep", "unrelated.test")],
            origins: vec![origin_state("https://login.example.com"), origin_state("https://unrelated.test")],
        };
        std::fs::write(&path, serde_json::to_vec(&before).unwrap()).unwrap();
        let origins = vec![HttpsOrigin::parse("https://login.example.com").unwrap()];
        let new = StorageState { cookies: vec![cookie("new", "login.example.com")], origins: vec![origin_state("https://login.example.com")] };
        merge_into_file(&path, new, &origins).unwrap();
        let after: StorageState = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        let names: Vec<&str> = after.cookies.iter().map(|c| c.name.as_str()).collect();
        assert_eq!(names, vec!["keep", "new"]);
        assert_eq!(after.origins.len(), 2);
        assert_eq!(after.cookies[1].rest["httpOnly"], serde_json::json!(true));
        assert_eq!(std::fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o600);
    }
}
