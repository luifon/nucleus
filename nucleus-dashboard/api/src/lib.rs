//! nucleus-dashboard — unified operator app (ADR-015).
//!
//! Single axum binary subsuming the standalone `dashboard/`, `chat/`,
//! and `news/api/` crates. Serves the React SPA shell + every operator
//! API surface + the chat API + the public news API at one origin.
//!
//! Routes are path-scoped; see ADR-015 §"Routes (axum)". The frontend
//! lives at `nucleus-dashboard/web/` (React + Vite + Tailwind v4),
//! built into `nucleus-dashboard/web/dist/` and served via tower-http
//! ServeDir at the root.

mod handlers;
/// ADR-049 S11: chat.db's write function for a returning node's records.
pub mod route_policy;

/// The Content-Security-Policy of every local page file (ADR-053).
pub use handlers::local_pages::CSP as LOCAL_PAGE_CSP;

/// chat.db and its migrations (ADR-043).
pub use handlers::chat::SCHEMA as CHAT_SCHEMA;

pub async fn open_chat_store(root: &std::path::Path) -> Result<sqlx::SqlitePool> {
    let pool = db::open(&root.join(CHAT_SCHEMA.db)).await?;
    handlers::chat::ensure_schema(&pool).await?;
    Ok(pool)
}

use anyhow::{Context, Result};
use axum::{
    response::{Html, IntoResponse, Json},
    Router,
};
use nucleus_core::{claude_session, config::Settings, db, session_profile};
use serde::Serialize;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use tower_http::{
    services::ServeDir, trace::TraceLayer,
};

#[derive(Serialize)]
struct HealthResponse {
    status: &'static str,
    service: &'static str,
    version: &'static str,
}

async fn health() -> Json<HealthResponse> {
    Json(HealthResponse {
        status: "ok",
        service: "nucleus-dashboard",
        version: env!("CARGO_PKG_VERSION"),
    })
}

/// Entry point for this subcommand of the `nucleus` binary. `args` is the
/// full argv for the subcommand, argv[0] included, so clap renders usage
/// under the right name.
pub async fn run(_args: Vec<std::ffi::OsString>) -> Result<()> {
    nucleus_core::init_tracing();
    let settings = Settings::load().context("loading settings")?;

    // Vite build output. In dev, the Vite dev server runs separately and
    // proxies /api/* to this server; the ServeDir below is only used in
    // production-style serving from one origin.
    let web_dist: PathBuf = match std::env::var_os("NUCLEUS_DASHBOARD_WEB_DIST") {
        Some(dir) => PathBuf::from(dir),
        None => settings.workspace_root()?.join("nucleus-dashboard/web/dist"),
    };
    let app = build_app(&settings, &web_dist, true).await?;

    let port = settings.ports.nucleus_dashboard;
    let addr = SocketAddr::from(([127, 0, 0, 1], port));
    tracing::info!(
        "nucleus-dashboard listening on http://{} (serving SPA from {:?})",
        addr,
        web_dist
    );

    let listener = tokio::net::TcpListener::bind(addr).await?;
    axum::serve(listener, app.into_make_service_with_connect_info::<SocketAddr>()).await?;
    Ok(())
}

/// The dashboard's whole app for `settings`: every surface whose store can
/// be opened, each route with its class (`route_policy`), and the page from
/// `web_dist`. `background` starts the daily chat compaction (off in tests).
pub async fn build_app(settings: &Settings, web_dist: &std::path::Path, background: bool) -> Result<Router> {
    let settings = settings.clone();
    let workspace_root = settings.workspace_root()?;
    // The DB is tolerated-missing — if the news subsystem hasn't been
    // initialized yet on this machine its routes are skipped
    // (requests fall through to a JSON 404) rather than crashing the binary.
    let news_pool = match db::open(&workspace_root.join("memory/news.db")).await {
        Ok(p) => Some(p),
        Err(e) => {
            tracing::warn!("nucleus-dashboard: news.db not openable: {}", e);
            None
        }
    };

    // ADR-040 §6: one operator gate for every route that changes state (the
    // dashboard ruling on state-changing routes) or returns secret material.
    let operator_gate = Arc::new(
        handlers::operator_gate::OperatorGate::new(settings.operator_auth.clone())
            .with_workspace(workspace_root.clone()),
    );

    let mut app = Router::new().nest("/api", infra_routes(operator_gate.clone()));
    app = app.nest(handlers::operator::PREFIX, handlers::operator::router(Arc::new(handlers::operator::OperatorState {
        gate: operator_gate.clone(),
        unlock_minutes: settings.operator_auth.unlock_minutes,
    })));

    if let Some(pool) = news_pool.clone() {
        let news_state = Arc::new(handlers::news::NewsState { pool, gate: operator_gate.clone() });
        app = app.nest(handlers::news::PREFIX, handlers::news::router(news_state));
    }

    // Usage accounting (ADR-034) — read-only over memory/usage.db; refresh
    // spawns `nucleus usage refresh` (the DB's single writer). Always
    // mounted: before the first refresh the endpoints report "no data".
    let scheduled_agents = nucleus_core::agents::Registry::load_from(workspace_root.join("agents.toml"))
        .map(|r| {
            r.enabled()
                .filter(|a| a.launch == nucleus_core::agents::Launch::LaunchdCron)
                .map(|a| a.name.clone())
                .collect()
        })
        .unwrap_or_default();
    let mut usage_state = handlers::usage::UsageState::new(workspace_root.clone(), scheduled_agents);
    usage_state.gate = operator_gate.clone();
    let usage_state = Arc::new(usage_state);
    app = app.nest(handlers::usage::PREFIX, handlers::usage::router(usage_state));

    // The Obsidian vault root, for Home and the chat. Tilde-expand the
    // configured vault_path since the config loader does not do it.
    let vault_path_raw = &settings.obsidian.vault_path;
    let vault_root = if let Some(rest) = vault_path_raw.strip_prefix("~/") {
        std::env::var("HOME")
            .map(|h| PathBuf::from(h).join(rest))
            .unwrap_or_else(|_| PathBuf::from(vault_path_raw))
    } else if vault_path_raw == "~" {
        std::env::var("HOME")
            .map(PathBuf::from)
            .unwrap_or_else(|_| PathBuf::from(vault_path_raw))
    } else {
        PathBuf::from(vault_path_raw)
    };

    let home_state = Arc::new(handlers::home::HomeState {
        config: settings.home.clone(),
        sources: nucleus_core::home::Sources::from_env(),
        workspace: workspace_root.clone(),
        vault: vault_root.clone(),
    });
    home_state.prepare_ledger().await;
    app = app.merge(handlers::home::mounted(home_state, operator_gate.clone()));

    let diary_root_for_dash = workspace_root.join(&settings.diary.root);
    let chat_pool_for_dash = match db::open(&workspace_root.join("memory/chat.db")).await {
        Ok(p) => Some(p),
        Err(_) => None,
    };
    let dashboard_state = Arc::new(handlers::dashboard::DashboardState {
        vault_path: vault_root.clone(),
        diary_root: diary_root_for_dash,
        news_pool: news_pool.clone(),
        chat_pool: chat_pool_for_dash,
        tunnel_probe_url: settings.public_urls.nucleus.clone(),
    });
    app = app.nest(handlers::dashboard::PREFIX, handlers::dashboard::router(dashboard_state, operator_gate.clone()));

    match init_chat(&workspace_root, &settings, &vault_root).await {
        Ok(mut state) => {
            state.gate = operator_gate.clone();
            let state = Arc::new(state);
            if background {
                spawn_daily_compaction(state.clone());
            }
            app = app.nest(handlers::chat::PREFIX, handlers::chat::router(state));
        }
        Err(e) => {
            tracing::warn!("nucleus-dashboard: chat init failed: {} — surface disabled", e);
        }
    }

    // What needs you (ADR-046) — the code-built list of what waits on the
    // operator, from every source's store. Read-only; always mounted (a
    // missing store is an empty source).
    let needs_you_state = Arc::new(handlers::needs_you::NeedsYouState {
        workspace_root: workspace_root.clone(),
    });
    app = app.nest(handlers::needs_you::PREFIX, handlers::needs_you::router(needs_you_state, operator_gate.clone()));

    // Local pages (ADR-053) — the operator's own static pages, named in
    // `[[dashboard.local_pages]]`. A wrong entry is logged and listed as not
    // available; it never stops the dashboard.
    // A live page's address must not be one of the dashboard's own origins.
    let configured: Vec<&str> = [settings.public_urls.nucleus.as_deref(), Some(settings.operator_auth.passkey_origin.as_str())]
        .into_iter()
        .flatten()
        .collect();
    let local_pages = Arc::new(handlers::local_pages::LocalPagesState::load(
        &settings.dashboard.local_pages,
        handlers::local_pages::LiveRules {
            origins: handlers::local_pages::dashboard_origins(&configured, settings.ports.nucleus_dashboard),
            loopback_for_tests: settings.dashboard.live_pages_on_loopback_for_tests,
        },
        Arc::new(route_policy::Grants::new(handlers::local_pages::GRANT_LIFETIME)?),
    ));
    app = app.merge(handlers::local_pages::mounted(local_pages.clone(), operator_gate.clone()));

    // Diary router — per ADR-004, every bot writes to
    // memory/diaries/<agent>/<YYYY-MM-DD>.md.
    let diary_root = workspace_root.join(&settings.diary.root);
    let diary_state = Arc::new(handlers::diary::DiaryState { root: diary_root });
    app = app.nest(handlers::diary::PREFIX, handlers::diary::router(diary_state, operator_gate.clone()));

    // Documents library viewer (ADR-018) — READ-ONLY over the TS-owned
    // documents.db (db::open_read_only; never db::open, whose
    // create_if_missing would conjure an empty foreign DB and mask "not
    // initialized"). Tolerated-missing like the other surfaces.
    let documents_files_dir = nucleus_core::whatsapp_queue::documents_dir(&workspace_root);
    let documents_db = workspace_root.join("memory/documents.db");
    let mut documents_state_for_files = None;
    if documents_db.exists() {
        match db::open_read_only(&documents_db).await {
            Ok(pool) => {
                // Probe the schema so a half-initialized DB disables the
                // surface instead of 500ing every request.
                match sqlx::query("SELECT 1 FROM documents LIMIT 1").fetch_optional(&pool).await {
                    Ok(_) => {
                        let documents_state =
                            Arc::new(handlers::documents::DocumentsState { pool, root: documents_files_dir });
                        documents_state_for_files = Some(documents_state.clone());
                        app = app.nest(
                            handlers::documents::PREFIX,
                            handlers::documents::router(documents_state, operator_gate.clone()),
                        );
                    }
                    Err(e) => {
                        tracing::warn!(
                            "nucleus-dashboard: documents.db schema probe failed: {} — /documents disabled",
                            e
                        );
                    }
                }
            }
            Err(e) => {
                tracing::warn!(
                    "nucleus-dashboard: documents.db not openable read-only: {} — /documents disabled",
                    e
                );
            }
        }
    } else {
        tracing::warn!("nucleus-dashboard: documents.db absent — /documents disabled");
    }

    let app = with_spa(app.nest(handlers::documents::FILES_PREFIX,
        handlers::documents::files_router(documents_state_for_files, operator_gate.clone())), web_dist, Some(local_pages));
    // The transition release of the sign-in cookie names (ADR-053): every
    // request, before any route reads a cookie.
    Ok(app.layer(axum::middleware::from_fn_with_state(operator_gate, handlers::operator_gate::migrate_cookies)))
}

/// `/api/health`: class open, no content. `/api/role` (ADR-049 S7): this
/// node's role and the primary's address, for the page's banner; class read.
fn infra_routes(gate: Arc<handlers::operator_gate::OperatorGate>) -> Router {
    route_policy::Routes::new("/api", gate.clone())
        .open(route_policy::Method::Get, "/health", "the process answers; no content", health)
        .finish()
        .with_state(gate)
}


/// The page: `/assets` and the SPA fallback (index.html for every path that
/// is not an API path, a JSON 404 for an unknown API path). The page's
/// `Content-Security-Policy` is `frame-src` of the local pages
/// (`LocalPagesState::page_csp`); without them, `frame-src 'none'`.
fn with_spa(app: Router, web_dist: &std::path::Path, local_pages: Option<Arc<handlers::local_pages::LocalPagesState>>) -> Router {
    // SPA fallback — any path that ServeDir can't resolve (React Router
    // routes like /news, /chat) returns index.html with 200 so the
    // client-side router takes over. ServeDir's own not_found_service
    // preserves the 404 status which Playwright + browsers treat as a
    // failed navigation, so we do the fallback ourselves.
    //
    // index.html is re-read on every request: it's tiny (<1KB), the OS
    // caches the file in page cache so the disk hit is free, and it
    // saves us from a stale cached copy after `npm run build` swaps
    // the content-hashed asset filenames out from under a long-running
    // server. Production-fine; we serve at most one of these per
    // navigation.
    let index_html_path = Arc::new(web_dist.join("index.html"));
    route_policy::record_static("/assets/{file}", "the page's built scripts and styles; no data");
    route_policy::record_static("/{page}", "the fallback: index.html for a page path, a JSON 404 for an unknown API path; no data");
    app.nest_service("/assets", ServeDir::new(web_dist.join("assets")))
        .fallback(move |uri: axum::http::Uri, headers: axum::http::HeaderMap| {
            let path = index_html_path.clone();
            let pages = local_pages.clone();
            async move {
                // An unmatched API path must NOT get the SPA shell — returning
                // HTML 200 for `/x/api/...` makes the frontend's jsonGet throw a
                // cryptic "Unexpected token '<'" instead of a clean error. Give
                // a real JSON 404 so a missing/typo'd/not-yet-deployed route is
                // legible (a deploy lag once showed as a "syntax error").
                let p = uri.path();
                // ADR-053: no path of the local pages' prefix gets the shell.
                if handlers::local_pages::under_prefix(p) {
                    return handlers::local_pages::prefix_not_found();
                }
                if p.contains("/api/") || p.ends_with("/api") {
                    return (
                        axum::http::StatusCode::NOT_FOUND,
                        Json(serde_json::json!({ "error": format!("no such API route: {p}") })),
                    )
                        .into_response();
                }
                match tokio::fs::read_to_string(path.as_ref()).await {
                    Ok(html) => {
                        // ADR-053: the page may frame only the static pages'
                        // file route and the live pages' origins.
                        let host = headers.get(axum::http::header::HOST).and_then(|h| h.to_str().ok());
                        let csp = match &pages {
                            Some(pages) => pages.page_csp(host),
                            None => handlers::local_pages::frame_src(None, &[]),
                        };
                        let mut r = Html(html).into_response();
                        if let Ok(v) = axum::http::HeaderValue::from_str(&csp) {
                            r.headers_mut().insert(axum::http::header::CONTENT_SECURITY_POLICY, v);
                        } else {
                            r.headers_mut().insert(
                                axum::http::header::CONTENT_SECURITY_POLICY,
                                axum::http::HeaderValue::from_static("frame-src 'none'"),
                            );
                        }
                        r
                    }
                    Err(e) => {
                        tracing::error!("nucleus-dashboard: reading SPA index.html: {}", e);
                        (
                            axum::http::StatusCode::INTERNAL_SERVER_ERROR,
                            "SPA shell not found",
                        )
                            .into_response()
                    }
                }
            }
        })
        // ADR-053: the dashboard never renders inside a frame, its own
        // included; only the static local-page route keeps its own policy.
        .layer(axum::middleware::from_fn(deny_framing))
        // The span carries the path with a local page's grant replaced
        // (ADR-053): a grant opens its page for its lifetime.
        .layer(TraceLayer::new_for_http().make_span_with(|req: &axum::http::Request<axum::body::Body>| {
            tracing::debug_span!(
                "request",
                method = %req.method(),
                uri = %handlers::local_pages::redacted_uri(req.uri()),
                version = ?req.version(),
            )
        }))
}

/// Every answer of the dashboard outside the static local-page route (the
/// page with its deep links, API answers and refusals, assets, 404s and
/// errors) gets [`forbid_framing`]. A live page's frame can be redirected
/// by its app to any path of the dashboard's origin, and CSP ignores a
/// source's path after a redirect (CSP3 §6.7.2.8); the browser then
/// refuses to show the dashboard in the frame. Every answer under
/// `/local-pages` keeps the route's own policy (`frame-ancestors 'self'`,
/// with `sandbox`, so its document has an opaque origin) (ADR-053).
async fn deny_framing(req: axum::extract::Request, next: axum::middleware::Next) -> axum::response::Response {
    let own_policy = handlers::local_pages::under_prefix(req.uri().path());
    let mut r = next.run(req).await;
    if !own_policy {
        forbid_framing(r.headers_mut());
    }
    r
}

/// `X-Frame-Options: DENY`, and `frame-ancestors 'none'` in every
/// `Content-Security-Policy` the answer has (one policy of its own when it
/// has none). A `frame-ancestors` already in a policy is replaced: a
/// browser uses the first of two directives with one name and ignores the
/// second. A policy that is not visible ASCII is kept unchanged, and
/// `frame-ancestors 'none'` is added as a policy of its own; a browser
/// enforces every policy it receives.
fn forbid_framing(h: &mut axum::http::HeaderMap) {
    use axum::http::{header, HeaderValue};
    const DENY: &str = "frame-ancestors 'none'";
    let mut policies: Vec<HeaderValue> = Vec::new();
    let mut separate = false;
    for v in h.get_all(header::CONTENT_SECURITY_POLICY) {
        let merged = v.to_str().ok().and_then(|s| {
            let mut directives: Vec<&str> = s
                .split(';')
                .map(str::trim)
                .filter(|d| !d.is_empty())
                .filter(|d| !d.split_ascii_whitespace().next().is_some_and(|n| n.eq_ignore_ascii_case("frame-ancestors")))
                .collect();
            directives.push(DENY);
            HeaderValue::from_str(&directives.join("; ")).ok()
        });
        match merged {
            Some(m) => policies.push(m),
            None => {
                policies.push(v.clone());
                separate = true;
            }
        }
    }
    if policies.is_empty() || separate {
        policies.push(HeaderValue::from_static(DENY));
    }
    h.remove(header::CONTENT_SECURITY_POLICY);
    for v in policies {
        h.append(header::CONTENT_SECURITY_POLICY, v);
    }
    h.insert(header::X_FRAME_OPTIONS, HeaderValue::from_static("DENY"));
}

async fn init_chat(
    workspace_root: &std::path::Path,
    settings: &Settings,
    vault_path: &std::path::Path,
) -> Result<handlers::chat::ChatState> {
    const CHAT_DB_PATH: &str = "memory/chat.db";

    // The one-time dashboard.db → chat.db migration is retired (ADR-016):
    // chat.db has long existed, so the `if !chat_db.exists()` guard never
    // fired, and dashboard.db's sole chat is already present in chat.db.
    let chat_db = workspace_root.join(CHAT_DB_PATH);
    let pool = open_chat_store(&workspace_root).await?;
    let pool = Some(pool);

    let persona = nucleus_core::config::resolve_persona(&settings.identity, "chat", None)
        .context("resolving chat persona")?;
    let persona_display_name = persona.display_name.clone();
    // ADR-012: the canvas spec is a VENUE capability, not part of the
    // persona character — appended here so only chat-hosted sessions ever
    // learn the block format (WhatsApp/Gmail stay text-only).
    let persona_body = format!("{}\n\n{}", persona.body, include_str!("canvas_spec.md"));

    let (mut pool_config, ask_options) = session_profile::interactive_pool(
        &session_profile::ProfileContext {
            workspace_root,
            claude: &settings.claude,
            tmux_session: "nucleus-chat",
            agent_label: "chat",
        },
        persona_body,
        std::time::Duration::from_secs(60 * 60 * 2),
    );
    // Vault answering needs --add-dir; pool fields are public for exactly
    // this kind of per-venue extension.
    pool_config.add_dirs = vec![vault_path.to_path_buf()];
    let sessions = claude_session::SessionPool::new(pool_config);

    Ok(handlers::chat::ChatState {
        // Replaced by the dashboard's shared gate before the routes mount;
        // until then every state-changing route is refused.
        gate: Arc::new(handlers::operator_gate::OperatorGate::new(Default::default())),
        pool,
        db_path: chat_db,
        persona_display_name,
        vault_path: vault_path.to_path_buf(),
        workspace_root: workspace_root.to_path_buf(),
        sessions,
        ask_options,
        claude: settings.claude.clone(),
        background: Default::default(),
        commit_gate: Default::default(),
    })
}

/// Daily 04:00 compaction (ADR-025) of the vault chats' sessions: every
/// chat in obsidian_chats with a session, active in the last 24 h, is
/// compacted in place (same session id). The lock under memory/compaction/
/// makes tools/restart-bots.sh, which restarts the dashboard at the same
/// minute, wait.
fn spawn_daily_compaction(state: Arc<handlers::chat::ChatState>) {
    tokio::spawn(async move {
        loop {
            let _lock =
                nucleus_core::compaction_lock::wait_for_daily_compaction(&state.workspace_root, "chat").await;
            let pool = match state.connection_pool().await {
                Ok(pool) => pool,
                Err(e) => {
                    tracing::warn!("chat: daily compaction: opening chat.db failed: {e:#}");
                    continue;
                }
            };
            let rows: Vec<(String, String, String)> = match sqlx::query_as(
                "SELECT id, claude_session_id, last_active FROM obsidian_chats \
                 WHERE claude_session_id IS NOT NULL",
            )
            .fetch_all(&pool)
            .await
            {
                Ok(r) => r,
                Err(e) => {
                    tracing::warn!("chat: daily compaction: reading obsidian_chats failed: {e:#}");
                    continue;
                }
            };
            let stored = rows
                .into_iter()
                .map(|(id, session, last_active)| claude_session::StoredSession::new(id, session, &last_active))
                .collect();
            let stats = state
                .sessions
                .daily_compact(
                    "chat",
                    stored,
                    nucleus_core::compaction_lock::DAILY_COMPACTION_BUDGET,
                )
                .await;
            tracing::info!(
                "chat: daily compaction — considered={} compacted={} skipped={} failed={}",
                stats.considered,
                stats.compacted,
                stats.skipped,
                stats.failed
            );
        }
    });
}

/// ADR-053: no answer of the dashboard outside the static local-page route
/// can be shown in a frame: the page and its deep links, API answers and
/// refusals, assets, 404s and errors.
#[cfg(test)]
mod frame_policy_tests {
    use super::*;
    use axum::http::{header, HeaderMap, Request, StatusCode};
    use handlers::local_pages::{LiveRules, LocalPagesState, FILES_PREFIX, LIST_PATH};
    use nucleus_core::config::LocalPageEntry;
    use tower::ServiceExt;

    async fn get(app: &Router, path: &str, fetch_site: &str) -> (StatusCode, HeaderMap, String) {
        let r = app
            .clone()
            .oneshot(
                Request::get(path)
                    .header(header::HOST, "dash.example.test")
                    .header("sec-fetch-site", fetch_site)
                    .body(axum::body::Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let (parts, body) = r.into_parts();
        let body = axum::body::to_bytes(body, 1 << 20).await.unwrap();
        (parts.status, parts.headers, String::from_utf8_lossy(&body).into_owned())
    }

    fn policies(h: &HeaderMap) -> Vec<String> {
        h.get_all(header::CONTENT_SECURITY_POLICY).iter().map(|v| v.to_str().unwrap().to_string()).collect()
    }

    fn assert_denied(path: &str, h: &HeaderMap) {
        assert_eq!(h.get(header::X_FRAME_OPTIONS).map(|v| v.to_str().unwrap()), Some("DENY"), "{path}");
        let p = policies(h);
        assert!(!p.is_empty(), "{path}");
        for policy in &p {
            assert!(policy.ends_with("frame-ancestors 'none'"), "{path}: {policy}");
            assert_eq!(policy.matches("frame-ancestors").count(), 1, "{path}: {policy}");
        }
    }

    /// The whole set of answer kinds, on an app built like the dashboard's:
    /// the health route, the local pages, the page, `/assets`.
    #[tokio::test]
    async fn every_answer_outside_the_local_page_route_refuses_every_frame() {
        let t = tempfile::tempdir().unwrap();
        let web = t.path().join("web");
        std::fs::create_dir_all(web.join("assets")).unwrap();
        std::fs::write(web.join("index.html"), "<!doctype html>shell").unwrap();
        std::fs::write(web.join("assets/app.js"), "console.log(1)").unwrap();
        let page = t.path().join("page");
        std::fs::create_dir_all(&page).unwrap();
        std::fs::write(page.join("index.html"), "<!doctype html>page").unwrap();
        let entry = LocalPageEntry {
            slug: Some("example".into()),
            title: Some("Example".into()),
            dir: Some(page.canonicalize().unwrap().display().to_string()),
            ..Default::default()
        };
        let gate = Arc::new(handlers::operator_gate::OperatorGate::open_for_tests());
        let state = Arc::new(LocalPagesState::load(
            &[entry],
            LiveRules::default(),
            Arc::new(route_policy::Grants::new(handlers::local_pages::GRANT_LIFETIME).unwrap()),
        ));
        let routes = Router::new()
            .nest("/api", infra_routes(gate.clone()))
            .merge(handlers::local_pages::mounted(state.clone(), gate));
        let app = with_spa(routes, &web, Some(state));

        // The page and a deep link; an open API answer; a read API answer;
        // a refused API request; an unknown API path; an asset; a missing
        // asset.
        for (path, site, status) in [
            ("/", "same-origin", StatusCode::OK),
            ("/news?x=1", "same-origin", StatusCode::OK),
            ("/api/health", "same-origin", StatusCode::OK),
            (LIST_PATH, "same-origin", StatusCode::OK),
            (LIST_PATH, "cross-site", StatusCode::FORBIDDEN),
            ("/chat/api/none", "same-origin", StatusCode::NOT_FOUND),
            ("/assets/app.js", "same-origin", StatusCode::OK),
            ("/assets/none.js", "same-origin", StatusCode::NOT_FOUND),
        ] {
            let (got, h, body) = get(&app, path, site).await;
            assert_eq!(got, status, "{path} {site}: {body}");
            assert_denied(path, &h);
        }
        // The page keeps its own `frame-src`, merged into one policy.
        let (_, h, _) = get(&app, "/news", "same-origin").await;
        assert_eq!(policies(&h), ["frame-src dash.example.test/local-pages/; frame-ancestors 'none'"]);

        // The static local-page route keeps its own policy: a served file
        // and the prefix's 404 may be framed by the dashboard only.
        let (_, _, list) = get(&app, LIST_PATH, "same-origin").await;
        let list: serde_json::Value = serde_json::from_str(&list).unwrap();
        let frame = list[0]["frame_url"].as_str().unwrap().to_string();
        for (path, status) in [(frame.as_str(), StatusCode::OK), ("/local-pages/", StatusCode::NOT_FOUND)] {
            let (got, h, _) = get(&app, path, "cross-site").await;
            assert_eq!(got, status, "{path}");
            assert!(!h.contains_key(header::X_FRAME_OPTIONS), "{path}");
            let p = policies(&h);
            assert_eq!(p[0], handlers::local_pages::CSP, "{path}");
            assert!(p.iter().all(|v| !v.contains("frame-ancestors 'none'")), "{path}: {p:?}");
        }
        assert!(frame.starts_with(FILES_PREFIX));

        // The page's error: index.html missing.
        std::fs::remove_file(web.join("index.html")).unwrap();
        let (got, h, _) = get(&app, "/news", "same-origin").await;
        assert_eq!(got, StatusCode::INTERNAL_SERVER_ERROR);
        assert_denied("/news (error)", &h);
    }

    #[test]
    fn forbid_framing_replaces_a_frame_ancestors_and_keeps_the_rest() {
        use axum::http::HeaderValue;
        let mut h = HeaderMap::new();
        h.append(header::CONTENT_SECURITY_POLICY, HeaderValue::from_static("default-src 'self'; FRAME-ANCESTORS *; img-src data:"));
        h.append(header::CONTENT_SECURITY_POLICY, HeaderValue::from_bytes(b"img-src \xe9").unwrap());
        h.insert(header::X_FRAME_OPTIONS, HeaderValue::from_static("SAMEORIGIN"));
        forbid_framing(&mut h);
        let p: Vec<&[u8]> = h.get_all(header::CONTENT_SECURITY_POLICY).iter().map(HeaderValue::as_bytes).collect();
        assert_eq!(
            p,
            [&b"default-src 'self'; img-src data:; frame-ancestors 'none'"[..], &b"img-src \xe9"[..], &b"frame-ancestors 'none'"[..]]
        );
        assert_eq!(h[header::X_FRAME_OPTIONS], "DENY");
    }
}
