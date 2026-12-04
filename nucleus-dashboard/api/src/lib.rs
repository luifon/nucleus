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
pub use handlers::chat::ChatChangeApplier;
pub mod route_policy;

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
    // ADR-045 §6 (review H1, M1, M5): the proxy socket makes this the
    // dashboard of its own OS user, the logins dashboard (Part 7, "Logins
    // dashboard deployment"), which the broker may accept for the lock, the
    // live view and (when enabled) the unlock. It reads only `[approvals]`.
    if let Some(socket) = std::env::var_os("NUCLEUS_DASHBOARD_PROXY_SOCKET").map(PathBuf::from) {
        return run_logins(socket).await;
    }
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
    // Both DBs are tolerated-missing — if the news / reminders subsystem
    // hasn't been initialized yet on this machine its routes are skipped
    // (requests fall through to a JSON 404) rather than crashing the binary.
    let news_pool = match db::open(&workspace_root.join("memory/news.db")).await {
        Ok(p) => Some(p),
        Err(e) => {
            tracing::warn!("nucleus-dashboard: news.db not openable: {}", e);
            None
        }
    };
    let reminders_pool = match db::open(&workspace_root.join("memory/reminders.db")).await {
        Ok(p) => Some(p),
        Err(e) => {
            tracing::warn!("nucleus-dashboard: reminders.db not openable: {}", e);
            None
        }
    };

    // ADR-040 §6: one operator gate for every route that changes state (the
    // dashboard ruling on state-changing routes) or returns secret material.
    let operator_gate = Arc::new(
        handlers::operator_gate::OperatorGate::new(settings.approvals.dashboard.clone())
            .with_workspace(workspace_root.clone())
            .with_dashboards(&settings.nodes.peers),
    );

    let mut app = Router::new().nest("/api", infra_routes(operator_gate.clone()));
    app = app.nest(handlers::swarm::PREFIX, handlers::swarm::router(workspace_root.clone(), settings.approvals.dashboard.totp_secret_file.clone(), operator_gate.clone()));

    if let Some(pool) = news_pool.clone() {
        let news_state = Arc::new(handlers::news::NewsState { pool, gate: operator_gate.clone() });
        app = app.nest(handlers::news::PREFIX, handlers::news::router(news_state));
    }

    // Reminders admin — requires the DB. Mount only when openable.
    // (The retired /cron surface's upcoming + fire-history views were folded
    // in here; its launchd list is superseded by /agents. ADR-016.)
    if let Some(pool) = reminders_pool.clone() {
        let state = Arc::new(handlers::reminders::RemindersState { pool, workspace_root: workspace_root.clone(), gate: operator_gate.clone() });
        app = app.nest(handlers::reminders::PREFIX, handlers::reminders::router(state));
    }


    // Agents — the ADR-016 front door (supersedes the old /sessions tmux
    // inspector, which is deleted). Reads agents.toml and probes
    // liveness per agent. Tolerated-missing: if the registry can't load
    // the surface is simply absent rather than crashing the binary.
    match nucleus_core::agents::Registry::load_from(workspace_root.join("agents.toml")) {
        Ok(registry) => {
            let agents_state = Arc::new(handlers::agents::AgentsState {
                workspace_root: workspace_root.clone(),
                registry,
                identity: settings.identity.clone(),
                pipeline_repos: nucleus_core::agents::pipeline_repos(&settings),
                agents: settings.agents.clone(),
                gate: operator_gate.clone(),
                write_lock: tokio::sync::Mutex::new(()),
            });
            app = app.nest(handlers::agents::PREFIX, handlers::agents::router(agents_state));
        }
        Err(e) => {
            tracing::warn!("nucleus-dashboard: agents.toml not loadable: {} — /agents disabled", e);
        }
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

    // ADR-045 broker lock, unlock and live login view: served only on the
    // proxy socket, to a client on another device (review M1), then behind
    // the ADR-040 §6 operator gate. The broker's socket is owner-checked at
    // every request.
    // NUCLEUS_BROKER_SOCKET, else a test instance's own (ADR-049), else the default.
    let broker_socket = nucleus_core::instance::broker_socket_of_this_process();
    let broker_routes = Arc::new(handlers::broker::BrokerRoutes {
        gate: operator_gate.clone(),
        broker: Arc::new(handlers::broker::SocketBroker { socket: broker_socket.clone() }),
        peer: Arc::new(handlers::broker::SystemProxyCheck { proxy_uids: proxy_uids()? }),
        alert: Some((workspace_root.clone(), broker_socket)),
    });
    app = app.nest(handlers::broker::PREFIX, handlers::broker::router(broker_routes));

    // Vault — filesystem mtime feed over the Obsidian vault.
    // Tilde-expand the configured vault_path since the config loader
    // doesn't do it for us today.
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
    // ADR-035 search: the index writer is the `vault-search` command, run
    // as a subprocess before each search; this process only reads the index.
    let vault_search = match handlers::vault::subprocess_reindex(workspace_root.clone()) {
        Ok(reindex) => Some(handlers::vault::VaultSearch {
            index_db: workspace_root.join(nucleus_core::vault::index::DB_PATH),
            refresh: handlers::vault::IndexRefresh::new(
                reindex,
                handlers::vault::vault_watermark(vault_root.clone(), workspace_root.clone()),
                std::time::Duration::from_secs(settings.vault_search.dashboard_reindex_fresh_secs),
                std::time::Duration::from_secs(settings.vault_search.dashboard_reindex_wait_secs),
            ),
        }),
        Err(e) => {
            tracing::warn!("nucleus-dashboard: cannot locate the nucleus binary: {e:#} — vault search disabled");
            None
        }
    };
    let vault_state = Arc::new(handlers::vault::VaultState {
        root: vault_root.clone(),
        workspace_root: workspace_root.clone(),
        search: vault_search,
        check_db: workspace_root.join(nucleus_core::vault::check::DB_PATH),
        bucket_verdicts: Default::default(),
    });
    app = app.nest(handlers::vault::PREFIX, handlers::vault::router(vault_state, operator_gate.clone()));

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
        workspace_root: workspace_root.clone(),
        vault_path: vault_root.clone(),
        diary_root: diary_root_for_dash,
        news_pool: news_pool.clone(),
        reminders_pool: reminders_pool.clone(),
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

    // Skills router — lists and manages the skill tiers
    // (`nucleus_core::skills::LibraryRoots`): personal =
    // `.nucleus/.claude/skills` (gitignored), repo = `.claude/skills`
    // (committed), global = `$HOME/.claude/skills`, plus both archives. All
    // tolerated-missing. The reminders pool lets writes refuse to move a
    // skill a live reminder references.
    let mut skills_state = handlers::skills::SkillsState::new(&workspace_root, reminders_pool.clone());
    skills_state.gate = operator_gate.clone();
    let skills_state = Arc::new(skills_state);
    app = app.nest(handlers::skills::PREFIX, handlers::skills::router(skills_state));

    // Tasks (ADR-033) — background-task ledger + conversational turns.
    // Both DBs are opened per request and tolerated missing.
    let tasks_state = Arc::new(handlers::tasks::TasksState {
        workspace_root: workspace_root.clone(),
        tasks: settings.tasks.clone(),
        gate: operator_gate.clone(),
    });
    app = app.nest(handlers::tasks::PREFIX, handlers::tasks::router(tasks_state));

    // Work (ADR-036) — the issue pipeline's items. work.db and tasks.db
    // are read per request and tolerated missing. Text typed on an item page
    // is read by the same one-shot interpreter as the operator's WhatsApp
    // messages while the item waits for him.
    let work_state = Arc::new(handlers::work::WorkState {
        workspace_root: workspace_root.clone(),
        work: settings.work.clone(),
        tasks: settings.tasks.clone(),
        public_url: settings.public_urls.nucleus.clone(),
        approvals: settings.approvals.clone(),
        test_instance: settings.instance.test,
        interpreter: Arc::new(nucleus_core::work::decide::SessionInterpreter {
            workspace_root: workspace_root.clone(),
            claude: settings.claude.clone(),
        }),
        intake_interpreter: Arc::new(nucleus_core::intake::model::SessionInterpreter {
            workspace_root: workspace_root.clone(),
            claude: settings.claude.clone(),
        }),
        gate: operator_gate.clone(),
    });
    app = app.nest(handlers::work::PREFIX, handlers::work::router(work_state));

    // Approvals (ADR-040) — the request list and Allow / Deny behind the
    // operator confirmation. approvals.db is opened per request.
    let approvals_state = Arc::new(handlers::approvals::ApprovalsState {
        workspace_root: workspace_root.clone(),
        cfg: settings.approvals.clone(),
        gate: operator_gate.clone(),
    });
    app = app.nest(handlers::approvals::PREFIX, handlers::approvals::router(approvals_state));
    // What needs you (ADR-046) — the code-built list of what waits on the
    // operator, from every source's store. Read-only; always mounted (a
    // missing store is an empty source).
    let needs_you_state = Arc::new(handlers::needs_you::NeedsYouState {
        workspace_root: workspace_root.clone(),
        reminders: reminders_pool.clone(),
    });
    app = app.nest(handlers::needs_you::PREFIX, handlers::needs_you::router(needs_you_state, operator_gate.clone()));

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

    Ok(with_spa(app.nest(handlers::documents::FILES_PREFIX,
        handlers::documents::files_router(documents_state_for_files, operator_gate.clone())), web_dist))
}

/// The logins dashboard: hardened (no core dump, no debugger), serving only
/// a page the workspace user cannot rewrite, only on the proxy socket. Its
/// workspace (`NUCLEUS_WORKSPACE_ROOT`, a root-owned folder) holds a
/// nucleus.toml with `[approvals]` only, read strictly; the confirmation
/// must be `totp`.
async fn run_logins(socket: PathBuf) -> Result<()> {
    nucleus_core::broker::harden::harden().context("hardening the dashboard process")?;
    let web_dist = std::env::var_os("NUCLEUS_DASHBOARD_WEB_DIST")
        .map(PathBuf::from)
        .context("NUCLEUS_DASHBOARD_WEB_DIST must name the root-owned page copy of the logins dashboard")?;
    protected_web_dist(&web_dist)?;
    let ws = std::env::var_os("NUCLEUS_WORKSPACE_ROOT")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .context("NUCLEUS_WORKSPACE_ROOT must name the logins dashboard's configuration folder (absolute)")?;
    let approvals = nucleus_core::config::load_approvals_strict(&ws)?;
    if approvals.dashboard.confirmation != "totp" {
        anyhow::bail!(
            "the logins dashboard needs [approvals.dashboard] confirmation = \"totp\" in {}",
            ws.join("nucleus.toml").display()
        );
    }
    // NUCLEUS_BROKER_SOCKET, else a test instance's own (ADR-049), else the default.
    let broker_socket = nucleus_core::instance::broker_socket_of_this_process();
    let app = logins_router(approvals.dashboard, broker_socket, proxy_uids()?, &web_dist);
    let unix = bind_proxy_socket(&socket)?;
    tracing::info!(
        "nucleus-dashboard: logins dashboard on the proxy socket {} only (serving the page from {})",
        socket.display(),
        web_dist.display()
    );
    axum::serve(unix, app.into_make_service_with_connect_info::<handlers::broker::ProxyPeer>()).await?;
    Ok(())
}

/// The routes of the logins dashboard, the dashboard of its own OS user
/// (ADR-045 Part 7): the health route, the broker routes behind the ADR-040
/// §6 gate and its own TOTP secret, and the page. No other surface is
/// mounted: no chat session, no work interpreter, no database of a
/// workspace. A failed unlock gets no immediate alert here (this user
/// cannot write the workspace's databases); the workspace's minute tick
/// opens the item and sends the alert. A code lockout queues no notice for
/// the same reason.
fn logins_router(
    gate: nucleus_core::config::ApprovalsDashboardConfig,
    broker_socket: PathBuf,
    proxy_uids: Vec<u32>,
    web_dist: &std::path::Path,
) -> Router {
    let broker_routes = Arc::new(handlers::broker::BrokerRoutes {
        gate: Arc::new(handlers::operator_gate::OperatorGate::new(gate)),
        broker: Arc::new(handlers::broker::SocketBroker { socket: broker_socket }),
        peer: Arc::new(handlers::broker::SystemProxyCheck { proxy_uids }),
        alert: None,
    });
    let gate = broker_routes.gate.clone();
    let app = Router::new()
        .nest("/api", infra_routes(gate))
        .nest(handlers::broker::PREFIX, handlers::broker::router(broker_routes));
    with_spa(app, web_dist)
}

/// `/api/health`: class open, no content. `/api/role` (ADR-049 S7): this
/// node's role and the primary's address, for the page's banner; class read.
fn infra_routes(gate: Arc<handlers::operator_gate::OperatorGate>) -> Router {
    route_policy::Routes::new("/api", gate.clone())
        .open(route_policy::Method::Get, "/health", "the process answers; no content", health)
        .open(route_policy::Method::Get, "/swarm-push-worker.js", "static notification worker code; no instance data", push_worker)
        .open(route_policy::Method::Get, "/swarm.webmanifest", "static web app manifest; no instance data", push_manifest)
        .read(route_policy::Method::Get, "/role", node_role)
        .finish()
        .with_state(gate)
}

async fn node_role(
    axum::extract::State(gate): axum::extract::State<Arc<handlers::operator_gate::OperatorGate>>,
) -> Json<handlers::operator_gate::NodeRoleView> {
    Json(gate.node_role())
}

/// The page: `/assets` and the SPA fallback (index.html for every path that
/// is not an API path, a JSON 404 for an unknown API path).
fn with_spa(app: Router, web_dist: &std::path::Path) -> Router {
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
        .fallback(move |uri: axum::http::Uri| {
            let path = index_html_path.clone();
            async move {
                // An unmatched API path must NOT get the SPA shell — returning
                // HTML 200 for `/x/api/...` makes the frontend's jsonGet throw a
                // cryptic "Unexpected token '<'" instead of a clean error. Give
                // a real JSON 404 so a missing/typo'd/not-yet-deployed route is
                // legible (this is what turned the /cron→/reminders deploy lag
                // into a scary "syntax error").
                let p = uri.path();
                if p.contains("/api/") || p.ends_with("/api") {
                    return (
                        axum::http::StatusCode::NOT_FOUND,
                        Json(serde_json::json!({ "error": format!("no such API route: {p}") })),
                    )
                        .into_response();
                }
                match tokio::fs::read_to_string(path.as_ref()).await {
                    Ok(html) => Html(html).into_response(),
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
        .layer(TraceLayer::new_for_http())
}

/// The tailnet proxy's uids (`NUCLEUS_DASHBOARD_PROXY_UIDS`, comma-separated;
/// default root, Caddy's LaunchDaemon or systemd unit).
fn proxy_uids() -> Result<Vec<u32>> {
    match std::env::var("NUCLEUS_DASHBOARD_PROXY_UIDS") {
        Ok(v) if !v.trim().is_empty() => v
            .split(',')
            .map(|u| u.trim().parse::<u32>().with_context(|| format!("NUCLEUS_DASHBOARD_PROXY_UIDS: {u:?} is not a uid")))
            .collect(),
        _ => Ok(vec![0]),
    }
}

/// The proxy socket: a fresh Unix socket (a stale one of this user is
/// replaced) that only this user can connect to, besides root (the proxy).
fn bind_proxy_socket(path: &std::path::Path) -> Result<tokio::net::UnixListener> {
    use std::os::unix::fs::{FileTypeExt, MetadataExt, PermissionsExt};
    // SAFETY: geteuid has no failure mode.
    let me = unsafe { libc::geteuid() };
    if let Ok(meta) = std::fs::symlink_metadata(path) {
        if !meta.file_type().is_socket() || meta.uid() != me {
            anyhow::bail!("{} exists and is not this user's socket", path.display());
        }
        std::fs::remove_file(path)?;
    }
    let listener = tokio::net::UnixListener::bind(path).with_context(|| format!("binding {}", path.display()))?;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))?;
    Ok(listener)
}

/// Review H1: the page that takes the operator's input (and, with the
/// dashboard unlock, the master password) must come from a directory the
/// workspace user cannot write: `web_dist`, its files and every directory
/// above it belong to root or to this dashboard's own user and are not
/// writable by group or others.
fn protected_web_dist(web_dist: &std::path::Path) -> Result<()> {
    // SAFETY: geteuid has no failure mode.
    let owners = [0, unsafe { libc::geteuid() }];
    let dir = std::fs::canonicalize(web_dist).with_context(|| format!("reading {}", web_dist.display()))?;
    nucleus_core::broker::allowlist::check_protected_dirs(&dir, &owners)
        .with_context(|| format!("the dashboard's page directory {} is not protected", dir.display()))?;
    let mut stack = vec![dir];
    while let Some(d) = stack.pop() {
        for e in std::fs::read_dir(&d)? {
            let p = e?.path();
            let is_dir = std::fs::symlink_metadata(&p)?.is_dir();
            nucleus_core::broker::allowlist::check_protected(&p, &owners, is_dir)
                .with_context(|| format!("the dashboard's page file {} is not protected", p.display()))?;
            if is_dir {
                stack.push(p);
            }
        }
    }
    Ok(())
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
    let pool = if settings.swarm.enabled {
        pool.close().await;
        None
    } else {
        Some(pool)
    };

    let persona = nucleus_core::config::resolve_persona(&settings.identity, "chat", None)
        .context("resolving chat persona")?;
    let persona_display_name = persona.display_name.clone();
    // ADR-012: the canvas spec is a VENUE capability, not part of the
    // persona character — appended here so only chat-hosted sessions ever
    // learn the block format (Discord/WhatsApp/Gmail stay text-only).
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
        checked_output: settings.checked_output.clone(),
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
                    nucleus_core::checked_output::operator_action_list(&state.workspace_root, &state.checked_output)
                        .await
                        .as_deref(),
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

#[cfg(test)]
mod logins_tests {
    use super::*;
    use tower::ServiceExt;

    /// The logins dashboard mounts the health route, the broker routes and
    /// the page, and no other surface.
    #[tokio::test]
    async fn the_logins_dashboard_serves_only_its_routes() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("index.html"), "<!doctype html>logins").unwrap();
        let app = logins_router(Default::default(), dir.path().join("no-broker.sock"), vec![0], dir.path());
        let get = |path: &str| {
            let app = app.clone();
            let path = path.to_string();
            async move {
                let r = app.oneshot(axum::http::Request::get(path).body(axum::body::Body::empty()).unwrap()).await.unwrap();
                let status = r.status();
                let body = axum::body::to_bytes(r.into_body(), 1 << 20).await.unwrap();
                (status, String::from_utf8_lossy(&body).into_owned())
            }
        };
        assert_eq!(get("/api/health").await.0, axum::http::StatusCode::OK);
        let (status, body) = get("/logins?step=x").await;
        assert_eq!((status, body.as_str()), (axum::http::StatusCode::OK, "<!doctype html>logins"));
        for path in ["/chat/api/sessions", "/work/api/items", "/approvals/api/requests", "/vault/api/recent", "/needs-you/api/list", "/skills/api/list"] {
            let (status, body) = get(path).await;
            assert_eq!(status, axum::http::StatusCode::NOT_FOUND, "{path}");
            assert!(body.contains("no such API route"), "{path}: {body}");
        }
        let (status, body) = get("/broker/api/state").await;
        assert!(!body.contains("no such API route"), "the broker routes are mounted: {status} {body}");
        // A request that did not arrive through the proxy socket has no
        // `ProxyPeer`: the lock is refused before anything else is checked.
        let r = app
            .clone()
            .oneshot(
                axum::http::Request::post("/broker/api/lock")
                    .header("content-type", "application/json")
                    .body(axum::body::Body::from("{}"))
                    .unwrap(),
            )
            .await
            .unwrap();
        let status = r.status();
        let body = String::from_utf8_lossy(&axum::body::to_bytes(r.into_body(), 1 << 20).await.unwrap()).into_owned();
        assert_eq!(status, axum::http::StatusCode::FORBIDDEN, "{body}");
        assert!(body.contains("not_through_proxy"), "{body}");
    }
}

async fn push_worker()->impl IntoResponse {
    ([(axum::http::header::CONTENT_TYPE,"application/javascript"),(axum::http::header::CACHE_CONTROL,"no-cache"),(axum::http::HeaderName::from_static("service-worker-allowed"),"/")],include_str!("../../web/public/swarm-push-worker.js"))
}

async fn push_manifest()->impl IntoResponse {
    ([(axum::http::header::CONTENT_TYPE,"application/manifest+json")],r##"{"name":"Nucleus","short_name":"Nucleus","start_url":"/","scope":"/","display":"standalone","theme_color":"#0a0a0a","background_color":"#0a0a0a"}"##)
}
