//! Local pages (ADR-053): folders of the operator's own static pages,
//! named in `[[dashboard.local_pages]]` of the untracked nucleus.toml, shown
//! by the page in a sandboxed frame (`sandbox="allow-scripts"`, no
//! `allow-same-origin`). An entry with `new_tab_links = true` also gets
//! `allow-popups allow-popups-to-escape-sandbox`, so its links can open a new
//! browser tab without a sandbox ([`NEW_TAB_FRAME`]); no other flag is ever
//! given. The content belongs to the operator and lives outside this
//! repository; this module only checks the settings and serves the files.
//!
//! An entry with `url` instead of `dir` is a live page: a web app at another
//! origin that the browser frames by its address. The dashboard never
//! fetches it and gives it nothing; [`check_url`] refuses an address on the
//! dashboard's own origin or host ([`conflict`]), and the web app's page
//! allows frames only of the file route and the live origins
//! ([`LocalPagesState::page_csp`]).
//!
//!   GET /api/local-pages                       — class read: every entry
//!       (slug, title, kind, available, reason) and, for an available page,
//!       the frame's URL: a static page's with a grant
//!       (`route_policy::Grants`), a live page's address; and the frame's
//!       sandbox for an available static page
//!   GET /local-pages/{slug}/{grant}/{*path}    — class grant: one file of
//!       that page's folder
//!
//! The file route needs a grant because the frame has an opaque origin: the
//! browser sends the frame's requests without the dashboard's cookies and,
//! over https and at a loopback address, as cross-site, so the read check
//! would refuse them there. Only a browser that passed the read check on the
//! list gets a grant, and a grant opens only the folder of the page it was
//! given for.
//!
//! The file route serves regular files inside the folder only: no `..`, no
//! empty or dot segment, no dotfile, no symlink that resolves outside the
//! folder (opened with directory descriptors, [`open_in_root`]), a fixed
//! type table by extension, at most [`MAX_FILE_BYTES`]. Every
//! answer carries [`CSP`] (a file of a page with `new_tab_links` the policy
//! of [`NEW_TAB_FRAME`]), `nosniff` and `no-store`. Nothing in the folder is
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
use url::Url;

use crate::route_policy::Grants;

/// Where the file route is mounted; also the grants' prefix.
pub const FILES_PREFIX: &str = "/local-pages";
/// The list route.
pub const LIST_PATH: &str = "/api/local-pages";
/// The largest file served.
pub const MAX_FILE_BYTES: u64 = 10 * 1024 * 1024;
/// How long a frame URL from the list stays valid.
pub const GRANT_LIFETIME: std::time::Duration = std::time::Duration::from_secs(12 * 60 * 60);

/// What a static page's frame may do: the flags of the frame's `sandbox`
/// attribute (sent to the web app in [`LocalPageView::sandbox`]) and the
/// Content-Security-Policy of the page's files, whose `sandbox` directive
/// has the same flags. A browser applies the restrictions of both.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StaticFrame {
    pub sandbox: &'static str,
    pub csp: &'static str,
}

/// A [`StaticFrame`] from its flags, written once for both values.
macro_rules! static_frame {
    ($flags:literal) => {
        StaticFrame {
            sandbox: $flags,
            csp: concat!(
                "sandbox ",
                $flags,
                "; default-src 'none'; img-src 'self' data:; style-src 'self' 'unsafe-inline'; script-src 'self'; \
                 font-src 'self'; connect-src 'none'; frame-ancestors 'self'; base-uri 'none'; form-action 'none'"
            ),
        }
    };
}

/// The frame of every static page without `new_tab_links`.
pub const STATIC_FRAME: StaticFrame = static_frame!("allow-scripts");
/// The frame of a static page with `new_tab_links = true`. `allow-popups`
/// lets a link with `target="_blank"` (and a script's `window.open`) open a
/// tab; `allow-popups-to-escape-sandbox` keeps the page's sandbox off that
/// tab, because with it the site there has an opaque origin and the page's
/// other restrictions: its scripts cannot use its cookies or storage and its
/// forms do not work. A document in the tab is still in a sandbox when its
/// own answer has a `sandbox` directive, for example a page's own file.
pub const NEW_TAB_FRAME: StaticFrame = static_frame!("allow-scripts allow-popups allow-popups-to-escape-sandbox");

/// The Content-Security-Policy of every answer of the file route, except the
/// served files of a page with `new_tab_links` ([`NEW_TAB_FRAME`], the same
/// policy with two more sandbox flags). `sandbox` without `allow-same-origin`
/// gives the document an opaque origin wherever it is shown, in the
/// dashboard's frame or opened directly by its URL, so its scripts never run
/// with the dashboard's origin, storage or cookies. Resources only from the
/// dashboard's origin, no `fetch`/XHR/WebSocket, no form posts, no framing by
/// another site. A served file also gets [`scoped_csp`], which limits its
/// resources to its own page's grant path.
pub const CSP: &str = STATIC_FRAME.csp;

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
    if !usable_host(host) || !safe(slug) || !safe(grant) {
        return None;
    }
    let p = format!("{host}{FILES_PREFIX}/{slug}/{grant}/");
    Some(format!("default-src 'none'; img-src {p} data:; style-src {p} 'unsafe-inline'; script-src {p}; font-src {p}"))
}

/// Whether a `Host` header can be written into a CSP source as it is:
/// `name` or `name:port`, the name of letters, digits, `.` and `-`.
fn usable_host(host: &str) -> bool {
    let (name, port) = match host.rsplit_once(':') {
        Some((n, p)) => (n, Some(p)),
        None => (host, None),
    };
    let name_ok = !name.is_empty() && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'.');
    let port_ok = port.is_none_or(|p| !p.is_empty() && p.len() <= 5 && p.bytes().all(|b| b.is_ascii_digit()));
    name_ok && port_ok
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

/// The two kinds of local page.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, ts_rs::TS)]
#[serde(rename_all = "lowercase")]
#[ts(export)]
pub enum LocalPageKind {
    /// A folder of static files (`dir`), served by the file route.
    Static,
    /// A web app at another origin (`url`), framed directly by the browser.
    Live,
}

/// Where an available page comes from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Source {
    /// The folder of a static page (canonical).
    Dir(PathBuf),
    /// The address of a live page, checked by [`check_url`].
    Live(Url),
}

/// One configured page after the check.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LocalPage {
    pub slug: String,
    pub title: String,
    /// The kind the entry asks for: live when it has `url` and no `dir`.
    pub kind: LocalPageKind,
    /// The folder or the address, or why the page is not available.
    pub source: Result<Source, String>,
    /// `new_tab_links` of the entry; [`check`] refuses true on a live page.
    pub new_tab_links: bool,
}

impl LocalPage {
    /// The address of an available live page.
    pub fn live_url(&self) -> Option<&Url> {
        match &self.source {
            Ok(Source::Live(u)) => Some(u),
            _ => None,
        }
    }

    /// The folder and the frame of an available static page.
    pub fn static_page(&self) -> Option<(&FsPath, StaticFrame)> {
        match &self.source {
            Ok(Source::Dir(d)) => Some((d, if self.new_tab_links { NEW_TAB_FRAME } else { STATIC_FRAME })),
            _ => None,
        }
    }
}

/// Whether `host` is a loopback address or `localhost`.
fn is_loopback(host: &url::Host<&str>) -> bool {
    match host {
        url::Host::Domain(d) => d.eq_ignore_ascii_case("localhost"),
        url::Host::Ipv4(a) => a.is_loopback(),
        url::Host::Ipv6(a) => a.is_loopback(),
    }
}

/// Why the live address `live` cannot be shown by the dashboard at
/// `dashboard`, or `None`. The reason names the rule and never the
/// address. The same origin is refused: a page there runs with the
/// dashboard's origin, so it could read the dashboard's storage and page
/// and call its API with its cookies. The same host on another port or
/// scheme is refused too: cookies are kept per host, not per port, so a
/// page there could set cookies the dashboard then receives. A loopback
/// address is refused whenever the dashboard is on a loopback host, for the
/// same reason (an app there also receives the dashboard's cookies), unless
/// `loopback_for_tests` ([`LiveRules`]).
pub fn conflict(live: &Url, dashboard: &Url, loopback_for_tests: bool) -> Option<String> {
    if live.origin() == dashboard.origin() {
        return Some(format!(
            "is on the dashboard's own origin {}: a page there could read the dashboard's storage and call its API",
            dashboard.origin().ascii_serialization()
        ));
    }
    let (Some(a), Some(b)) = (live.host(), dashboard.host()) else {
        return None;
    };
    if is_loopback(&a) && is_loopback(&b) {
        if loopback_for_tests {
            return None;
        }
        return Some(format!(
            "is on a loopback host while the dashboard is served on the loopback host {b}: cookies are kept per host and not per port, so the app there would receive the dashboard's cookies"
        ));
    }
    if a.to_string().eq_ignore_ascii_case(&b.to_string()) {
        return Some(format!(
            "is on the dashboard's own host {b}: cookies are kept per host, so a page there could set cookies the dashboard receives"
        ));
    }
    None
}

/// The rules a live page's address is checked with, besides its own form.
#[derive(Debug, Clone, Default)]
pub struct LiveRules {
    /// The dashboard's configured origins ([`dashboard_origins`]), checked
    /// at start and again at every request beside the request's `Host`.
    pub origins: Vec<Url>,
    /// `[dashboard] live_pages_on_loopback_for_tests` (test-only, absent
    /// from the example file): a loopback address, and `http` for it, is
    /// allowed although the dashboard is on a loopback host.
    pub loopback_for_tests: bool,
}

/// The origins the dashboard is configured with: each of `configured`
/// that parses (the public URL), and the loopback
/// address it listens on, `port`, by number and by name.
pub fn dashboard_origins(configured: &[&str], port: u16) -> Vec<Url> {
    let mut out: Vec<Url> = configured.iter().filter(|s| !s.trim().is_empty()).filter_map(|s| Url::parse(s.trim()).ok()).collect();
    for h in ["127.0.0.1", "localhost"] {
        if let Ok(u) = Url::parse(&format!("http://{h}:{port}/")) {
            out.push(u);
        }
    }
    out
}

/// [`check_live_url`] with the operator's rules (no test exception), for
/// an entry without a name.
#[cfg(test)]
pub fn check_url(url: &str, dashboard: &[Url]) -> Result<Url, String> {
    check_live_url(None, url, &LiveRules { origins: dashboard.to_vec(), loopback_for_tests: false })
}

/// How a reason names the address of the entry `slug`: by the slug, never
/// by the address, which can hold a user name, a password, a path or a
/// query.
fn the_url(slug: Option<&str>) -> String {
    match slug {
        Some(s) => format!("the url of {s:?}"),
        None => "the url".to_string(),
    }
}

/// The address of a live page, when it is an absolute `https` URL (`http`
/// only for a loopback address under the test exception), names a host a
/// Content-Security-Policy can hold (a name or an IPv4 address), has no
/// credentials and no fragment, and does not [`conflict`] with any of the
/// dashboard's origins in `rules`. A reason names the entry by `slug` and
/// the rule that failed; it never contains the address.
pub fn check_live_url(slug: Option<&str>, url: &str, rules: &LiveRules) -> Result<Url, String> {
    let it = the_url(slug);
    // The parser's error is a fixed text that does not quote the input.
    let u = Url::parse(url).map_err(|e| format!("{it} is not an absolute address ({e})"))?;
    let host = u.host().ok_or_else(|| format!("{it} has no host"))?;
    match &host {
        url::Host::Ipv6(_) => {
            return Err(format!("{it} has an IPv6 address, which a Content-Security-Policy cannot name; use a host name"))
        }
        url::Host::Domain(d) if !d.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'.') => {
            return Err(format!("{it} has a host with a character a Content-Security-Policy cannot name"))
        }
        _ => {}
    }
    if !u.username().is_empty() || u.password().is_some() {
        return Err(format!("{it} must not contain credentials (a user name or a password)"));
    }
    if u.fragment().is_some() {
        return Err(format!("{it} must not have a fragment (#…)"));
    }
    // The same origin first, so that its reason is the one given.
    let same = rules.origins.iter().filter(|d| d.origin() == u.origin());
    if let Some(why) = same.chain(&rules.origins).find_map(|d| conflict(&u, d, rules.loopback_for_tests)) {
        return Err(format!("{it} {why}"));
    }
    // A `frame-src` source with the scheme `http` also matches `https` on
    // the same host and port (CSP3 §6.7.2.9, scheme-part matching), and no
    // source form excludes that. `http` is therefore allowed only where the
    // test exception allows the loopback address at all.
    match u.scheme() {
        "https" => {}
        "http" if is_loopback(&host) && rules.loopback_for_tests => {}
        _ => {
            return Err(format!(
                "{it} must use https (http only for a loopback address, with the test-only setting live_pages_on_loopback_for_tests)"
            ))
        }
    }
    Ok(u)
}

/// The dashboard as the request reached it: its `Host` header read with
/// the scheme of `live` (the scheme of the request is not known behind a
/// proxy). `None` without a usable `Host`.
fn request_dashboard(host: Option<&str>, live: &Url) -> Option<Url> {
    let host = host?;
    if host.is_empty() || host.contains(['/', '?', '#', '@', '\\']) {
        return None;
    }
    Url::parse(&format!("{}://{host}/", live.scheme())).ok()
}

/// Whether the live address `live` of the page `slug`, accepted at start,
/// may be shown to a request with the `Host` header `host`: not when it
/// [`conflict`]s with the dashboard as this request reached it, or with one
/// of the configured origins in `rules`. Behind a reverse proxy that
/// rewrites `Host`, only the configured origins name the address the
/// browser used (ADR-053, "Behind a reverse proxy").
pub fn live_now(slug: &str, live: &Url, host: Option<&str>, rules: &LiveRules) -> Result<(), String> {
    let why = request_dashboard(host, live)
        .into_iter()
        .chain(rules.origins.iter().cloned())
        .find_map(|d| conflict(live, &d, rules.loopback_for_tests));
    match why {
        Some(why) => Err(format!("{} {why}", the_url(Some(slug)))),
        None => Ok(()),
    }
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

/// Check every entry against the dashboard's own origins in `rules`
/// ([`LiveRules`]). A wrong entry is kept, not available, with the
/// reason. An entry has exactly one of `dir` (a static page) and `url` (a
/// live page); `new_tab_links = true` is only for `dir`. One rule for duplicates: the first entry that passes every
/// check takes its slug, and a static page its folder; a later entry with
/// that slug, or a static page with a folder that is the same as, inside or
/// around a taken folder, is not available. An entry that fails a check
/// takes nothing, so it cannot hide a later valid entry with its slug. Two
/// live pages may have the same origin.
pub fn check(entries: &[LocalPageEntry], rules: &LiveRules) -> Vec<LocalPage> {
    let mut slugs: Vec<String> = Vec::new();
    let mut dirs: Vec<(String, PathBuf)> = Vec::new();
    entries
        .iter()
        .map(|e| {
            let slug = e.slug.clone().unwrap_or_default();
            let title = e.title.clone().unwrap_or_default();
            let kind = if e.url.is_some() && e.dir.is_none() { LocalPageKind::Live } else { LocalPageKind::Static };
            let source = (|| {
                if !e.unknown.is_empty() {
                    return Err(e.unknown.join("; "));
                }
                let (Some(s), Some(t)) = (&e.slug, &e.title) else {
                    return Err("slug and title are both required".to_string());
                };
                check_slug(s)?;
                check_title(t)?;
                let source = match (&e.dir, &e.url) {
                    (Some(_), Some(_)) => return Err("set dir (a static page) or url (a live page), not both".to_string()),
                    (None, None) => return Err("dir (a static page) or url (a live page) is required".to_string()),
                    (None, Some(_)) if e.new_tab_links => {
                        return Err("new_tab_links = true is only for a page with dir (a static page), not for a live page (url)".to_string())
                    }
                    (Some(d), None) => Source::Dir(check_dir(d)?),
                    (None, Some(u)) => Source::Live(check_live_url(Some(s), u, rules)?),
                };
                if slugs.contains(s) {
                    return Err(format!("slug {s:?} is used by an earlier entry"));
                }
                if let Source::Dir(dir) = &source {
                    if let Some((other, _)) = dirs.iter().find(|(_, o)| o.starts_with(dir) || dir.starts_with(o)) {
                        return Err(format!(
                            "dir {:?} overlaps the folder of the earlier page {other:?} (the same folder, or one inside the other)",
                            e.dir.as_deref().unwrap_or_default()
                        ));
                    }
                    dirs.push((s.clone(), dir.clone()));
                }
                slugs.push(s.clone());
                Ok(source)
            })();
            LocalPage { slug, title, kind, source, new_tab_links: e.new_tab_links }
        })
        .collect()
}

pub struct LocalPagesState {
    pub pages: Vec<LocalPage>,
    pub grants: Arc<Grants>,
    /// The rules a live page is checked with again at every request.
    pub rules: LiveRules,
}

impl LocalPagesState {
    /// Check `entries` against the dashboard's own origins in `rules` and
    /// log every page that is not available, by its slug and the rule that
    /// failed (a reason never contains a live page's address).
    pub fn load(entries: &[LocalPageEntry], rules: LiveRules, grants: Arc<Grants>) -> LocalPagesState {
        if rules.loopback_for_tests {
            tracing::warn!(
                "nucleus-dashboard: [dashboard] live_pages_on_loopback_for_tests is on: a live page on a loopback host receives this dashboard's cookies; this setting is for tests only"
            );
        }
        let pages = check(entries, &rules);
        for p in &pages {
            if let Err(why) = &p.source {
                tracing::warn!("nucleus-dashboard: local page {:?} is not available: {why}", p.slug);
            }
        }
        LocalPagesState { pages, grants, rules }
    }

    /// The folder and the frame of the available static page `slug`.
    fn available(&self, slug: &str) -> Option<(&FsPath, StaticFrame)> {
        // At most one entry per slug is available (`check`).
        self.pages.iter().filter(|p| p.slug == slug).find_map(LocalPage::static_page)
    }

    /// The `Content-Security-Policy` of the web app's page for a request
    /// with the `Host` header `host`: [`frame_src`] of the static route and
    /// the origins of the live pages this request may show ([`live_now`]).
    pub fn page_csp(&self, host: Option<&str>) -> String {
        let mut origins: Vec<String> = self
            .pages
            .iter()
            .filter_map(|p| p.live_url().map(|u| (p, u)))
            .filter(|(p, u)| live_now(&p.slug, u, host, &self.rules).is_ok())
            .map(|(_, u)| u)
            .map(|u| u.origin().ascii_serialization())
            .collect();
        origins.sort();
        origins.dedup();
        frame_src(host, &origins)
    }
}

/// The dashboard page's `Content-Security-Policy` (ADR-053): only
/// `frame-src`, so it limits frames and nothing else. A frame may show the
/// file route of the static pages, `{host}/local-pages/` (written like
/// [`scoped_csp`], from the request's `Host`, without a scheme), and the
/// origins of the live pages, `live_origins`. Without a usable `Host` the
/// static route is left out; with nothing to allow it is `frame-src 'none'`.
pub fn frame_src(host: Option<&str>, live_origins: &[String]) -> String {
    let mut sources: Vec<String> = Vec::new();
    if let Some(h) = host.filter(|h| usable_host(h)) {
        sources.push(format!("{h}{FILES_PREFIX}/"));
    }
    sources.extend(live_origins.iter().cloned());
    if sources.is_empty() {
        return "frame-src 'none'".to_string();
    }
    format!("frame-src {}", sources.join(" "))
}

/// One entry of `GET /api/local-pages` (ADR-053).
#[derive(Debug, Serialize, ts_rs::TS)]
#[ts(export)]
pub struct LocalPageView {
    pub slug: String,
    pub title: String,
    /// `static` (a folder served by the dashboard) or `live` (a web app at
    /// another origin, framed by the browser).
    pub kind: LocalPageKind,
    pub available: bool,
    /// Why the page is not available.
    pub reason: Option<String>,
    /// The frame's URL: for a static page the file route's URL with a
    /// grant; for a live page its address. Only for an available page.
    pub frame_url: Option<String>,
    /// The whole `sandbox` attribute of the frame of an available static
    /// page, the same flags as in the header of its files. `null` for a live
    /// page, whose frame has the web app's own fixed sandbox, and for a page
    /// that is not available.
    pub sandbox: Option<String>,
}

/// The list route and the file route, each with its class.
pub fn mounted(state: Arc<LocalPagesState>) -> Router {
    use crate::route_policy::{Method::Get, Routes};
    let list_routes = Routes::new("")
        .read(Get, LIST_PATH, list)
        .finish()
        .layer(SetResponseHeaderLayer::overriding(header::CACHE_CONTROL, HeaderValue::from_static("no-store")))
        .with_state(state.clone());
    let files = Routes::new(FILES_PREFIX)
        .grant(Get, "/{scope}/{grant}/{*path}", state.grants.clone(), file)
        .finish_with_not_found("no such local page file")
        // A served file sets its page's policy and its [`scoped_csp`] itself; every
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

async fn list(State(s): State<Arc<LocalPagesState>>, headers: axum::http::HeaderMap) -> Json<Vec<LocalPageView>> {
    let host = headers.get(header::HOST).and_then(|h| h.to_str().ok());
    let views = s
        .pages
        .iter()
        .map(|p| {
            let now = match &p.source {
                // A folder that was available at start may be gone now.
                Ok(Source::Dir(d)) => check_index(d)
                    .map(|()| format!("{FILES_PREFIX}/{}/{}/index.html", p.slug, s.grants.issue(FILES_PREFIX, &p.slug)))
                    .map_err(|r| index_reason(&d.display().to_string(), r, " now")),
                // The dashboard as this request reached it may be at the
                // page's origin or host.
                Ok(Source::Live(u)) => live_now(&p.slug, u, host, &s.rules).map(|()| u.as_str().to_string()),
                Err(why) => Err(why.clone()),
            };
            let (available, reason, frame_url) = match now {
                Ok(url) => (true, None, Some(url)),
                Err(why) => (false, Some(why), None),
            };
            let sandbox = p.static_page().filter(|_| available).map(|(_, frame)| frame.sandbox.to_string());
            LocalPageView { slug: p.slug.clone(), title: p.title.clone(), kind: p.kind, available, reason, frame_url, sandbox }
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
    let Some((root, frame)) = s.available(&slug) else {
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
            h.insert(header::CONTENT_SECURITY_POLICY, HeaderValue::from_static(frame.csp));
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
    use axum::body::{to_bytes, Body};
    use tower::ServiceExt;

    fn entry(slug: &str, title: &str, dir: &str) -> LocalPageEntry {
        LocalPageEntry { slug: Some(slug.into()), title: Some(title.into()), dir: Some(dir.into()), ..Default::default() }
    }

    /// A folder with an index.html.
    fn page_dir(root: &FsPath, name: &str) -> PathBuf {
        let d = root.join(name);
        std::fs::create_dir_all(&d).unwrap();
        std::fs::write(d.join("index.html"), "<!doctype html><p>example</p>").unwrap();
        d.canonicalize().unwrap()
    }

    fn check_all(entries: &[LocalPageEntry]) -> Vec<LocalPage> {
        check(entries, &LiveRules::default())
    }

    fn reason(p: &LocalPage) -> String {
        p.source.clone().err().unwrap_or_default()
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
            (LocalPageEntry { slug: Some("m".into()), ..Default::default() }, Some("both required")),
            (LocalPageEntry { unknown: vec!["unknown key color".into()], ..entry("u", "U", &g) }, Some("unknown key color")),
        ];
        let entries: Vec<LocalPageEntry> = cases.iter().map(|(e, _)| e.clone()).collect();
        let pages = check(&entries, &LiveRules::default());
        for (page, (e, want)) in pages.iter().zip(&cases) {
            match want {
                None => assert_eq!(page.source, Ok(Source::Dir(good.clone())), "{e:?}"),
                Some(w) => assert!(reason(page).contains(w), "{e:?}: {:?}", page.source),
            }
        }
        // The 40-character title is accepted (characters, not bytes).
        let ok40 = check_all(&[entry("t", &"é".repeat(40), &g)]);
        assert!(ok40[0].source.is_ok());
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
        let pages = check(&entries, &LiveRules::default());
        assert!(reason(&pages[0]).contains("absolute path"));
        assert!(reason(&pages[1]).contains("unknown key x"));
        assert_eq!(pages[2].source, Ok(Source::Dir(b.clone())));
        assert!(reason(&pages[3]).contains("earlier entry"), "{:?}", pages[3].source);
        let grants = Arc::new(Grants::new(GRANT_LIFETIME).unwrap());
        let state = Arc::new(LocalPagesState::load(&entries, LiveRules::default(), grants));
        let app = mounted(state.clone());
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
        let pages = check_all(&[
            entry("outer", "O", &s(&outer)),
            entry("same", "S", &s(&t.path().join("outer-link"))),
            entry("inner", "I", &s(&inner)),
            entry("deeper", "D", &s(&deeper)),
            entry("side", "S", &s(&side)),
        ]);
        assert!(pages[0].source.is_ok());
        for i in [1, 2, 4] {
            assert!(reason(&pages[i]).contains("overlaps the folder of the earlier page"), "{:?}", pages[i]);
        }
        assert!(pages[3].source.is_ok());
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
        let pages = check_all(&[
            entry("out", "O", &s(&out)),
            entry("dot", "D", &s(&dot)),
            entry("folder", "F", &s(&folder)),
            entry("inside", "I", &s(&inside)),
        ]);
        for p in &pages[..3] {
            assert!(reason(p).contains("no index.html"), "{p:?}");
        }
        assert_eq!(pages[3].source, Ok(Source::Dir(inside)));
    }

    struct Fixture {
        _t: tempfile::TempDir,
        root: PathBuf,
        app: Router,
        state: Arc<LocalPagesState>,
    }

    fn fixture() -> Fixture {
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
        let state = Arc::new(LocalPagesState::load(&entries, LiveRules::default(), grants));
        let app = mounted(state.clone());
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
        let f = fixture();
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
        let f = fixture();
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
        let f = fixture();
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
        let f = fixture();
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
        let f = fixture();
        let web = page_dir(f._t.path(), "web");
        let app = crate::with_spa(f.app, &web, Some(f.state.clone()));
        let (status, headers, _) = get(&app, &format!("{FILES_PREFIX}/")).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_file_headers(&headers);
    }

    /// A FIFO inside the folder is refused at once (opened without
    /// blocking, refused by its type), as a file and as a folder.
    #[tokio::test]
    async fn a_fifo_does_not_block_the_file_route() {
        let f = fixture();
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
        let f = fixture();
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
        let f = fixture();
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
        let f = fixture();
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

    /// An entry as nucleus.toml gives it, from its keys and values.
    fn written(entry: serde_json::Value) -> LocalPageEntry {
        serde_json::from_value(entry).unwrap()
    }

    /// The header text of a page without `new_tab_links`, whole.
    const CSP_WITHOUT_THE_SETTING: &str = "sandbox allow-scripts; default-src 'none'; img-src 'self' data:; \
        style-src 'self' 'unsafe-inline'; script-src 'self'; font-src 'self'; connect-src 'none'; frame-ancestors 'self'; \
        base-uri 'none'; form-action 'none'";
    /// The header text of a page with `new_tab_links = true`, whole.
    const CSP_WITH_THE_SETTING: &str = "sandbox allow-scripts allow-popups allow-popups-to-escape-sandbox; default-src 'none'; \
        img-src 'self' data:; style-src 'self' 'unsafe-inline'; script-src 'self'; font-src 'self'; connect-src 'none'; \
        frame-ancestors 'self'; base-uri 'none'; form-action 'none'";

    /// `new_tab_links = true` adds the two popup flags to the frame's
    /// sandbox in the list and to the `sandbox` directive of every served
    /// file of that page, and to nothing else: a page without the setting
    /// (missing or false) and every refusal keep the header of before.
    #[tokio::test]
    async fn new_tab_links_adds_the_popup_flags_to_that_page_only() {
        let t = tempfile::tempdir().unwrap();
        let dir = |name: &str| {
            let d = page_dir(t.path(), name);
            std::fs::write(d.join("site.css"), "p{color:red}").unwrap();
            std::fs::write(d.join("app.js"), "1").unwrap();
            std::fs::write(d.join("notes.txt"), "text").unwrap();
            d.to_string_lossy().to_string()
        };
        let entries = [
            written(serde_json::json!({"slug": "tabs", "title": "Tabs", "dir": dir("tabs"), "new_tab_links": true})),
            written(serde_json::json!({"slug": "off", "title": "Off", "dir": dir("off"), "new_tab_links": false})),
            written(serde_json::json!({"slug": "plain", "title": "Plain", "dir": dir("plain")})),
            written(serde_json::json!({"slug": "broken", "title": "Broken", "dir": "relative", "new_tab_links": true})),
            live("app", "https://app.example.test/"),
        ];
        let state = live_state(&entries);
        let app = mounted(state.clone());
        let (_, _, body) = get_host(&app, LIST_PATH, "dash.example.test").await;
        let list: serde_json::Value = serde_json::from_slice(&body).unwrap();
        let with = "allow-scripts allow-popups allow-popups-to-escape-sandbox";
        for (i, available, sandbox) in [
            (0, true, Some(with)),
            (1, true, Some("allow-scripts")),
            (2, true, Some("allow-scripts")),
            // Not available: no frame, so no sandbox. A live page's frame
            // has the web app's own fixed sandbox.
            (3, false, None),
            (4, true, None),
        ] {
            assert_eq!(list[i]["available"], available, "{}", list[i]);
            assert_eq!(list[i]["sandbox"].as_str(), sandbox, "{}", list[i]);
            assert!(list[i].as_object().unwrap().contains_key("sandbox"), "{}", list[i]);
        }
        for (i, slug, csp) in
            [(0, "tabs", CSP_WITH_THE_SETTING), (1, "off", CSP_WITHOUT_THE_SETTING), (2, "plain", CSP_WITHOUT_THE_SETTING)]
        {
            // Every address of the page comes from the list's `frame_url`.
            let frame_url = list[i]["frame_url"].as_str().unwrap();
            let folder = frame_url.strip_suffix("index.html").unwrap();
            let grant = folder.strip_prefix(&format!("{FILES_PREFIX}/{slug}/")).and_then(|g| g.strip_suffix('/')).unwrap();
            for path in ["index.html", "site.css", "app.js"] {
                let (status, h, _) = get_host(&app, &format!("{folder}{path}"), "dash.example.test").await;
                assert_eq!(status, StatusCode::OK, "{slug} {path}");
                let policies: Vec<_> = h.get_all(header::CONTENT_SECURITY_POLICY).iter().map(|v| v.to_str().unwrap()).collect();
                let scoped = scoped_csp("dash.example.test", slug, grant).unwrap();
                assert_eq!(policies, [csp, scoped.as_str()], "{slug} {path}");
            }
            // A refusal under the page's own grant.
            for path in ["missing.css", "notes.txt", ".x.css"] {
                let (status, h, _) = get_host(&app, &format!("{folder}{path}"), "dash.example.test").await;
                assert!(status.is_client_error(), "{slug} {path}");
                assert_file_headers(&h);
                assert_eq!(h.get_all(header::CONTENT_SECURITY_POLICY).iter().count(), 1, "{slug} {path}");
            }
        }
        // Refused: no such page, a page that is not available, no valid grant.
        for (path, want) in [
            (format!("nope/{}/index.html", state.grants.issue(FILES_PREFIX, "nope")), StatusCode::NOT_FOUND),
            (format!("broken/{}/index.html", state.grants.issue(FILES_PREFIX, "broken")), StatusCode::NOT_FOUND),
            ("tabs/123-abc/index.html".to_string(), StatusCode::UNAUTHORIZED),
        ] {
            let (status, h, _) = get_host(&app, &format!("{FILES_PREFIX}/{path}"), "dash.example.test").await;
            assert_eq!(status, want, "{path}");
            assert_file_headers(&h);
        }
        assert_eq!(CSP, CSP_WITHOUT_THE_SETTING);
        for text in [STATIC_FRAME.csp, STATIC_FRAME.sandbox, NEW_TAB_FRAME.csp, NEW_TAB_FRAME.sandbox] {
            for flag in ["allow-same-origin", "allow-top-navigation", "allow-forms", "allow-modals"] {
                assert!(!text.contains(flag), "{flag}: {text}");
            }
        }
    }

    /// The value true is only for a page with `dir`: a live page with it is
    /// not available, and one with false is. An entry whose value is not a
    /// boolean is not available.
    #[test]
    fn new_tab_links_is_refused_on_a_live_page_and_when_not_a_boolean() {
        let t = tempfile::tempdir().unwrap();
        let g = page_dir(t.path(), "good").to_string_lossy().to_string();
        let url = "https://app.example.test/";
        let pages = check(
            &[
                written(serde_json::json!({"slug": "l1", "title": "L", "url": url, "new_tab_links": true})),
                written(serde_json::json!({"slug": "l2", "title": "L", "url": url, "new_tab_links": false})),
                written(serde_json::json!({"slug": "s1", "title": "S", "dir": g, "new_tab_links": "true"})),
                written(serde_json::json!({"slug": "s2", "title": "S", "dir": g, "new_tab_links": 1})),
                written(serde_json::json!({"slug": "s3", "title": "S", "dir": g, "new_tab_links": true})),
            ],
            &own_rules(false),
        );
        assert_eq!(reason(&pages[0]), "new_tab_links = true is only for a page with dir (a static page), not for a live page (url)");
        assert_eq!(pages[0].kind, LocalPageKind::Live);
        assert!(pages[1].live_url().is_some(), "{:?}", pages[1]);
        for p in &pages[2..4] {
            assert_eq!(reason(p), "new_tab_links is not a boolean");
        }
        assert!(pages[4].source.is_ok(), "{:?}", pages[4]);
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
        let f = fixture();
        let web = page_dir(f._t.path(), "web");
        let app = crate::with_spa(f.app.clone(), &web, Some(f.state.clone()));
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
        let f = fixture();
        let web = page_dir(f._t.path(), "web");
        let app = crate::with_spa(f.app.clone(), &web, Some(f.state.clone()));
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

    /// A cross-site request to the list (class read) is refused, so no
    /// grant is given that way, and the file route is refused without a
    /// grant, whatever cookie the request carries (the old sign-in cookie
    /// names included: nothing reads them).
    #[tokio::test]
    async fn cross_site_there_is_no_list_and_without_a_grant_no_file() {
        let f = fixture();
        let r = f
            .app
            .clone()
            .oneshot(axum::http::Request::get(LIST_PATH).header("sec-fetch-site", "cross-site").body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::FORBIDDEN);
        let r = f
            .app
            .clone()
            .oneshot(
                axum::http::Request::get(format!("{FILES_PREFIX}/site/0-00/index.html"))
                    .header("cookie", "__Host-nucleus_device=x; __Host-nucleus_operator_unlock=y; nucleus_dev_device=x")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::UNAUTHORIZED);
    }

    fn live(slug: &str, url: &str) -> LocalPageEntry {
        LocalPageEntry { slug: Some(slug.into()), title: Some("Live".into()), url: Some(url.into()), ..Default::default() }
    }

    /// The dashboard's own origins in the tests: a made-up public address
    /// and the loopback port 8787.
    fn own() -> Vec<Url> {
        dashboard_origins(&["https://dash.example.test", ""], 8787)
    }

    /// [`own`] as the rules of the check, with or without the test-only
    /// loopback exception.
    fn own_rules(loopback_for_tests: bool) -> LiveRules {
        LiveRules { origins: own(), loopback_for_tests }
    }

    #[test]
    fn the_settings_check_of_a_live_page() {
        let t = tempfile::tempdir().unwrap();
        let g = page_dir(t.path(), "good").to_string_lossy().to_string();
        let both = LocalPageEntry { dir: Some(g.clone()), ..live("both", "https://app.example.test/") };
        let neither = LocalPageEntry { url: None, ..live("neither", "x") };
        // Credentials in the address (written in parts).
        let user = concat!("https://user", "@", "app.example.test/");
        let pass = concat!("https://user:pw", "@", "app.example.test/");
        let cases: Vec<(LocalPageEntry, Result<&str, &str>)> = vec![
            (live("ok", "https://app.example.test/"), Ok("https://app.example.test/")),
            (live("path", "https://app.example.test:8443/app/?view=1"), Ok("https://app.example.test:8443/app/?view=1")),
            // The dashboard is on a loopback host: every loopback address is
            // refused without the test-only exception, on any port and scheme.
            (live("loop", "http://127.0.0.1:9000/"), Err("is on a loopback host while the dashboard is served on the loopback host")),
            (live("loop-name", "http://localhost:9000/x"), Err("is on a loopback host")),
            (live("loop-tls", "https://localhost:9443/"), Err("is on a loopback host")),
            (live("loop-other", "https://127.0.0.2/"), Err("is on a loopback host")),
            (both, Err("not both")),
            (neither, Err("dir (a static page) or url (a live page) is required")),
            (live("rel", "/app/"), Err("not an absolute address")),
            (live("plain", "http://app.example.test/"), Err("must use https")),
            (live("ftp", "ftp://app.example.test/"), Err("must use https")),
            (live("js", "javascript:alert(1)"), Err("has no host")),
            (live("data", "data:text/html,x"), Err("has no host")),
            (live("user", user), Err("must not contain credentials")),
            (live("pass", pass), Err("must not contain credentials")),
            (live("frag", "https://app.example.test/#x"), Err("must not have a fragment")),
            (live("v6", "http://[::1]:9000/"), Err("IPv6")),
            (live("under", "https://a_b.example.test/"), Err("cannot name")),
            (live("same", "https://dash.example.test/other"), Err("the dashboard's own origin")),
            (live("same-port", "https://dash.example.test:443/"), Err("the dashboard's own origin")),
            (live("same-host", "https://dash.example.test:8443/"), Err("the dashboard's own host")),
            (live("same-loop", "http://127.0.0.1:8787/x"), Err("the dashboard's own origin")),
            (live("same-loop-name", "http://localhost:8787/"), Err("the dashboard's own origin")),
            (live("Bad", "https://app.example.test/"), Err("1 to 32 characters")),
            (live("ok", "https://other.example.test/"), Err("earlier entry")),
            // Two live pages may share an origin.
            (live("ok2", "https://app.example.test/second"), Ok("https://app.example.test/second")),
        ];
        let entries: Vec<LocalPageEntry> = cases.iter().map(|(e, _)| e.clone()).collect();
        let pages = check(&entries, &own_rules(false));
        for (page, (e, want)) in pages.iter().zip(&cases) {
            match want {
                Ok(u) => {
                    assert_eq!(page.live_url().map(Url::as_str), Some(*u), "{e:?}: {:?}", page.source);
                    assert_eq!(page.kind, LocalPageKind::Live);
                }
                Err(w) => assert!(reason(page).contains(w), "{e:?}: {:?}", page.source),
            }
        }
        // Both keys: the entry is reported as the static kind it also asks for.
        assert_eq!(pages[6].kind, LocalPageKind::Static);
        assert!(reason(&pages[6]).contains("not both"));
        // A static page and a live page cannot share a slug either.
        let mixed = check(&[entry("x", "X", &g), live("x", "https://app.example.test/")], &own_rules(false));
        assert!(mixed[0].source.is_ok());
        assert!(reason(&mixed[1]).contains("earlier entry"));
    }

    /// The test-only exception allows a loopback address on another port,
    /// and `http` for it; it allows nothing else.
    #[test]
    fn the_loopback_exception_is_only_for_loopback() {
        let rules = own_rules(true);
        for ok in ["http://127.0.0.1:9000/", "http://localhost:9000/x", "https://localhost:9443/"] {
            assert_eq!(check_live_url(Some("t"), ok, &rules).map(|u| u.to_string()).as_deref(), Ok(ok));
        }
        for (address, why) in [
            ("http://127.0.0.1:8787/", "the dashboard's own origin"),
            ("http://localhost:8787/x", "the dashboard's own origin"),
            ("http://app.example.test/", "must use https"),
            ("https://dash.example.test:8443/", "the dashboard's own host"),
        ] {
            let reason = check_live_url(Some("t"), address, &rules).unwrap_err();
            assert!(reason.contains(why), "{address}: {reason}");
        }
    }

    /// A refused address is never written into the reason (the log line and
    /// the list): the reason names the entry by its slug and the rule.
    #[test]
    fn a_reason_names_the_slug_and_never_the_address() {
        // Credentials in the address, written in parts.
        let (name, secret, at) = ("name-made-up", "pw-made-up", "@");
        let cases = [
            format!("https://{name}:{secret}{at}app.example.test/private-path?q=token"),
            format!("http://{name}:{secret}{at}app.example.test/private-path?q=token"),
            format!("https://{name}:{secret}{at}dash.example.test/private-path?q=token"),
            format!("https://{name}:{secret}{at}/private-path?q=token"),
            "https://dash.example.test/private-path?q=token".to_string(),
            "https://dash.example.test:8443/private-path?q=token".to_string(),
            "http://localhost:9000/private-path?q=token".to_string(),
            "https://app.example.test/private-path?q=token#frag-made-up".to_string(),
            "https://[::1]/private-path?q=token".to_string(),
            "https://a_b.example.test/private-path?q=token".to_string(),
            "ftp://app.example.test/private-path?q=token".to_string(),
        ];
        let entries: Vec<LocalPageEntry> = cases.iter().map(|u| live("named", u)).collect();
        for (page, address) in check(&entries, &own_rules(false)).iter().zip(&cases) {
            let reason = reason(page);
            assert!(reason.contains("the url of \"named\""), "{address}: {reason}");
            for part in [name, secret, "private-path", "q=token", "frag-made-up"] {
                assert!(!reason.contains(part), "{address}: {reason}");
            }
        }
    }

    /// Behind a proxy that rewrites `Host` to the loopback address, the
    /// configured public origin still refuses an address on its host.
    #[test]
    fn the_request_check_also_uses_the_configured_origins() {
        let rules = own_rules(false);
        let on_host = Url::parse("https://dash.example.test:8443/").unwrap();
        let why = live_now("app", &on_host, Some("127.0.0.1:8787"), &rules).unwrap_err();
        assert!(why.contains("the url of \"app\" is on the dashboard's own host"), "{why}");
        let other = Url::parse("https://app.example.test/").unwrap();
        assert_eq!(live_now("app", &other, Some("127.0.0.1:8787"), &rules), Ok(()));
        // The request's Host is checked as well.
        assert!(live_now("app", &other, Some("app.example.test"), &rules).is_err());
    }

    /// A `frame-src` source with `http` also matches `https` on its host and
    /// port (CSP3 §6.7.2.9), so the page's policy holds an `http` source
    /// only under the test-only exception.
    #[test]
    fn the_page_csp_has_an_http_source_only_under_the_test_exception() {
        let entries = [live("loop", "http://127.0.0.1:9000/"), live("app", "https://app.example.test/")];
        let grants = || Arc::new(Grants::new(GRANT_LIFETIME).unwrap());
        let operator = LocalPagesState::load(&entries, own_rules(false), grants());
        let csp = operator.page_csp(Some("dash.example.test"));
        assert_eq!(csp, "frame-src dash.example.test/local-pages/ https://app.example.test");
        let test = LocalPagesState::load(&entries, own_rules(true), grants());
        let csp = test.page_csp(Some("127.0.0.1:8787"));
        assert_eq!(csp, "frame-src 127.0.0.1:8787/local-pages/ http://127.0.0.1:9000 https://app.example.test");
    }

    #[test]
    fn the_dashboard_origins_are_the_configured_ones_and_the_loopback_port() {
        let o: Vec<String> = dashboard_origins(&["https://dash.example.test/", " ", "not a url"], 8787)
            .iter()
            .map(|u| u.origin().ascii_serialization())
            .collect();
        assert_eq!(o, ["https://dash.example.test", "http://127.0.0.1:8787", "http://localhost:8787"]);
    }

    #[test]
    fn equivalent_host_and_port_spellings_conflict() {
        let origins = dashboard_origins(&["https://bücher.example.test/"], 8787);
        for address in [
            "https://XN--BCHER-KVA.example.test:443/",
            "https://BÜCHER.example.test/",
            "http://127.1:8787/",
        ] {
            let reason = check_url(address, &origins).unwrap_err();
            assert!(reason.contains("the dashboard's own origin"), "{address}: {reason}");
        }
    }

    async fn get_host(app: &Router, path: &str, host: &str) -> (StatusCode, axum::http::HeaderMap, Vec<u8>) {
        let r = app
            .clone()
            .oneshot(
                axum::http::Request::get(path)
                    .header("sec-fetch-site", "same-origin")
                    .header(header::HOST, host)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let (parts, body) = r.into_parts();
        (parts.status, parts.headers, to_bytes(body, 1 << 25).await.unwrap().to_vec())
    }

    fn live_state(entries: &[LocalPageEntry]) -> Arc<LocalPagesState> {
        Arc::new(LocalPagesState::load(entries, own_rules(false), Arc::new(Grants::new(GRANT_LIFETIME).unwrap())))
    }

    /// The list gives a live page's kind and address, never a grant, and
    /// refuses it for a request that reached the dashboard at the page's
    /// origin or host.
    #[tokio::test]
    async fn the_list_gives_a_live_page_its_kind_and_address() {
        let t = tempfile::tempdir().unwrap();
        let g = page_dir(t.path(), "site").to_string_lossy().to_string();
        let state = live_state(&[
            entry("site", "Site", &g),
            live("app", "https://app.example.test/start?x=1"),
            live("bad", "http://app.example.test/"),
        ]);
        let app = mounted(state);
        let (status, _, body) = get_host(&app, LIST_PATH, "dash.example.test").await;
        assert_eq!(status, StatusCode::OK);
        let v: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(v[0]["kind"], "static");
        assert!(v[0]["frame_url"].as_str().unwrap().starts_with("/local-pages/site/"));
        assert_eq!(
            v[1],
            serde_json::json!({
                "slug": "app", "title": "Live", "kind": "live", "available": true, "reason": null,
                "frame_url": "https://app.example.test/start?x=1", "sandbox": null
            })
        );
        assert_eq!((v[2]["kind"].as_str(), v[2]["available"].as_bool()), (Some("live"), Some(false)));
        assert!(v[2]["reason"].as_str().unwrap().contains("must use https"));
        assert!(v[2]["frame_url"].is_null());
        // The same dashboard reached at the page's host (another name for
        // it): the page is not available to that request.
        for host in ["app.example.test", "app.example.test:443", "app.example.test:8080"] {
            let (_, _, body) = get_host(&app, LIST_PATH, host).await;
            let v: serde_json::Value = serde_json::from_slice(&body).unwrap();
            assert_eq!(v[1]["available"], false, "{host}");
            assert!(v[1]["reason"].as_str().unwrap().contains("the dashboard's own"), "{host}: {}", v[1]["reason"]);
            assert!(v[1]["frame_url"].is_null());
        }
    }

    #[tokio::test]
    async fn the_list_refuses_requests_from_the_configured_sibling_app() {
        let state = live_state(&[live("app", "https://app.example.test/")]);
        let app = mounted(state);
        for (name, value) in [("sec-fetch-site", "same-site"), ("origin", "https://app.example.test")] {
            let response = app
                .clone()
                .oneshot(
                    axum::http::Request::get(LIST_PATH)
                        .header(header::HOST, "dash.example.test")
                        .header(name, value)
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::FORBIDDEN, "{name}");
            assert!(!response.headers().contains_key(header::ACCESS_CONTROL_ALLOW_ORIGIN));
        }
    }

    #[test]
    fn frame_src_names_the_static_route_and_exactly_the_live_origins() {
        assert_eq!(frame_src(None, &[]), "frame-src 'none'");
        assert_eq!(frame_src(Some("dash.example.test"), &[]), "frame-src dash.example.test/local-pages/");
        assert_eq!(
            frame_src(Some("127.0.0.1:8787"), &["https://app.example.test".into()]),
            "frame-src 127.0.0.1:8787/local-pages/ https://app.example.test"
        );
        assert_eq!(
            frame_src(Some("dash.example.test"), &["https://a.example.test".into(), "https://b.example.test:8443".into()]),
            "frame-src dash.example.test/local-pages/ https://a.example.test https://b.example.test:8443"
        );
        // A Host that a policy cannot hold as written is left out.
        assert_eq!(frame_src(Some("x y"), &["https://a.example.test".into()]), "frame-src https://a.example.test");
        assert_eq!(frame_src(Some("[::1]:8787"), &[]), "frame-src 'none'");
    }

    /// The web app's page carries `frame-src` with zero, one and two live
    /// origins: each origin once, only for available pages, never a path.
    #[tokio::test]
    async fn the_page_csp_with_zero_one_and_two_live_pages() {
        let t = tempfile::tempdir().unwrap();
        let web = page_dir(t.path(), "web");
        let cases: Vec<(Vec<LocalPageEntry>, &str)> = vec![
            (vec![], "frame-src dash.example.test/local-pages/"),
            (
                vec![live("a", "https://a.example.test/app/"), live("bad", "https://dash.example.test/")],
                "frame-src dash.example.test/local-pages/ https://a.example.test",
            ),
            (
                vec![
                    live("b", "https://b.example.test:8443/x"),
                    live("a", "https://a.example.test/app/"),
                    live("a2", "https://a.example.test/other"),
                ],
                "frame-src dash.example.test/local-pages/ https://a.example.test https://b.example.test:8443",
            ),
        ];
        for (entries, want) in cases {
            let state = live_state(&entries);
            let app = crate::with_spa(mounted(state.clone()), &web, Some(state));
            for path in ["/", "/pages/a", "/news"] {
                let (status, h, _) = get_host(&app, path, "dash.example.test").await;
                assert_eq!(status, StatusCode::OK);
                // The page itself may never be framed (`crate::forbid_framing`).
                assert_eq!(h[header::CONTENT_SECURITY_POLICY], format!("{want}; frame-ancestors 'none'"), "{path}");
                assert_eq!(h[header::X_FRAME_OPTIONS], "DENY", "{path}");
            }
        }
        // A request that reached the dashboard at a live page's host does
        // not allow that page's origin.
        let state = live_state(&[live("a", "https://a.example.test/")]);
        let app = crate::with_spa(Router::new(), &web, Some(state));
        let (_, h, _) = get_host(&app, "/", "a.example.test:9000").await;
        assert_eq!(h[header::CONTENT_SECURITY_POLICY], "frame-src a.example.test:9000/local-pages/; frame-ancestors 'none'");
        // Without local pages, no frame at all.
        let app = crate::with_spa(Router::new(), &web, None);
        let (_, h, _) = get_host(&app, "/", "dash.example.test").await;
        assert_eq!(h[header::CONTENT_SECURITY_POLICY], "frame-src 'none'; frame-ancestors 'none'");
    }
}
