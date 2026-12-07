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
//! folder, a fixed type table by extension, at most [`MAX_FILE_BYTES`]. Every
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
use tokio::io::AsyncReadExt;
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
/// The Content-Security-Policy of every answer of the file route: resources
/// only from the dashboard's origin (and the grant limits that to the page's
/// own folder), no network access, no form posts, no other framing.
pub const CSP: &str = "default-src 'none'; img-src 'self' data:; style-src 'self' 'unsafe-inline'; script-src 'self'; \
                       font-src 'self'; connect-src 'none'; frame-ancestors 'self'; base-uri 'none'; form-action 'none'";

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

/// The folder, canonical, when it is an absolute path to a directory that
/// holds a regular `index.html`.
fn check_dir(dir: &str) -> Result<PathBuf, String> {
    let p = FsPath::new(dir);
    if !p.is_absolute() {
        return Err(format!("dir {dir:?} must be an absolute path"));
    }
    let canonical = std::fs::canonicalize(p).map_err(|e| format!("dir {dir:?} cannot be read: {e}"))?;
    if !canonical.is_dir() {
        return Err(format!("dir {dir:?} is not a directory"));
    }
    match std::fs::metadata(canonical.join("index.html")) {
        Ok(m) if m.is_file() => Ok(canonical),
        _ => Err(format!("dir {dir:?} has no index.html")),
    }
}

/// Check every entry. A wrong entry is kept, not available, with the reason;
/// a later entry with the slug of an earlier one is not available.
pub fn check(entries: &[LocalPageEntry]) -> Vec<LocalPage> {
    let mut seen = std::collections::HashSet::new();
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
                if !seen.insert(s.clone()) {
                    return Err(format!("slug {s:?} is used by an earlier entry"));
                }
                check_dir(d)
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
        self.pages.iter().find(|p| p.slug == slug).and_then(|p| p.dir.as_deref().ok())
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
        .layer(SetResponseHeaderLayer::overriding(header::CONTENT_SECURITY_POLICY, HeaderValue::from_static(CSP)))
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
                Ok(d) if d.join("index.html").is_file() => Ok(()),
                Ok(d) => Err(format!("{} has no index.html now", d.display())),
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
    Path((slug, _grant, path)): Path<(String, String, String)>,
) -> Response {
    let Some(root) = s.available(&slug) else {
        return refuse(StatusCode::NOT_FOUND, "no such local page");
    };
    let Some(segs) = plain_segments(&path) else {
        return refuse(StatusCode::NOT_FOUND, "not a plain path inside the page's folder");
    };
    if content_type(segs[segs.len() - 1]).is_none() {
        return refuse(StatusCode::UNSUPPORTED_MEDIA_TYPE, "this file type is not served");
    }
    let requested: PathBuf = segs.iter().fold(root.to_path_buf(), |p, s| p.join(s));
    // Resolve every symlink and require the result inside the folder, with
    // no dot segment, of a served type.
    let Ok(real) = tokio::fs::canonicalize(&requested).await else {
        return refuse(StatusCode::NOT_FOUND, "no such file");
    };
    let Ok(inside) = real.strip_prefix(root) else {
        tracing::warn!("nucleus-dashboard: local page {slug:?}: {path:?} resolves outside its folder; refused");
        return refuse(StatusCode::NOT_FOUND, "no such file");
    };
    if inside.components().any(|c| c.as_os_str().to_string_lossy().starts_with('.')) {
        return refuse(StatusCode::NOT_FOUND, "no such file");
    }
    let Some(ctype) = real.file_name().and_then(|n| content_type(&n.to_string_lossy())) else {
        return refuse(StatusCode::UNSUPPORTED_MEDIA_TYPE, "this file type is not served");
    };
    let Ok(mut f) = tokio::fs::File::open(&real).await else {
        return refuse(StatusCode::NOT_FOUND, "no such file");
    };
    // The opened file's own metadata: a regular file, not too large.
    match f.metadata().await {
        Ok(m) if m.is_file() && m.len() <= MAX_FILE_BYTES => {}
        Ok(m) if m.is_file() => return refuse(StatusCode::PAYLOAD_TOO_LARGE, "the file is larger than the limit"),
        _ => return refuse(StatusCode::NOT_FOUND, "no such file"),
    }
    let mut bytes = Vec::new();
    if (&mut f).take(MAX_FILE_BYTES + 1).read_to_end(&mut bytes).await.is_err() {
        return refuse(StatusCode::NOT_FOUND, "no such file");
    }
    if bytes.len() as u64 > MAX_FILE_BYTES {
        return refuse(StatusCode::PAYLOAD_TOO_LARGE, "the file is larger than the limit");
    }
    ([(header::CONTENT_TYPE, ctype)], bytes).into_response()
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
