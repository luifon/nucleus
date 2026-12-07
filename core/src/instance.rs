//! Workspace selection and deployment diagnostics.

use anyhow::Result;
use std::ffi::OsString;
use std::path::{Component, Path, PathBuf};

/// The nearest folder at or above `dir` that holds a `nucleus.toml`.
pub fn nearest_root(dir: &Path) -> Option<PathBuf> {
    dir.ancestors().find(|d| d.join("nucleus.toml").symlink_metadata().is_ok()).map(Path::to_path_buf)
}

/// The value of a workspace option among a command's arguments
/// (`--workspace-root`, `--workspace`, `--root`; `--x v` or `--x=v`). Every
/// command that takes another root names it with one of these.
pub fn override_root(args: &[OsString]) -> Option<PathBuf> {
    const NAMES: [&str; 3] = ["--workspace-root", "--workspace", "--root"];
    let args: Vec<String> = args.iter().map(|a| a.to_string_lossy().into_owned()).collect();
    let mut found = None;
    let mut i = 0;
    while i < args.len() {
        let a = &args[i];
        if NAMES.contains(&a.as_str()) {
            if let Some(v) = args.get(i + 1) {
                found = Some(PathBuf::from(v));
            }
            i += 2;
            continue;
        }
        if let Some((k, v)) = a.split_once('=') {
            if NAMES.contains(&k) {
                found = Some(PathBuf::from(v));
            }
        }
        i += 1;
    }
    found
}

/// `NUCLEUS_WORKSPACE_ROOT` from the first `.env` at or above `dir`, as
/// `dotenvy::dotenv` finds it for `Settings::load`.
fn dotenv_root(dir: &Path) -> Option<String> {
    dir.ancestors().map(|d| d.join(".env")).find(|f| f.is_file()).and_then(|f| env_file_value(&f, "NUCLEUS_WORKSPACE_ROOT"))
}

/// The send gate's state and settings directories, bound to the running
/// executable's installation. A system installation records the state path
/// in its root-owned configuration rather than inheriting the caller's env.
pub(crate) fn gate_binding() -> Option<(PathBuf, PathBuf)> {
    let exe = std::env::current_exe().ok()?.canonicalize().ok()?;
    let dir = exe.parent()?;
    if dir.ends_with("target/release") || dir.ends_with("target/debug") {
        let root = dir.parent()?.parent()?.to_path_buf();
        return Some((root.clone(), root));
    }


    if exe.file_name()? == "nucleus" && dir.file_name().and_then(|n| n.to_str()).is_some_and(|name| {
        name == "supervisor" || name.strip_prefix("gen-").is_some_and(|n| n.len() >= 6 && n.bytes().all(|b| b.is_ascii_digit()))
    }) {
        #[derive(serde::Deserialize)]
        struct GenerationOwner {
            root: PathBuf,
        }
        #[derive(serde::Deserialize)]
        struct GenerationSettings {
            #[serde(default)]
            generations: crate::config::GenerationsConfig,
        }
        let generation_dir = dir.parent()?;
        let owner: GenerationOwner = serde_json::from_slice(&std::fs::read(generation_dir.join("owner.json")).ok()?).ok()?;
        let root = owner.root.canonicalize().ok()?;
        let text = std::fs::read_to_string(root.join("nucleus.toml")).ok()?;
        let config: GenerationSettings = toml::from_str(&text).ok()?;
        let configured = root.join(config.generations.dir).canonicalize().ok()?;
        return (generation_dir == configured).then(|| (root.clone(), root));
    }

    if dir.parent()? != Path::new("/usr/local/lib") || exe.file_name()? != "nucleus" {
        return None;
    }
    let name = dir.file_name()?.to_str()?;
    let (prefix, signer) = match (name.strip_suffix("-node"), name.strip_suffix("-signer")) {
        (Some(prefix), _) => (prefix, false),
        (_, Some(prefix)) => (prefix, true),
        _ => return None,
    };
    let prefix = if prefix == "nucleus" {
        None
    } else {
        if crate::instance_names::pattern_problem(prefix).is_some() {
            return None;
        }
        Some(prefix)
    };
    let os = if cfg!(target_os = "macos") { crate::instance_names::Os::Macos } else { crate::instance_names::Os::Linux };
    let names = crate::instance_names::names_for(prefix, os);
    let settings = PathBuf::from(if signer { names.signer_etc } else { names.node_etc }).canonicalize().ok()?;
    let env = settings.join(".env");
    for path in [&exe, &env, &settings.join("nucleus.toml")] {
        use std::os::unix::fs::MetadataExt;
        if !path.is_file() || path.ancestors().any(|p| {
            std::fs::symlink_metadata(p).map_or(true, |m| {
                m.file_type().is_symlink() || m.uid() != 0 || m.mode() & 0o022 != 0
            })
        }) {
            return None;
        }
    }
    let state = PathBuf::from(env_file_value(&env, "NUCLEUS_WORKSPACE_ROOT")?);
    if !state.is_absolute() {
        return None;
    }
    Some((state.canonicalize().ok()?, settings))
}

/// Where a process stands: the root it will use and the roots it was
/// started in.
#[derive(Debug, Clone, PartialEq)]
pub struct Roots {
    /// The workspace root the command uses, after every override: the
    /// command's workspace option, else `NUCLEUS_WORKSPACE_ROOT` from the
    /// environment, else from the first `.env` at or above the working
    /// folder, else the working folder.
    pub resolved: PathBuf,
    /// The roots the process was started in: the nearest `nucleus.toml`
    /// folder at or above the working folder, and the binary's checkout.
    pub starts: Vec<PathBuf>,
}

/// [`Roots`] from the given facts. Pure apart from reading `.env` files.
pub fn roots_for(args: &[OsString], cwd: &Path, env_root: Option<&str>, _exe_root: Option<PathBuf>) -> Roots {
    let resolved = override_root(args)
        .map(|p| if p.is_absolute() { p } else { cwd.join(p) })
        .or_else(|| env_root.filter(|v| !v.trim().is_empty()).map(|v| PathBuf::from(v.trim())))
        .or_else(|| dotenv_root(cwd).map(PathBuf::from))
        .unwrap_or_else(|| cwd.to_path_buf());
    let starts: Vec<PathBuf> = nearest_root(cwd).into_iter().collect();
    Roots { resolved, starts }
}

/// The roots of this process ([`roots_for`] with its real facts).
pub fn this_process_roots(args: &[OsString]) -> Result<Roots> {
    // A working folder that no longer exists has no nucleus.toml.
    let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("/"));
    Ok(roots_for(args, &cwd, std::env::var("NUCLEUS_WORKSPACE_ROOT").ok().as_deref(), None))
}

/// The live instance's prefix of machine-wide names (`NUCLEUS_LAUNCHD_PREFIX`
/// unset). Launchd labels are `<prefix>.<job>`.
pub const DEFAULT_PREFIX: &str = crate::instance_names::DEFAULT_PREFIX;

/// `NUCLEUS_LAUNCHD_PREFIX`, the one prefix of every machine-wide name of
/// an instance: from the environment, else from `<root>/.env`.
pub fn instance_prefix(root: &Path) -> Option<String> {
    std::env::var("NUCLEUS_LAUNCHD_PREFIX")
        .ok()
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
        .or_else(|| env_file_value(&root.join(".env"), "NUCLEUS_LAUNCHD_PREFIX"))
}

/// The systemd user unit prefix: `nucleus` for the live instance, the
/// prefix with `.` as `-` otherwise (`tools/systemd/install.sh` and
/// `tools/restart-bots.sh` use the same rule).
pub fn systemd_unit_prefix(prefix: Option<&str>) -> String {
    match prefix {
        None => "nucleus".into(),
        Some(p) if p == DEFAULT_PREFIX => "nucleus".into(),
        Some(p) => p.replace('.', "-"),
    }
}

pub(crate) fn env_file_value(path: &Path, key: &str) -> Option<String> {
    let iter = dotenvy::from_path_iter(path).ok()?;
    let mut out = None;
    for (k, v) in iter.flatten() {
        if k == key {
            out = Some(v);
        }
    }
    out.map(|v| v.trim().to_string()).filter(|v| !v.is_empty())
}

/// What will not work with `[swarm]` on, in code-owned lines (none with it
/// off). F-A: the "own jobs" item can never pass without an installed
/// generation and its supervisor (`swarm::beat::jobs_beat_cause`).
/// F-D: the data clone's pinned `sqlite3_rsync` (`[swarm] rsync_bin`,
/// `rsync_sha256`) is named when it is missing or does not verify.
pub fn swarm_warnings(root: &Path, swarm: &crate::config::SwarmConfig) -> Vec<String> {
    if !swarm.enabled {
        return Vec::new();
    }
    let mut out: Vec<String> = crate::swarm::beat::jobs_beat_cause(root).into_iter().collect();
    // F-H: the swarm's notices then go without their dashboard link.
    if crate::swarm::notices::dashboard_link(root).is_none() {
        out.push("NUCLEUS_PUBLIC_URL is not set (or not an http(s) address): the swarm's notices go without their dashboard link".into());
    }
    // F-R: what a return needs to prepare the bot's databases.
    if let Err(e) = crate::swarm::base_schema::tool_check(root, swarm) {
        out.push(format!("a return cannot be compared: {e:#}"));
    }
    if let Err(e) = crate::swarm::clone::tool(swarm) {
        out.push(format!(
            "the data clone cannot run: {e:#}; pin a root-owned sqlite3_rsync of SQLite 3.50.0 or later with [swarm] rsync_bin and rsync_sha256"
        ));
    }
    out
}

/// The rows the broker-side commands' check evaluates (F-F): the root
/// kind, the workspace root, the instance prefix and the signer's own names.
pub fn add_copy_state(report: &mut Report, workspace_root: &Path) {
    if crate::swarm::role::Local::load(workspace_root).is_ok_and(|local| {
        crate::swarm::copy::before_genesis(workspace_root, &local, &swarm_proto::clock::SystemClock)
    }) {
        report.paths.push(PathRule { name: "Swarm genesis", ok: false, detail: crate::swarm::copy::BEFORE_GENESIS.into() });
    }
    let row = crate::swarm::copy::instance_row(workspace_root);
    report.states.push(StateRow { name: "Swarm confirmed copy", waiting: !row.eligible, detail: row.detail });
    report.warnings.extend(row.warning);
}

fn add_reconciliation_state(report: &mut Report, cfg: &crate::config::SwarmConfig) {
    report.states.push(StateRow {
        name: "Swarm reconciliation agent runs",
        waiting: false,
        detail: format!("reconcile_agent_runs = {}", cfg.reconcile_agent_runs),
    });
}


/// The real path of an absolute `path`, in file-system order: each existing
/// component is resolved (links followed) before the next one, so a `..`
/// after a link goes to the parent of the link's target, as the file system
/// does. Once a component does not exist, the rest is taken as written (a
/// `..` there removes the previous missing component). None when the path
/// is relative, or an existing component cannot be resolved (a dangling or
/// unreadable link): the caller refuses it.
pub fn resolve(path: &Path) -> Option<PathBuf> {
    if !path.is_absolute() {
        return None;
    }
    let mut cur = std::fs::canonicalize("/").ok()?;
    let mut missing: Vec<std::ffi::OsString> = Vec::new();
    for c in path.components() {
        match c {
            Component::RootDir | Component::Prefix(_) | Component::CurDir => {}
            Component::ParentDir => {
                if missing.pop().is_none() {
                    // `cur` is a real path, so its parent is real too.
                    if let Some(p) = cur.parent() {
                        cur = p.to_path_buf();
                    }
                }
            }
            Component::Normal(n) => {
                if !missing.is_empty() {
                    missing.push(n.to_os_string());
                    continue;
                }
                let next = cur.join(n);
                match std::fs::symlink_metadata(&next) {
                    Ok(_) => cur = std::fs::canonicalize(&next).ok()?,
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => missing.push(n.to_os_string()),
                    Err(_) => return None,
                }
            }
        }
    }
    for m in missing {
        cur.push(m);
    }
    Some(cur)
}

/// True when `path` is an absolute path strictly inside `root`, both
/// resolved by [`resolve`]. A path that cannot be resolved is not inside.
pub fn inside(root: &Path, path: &Path) -> bool {
    match (resolve(root), resolve(path)) {
        (Some(root), Some(path)) => path != root && path.starts_with(&root),
        _ => false,
    }
}

/// F-S: the warning of `nucleus instance check` when the installed window
/// supervisor refuses the current `nucleus.toml` or is missing (its own
/// settings check, bounded in time; `swarm::supervisor_check`).
pub fn supervisor_warning(root: &Path, node: &str) -> Option<String> {
    use crate::swarm::supervisor_check::{self as sc, Outcome};
    match sc::run(root) {
        Outcome::Cause(c) if c.found_by_check() => {
            let node = if node.trim().is_empty() { "this node" } else { node };
            Some(sc::line(node, &c))
        }
        _ => None,
    }
}

const PERSONAS: &[(&str, &str, Option<&str>)] = &[
    ("WhatsApp persona", "whatsapp", None),
    ("WhatsApp group persona", "whatsapp", Some("group")),
    ("WhatsApp DM persona", "whatsapp", Some("dm")),
    ("WhatsApp brain-dump persona", "whatsapp", Some("braindump")),
    ("Dashboard chat persona", "chat", None),
    ("Discord persona", "discord", None),
];

fn add_persona_rows(
    report: &mut Report,
    identity: &crate::config::Identity,
    jobs: &[String],
    discord_token: bool,
    dashboard_chat: bool,
) {
    for &(name, venue, context) in PERSONAS {
        let selected = |job| jobs.is_empty() || jobs.iter().any(|name| name == job);
        let enabled = match venue {
            "whatsapp" => selected("whatsapp"),
            "discord" => discord_token && selected("discord"),
            "chat" => dashboard_chat && selected("nucleus-dashboard"),
            _ => false,
        };
        if !enabled {
            report.paths.push(PathRule { name, ok: true, detail: "disabled (surface excluded)".into() });
            continue;
        }
        let persona = crate::config::resolve_persona(identity, venue, context);
        report.paths.push(PathRule {
            name,
            ok: persona.is_ok(),
            detail: persona.map(|p| p.display_name).unwrap_or_else(|e| format!("{e:#}")),
        });
    }
}


/// The workspace root resolved from the command line at startup.
static ROOT: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();

pub fn configure_root(args: &[OsString]) -> Result<()> {
    let _ = ROOT.set(this_process_roots(args)?.resolved);
    Ok(())
}

pub fn command_root() -> Option<&'static Path> {
    ROOT.get().map(PathBuf::as_path)
}

pub fn broker_socket_of_this_process() -> PathBuf {
    std::env::var_os("NUCLEUS_BROKER_SOCKET").filter(|v| !v.is_empty())
        .map(PathBuf::from).unwrap_or_else(|| PathBuf::from(crate::broker::client::DEFAULT_SOCKET))
}

pub fn claude_home() -> PathBuf {
    PathBuf::from(std::env::var_os("HOME").unwrap_or_default()).join(".claude")
}

pub fn claude_projects_dir() -> PathBuf {
    claude_home().join("projects")
}

#[derive(Debug, Clone)]
pub struct PathRule {
    pub name: &'static str,
    pub ok: bool,
    pub detail: String,
}

/// A state shown with the paths that never stops a start (rule A: a node
/// without a confirmed copy waits for its first clone, which only a
/// started node can receive).
#[derive(Debug, Clone)]
pub struct StateRow {
    pub name: &'static str,
    /// Shown as "waiting" (otherwise "ok"); never counted by `passes`.
    pub waiting: bool,
    pub detail: String,
}

#[derive(Debug, Clone)]
pub struct Report {
    pub paths: Vec<PathRule>,
    /// States that never stop a start ([`StateRow`]).
    pub states: Vec<StateRow>,
    /// Code-owned lines that do not stop a start but name why something
    /// will not work (F-A: no jobs beat with the swarm on).
    pub warnings: Vec<String>,
}

impl Report {
    pub fn passes(&self) -> bool {
        self.paths.iter().all(|path| path.ok)
    }

    pub fn render(&self) -> String {
        let mut s = String::new();
        s.push_str("Installation checks:\n");
        let w = self.paths.iter().map(|p| p.name.len()).chain(self.states.iter().map(|r| r.name.len())).max().unwrap_or(0);
        for p in &self.paths {
            s.push_str(&format!("  {:<w$}  {:<7}  {}\n", p.name, if p.ok { "ok" } else { "REFUSED" }, p.detail, w = w));
        }
        for r in &self.states {
            s.push_str(&format!("  {:<w$}  {:<7}  {}\n", r.name, if r.waiting { "waiting" } else { "ok" }, r.detail, w = w));
        }
        if !self.warnings.is_empty() {
            s.push_str("\nWarnings:\n");
            for w in &self.warnings {
                s.push_str(&format!("  {w}\n"));
            }
        }
        s
    }
}

/// Load the settings and build the report (`nucleus instance check`).
pub fn check(jobs: &[String], dashboard_chat: bool) -> Result<Report> {
    let settings = crate::config::Settings::load()?;
    let ws = &settings.identity.workspace_root;
    let discord_token = std::env::var("DISCORD_BOT_TOKEN").is_ok_and(|value| !value.trim().is_empty());
    let mut report = Report { paths: Vec::new(), states: Vec::new(), warnings: swarm_warnings(ws, &settings.swarm) };
    add_persona_rows(&mut report, &settings.identity, jobs, discord_token, dashboard_chat);
    if settings.swarm.enabled {
        // Rule A (operator decision of 2026-11-23): this node's confirmed
        // copy, and whether any node may serve.
        add_copy_state(&mut report, ws);
        add_reconciliation_state(&mut report, &settings.swarm);
        let node = crate::swarm::whatsapp_node(ws, &settings.swarm);
        report.paths.push(PathRule {
            name: "Swarm WhatsApp schema Node.js",
            ok: node.is_ok(),
            detail: match node {
                Ok(path) => path.display().to_string(),
                Err(error) => format!("{error:#}"),
            },
        });
    }
    // F-S: the installed window supervisor (the rollback target's binary)
    // checks the current settings with its own loader.
    if let Some(w) = supervisor_warning(ws, &settings.nodes.name) {
        report.warnings.push(w);
    }
    Ok(report)
}
