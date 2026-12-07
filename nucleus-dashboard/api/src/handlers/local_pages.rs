//! Local pages (ADR-053): folders of the operator's own static pages,
//! named in `[[dashboard.local_pages]]` of the untracked nucleus.toml, shown
//! by the page in a sandboxed frame (`sandbox="allow-scripts"`, no
//! `allow-same-origin`). The content belongs to the operator and lives
//! outside this repository; this module only checks the settings and serves
//! the files.
//!
//!   GET /api/local-pages                       — class read: every entry
//!       (slug, title, available, reason) and, for an available page, the
//!       frame's URL with a grant (`route_policy::Grants`)
//!   GET /local-pages/{slug}/{grant}/{*path}    — class grant: one file of
//!       that page's folder
//!
//! The file route needs a grant because the frame has an opaque origin: the
//! browser sends the frame's requests as cross-site and without the
//! dashboard's cookies, so the read check cannot pass for them. Only a
//! browser that passed the read check on the list gets a grant, and a grant
//! opens only the folder of the page it was given for.
//!
//! The file route serves regular files inside the folder only: no `..`, no
//! empty or dot segment, no dotfile, no symlink that resolves outside the
//! folder (opened with directory descriptors, [`open_in_root`]), a fixed
//! type table by extension, at most [`MAX_FILE_BYTES`]. Every
//! answer carries [`CSP`], `nosniff` and `no-store`. Nothing in the folder is
//! run by the dashboard.

use std::path::{Path as FsPath, PathBuf};
use std::sync::Arc;

use axum::{
    extract::{Path, State},
    http::{header, HeaderValue, StatusCode},
    response::{IntoResponse, Json, Response},
    Router,
};
use nucleus_core::config::LocalPageEntry;
use serde::Serialize;
use tower_http::set_header::SetResponseHeaderLayer;

use crate::route_policy::Grants;

/// Where the file route is mounted; also the grants' prefix.
pub const FILES_PREFIX: &str = "/local-pages";
/// The list route.
pub const LIST_PATH: &str = "/api/local-pages";
/// The largest file served.
pub const MAX_FILE_BYTES: u64 = 10 * 1024 * 1024;
/// How long a frame URL from the list stays valid.
pub const GRANT_LIFETIME: std::time::Duration = std::time::Duration::from_secs(12 * 60 * 60);
/// The Content-Security-Policy of every answer of the file route. `sandbox
/// allow-scripts` gives the document an opaque origin wherever it is shown,
/// in the dashboard's frame or opened directly by its URL, so its scripts
/// never run with the dashboard's origin, storage or cookies. Resources only
/// from the dashboard's origin, no `fetch`/XHR/WebSocket, no form posts, no
/// framing by another site. A served file also gets [`scoped_csp`], which
/// limits its resources to its own page's grant path.
pub const CSP: &str = "sandbox allow-scripts; default-src 'none'; img-src 'self' data:; style-src 'self' 'unsafe-inline'; \
                       script-src 'self'; font-src 'self'; connect-src 'none'; frame-ancestors 'self'; base-uri 'none'; \
                       form-action 'none'";

/// The second policy of a served file when the request has no usable
/// `Host`: no resource at all (the page shows without its stylesheets,
/// scripts and images; a browser always sends `Host`).
pub const SCOPED_CSP_WITHOUT_HOST: &str = "default-src 'none'";

/// The second policy of a served file: every resource from under
/// `{host}/local-pages/{slug}/{grant}/`. A browser enforces both policies,
/// so a resource must pass both: [`CSP`] limits it to the dashboard's
/// origin, this one to the page's own path. A CSP source with a path must
/// name a host; Chromium does not match a page's own files with `*` as the
/// host, so the host is the request's `Host` header (`host` or
/// `host:port`), written without a scheme so that it matches the scheme of
/// the page. `None` when the host, slug or grant has a character a policy
/// could not hold as written.
pub fn scoped_csp(host: &str, slug: &str, grant: &str) -> Option<String> {
    let safe = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-');
    let (name, port) = match host.rsplit_once(':') {
        Some((n, p)) => (n, Some(p)),
        None => (host, None),
    };
    let name_ok = !name.is_empty() && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'.');
    let port_ok = port.is_none_or(|p| !p.is_empty() && p.len() <= 5 && p.bytes().all(|b| b.is_ascii_digit()));
    if !name_ok || !port_ok || !safe(slug) || !safe(grant) {
        return None;
    }
    let p = format!("{host}{FILES_PREFIX}/{slug}/{grant}/");
    Some(format!("default-src 'none'; img-src {p} data:; style-src {p} 'unsafe-inline'; script-src {p}; font-src {p}"))
}

/// Slugs that name a route the dashboard already uses (a page of the web
/// app or a server prefix). `web/src/App.test.tsx` checks that every page
/// of the web app is listed here.
pub const RESERVED_SLUGS: &[&str] = &[
    "agents", "api", "assets", "broker", "chat", "diary", "documents", "home", "local-pages", "logins", "needs-you", "news",
    "operator", "pages", "reminders", "skills", "status", "tasks", "usage", "vault",
];

/// The content type of a file name, from its extension; `None` for every
/// other file (refused).
pub fn content_type(name: &str) -> Option<&'static str> {
    let (_, ext) = name.rsplit_once('.')?;
    Some(match ext.to_ascii_lowercase().as_str() {
        "html" => "text/html; charset=utf-8",
        "css" => "text/css; charset=utf-8",
        "js" => "text/javascript; charset=utf-8",
        "json" => "application/json",
        "svg" => "image/svg+xml",
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "webp" => "image/webp",
        "woff2" => "font/woff2",
        _ => return None,
    })
}

/// Why a file of a page is not served.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Refusal {
    /// Missing, outside the folder, a dot name inside it, or not a regular
    /// file (404).
    NotFound,
    /// A type outside the table (415).
    Type,
    /// Larger than [`MAX_FILE_BYTES`] (413).
    TooLarge,
}

/// The most symlinks followed while resolving one path.
const MAX_SYMLINKS: usize = 40;

/// `openat(dir, name)` without following a symlink at `name`, without
/// blocking on a FIFO and without taking a terminal.
fn open_at(dir: std::os::fd::BorrowedFd<'_>, name: &str) -> std::io::Result<std::os::fd::OwnedFd> {
    use std::os::fd::{AsRawFd, FromRawFd};
    let c = std::ffi::CString::new(name).map_err(|_| std::io::Error::from(std::io::ErrorKind::InvalidInput))?;
    let flags = libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_NOCTTY | libc::O_CLOEXEC;
    // SAFETY: `dir` is an open descriptor and `c` a NUL-terminated string.
    let fd = unsafe { libc::openat(dir.as_raw_fd(), c.as_ptr(), flags) };
    if fd < 0 {
        return Err(std::io::Error::last_os_error());
    }
    // SAFETY: `fd` was just opened and is owned by nothing else.
    Ok(unsafe { std::os::fd::OwnedFd::from_raw_fd(fd) })
}

/// The target of the symlink `name` in `dir`.
fn read_link_at(dir: std::os::fd::BorrowedFd<'_>, name: &str) -> std::io::Result<Vec<u8>> {
    use std::os::fd::AsRawFd;
    let c = std::ffi::CString::new(name).map_err(|_| std::io::Error::from(std::io::ErrorKind::InvalidInput))?;
    let mut buf = vec![0u8; libc::PATH_MAX as usize];
    // SAFETY: `buf` has `buf.len()` writable bytes.
    let n = unsafe { libc::readlinkat(dir.as_raw_fd(), c.as_ptr(), buf.as_mut_ptr().cast(), buf.len()) };
    if n < 0 {
        return Err(std::io::Error::last_os_error());
    }
    buf.truncate(n as usize);
    Ok(buf)
}

/// Open the file `segs` (plain names, see [`plain_segments`]) of the folder
/// `root` (an absolute path without symlinks), with descriptors only: every
/// component of `root` and of the path, and of every symlink target met on
/// the way, is opened with `openat(O_NOFOLLOW | O_NONBLOCK)` from the
/// descriptor of the directory before it. A symlink is read with
/// `readlinkat` and its target resolved the same way; `..` returns to the
/// descriptor of the directory before. The file is served only when the
/// chain of names that was actually opened starts with `root`, has no name
/// inside it that starts with a dot, ends in a name of a served type, and
/// the opened descriptor is a regular file of at most [`MAX_FILE_BYTES`].
///
/// A component replaced between two steps cannot move the result out of
/// the folder: each step opens exactly one name from a descriptor already
/// held, never a path, and the final check is on the names of the
/// descriptors held. A FIFO or other special file is opened without
/// blocking and refused by its type.
pub fn open_in_root(root: &FsPath, segs: &[&str]) -> Result<(std::fs::File, &'static str), Refusal> {
    use std::os::fd::AsFd;
    use std::path::Component;
    let mut root_names = Vec::new();
    for c in root.components() {
        match c {
            Component::RootDir => {}
            Component::Normal(n) => root_names.push(n.to_str().ok_or(Refusal::NotFound)?.to_string()),
            _ => return Err(Refusal::NotFound),
        }
    }
    let slash: std::os::fd::OwnedFd = std::fs::File::open("/").map_err(|_| Refusal::NotFound)?.into();
    // The names and descriptors opened so far, below "/".
    let mut chain: Vec<(String, std::os::fd::OwnedFd)> = Vec::new();
    let mut pending: std::collections::VecDeque<String> =
        root_names.iter().cloned().chain(segs.iter().map(|s| s.to_string())).collect();
    let mut links = 0;
    while let Some(name) = pending.pop_front() {
        match name.as_str() {
            "" | "." => continue,
            ".." => {
                chain.pop();
                continue;
            }
            _ => {}
        }
        let opened = {
            let dir = chain.last().map(|(_, fd)| fd.as_fd()).unwrap_or(slash.as_fd());
            match open_at(dir, &name) {
                Ok(fd) => Ok(fd),
                // ELOOP: `name` is a symlink (O_NOFOLLOW).
                Err(e) if e.raw_os_error() == Some(libc::ELOOP) => Err(read_link_at(dir, &name).ok()),
                Err(_) => Err(None),
            }
        };
        match opened {
            Ok(fd) => chain.push((name, fd)),
            Err(None) => return Err(Refusal::NotFound),
            Err(Some(target)) => {
                links += 1;
                if links > MAX_SYMLINKS {
                    return Err(Refusal::NotFound);
                }
                let target = String::from_utf8(target).map_err(|_| Refusal::NotFound)?;
                if target.starts_with('/') {
                    chain.clear();
                }
                for part in target.split('/').rev() {
                    pending.push_front(part.to_string());
                }
            }
        }
    }
    let n = root_names.len();
    if chain.len() <= n || chain[..n].iter().map(|(name, _)| name).ne(root_names.iter()) {
        return Err(Refusal::NotFound);
    }
    if chain[n..].iter().any(|(name, _)| name.starts_with('.')) {
        return Err(Refusal::NotFound);
    }
    let (name, fd) = chain.pop().ok_or(Refusal::NotFound)?;
    let ctype = content_type(&name).ok_or(Refusal::Type)?;
    let file = std::fs::File::from(fd);
    let meta = file.metadata().map_err(|_| Refusal::NotFound)?;
    if !meta.is_file() {
        return Err(Refusal::NotFound);
    }
    if meta.len() > MAX_FILE_BYTES {
        return Err(Refusal::TooLarge);
    }
    Ok((file, ctype))
}

/// Read the file `segs` of `root` ([`open_in_root`]), at most
/// [`MAX_FILE_BYTES`] even when the file grows while it is read.
fn read_in_root(root: &FsPath, segs: &[&str]) -> Result<(Vec<u8>, &'static str), Refusal> {
    use std::io::Read;
    let (file, ctype) = open_in_root(root, segs)?;
    let mut bytes = Vec::new();
    file.take(MAX_FILE_BYTES + 1).read_to_end(&mut bytes).map_err(|_| Refusal::NotFound)?;
    if bytes.len() as u64 > MAX_FILE_BYTES {
        return Err(Refusal::TooLarge);
    }
    Ok((bytes, ctype))
}

/// One configured page after the check.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LocalPage {
    pub slug: String,
    pub title: String,
    /// The folder (canonical), or why the page is not available.
    pub dir: Result<PathBuf, String>,
}

fn check_slug(slug: &str) -> Result<(), String> {
    let ok_chars = slug.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-');
    if slug.is_empty() || slug.len() > 32 || !ok_chars {
        return Err(format!("slug {slug:?} must be 1 to 32 characters of a-z, 0-9 and -"));
    }
    if RESERVED_SLUGS.contains(&slug) {
        return Err(format!("slug {slug:?} is a route the dashboard already uses"));
    }
    Ok(())
}

fn check_title(title: &str) -> Result<(), String> {
    let n = title.chars().count();
    if n == 0 || n > 40 || title.trim().is_empty() {
        return Err(format!("title must be 1 to 40 characters (it has {n})"));
    }
    if title.chars().any(char::is_control) {
        return Err("title must not contain control characters".into());
    }
    Ok(())
}

/// Whether the folder `root` has an `index.html` the file route would
/// serve, checked with the file route's own [`open_in_root`].
fn check_index(root: &FsPath) -> Result<(), Refusal> {
    open_in_root(root, &["index.html"]).map(|_| ())
}

/// The reason for an index that [`check_index`] refused.
fn index_reason(what: &str, refusal: Refusal, when: &str) -> String {
    match refusal {
        Refusal::TooLarge => format!("{what} has an index.html larger than the limit{when}"),
        _ => format!("{what} has no index.html{when} (a regular file inside the folder)"),
    }
}

/// The folder, canonical, when it is an absolute path to a directory that
/// holds an `index.html` the file route would serve.
fn check_dir(dir: &str) -> Result<PathBuf, String> {
    let p = FsPath::new(dir);
    if !p.is_absolute() {
        return Err(format!("dir {dir:?} must be an absolute path"));
    }
    let canonical = std::fs::canonicalize(p).map_err(|e| format!("dir {dir:?} cannot be read: {e}"))?;
    if !canonical.is_dir() {
        return Err(format!("dir {dir:?} is not a directory"));
    }
    check_index(&canonical).map_err(|r| index_reason(&format!("dir {dir:?}"), r, ""))?;
    Ok(canonical)
}

/// Check every entry. A wrong entry is kept, not available, with the reason.
/// One rule for duplicates: the first entry that passes every check takes
/// its slug and its folder; a later entry with that slug, or with a folder
/// that is the same as, inside or around a taken folder, is not available.
/// An entry that fails a check takes nothing, so it cannot hide a later
/// valid entry with its slug.
pub fn check(entries: &[LocalPageEntry]) -> Vec<LocalPage> {
    let mut taken: Vec<(String, PathBuf)> = Vec::new();
    entries
        .iter()
        .map(|e| {
            let slug = e.slug.clone().unwrap_or_default();
            let title = e.title.clone().unwrap_or_default();
            let dir = (|| {
                if !e.unknown.is_empty() {
                    return Err(e.unknown.join("; "));
                }
                let (Some(s), Some(t), Some(d)) = (&e.slug, &e.title, &e.dir) else {
                    return Err("slug, title and dir are all required".to_string());
                };
                check_slug(s)?;
                check_title(t)?;
                let dir = check_dir(d)?;
                if taken.iter().any(|(other, _)| other == s) {
                    return Err(format!("slug {s:?} is used by an earlier entry"));
                }
                if let Some((other, _)) = taken.iter().find(|(_, o)| o.starts_with(&dir) || dir.starts_with(o)) {
                    return Err(format!(
                        "dir {d:?} overlaps the folder of the earlier page {other:?} (the same folder, or one inside the other)"
                    ));
                }
                taken.push((s.clone(), dir.clone()));
                Ok(dir)
            })();
            LocalPage { slug, title, dir }
        })
        .collect()
}

pub struct LocalPagesState {
    pub pages: Vec<LocalPage>,
    pub grants: Arc<Grants>,
}

impl LocalPagesState {
    /// Check `entries` and log every page that is not available.
    pub fn load(entries: &[LocalPageEntry], grants: Arc<Grants>) -> LocalPagesState {
        let pages = check(entries);
        for p in &pages {
            if let Err(why) = &p.dir {
                tracing::warn!("nucleus-dashboard: local page {:?} is not available: {why}", p.slug);
            }
        }
        LocalPagesState { pages, grants }
    }

    fn available(&self, slug: &str) -> Option<&FsPath> {
        // At most one entry per slug is available (`check`).
        self.pages.iter().find_map(|p| if p.slug == slug { p.dir.as_deref().ok() } else { None })
    }
}

/// One entry of `GET /api/local-pages` (ADR-053).
#[derive(Debug, Serialize, ts_rs::TS)]
#[ts(export)]
pub struct LocalPageView {
    pub slug: String,
    pub title: String,
    pub available: bool,
    /// Why the page is not available.
    pub reason: Option<String>,
    /// The frame's URL with a grant, for an available page.
    pub frame_url: Option<String>,
}

/// The list route and the file route, each with its class.
pub fn mounted(state: Arc<LocalPagesState>, gate: Arc<super::operator_gate::OperatorGate>) -> Router {
    use crate::route_policy::{Method::Get, Routes};
    let list_routes = Routes::new("", gate.clone())
        .read(Get, LIST_PATH, list)
        .finish()
        .layer(SetResponseHeaderLayer::overriding(header::CACHE_CONTROL, HeaderValue::from_static("no-store")))
        .with_state(state.clone());
    let files = Routes::new(FILES_PREFIX, gate)
        .grant(Get, "/{scope}/{grant}/{*path}", state.grants.clone(), file)
        .finish_with_not_found("no such local page file")
        // A served file sets [`CSP`] and its [`scoped_csp`] itself; every
        // other answer gets [`CSP`] here.
        .layer(SetResponseHeaderLayer::if_not_present(header::CONTENT_SECURITY_POLICY, HeaderValue::from_static(CSP)))
        .layer(SetResponseHeaderLayer::overriding(header::X_CONTENT_TYPE_OPTIONS, HeaderValue::from_static("nosniff")))
        .layer(SetResponseHeaderLayer::overriding(header::CACHE_CONTROL, HeaderValue::from_static("no-store")))
        .layer(SetResponseHeaderLayer::overriding(header::REFERRER_POLICY, HeaderValue::from_static("no-referrer")))
        // The frame's origin is opaque ("null"): a module script or a font
        // is a CORS request and needs this. It gives no cookie and no other
        // route: the grant in the path is the only access.
        .layer(SetResponseHeaderLayer::overriding(header::ACCESS_CONTROL_ALLOW_ORIGIN, HeaderValue::from_static("null")))
        .with_state(state);
    // The nest takes `/local-pages` and every path below it with a
    // non-empty rest. `/local-pages/` reaches the web app's fallback, which
    // answers it with [`prefix_not_found`].
    list_routes.merge(Router::new().nest(FILES_PREFIX, files))
}

/// Whether `path` is the file route's prefix or under it.
pub fn under_prefix(path: &str) -> bool {
    path.strip_prefix(FILES_PREFIX).is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
}

/// The answer of the web app's fallback for a path [`under_prefix`] that no
/// route matched (`/local-pages/`): the file route's 404 with the file
/// route's headers, never the web app's index.html.
pub fn prefix_not_found() -> Response {
    let mut r = refuse(StatusCode::NOT_FOUND, "no such local page file");
    let h = r.headers_mut();
    h.insert(header::CONTENT_SECURITY_POLICY, HeaderValue::from_static(CSP));
    h.insert(header::X_CONTENT_TYPE_OPTIONS, HeaderValue::from_static("nosniff"));
    h.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    h.insert(header::REFERRER_POLICY, HeaderValue::from_static("no-referrer"));
    h.insert(header::ACCESS_CONTROL_ALLOW_ORIGIN, HeaderValue::from_static("null"));
    r
}

async fn list(State(s): State<Arc<LocalPagesState>>) -> Json<Vec<LocalPageView>> {
    let views = s
        .pages
        .iter()
        .map(|p| {
            // A folder that was available at start may be gone now.
            let now = match &p.dir {
                Ok(d) => check_index(d).map_err(|r| index_reason(&d.display().to_string(), r, " now")),
                Err(why) => Err(why.clone()),
            };
            match now {
                Ok(()) => LocalPageView {
                    slug: p.slug.clone(),
                    title: p.title.clone(),
                    available: true,
                    reason: None,
                    frame_url: Some(format!(
                        "{FILES_PREFIX}/{}/{}/index.html",
                        p.slug,
                        s.grants.issue(FILES_PREFIX, &p.slug)
                    )),
                },
                Err(why) => LocalPageView {
                    slug: p.slug.clone(),
                    title: p.title.clone(),
                    available: false,
                    reason: Some(why),
                    frame_url: None,
                },
            }
        })
        .collect();
    Json(views)
}

/// The request's path and query for logs: in a path of the file route, the
/// grant segment is replaced by `<grant>`. A grant opens its page for its
/// lifetime, so it must not be written to a log.
pub fn redacted_uri(uri: &axum::http::Uri) -> String {
    let full = uri.path_and_query().map(|p| p.as_str()).unwrap_or("/");
    let Some(rest) = full.strip_prefix(FILES_PREFIX).and_then(|r| r.strip_prefix('/')) else {
        return full.to_string();
    };
    // `rest` is `{slug}/{grant}/{path}`: the second segment is replaced, and
    // so is any other segment with a grant's form (`{expiry}-{hex}`), for a
    // path with extra or missing slashes.
    let looks_like_grant = |s: &str| {
        s.split_once('-').is_some_and(|(e, h)| {
            !e.is_empty() && e.bytes().all(|b| b.is_ascii_digit()) && h.len() >= 16 && h.bytes().all(|b| b.is_ascii_hexdigit())
        })
    };
    let parts: Vec<&str> = rest
        .split('/')
        .enumerate()
        .map(|(i, s)| if i == 1 || looks_like_grant(s.split(['?', '#']).next().unwrap_or(s)) { "<grant>" } else { s })
        .collect();
    format!("{FILES_PREFIX}/{}", parts.join("/"))
}

fn refuse(code: StatusCode, why: &str) -> Response {
    (code, Json(serde_json::json!({ "error": why }))).into_response()
}

/// The segments of a requested path, when every one is a plain name: not
/// empty, not `.` or `..`, not starting with a dot, no backslash or NUL.
fn plain_segments(path: &str) -> Option<Vec<&str>> {
    let segs: Vec<&str> = path.split('/').collect();
    let ok = segs.iter().all(|s| !s.is_empty() && !s.starts_with('.') && !s.contains(['\\', '\0']));
    ok.then_some(segs)
}

async fn file(
    State(s): State<Arc<LocalPagesState>>,
    Path((slug, grant, path)): Path<(String, String, String)>,
    headers: axum::http::HeaderMap,
) -> Response {
    let host = headers.get(header::HOST).and_then(|h| h.to_str().ok()).map(str::to_string);
    let Some(root) = s.available(&slug) else {
        return refuse(StatusCode::NOT_FOUND, "no such local page");
    };
    let Some(segs) = plain_segments(&path) else {
        return refuse(StatusCode::NOT_FOUND, "not a plain path inside the page's folder");
    };
    if content_type(segs[segs.len() - 1]).is_none() {
        return refuse(StatusCode::UNSUPPORTED_MEDIA_TYPE, "this file type is not served");
    }
    let root = root.to_path_buf();
    let segs: Vec<String> = segs.iter().map(|s| s.to_string()).collect();
    let read = tokio::task::spawn_blocking(move || {
        let segs: Vec<&str> = segs.iter().map(String::as_str).collect();
        read_in_root(&root, &segs)
    })
    .await
    .unwrap_or(Err(Refusal::NotFound));
    match read {
        Ok((bytes, ctype)) => {
            let mut r = ([(header::CONTENT_TYPE, ctype)], bytes).into_response();
            let h = r.headers_mut();
            h.insert(header::CONTENT_SECURITY_POLICY, HeaderValue::from_static(CSP));
            // `scoped_csp` checks every character before it enters a header;
            // without a usable Host the page gets no resource at all.
            let scoped = host
                .and_then(|host| scoped_csp(&host, &slug, &grant))
                .and_then(|p| HeaderValue::from_str(&p).ok())
                .unwrap_or(HeaderValue::from_static(SCOPED_CSP_WITHOUT_HOST));
            h.append(header::CONTENT_SECURITY_POLICY, scoped);
            r
        }
        Err(Refusal::NotFound) => refuse(StatusCode::NOT_FOUND, "no such file"),
        Err(Refusal::Type) => refuse(StatusCode::UNSUPPORTED_MEDIA_TYPE, "this file type is not served"),
        Err(Refusal::TooLarge) => refuse(StatusCode::PAYLOAD_TOO_LARGE, "the file is larger than the limit"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::handlers::operator_gate::{locked_for_tests, OperatorGate};
    use axum::body::{to_bytes, Body};
    use tower::ServiceExt;

    fn entry(slug: &str, title: &str, dir: &str) -> LocalPageEntry {
        LocalPageEntry { slug: Some(slug.into()), title: Some(title.into()), dir: Some(dir.into()), unknown: vec![] }
    }

    /// A folder with an index.html.
    fn page_dir(root: &FsPath, name: &str) -> PathBuf {
        let d = root.join(name);
        std::fs::create_dir_all(&d).unwrap();
        std::fs::write(d.join("index.html"), "<!doctype html><p>example</p>").unwrap();
        d.canonicalize().unwrap()
    }

    fn reason(p: &LocalPage) -> String {
        p.dir.clone().err().unwrap_or_default()
    }

    #[test]
    fn the_settings_check_accepts_a_good_entry_and_explains_each_wrong_one() {
        let t = tempfile::tempdir().unwrap();
        let good = page_dir(t.path(), "good");
        let g = good.to_string_lossy().to_string();
        std::fs::create_dir_all(t.path().join("empty")).unwrap();
        std::fs::write(t.path().join("a-file"), "x").unwrap();
        let empty = t.path().join("empty").to_string_lossy().to_string();
        let a_file = t.path().join("a-file").to_string_lossy().to_string();
        let missing = t.path().join("missing").to_string_lossy().to_string();
        let long_title = "x".repeat(41);
        let cases: Vec<(LocalPageEntry, Option<&str>)> = vec![
            (entry("example-1", "Example", &g), None),
            (entry("Example", "E", &g), Some("1 to 32 characters")),
            (entry("", "E", &g), Some("1 to 32 characters")),
            (entry(&"a".repeat(33), "E", &g), Some("1 to 32 characters")),
            (entry("a_b", "E", &g), Some("1 to 32 characters")),
            (entry("chat", "E", &g), Some("already uses")),
            (entry("pages", "E", &g), Some("already uses")),
            (entry("t1", "", &g), Some("1 to 40 characters")),
            (entry("t2", "   ", &g), Some("1 to 40 characters")),
            (entry("t3", &long_title, &g), Some("1 to 40 characters")),
            (entry("t4", "a\nb", &g), Some("control characters")),
            (entry("d1", "D", "relative/dir"), Some("absolute path")),
            (entry("d2", "D", &missing), Some("cannot be read")),
            (entry("d3", "D", &a_file), Some("not a directory")),
            (entry("d4", "D", &empty), Some("no index.html")),
            (entry("example-1", "Again", &g), Some("earlier entry")),
            (LocalPageEntry { slug: Some("m".into()), ..Default::default() }, Some("all required")),
            (LocalPageEntry { unknown: vec!["unknown key color".into()], ..entry("u", "U", &g) }, Some("unknown key color")),
        ];
        let entries: Vec<LocalPageEntry> = cases.iter().map(|(e, _)| e.clone()).collect();
        let pages = check(&entries);
        for (page, (e, want)) in pages.iter().zip(&cases) {
            match want {
                None => assert_eq!(page.dir, Ok(good.clone()), "{e:?}"),
                Some(w) => assert!(reason(page).contains(w), "{e:?}: {:?}", page.dir),
            }
        }
        // The 40-character title is accepted (characters, not bytes).
        let ok40 = check(&[entry("t", &"é".repeat(40), &g)]);
        assert!(ok40[0].dir.is_ok());
    }

    /// Duplicates: the first entry that passes every check wins; a wrong
    /// earlier entry with the same slug does not hide a later valid one,
    /// in the check and at the file route.
    #[tokio::test]
    async fn the_first_valid_entry_wins_a_slug() {
        let t = tempfile::tempdir().unwrap();
        let a = page_dir(t.path(), "a");
        let b = page_dir(t.path(), "b");
        std::fs::write(b.join("index.html"), "from b").unwrap();
        let entries = [
            entry("dup", "Dup", "relative"),
            LocalPageEntry { unknown: vec!["unknown key x".into()], ..entry("dup", "Dup", &a.to_string_lossy()) },
            entry("dup", "Dup", &b.to_string_lossy()),
            entry("dup", "Dup", &a.to_string_lossy()),
        ];
        let pages = check(&entries);
        assert!(reason(&pages[0]).contains("absolute path"));
        assert!(reason(&pages[1]).contains("unknown key x"));
        assert_eq!(pages[2].dir, Ok(b.clone()));
        assert!(reason(&pages[3]).contains("earlier entry"), "{:?}", pages[3].dir);
        let grants = Arc::new(Grants::new(GRANT_LIFETIME).unwrap());
        let state = Arc::new(LocalPagesState::load(&entries, grants));
        let app = mounted(state.clone(), Arc::new(OperatorGate::open_for_tests()));
        let u = format!("{FILES_PREFIX}/dup/{}/index.html", state.grants.issue(FILES_PREFIX, "dup"));
        let (status, _, body) = get(&app, &u).await;
        assert_eq!((status, body.as_slice()), (StatusCode::OK, b"from b".as_slice()));
        let (_, _, body) = get(&app, LIST_PATH).await;
        let v: serde_json::Value = serde_json::from_slice(&body).unwrap();
        let available: Vec<bool> = v.as_array().unwrap().iter().map(|p| p["available"].as_bool().unwrap()).collect();
        assert_eq!(available, [false, false, true, false]);
    }

    /// A folder equal to, inside or around the folder of an earlier
    /// available page is refused, so a grant for one page cannot read
    /// another page's files.
    #[test]
    fn overlapping_folders_are_refused() {
        let t = tempfile::tempdir().unwrap();
        let outer = page_dir(t.path(), "outer");
        let inner = page_dir(&outer, "inner");
        let side = page_dir(t.path(), "side");
        let deeper = page_dir(&side, "deeper");
        let s = |p: &PathBuf| p.to_string_lossy().to_string();
        // The same folder through a symlink is the same folder.
        std::os::unix::fs::symlink(&outer, t.path().join("outer-link")).unwrap();
        let pages = check(&[
            entry("outer", "O", &s(&outer)),
            entry("same", "S", &s(&t.path().join("outer-link"))),
            entry("inner", "I", &s(&inner)),
            entry("deeper", "D", &s(&deeper)),
            entry("side", "S", &s(&side)),
        ]);
        assert!(pages[0].dir.is_ok());
        for i in [1, 2, 4] {
            assert!(reason(&pages[i]).contains("overlaps the folder of the earlier page"), "{:?}", pages[i]);
        }
        assert!(pages[3].dir.is_ok());
    }

    /// An index.html that is a symlink out of the folder (or to a dotfile,
    /// or to a folder) is refused at the check, as the file route would
    /// refuse it; a symlink to a file inside is accepted.
    #[test]
    fn an_index_that_the_file_route_would_refuse_is_not_available() {
        let t = tempfile::tempdir().unwrap();
        std::fs::write(t.path().join("outside.html"), "x").unwrap();
        let mk = |name: &str| {
            let d = t.path().join(name);
            std::fs::create_dir_all(&d).unwrap();
            d.canonicalize().unwrap()
        };
        let out = mk("out");
        std::os::unix::fs::symlink(t.path().join("outside.html"), out.join("index.html")).unwrap();
        let dot = mk("dot");
        std::fs::write(dot.join(".real.html"), "x").unwrap();
        std::os::unix::fs::symlink(dot.join(".real.html"), dot.join("index.html")).unwrap();
        let folder = mk("folder");
        std::fs::create_dir_all(folder.join("index.html")).unwrap();
        let inside = mk("inside");
        std::fs::write(inside.join("real.html"), "x").unwrap();
        std::os::unix::fs::symlink("real.html", inside.join("index.html")).unwrap();
        let s = |p: &PathBuf| p.to_string_lossy().to_string();
        let pages = check(&[
            entry("out", "O", &s(&out)),
            entry("dot", "D", &s(&dot)),
            entry("folder", "F", &s(&folder)),
            entry("inside", "I", &s(&inside)),
        ]);
        for p in &pages[..3] {
            assert!(reason(p).contains("no index.html"), "{p:?}");
        }
        assert_eq!(pages[3].dir, Ok(inside));
    }

    struct Fixture {
        _t: tempfile::TempDir,
        root: PathBuf,
        app: Router,
        state: Arc<LocalPagesState>,
    }

    fn fixture(gate: OperatorGate) -> Fixture {
        let t = tempfile::tempdir().unwrap();
        let root = page_dir(t.path(), "site");
        std::fs::create_dir_all(root.join("css")).unwrap();
        std::fs::write(root.join("css/site.css"), "p{color:red}").unwrap();
        std::fs::write(root.join("app.js"), "document.body.dataset.ok='1'").unwrap();
        std::fs::write(root.join("logo.PNG"), [0x89, b'P', b'N', b'G']).unwrap();
        std::fs::write(root.join(".secret.json"), "{}").unwrap();
        std::fs::create_dir_all(root.join(".hidden")).unwrap();
        std::fs::write(root.join(".hidden/x.css"), "p{}").unwrap();
        std::fs::write(root.join("notes.txt"), "text").unwrap();
        std::fs::write(root.join("run.sh"), "echo").unwrap();
        std::fs::write(t.path().join("outside.css"), "p{}").unwrap();
        std::os::unix::fs::symlink(t.path().join("outside.css"), root.join("out.css")).unwrap();
        std::os::unix::fs::symlink(t.path(), root.join("up")).unwrap();
        std::os::unix::fs::symlink(root.join("css/site.css"), root.join("alias.css")).unwrap();
        std::os::unix::fs::symlink(root.join(".secret.json"), root.join("visible.json")).unwrap();
        std::os::unix::fs::symlink(root.join("notes.txt"), root.join("notes.css")).unwrap();
        std::fs::create_dir_all(root.join("folder.css")).unwrap();
        let big = std::fs::File::create(root.join("big.png")).unwrap();
        big.set_len(MAX_FILE_BYTES + 1).unwrap();
        let other = page_dir(t.path(), "other");
        let entries = [
            entry("site", "Site", &root.to_string_lossy()),
            entry("other", "Other", &other.to_string_lossy()),
            entry("broken", "Broken", "relative"),
        ];
        let grants = Arc::new(Grants::new(GRANT_LIFETIME).unwrap());
        let state = Arc::new(LocalPagesState::load(&entries, grants));
        let app = mounted(state.clone(), Arc::new(gate));
        Fixture { root, app, state, _t: t }
    }

    async fn get(app: &Router, path: &str) -> (StatusCode, axum::http::HeaderMap, Vec<u8>) {
        let r = app
            .clone()
            .oneshot(axum::http::Request::get(path).header("sec-fetch-site", "same-origin").body(Body::empty()).unwrap())
            .await
            .unwrap();
        let (parts, body) = r.into_parts();
        (parts.status, parts.headers, to_bytes(body, 1 << 25).await.unwrap().to_vec())
    }

    fn url(f: &Fixture, slug: &str, path: &str) -> String {
        format!("{FILES_PREFIX}/{slug}/{}/{path}", f.state.grants.issue(FILES_PREFIX, slug))
    }

    fn assert_file_headers(headers: &axum::http::HeaderMap) {
        assert_eq!(headers[header::CONTENT_SECURITY_POLICY], CSP);
        assert_eq!(headers[header::X_CONTENT_TYPE_OPTIONS], "nosniff");
        assert_eq!(headers[header::CACHE_CONTROL], "no-store");
        assert_eq!(headers[header::REFERRER_POLICY], "no-referrer");
        assert_eq!(headers[header::ACCESS_CONTROL_ALLOW_ORIGIN], "null");
        assert!(!headers.contains_key(header::ACCESS_CONTROL_ALLOW_CREDENTIALS));
        assert!(!headers.contains_key(header::SET_COOKIE));
    }

    #[tokio::test]
    async fn the_list_gives_each_entry_and_a_frame_url_for_an_available_page() {
        let f = fixture(OperatorGate::open_for_tests());
        let (status, headers, body) = get(&f.app, LIST_PATH).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(headers[header::CACHE_CONTROL], "no-store");
        let v: serde_json::Value = serde_json::from_slice(&body).unwrap();
        let list = v.as_array().unwrap();
        assert_eq!(list.len(), 3);
        assert_eq!((list[0]["slug"].as_str(), list[0]["title"].as_str(), list[0]["available"].as_bool()), (Some("site"), Some("Site"), Some(true)));
        assert!(list[0]["reason"].is_null());
        let frame = list[0]["frame_url"].as_str().unwrap();
        assert!(frame.starts_with("/local-pages/site/") && frame.ends_with("/index.html"), "{frame}");
        assert_eq!(list[2]["available"], false);
        assert!(list[2]["frame_url"].is_null());
        assert!(list[2]["reason"].as_str().unwrap().contains("absolute path"));
        // The frame URL from the list opens the page.
        let (status, _, body) = get(&f.app, frame).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body, b"<!doctype html><p>example</p>");
        // A folder that loses its index.html is reported at the next list.
        std::fs::remove_file(f.root.join("index.html")).unwrap();
        let (_, _, body) = get(&f.app, LIST_PATH).await;
        let v: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(v[0]["available"], false);
        assert!(v[0]["reason"].as_str().unwrap().contains("no index.html now"));
    }

    #[tokio::test]
    async fn the_file_route_serves_plain_files_with_the_fixed_headers() {
        let f = fixture(OperatorGate::open_for_tests());
        for (path, ctype) in [
            ("index.html", "text/html; charset=utf-8"),
            ("css/site.css", "text/css; charset=utf-8"),
            ("app.js", "text/javascript; charset=utf-8"),
            ("logo.PNG", "image/png"),
            ("alias.css", "text/css; charset=utf-8"),
        ] {
            let (status, h, _) = get(&f.app, &url(&f, "site", path)).await;
            assert_eq!(status, StatusCode::OK, "{path}");
            assert_eq!(h[header::CONTENT_TYPE], ctype, "{path}");
            assert_file_headers(&h);
        }
        assert!(CSP.contains("connect-src 'none'") && CSP.contains("script-src 'self';") && CSP.contains("frame-ancestors 'self'"));
    }

    #[tokio::test]
    async fn the_file_route_refuses_everything_else() {
        let f = fixture(OperatorGate::open_for_tests());
        let cases = [
            // Traversal, raw and encoded, and absolute or empty segments.
            ("../outside.css", StatusCode::NOT_FOUND),
            ("css/../../outside.css", StatusCode::NOT_FOUND),
            ("%2e%2e/outside.css", StatusCode::NOT_FOUND),
            ("css%2F..%2F..%2Foutside.css", StatusCode::NOT_FOUND),
            ("./index.html", StatusCode::NOT_FOUND),
            ("/etc/hosts.css", StatusCode::NOT_FOUND),
            ("%2Findex.html", StatusCode::NOT_FOUND),
            ("css//site.css", StatusCode::NOT_FOUND),
            ("css\\site.css", StatusCode::NOT_FOUND),
            ("css%5Csite.css", StatusCode::NOT_FOUND),
            ("index%00.html", StatusCode::NOT_FOUND),
            // Symlinks that leave the folder, or reach a dotfile or a type
            // that is not served.
            ("out.css", StatusCode::NOT_FOUND),
            ("up/outside.css", StatusCode::NOT_FOUND),
            ("visible.json", StatusCode::NOT_FOUND),
            ("notes.css", StatusCode::UNSUPPORTED_MEDIA_TYPE),
            // Dotfiles and dot folders.
            (".secret.json", StatusCode::NOT_FOUND),
            (".hidden/x.css", StatusCode::NOT_FOUND),
            // Types outside the table.
            ("notes.txt", StatusCode::UNSUPPORTED_MEDIA_TYPE),
            ("run.sh", StatusCode::UNSUPPORTED_MEDIA_TYPE),
            ("index", StatusCode::UNSUPPORTED_MEDIA_TYPE),
            // Not a regular file, missing, too large.
            ("folder.css", StatusCode::NOT_FOUND),
            ("missing.css", StatusCode::NOT_FOUND),
            ("big.png", StatusCode::PAYLOAD_TOO_LARGE),
        ];
        for (path, want) in cases {
            let (status, h, body) = get(&f.app, &url(&f, "site", path)).await;
            assert_eq!(status, want, "{path}: {}", String::from_utf8_lossy(&body));
            assert_file_headers(&h);
            assert!(!String::from_utf8_lossy(&body).contains("p{}"), "{path}");
        }
        // An unknown or unavailable slug, with a grant for it.
        assert_eq!(get(&f.app, &url(&f, "nope", "index.html")).await.0, StatusCode::NOT_FOUND);
        assert_eq!(get(&f.app, &url(&f, "broken", "index.html")).await.0, StatusCode::NOT_FOUND);
        // Another page's grant, no grant, a made-up grant.
        let other = f.state.grants.issue(FILES_PREFIX, "other");
        assert_eq!(get(&f.app, &format!("{FILES_PREFIX}/site/{other}/index.html")).await.0, StatusCode::UNAUTHORIZED);
        assert_eq!(get(&f.app, &format!("{FILES_PREFIX}/site/index.html")).await.0, StatusCode::NOT_FOUND);
        assert_eq!(get(&f.app, &format!("{FILES_PREFIX}/site/123-abc/index.html")).await.0, StatusCode::UNAUTHORIZED);
        // Only GET.
        let post = f
            .app
            .clone()
            .oneshot(axum::http::Request::post(url(&f, "site", "index.html")).body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(post.status(), StatusCode::METHOD_NOT_ALLOWED);
        assert_file_headers(post.headers());
    }

    #[tokio::test]
    async fn grant_refusal_extractor_error_and_fallback_send_file_headers() {
        let f = fixture(OperatorGate::open_for_tests());
        let cases = [
            (format!("{FILES_PREFIX}/site/123-abc/index.html"), StatusCode::UNAUTHORIZED),
            (url(&f, "site", "%FF.html"), StatusCode::BAD_REQUEST),
            (format!("{FILES_PREFIX}/site/index.html"), StatusCode::NOT_FOUND),
            (FILES_PREFIX.to_string(), StatusCode::NOT_FOUND),
        ];
        for (path, expected) in cases {
            let request = axum::http::Request::get(&path)
                .header(header::ORIGIN, "null")
                .header("sec-fetch-site", "cross-site")
                .body(Body::empty())
                .unwrap();
            let response = f.app.clone().oneshot(request).await.unwrap();
            assert_eq!(response.status(), expected, "{path}");
            assert_file_headers(response.headers());
        }
    }

    #[tokio::test]
    async fn the_file_prefix_with_a_trailing_slash_has_the_same_policy() {
        let f = fixture(OperatorGate::open_for_tests());
        let web = page_dir(f._t.path(), "web");
        let app = crate::with_spa(f.app, &web);
        let (status, headers, _) = get(&app, &format!("{FILES_PREFIX}/")).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_file_headers(&headers);
    }

    /// A FIFO inside the folder is refused at once (opened without
    /// blocking, refused by its type), as a file and as a folder.
    #[tokio::test]
    async fn a_fifo_does_not_block_the_file_route() {
        let f = fixture(OperatorGate::open_for_tests());
        for name in ["pipe.css", "pipedir"] {
            let c = std::ffi::CString::new(f.root.join(name).to_string_lossy().as_bytes()).unwrap();
            // SAFETY: a NUL-terminated path.
            assert_eq!(unsafe { libc::mkfifo(c.as_ptr(), 0o600) }, 0);
        }
        for path in ["pipe.css", "pipedir/x.css"] {
            let r = tokio::time::timeout(std::time::Duration::from_secs(5), get(&f.app, &url(&f, "site", path))).await;
            let (status, h, _) = r.unwrap_or_else(|_| panic!("{path}: the request blocked"));
            assert_eq!(status, StatusCode::NOT_FOUND, "{path}");
            assert_file_headers(&h);
        }
    }

    /// A parent, the leaf or the folder itself replaced by a symlink that
    /// leaves the folder is refused: every component is opened with
    /// O_NOFOLLOW from the descriptor before it.
    #[tokio::test]
    async fn a_replaced_parent_leaf_or_folder_cannot_leave_the_folder() {
        let f = fixture(OperatorGate::open_for_tests());
        let outside = f._t.path().join("outside");
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(outside.join("site.css"), "p{}").unwrap();
        std::fs::write(outside.join("index.html"), "p{}").unwrap();
        // The parent `css` replaced by a symlink to a folder outside.
        std::fs::remove_dir_all(f.root.join("css")).unwrap();
        std::os::unix::fs::symlink(&outside, f.root.join("css")).unwrap();
        // The leaf replaced by a symlink to a file outside.
        std::fs::remove_file(f.root.join("app.js")).unwrap();
        std::os::unix::fs::symlink(outside.join("site.css"), f.root.join("app.js")).unwrap();
        for path in ["css/site.css", "app.js"] {
            let (status, _, body) = get(&f.app, &url(&f, "site", path)).await;
            assert_eq!(status, StatusCode::NOT_FOUND, "{path}");
            assert!(!String::from_utf8_lossy(&body).contains("p{}"), "{path}");
        }
        // The folder itself replaced by a symlink to a folder outside.
        let moved = f._t.path().join("moved-site");
        std::fs::rename(&f.root, &moved).unwrap();
        std::os::unix::fs::symlink(&outside, &f.root).unwrap();
        let (status, _, body) = get(&f.app, &url(&f, "site", "index.html")).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert!(!String::from_utf8_lossy(&body).contains("p{}"));
    }

    /// A leaf swapped again and again between a file inside and a symlink
    /// to a file outside, while it is requested: no answer has the outside
    /// file's content.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_leaf_swapped_during_requests_never_serves_the_outside_file() {
        let f = fixture(OperatorGate::open_for_tests());
        let outside = f._t.path().join("secret.css");
        std::fs::write(&outside, "OUTSIDE").unwrap();
        let leaf = f.root.join("swap.css");
        let inside_tmp = f.root.join("swap-inside.tmp");
        let link_tmp = f.root.join("swap-link.tmp");
        std::fs::write(&leaf, "inside").unwrap();
        let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let swapper = {
            let (stop, leaf, inside_tmp, link_tmp, outside) =
                (stop.clone(), leaf.clone(), inside_tmp.clone(), link_tmp.clone(), outside.clone());
            std::thread::spawn(move || {
                while !stop.load(std::sync::atomic::Ordering::Relaxed) {
                    let _ = std::fs::remove_file(&link_tmp);
                    std::os::unix::fs::symlink(&outside, &link_tmp).unwrap();
                    std::fs::rename(&link_tmp, &leaf).unwrap();
                    std::fs::write(&inside_tmp, "inside").unwrap();
                    std::fs::rename(&inside_tmp, &leaf).unwrap();
                }
            })
        };
        let mut served = 0;
        for _ in 0..2000 {
            let (status, _, body) = get(&f.app, &url(&f, "site", "swap.css")).await;
            assert!(!String::from_utf8_lossy(&body).contains("OUTSIDE"));
            if status == StatusCode::OK {
                served += 1;
            }
        }
        stop.store(true, std::sync::atomic::Ordering::Relaxed);
        swapper.join().unwrap();
        assert!(served > 0, "the file inside was never served");
    }

    /// The routine itself: symlinks inside the folder are followed, `..` in
    /// a target returns to the directory before, and a loop ends.
    #[test]
    fn open_in_root_follows_symlinks_inside_and_ends_loops() {
        let t = tempfile::tempdir().unwrap();
        let root = page_dir(t.path(), "r");
        std::fs::create_dir_all(root.join("a/b")).unwrap();
        std::fs::write(root.join("a/b/s.css"), "x").unwrap();
        std::os::unix::fs::symlink("a/b", root.join("ab")).unwrap();
        std::os::unix::fs::symlink("../b/s.css", root.join("a/b/rel.css")).unwrap();
        std::os::unix::fs::symlink("loop2.css", root.join("loop1.css")).unwrap();
        std::os::unix::fs::symlink("loop1.css", root.join("loop2.css")).unwrap();
        std::os::unix::fs::symlink("../../r/index.html", root.join("a/back.html")).unwrap();
        assert!(open_in_root(&root, &["ab", "s.css"]).is_ok());
        assert!(open_in_root(&root, &["a", "b", "rel.css"]).is_ok());
        assert!(open_in_root(&root, &["a", "back.html"]).is_ok());
        assert_eq!(open_in_root(&root, &["loop1.css"]).unwrap_err(), Refusal::NotFound);
        assert_eq!(open_in_root(&root, &["a"]).unwrap_err(), Refusal::Type);
    }

    /// Every answer carries the sandbox; a served file also carries the
    /// second policy limited to its own page's grant path. A refusal has
    /// only the first.
    #[tokio::test]
    async fn every_answer_is_sandboxed_and_a_file_is_limited_to_its_grant_path() {
        let f = fixture(OperatorGate::open_for_tests());
        assert!(CSP.starts_with("sandbox allow-scripts;"));
        assert!(!CSP.contains("allow-same-origin"));
        let grant = f.state.grants.issue(FILES_PREFIX, "site");
        let uri = format!("{FILES_PREFIX}/site/{grant}/index.html");
        let policies_for = |host: Option<&'static str>| {
            let app = f.app.clone();
            let uri = uri.clone();
            async move {
                let mut r = axum::http::Request::get(&uri);
                if let Some(h) = host {
                    r = r.header(header::HOST, h);
                }
                let resp = app.oneshot(r.body(Body::empty()).unwrap()).await.unwrap();
                assert_eq!(resp.status(), StatusCode::OK);
                resp.headers()
                    .get_all(header::CONTENT_SECURITY_POLICY)
                    .iter()
                    .map(|v| v.to_str().unwrap().to_string())
                    .collect::<Vec<_>>()
            }
        };
        let p = format!("dash.example:8092/local-pages/site/{grant}/");
        assert_eq!(
            policies_for(Some("dash.example:8092")).await,
            [CSP.to_string(), format!("default-src 'none'; img-src {p} data:; style-src {p} 'unsafe-inline'; script-src {p}; font-src {p}")]
        );
        // No Host, or one a policy cannot hold: no resource at all.
        for host in [None, Some("a b"), Some("x;y"), Some("[::1]:80"), Some("h:"), Some("h:123456")] {
            assert_eq!(policies_for(host).await, [CSP, SCOPED_CSP_WITHOUT_HOST], "{host:?}");
        }
        for path in ["missing.css", "notes.txt"] {
            let (_, h, _) = get(&f.app, &format!("{FILES_PREFIX}/site/{grant}/{path}")).await;
            let policies: Vec<_> = h.get_all(header::CONTENT_SECURITY_POLICY).iter().collect();
            assert_eq!(policies, [CSP], "{path}");
        }
        assert_eq!(scoped_csp("h", "site", "1-ab; script-src *"), None);
        assert_eq!(scoped_csp("h", "", "1-ab"), None);
        assert!(scoped_csp("localhost", "site", "1-ab").is_some());
    }

    #[test]
    fn redacted_uri_replaces_the_grant() {
        let g = "1700000000-0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
        let r = |p: &str| redacted_uri(&p.parse().unwrap());
        assert_eq!(r(&format!("/local-pages/site/{g}/css/a.css")), "/local-pages/site/<grant>/css/a.css");
        assert_eq!(r(&format!("/local-pages//site/{g}/a.css")), "/local-pages//<grant>/<grant>/a.css");
        assert_eq!(r(&format!("/local-pages/site/{g}")), "/local-pages/site/<grant>");
        assert_eq!(r(&format!("/local-pages/site/{g}?x=1")), "/local-pages/site/<grant>");
        assert_eq!(r("/local-pages/site"), "/local-pages/site");
        assert_eq!(r("/api/local-pages?x=1"), "/api/local-pages?x=1");
        assert_eq!(r("/news"), "/news");
    }

    /// The request span of the app (`with_spa`) never holds a grant: an
    /// answered file, a refused file and a path with extra slashes.
    #[tokio::test]
    async fn no_grant_reaches_the_log() {
        use std::io::Write;
        #[derive(Clone, Default)]
        struct Buf(Arc<std::sync::Mutex<Vec<u8>>>);
        impl Write for Buf {
            fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
                self.0.lock().unwrap().extend_from_slice(b);
                Ok(b.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        let buf = Buf::default();
        let writer = buf.clone();
        let subscriber = tracing_subscriber::fmt()
            .with_max_level(tracing::Level::TRACE)
            .with_ansi(false)
            .with_writer(move || writer.clone())
            .finish();
        let _guard = tracing::subscriber::set_default(subscriber);
        let f = fixture(OperatorGate::open_for_tests());
        let web = page_dir(f._t.path(), "web");
        let app = crate::with_spa(f.app.clone(), &web);
        let grant = f.state.grants.issue(FILES_PREFIX, "site");
        // Tests on other threads register the same callsites without a
        // subscriber, and a callsite can keep the interest "never" it got
        // then. Hit every callsite once, recompute the interest with this
        // subscriber present, and start the log from there.
        get(&app, &format!("{FILES_PREFIX}/site/{grant}/index.html")).await;
        tracing::callsite::rebuild_interest_cache();
        buf.0.lock().unwrap().clear();
        for path in ["index.html", "out.css", "missing.css"] {
            get(&app, &format!("{FILES_PREFIX}/site/{grant}/{path}")).await;
        }
        get(&app, &format!("{FILES_PREFIX}//site/{grant}/index.html")).await;
        let log = String::from_utf8(buf.0.lock().unwrap().clone()).unwrap();
        assert!(log.contains("/local-pages/site/<grant>/index.html"), "{log}");
        assert!(!log.contains(&grant), "{log}");
        let tag = grant.split_once('-').unwrap().1;
        assert!(!log.contains(tag), "{log}");
    }

    /// Every path under the prefix that is not a file request gets the
    /// route's 404 with its headers, never the web app's index.html.
    #[tokio::test]
    async fn no_path_of_the_file_prefix_reaches_the_web_app() {
        let f = fixture(OperatorGate::open_for_tests());
        let web = page_dir(f._t.path(), "web");
        let app = crate::with_spa(f.app.clone(), &web);
        let grant = f.state.grants.issue(FILES_PREFIX, "site");
        for path in [
            FILES_PREFIX.to_string(),
            format!("{FILES_PREFIX}/"),
            format!("{FILES_PREFIX}//"),
            format!("{FILES_PREFIX}/site"),
            format!("{FILES_PREFIX}/site/"),
            format!("{FILES_PREFIX}/site/{grant}"),
            format!("{FILES_PREFIX}/site/{grant}/"),
            format!("{FILES_PREFIX}/x/y/z/w"),
        ] {
            let (status, headers, body) = get(&app, &path).await;
            assert!(status == StatusCode::NOT_FOUND || status == StatusCode::UNAUTHORIZED, "{path}: {status}");
            assert_file_headers(&headers);
            assert!(!String::from_utf8_lossy(&body).contains("example"), "{path}");
        }
        // Any method on the bare prefix with a slash.
        let r = app
            .clone()
            .oneshot(axum::http::Request::post(format!("{FILES_PREFIX}/")).body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::NOT_FOUND);
        assert_file_headers(r.headers());
        assert!(under_prefix("/local-pages") && under_prefix("/local-pages/") && under_prefix("/local-pages/x"));
        assert!(!under_prefix("/local-pagesx") && !under_prefix("/api/local-pages") && !under_prefix("/pages/x"));
    }

    /// Not signed in: the list (class read) is refused, so no grant is
    /// given, and the file route is refused without one, whatever cookie
    /// the request carries.
    #[tokio::test]
    async fn without_the_sign_in_there_is_no_list_and_no_file() {
        use nucleus_core::config::{DashboardReads, OperatorAuthConfig};
        let t = tempfile::tempdir().unwrap();
        let f = fixture(locked_for_tests(t.path()));
        // Device mode with a confirmation method set up and no cookie: 401.
        let secret = t.path().join("secret/operator-totp");
        let locked = OperatorGate::new(OperatorAuthConfig {
            reads: DashboardReads::Device,
            confirmation: "totp".into(),
            totp_secret_file: secret.to_string_lossy().to_string(),
            passkey_file: t.path().join("secret/passkeys").to_string_lossy().to_string(),
            ..Default::default()
        })
        .with_workspace(t.path().to_path_buf());
        let app = mounted(f.state.clone(), Arc::new(locked));
        let (status, _, body) = get(&app, LIST_PATH).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "{}", String::from_utf8_lossy(&body));
        assert!(String::from_utf8_lossy(&body).contains("\"needs_confirmation\":true"));
        // Device mode with no confirmation method: 403.
        let none = OperatorGate::new(OperatorAuthConfig { reads: DashboardReads::Device, ..Default::default() });
        let (status, _, _) = get(&mounted(f.state.clone(), Arc::new(none)), LIST_PATH).await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        // A cross-site request to the list is refused even in open mode.
        let r = f
            .app
            .clone()
            .oneshot(axum::http::Request::get(LIST_PATH).header("sec-fetch-site", "cross-site").body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::FORBIDDEN);
        let r = app
            .clone()
            .oneshot(
                axum::http::Request::get(format!("{FILES_PREFIX}/site/0-00/index.html"))
                    .header("cookie", "nucleus_device=x; nucleus_operator_unlock=y")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::UNAUTHORIZED);
    }
}
