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
use zeroize::Zeroizing;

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

    /// Whether any text of the state (cookie names, values, domains and
    /// paths, every per-origin storage key and value) holds `value` in a
    /// form a page script can produce cheaply: as it is, in another letter
    /// case, percent-encoded (`encodeURIComponent` or form encoding),
    /// JSON-escaped, base64 or base64url (at any byte alignment inside a
    /// longer encoded text), or hex (review M1: a page that copies the typed
    /// password into a cookie or `localStorage` must not hand it to the
    /// session). An empty value is never found.
    pub fn holds(&self, value: &str) -> bool {
        if value.is_empty() {
            return false;
        }
        let needles = Needles::new(value);
        let mut texts: Vec<&str> = Vec::new();
        for c in &self.cookies {
            texts.extend([c.name.as_str(), c.value.as_str(), c.domain.as_str(), c.path.as_str()]);
            json_texts(&c.rest, &mut texts);
        }
        for o in &self.origins {
            texts.push(o.origin.as_str());
            json_texts(&o.rest, &mut texts);
        }
        texts.into_iter().any(|t| needles.found_in(t))
    }
}

fn json_texts<'a>(m: &'a serde_json::Map<String, serde_json::Value>, out: &mut Vec<&'a str>) {
    fn walk<'a>(v: &'a serde_json::Value, out: &mut Vec<&'a str>) {
        match v {
            serde_json::Value::String(s) => out.push(s),
            serde_json::Value::Array(a) => a.iter().for_each(|x| walk(x, out)),
            serde_json::Value::Object(o) => json_texts(o, out),
            _ => {}
        }
    }
    for (k, v) in m {
        out.push(k);
        walk(v, out);
    }
}

/// The encoded forms of one secret value, zeroed on drop.
struct Needles {
    /// Compared as they are: the value, its JSON escape, base64 forms.
    exact: Vec<Zeroizing<String>>,
    /// Compared with a lowercased text: the lowercased value and its hex.
    folded: Vec<Zeroizing<String>>,
}

impl Needles {
    fn new(value: &str) -> Self {
        use base64::Engine;
        let mut exact = vec![Zeroizing::new(value.to_string())];
        let json = Zeroizing::new(serde_json::to_string(value).unwrap_or_default());
        exact.push(Zeroizing::new(json.trim_matches('"').to_string()));
        // base64 of the value at each alignment inside a longer text: only
        // the characters every bit of which comes from the value.
        let bytes = value.as_bytes();
        for k in 0..3usize {
            let mut buf = Zeroizing::new(vec![0u8; k]);
            buf.extend_from_slice(bytes);
            for engine in [&base64::engine::general_purpose::STANDARD, &base64::engine::general_purpose::URL_SAFE] {
                let enc = Zeroizing::new(engine.encode(&*buf));
                let start = (k * 8).div_ceil(6);
                let end = (buf.len() * 8) / 6;
                if end >= start + 4 {
                    exact.push(Zeroizing::new(enc[start..end].to_string()));
                }
            }
        }
        let mut hex = Zeroizing::new(String::with_capacity(bytes.len() * 2));
        for b in bytes {
            hex.push_str(&format!("{b:02x}"));
        }
        let folded = vec![Zeroizing::new(value.to_lowercase()), hex];
        exact.retain(|n| !n.is_empty());
        exact.dedup();
        Self { exact, folded }
    }

    fn found_in(&self, text: &str) -> bool {
        let variants = [Zeroizing::new(text.to_string()), percent_decoded(text, false), percent_decoded(text, true)];
        variants.iter().any(|t| {
            let lower = Zeroizing::new(t.to_lowercase());
            self.exact.iter().any(|n| t.contains(n.as_str())) || self.folded.iter().any(|n| lower.contains(n.as_str()))
        })
    }
}

/// `text` with every `%XX` decoded (and `+` as a space with `plus`); bytes
/// that are not UTF-8 after decoding become U+FFFD.
fn percent_decoded(text: &str, plus: bool) -> Zeroizing<String> {
    let b = text.as_bytes();
    let mut out = Zeroizing::new(Vec::with_capacity(b.len()));
    let mut i = 0;
    while i < b.len() {
        let hex = |c: u8| (c as char).to_digit(16).map(|d| d as u8);
        match b[i] {
            b'%' if i + 2 < b.len() => {
                if let (Some(h), Some(l)) = (hex(b[i + 1]), hex(b[i + 2])) {
                    out.push(h * 16 + l);
                    i += 3;
                    continue;
                }
                out.push(b'%');
            }
            b'+' if plus => out.push(b' '),
            c => out.push(c),
        }
        i += 1;
    }
    Zeroizing::new(String::from_utf8_lossy(&out).into_owned())
}

/// Merge `new` (already limited to `origins`) into the storage-state file
/// at `path`: the file's cookies that apply to those origins' hosts and its
/// storage of those origins are replaced; everything else stays. Written
/// through a temporary file with mode 0600 and a rename, under an exclusive
/// `flock` on `<path>.lock`, so concurrent merges (two logins, or
/// `tools/playwright-auth` taking the same lock) do not lose updates
/// (review L8).
pub fn merge_into_file(path: &Path, new: StorageState, origins: &[HttpsOrigin]) -> Result<()> {
    use std::os::fd::AsRawFd;
    use std::os::unix::fs::OpenOptionsExt;
    let lock_path = path.with_extension("json.lock");
    let lock = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .mode(0o600)
        .open(&lock_path)
        .with_context(|| format!("opening {}", lock_path.display()))?;
    // SAFETY: flock on an open descriptor; released when `lock` is closed.
    if unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX) } != 0 {
        return Err(std::io::Error::last_os_error()).with_context(|| format!("locking {}", lock_path.display()));
    }
    let out = merge_locked(path, new, origins);
    drop(lock);
    out
}

fn merge_locked(path: &Path, new: StorageState, origins: &[HttpsOrigin]) -> Result<()> {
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

    /// Review M1: the password copied into a cookie or `localStorage` by
    /// a page script is found in every common encoding; other values are not.
    #[test]
    fn finds_the_password_in_any_common_encoding() {
        use base64::Engine;
        use base64::engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD};
        let pw = "S1te pass/Qx9+é";
        let b64 = |s: &str| STANDARD.encode(s);
        let hex: String = pw.bytes().map(|b| format!("{b:02X}")).collect();
        let pct: String = url::form_urlencoded::byte_serialize(pw.as_bytes()).collect();
        let uri = pct.replace('+', "%20");
        let forms = [
            pw.to_string(),
            pw.to_uppercase(),
            format!("pw={uri}; path=/"),
            pct.clone(),
            b64(pw),
            URL_SAFE_NO_PAD.encode(pw),
            // Inside a longer encoded text, at each byte alignment.
            b64(&format!("{{\"u\":\"a\",\"p\":\"{pw}\"}}")),
            b64(&format!("x{pw}")),
            b64(&format!("xy{pw}")),
            // base64 then percent-encoded (a cookie value).
            url::form_urlencoded::byte_serialize(b64(pw).as_bytes()).collect(),
            hex.clone(),
            hex.to_lowercase(),
            serde_json::json!({ "draft": { "password": pw } }).to_string(),
        ];
        for (i, f) in forms.iter().enumerate() {
            let mut c = cookie("c", "login.example.com");
            c.value = f.clone();
            assert!(StorageState { cookies: vec![c], origins: vec![] }.holds(pw), "cookie form {i}: {f}");
            let rest = serde_json::json!({"localStorage": [{"name": "autosave", "value": f}]});
            let o = OriginState { origin: "https://login.example.com".into(), rest: rest.as_object().unwrap().clone() };
            assert!(StorageState { cookies: vec![], origins: vec![o] }.holds(pw), "storage form {i}: {f}");
            // In a storage key.
            let rest = serde_json::json!({"localStorage": [{"name": f, "value": "1"}]});
            let o = OriginState { origin: "https://login.example.com".into(), rest: rest.as_object().unwrap().clone() };
            assert!(StorageState { cookies: vec![], origins: vec![o] }.holds(pw), "storage key form {i}: {f}");
        }
        let clean = StorageState { cookies: vec![cookie("sid", "login.example.com")], origins: vec![origin_state("https://login.example.com")] };
        assert!(!clean.holds(pw));
        assert!(!clean.holds(""));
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

    /// Review L8: concurrent merges of different origins keep every update.
    #[test]
    fn concurrent_merges_lose_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let path = std::sync::Arc::new(dir.path().join("playwright-storage.json"));
        let threads: Vec<_> = (0..8)
            .map(|i| {
                let path = path.clone();
                std::thread::spawn(move || {
                    let host = format!("s{i}.example.com");
                    let origins = vec![HttpsOrigin::parse(&format!("https://{host}")).unwrap()];
                    for _ in 0..10 {
                        let new = StorageState { cookies: vec![cookie(&format!("c{i}"), &host)], origins: vec![] };
                        merge_into_file(&path, new, &origins).unwrap();
                    }
                })
            })
            .collect();
        for t in threads {
            t.join().unwrap();
        }
        let after: StorageState = serde_json::from_slice(&std::fs::read(&*path).unwrap()).unwrap();
        let mut names: Vec<String> = after.cookies.iter().map(|c| c.name.clone()).collect();
        names.sort();
        assert_eq!(names, (0..8).map(|i| format!("c{i}")).collect::<Vec<_>>());
    }
}
