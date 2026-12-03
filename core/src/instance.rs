//! The test instance (ADR-049 §6 step 2).
//!
//! A test instance is a complete Nucleus instance that runs on another
//! machine with a copy of the live databases. It defaults to acting on nothing real.
//! `[instance] test = true` in `nucleus.toml` marks it. Without the setting
//! nothing in this module changes behaviour, except that `nucleus instance
//! check` prints its report.
//!
//! In a test instance:
//!
//! - every session gets the deny rule [`CONNECTOR_DENY`] for the Claude
//!   account's connector tools ([`session_deny_rules`], used by
//!   `claude_session::build_claude_args`, the one place that builds the
//!   arguments of every session);
//! - every command of the `nucleus` binary except a short list of read-only
//!   ones ([`exempt`]) runs [`start_gate`] first (`nucleus/src/main.rs`): it
//!   resolves the workspace root the command will use, refuses a process
//!   started in a root of the other kind, and in a test instance runs the
//!   check and moves the process to the instance's own tmux server. The
//!   WhatsApp package does the same in `messaging/whatsapp/src/instance.ts`;
//! - by default the WhatsApp bot opens no connection and writes outgoing
//!   messages to a file; S14 permits one explicitly confirmed test group
//!   with a separate device/auth folder (`messaging/whatsapp/src/file_transport.ts`).
//!
//! Whether a folder is a test instance is read from its `nucleus.toml`
//! ([`marked_test`]). Only a clean "false or absent" is a live instance: a
//! file that cannot be read or parsed, or an `instance` or `test` value of
//! another type, counts as a test instance. The cases are in
//! `core/fixtures/instance-marker-cases.json`, which the TypeScript tests
//! read too.

use anyhow::{Result, bail};
use serde::{Deserialize, Serialize};
use std::ffi::OsString;
use std::path::{Component, Path, PathBuf};

/// The deny rule for the connector tools of the Claude login (mail,
/// calendar, drive and the other claude.ai connectors). Claude Code names
/// the tools of the connectors it fetches itself `mcp__claude_ai_<server>__<tool>`,
/// and deny rules accept a glob in the tool-name position that must match
/// the whole tool name (Claude Code documentation, "Configure permissions",
/// sections "Tool name wildcards" and "MCP"), so this one rule removes every
/// such tool, also of a connector added later.
pub const CONNECTOR_DENY: &str = "mcp__claude_ai_*";

/// `[instance]` in `nucleus.toml`.
#[derive(Debug, Clone, Default, Deserialize, Serialize)]
pub struct InstanceConfig {
    /// This instance is a test instance (ADR-049 §6 step 2). Default false.
    #[serde(default)]
    pub test: bool,
    /// S14's explicit, default-closed real WhatsApp exception.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub whatsapp_transport: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub allow_real_whatsapp_to_test_group: Option<bool>,
}

pub const TEST_GROUP_ENV: &str = "NUCLEUS_TEST_WHATSAPP_GROUP_JID";
const WHATSAPP_SETTINGS_RULE: &str = "WhatsApp transport settings";
pub const TEST_GROUP_AUTH: &str = ".nucleus/whatsapp-group-auth";

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WhatsAppMode { Live, File, Group(String) }

fn valid_test_group_jid(jid: &str) -> bool {
    if jid.len() > 100 { return false; }
    let Some(head) = jid.strip_suffix("@g.us") else { return false; };
    let mut parts = head.split('-');
    let digits = |s: &str| !s.is_empty() && s.bytes().all(|c|c.is_ascii_digit());
    parts.next().is_some_and(digits) && parts.next().is_none_or(digits) && parts.next().is_none()
}

/// Mirrored by instance.ts and one shared fixture file. A live instance
/// refuses even a partial test-group setting; a test defaults to file.
pub fn whatsapp_mode(test: bool, transport: Option<&str>, confirmed: Option<bool>, group: Option<&str>, prefix: Option<&str>) -> Result<WhatsAppMode, String> {
    let group = group.map(str::trim).filter(|s|!s.is_empty());
    if !test {
        if transport.is_some() || confirmed.is_some() || group.is_some() {
            return Err("test WhatsApp group settings are refused in a live instance".into());
        }
        return Ok(WhatsAppMode::Live);
    }
    if transport.is_none() || transport == Some("file") {
        if confirmed == Some(true) || group.is_some() {
            return Err("test group settings require whatsapp_transport = group and explicit confirmation".into());
        }
        return Ok(WhatsAppMode::File);
    }
    let Some(group) = group.filter(|g|valid_test_group_jid(g)) else {
        return Err("group transport requires a group JID in this instance's .env and allow_real_whatsapp_to_test_group = true".into());
    };
    if transport != Some("group") || confirmed != Some(true) {
        return Err("group transport requires a group JID in this instance's .env and allow_real_whatsapp_to_test_group = true".into());
    }
    if let Some(why) = prefix_problem(prefix) { return Err(why); }
    Ok(WhatsAppMode::Group(group.into()))
}

fn whatsapp_mode_at(root: &Path) -> Result<WhatsAppMode> {
    let config: InstanceConfig = match std::fs::read_to_string(root.join("nucleus.toml")) {
        Ok(text) => {
            let doc: toml::Value = toml::from_str(&text)?;
            doc.get("instance").cloned().map(toml::Value::try_into).transpose()?.unwrap_or_default()
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => InstanceConfig::default(),
        Err(e) => return Err(e.into()),
    };
    whatsapp_mode(config.test, config.whatsapp_transport.as_deref(), config.allow_real_whatsapp_to_test_group,
        env_file_value(&root.join(".env"), TEST_GROUP_ENV).as_deref(), instance_prefix(root).as_deref()).map_err(anyhow::Error::msg)
}

fn test_group_auth_safe(root: &Path) -> bool {
    use std::os::unix::fs::MetadataExt;
    if !inside(root, &root.join(TEST_GROUP_AUTH)) { return false; }
    for (path, private) in [(root.join(".nucleus"), false), (root.join(TEST_GROUP_AUTH), true)] {
        match std::fs::symlink_metadata(&path) {
            Ok(m) if !m.is_dir() || m.file_type().is_symlink() || m.uid() != unsafe { libc::geteuid() }
                || (private && m.mode() & 0o077 != 0) => return false,
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => return false,
            _ => {},
        }
    }
    if let Ok(entries) = std::fs::read_dir(root.join(TEST_GROUP_AUTH)) {
        for entry in entries {
            let Ok(entry) = entry else {return false};
            let Ok(m) = std::fs::symlink_metadata(entry.path()) else {return false};
            if !m.is_file() || m.file_type().is_symlink() || m.uid() != unsafe {libc::geteuid()} || m.nlink()!=1 {return false;}
        }
    } else if root.join(TEST_GROUP_AUTH).exists() {return false;}
    true
}

fn short_test_group(group: &str) -> String {
    let head = group.split('@').next().unwrap_or("");
    let count = head.chars().count();
    let prefix: String = head.chars().take(if count >= 12 { 3 } else { 0 }).collect();
    let tail = count.saturating_sub(1).min(4);
    let suffix: String = head.chars().skip(count - tail).collect();
    format!("{prefix}…{suffix}@g.us")
}

/// True when `<root>/nucleus.toml` sets `[instance] test = true`, or exists
/// and cannot be read or parsed. A missing file is false.
pub fn marked_test(root: &Path) -> bool {
    match std::fs::read_to_string(root.join("nucleus.toml")) {
        Ok(text) => marked_test_text(&text),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => false,
        Err(_) => true,
    }
}

/// [`marked_test`] on the text of a `nucleus.toml`.
pub fn marked_test_text(text: &str) -> bool {
    let Ok(v) = toml::from_str::<toml::Value>(text) else { return true };
    match v.get("instance") {
        None => false,
        Some(toml::Value::Table(t)) => match t.get("test") {
            None => false,
            Some(toml::Value::Boolean(b)) => *b,
            // A value of another type is a broken setting: guard.
            Some(_) => true,
        },
        Some(_) => true,
    }
}

// ── the roots of a process (F2, F4, F8 of the review) ─────────────────────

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

/// The checkout of the running binary (`<root>/target/release/nucleus`).
pub(crate) fn exe_root() -> Option<PathBuf> {
    let exe = std::env::current_exe().ok()?;
    let exe = std::fs::canonicalize(&exe).unwrap_or(exe);
    exe.parent().filter(|p| p.ends_with("target/release")).and_then(|p| p.parent()).and_then(|p| p.parent()).map(Path::to_path_buf)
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

    if exe.file_name()? == "nucleus-approvals" {
        use std::os::unix::fs::MetadataExt;
        let owner_file = dir.join("instance-root");
        let owner = std::fs::symlink_metadata(&owner_file).ok()?;
        let owner_mode = owner.mode();
        if !owner.is_file() || owner.uid() != std::fs::metadata(&exe).ok()?.uid() || owner_mode & 0o022 != 0 {
            return None;
        }
        let root = PathBuf::from(std::fs::read_to_string(owner_file).ok()?.trim_end_matches('\n'));
        if !root.is_absolute() {
            return None;
        }
        let root = root.canonicalize().ok()?;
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
pub fn roots_for(args: &[OsString], cwd: &Path, env_root: Option<&str>, exe_root: Option<PathBuf>) -> Roots {
    let resolved = override_root(args)
        .map(|p| if p.is_absolute() { p } else { cwd.join(p) })
        .or_else(|| env_root.filter(|v| !v.trim().is_empty()).map(|v| PathBuf::from(v.trim())))
        .or_else(|| dotenv_root(cwd).map(PathBuf::from))
        .unwrap_or_else(|| cwd.to_path_buf());
    let mut starts: Vec<PathBuf> = nearest_root(cwd).into_iter().collect();
    starts.extend(exe_root.filter(|r| r.join("nucleus.toml").symlink_metadata().is_ok()));
    Roots { resolved, starts }
}

/// The roots of this process ([`roots_for`] with its real facts).
pub fn this_process_roots(args: &[OsString]) -> Result<Roots> {
    // A working folder that no longer exists has no nucleus.toml.
    let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("/"));
    Ok(roots_for(args, &cwd, std::env::var("NUCLEUS_WORKSPACE_ROOT").ok().as_deref(), exe_root()))
}

/// A start root whose kind differs from the resolved root's, as a refusal.
pub fn kind_conflict(roots: &Roots) -> Option<String> {
    let test = marked_test(&roots.resolved);
    let kind = |t: bool| if t { "a test instance" } else { "not a test instance" };
    roots.starts.iter().find(|s| marked_test(s) != test).map(|s| {
        format!(
            "the process was started in {} ({}) but uses the workspace root {} ({}); a process never mixes a test \
             instance and a live one",
            s.display(),
            kind(!test),
            roots.resolved.display(),
            kind(test)
        )
    })
}

// ── machine-wide names (F7) ───────────────────────────────────────────────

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

/// Why `prefix` cannot be a test instance's prefix, or None. A test
/// instance must set its own: not the default, not a name the live
/// instance's names start with, letters, digits, `.` and `-` only.
pub fn prefix_problem(prefix: Option<&str>) -> Option<String> {
    // The one rule (P2-01, P2-03): crate::instance_names, which the install
    // scripts reach through `nucleus instance names`.
    crate::instance_names::test_prefix_problem(prefix)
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

/// The folder of a test instance's own tmux server (`TMUX_TMPDIR`): every
/// tmux session of the instance is on that server, so a session name equal
/// to a live one never reaches the live server.
pub fn tmux_tmpdir(prefix: &str) -> PathBuf {
    PathBuf::from("/tmp").join(format!("{prefix}.tmux"))
}

/// A test instance's default login-broker socket.
pub fn broker_socket(prefix: &str) -> PathBuf {
    PathBuf::from(format!("/var/run/{prefix}-broker/broker.sock"))
}

/// The instance this process runs as, once [`start_gate`] passed.
#[derive(Debug, Clone, PartialEq)]
pub struct Current {
    pub test: bool,
    pub prefix: Option<String>,
    /// The workspace root the gate resolved.
    pub root: Option<PathBuf>,
}

static CURRENT: std::sync::OnceLock<Current> = std::sync::OnceLock::new();

/// The instance of this process; None before the gate ran (library code,
/// tests).
pub fn current() -> Option<&'static Current> {
    CURRENT.get()
}

/// The login-broker socket of this process: `NUCLEUS_BROKER_SOCKET`, else a
/// test instance's own ([`broker_socket`]), else the live default.
pub fn broker_socket_of_this_process() -> PathBuf {
    if let Some(v) = std::env::var_os("NUCLEUS_BROKER_SOCKET").filter(|v| !v.is_empty()) {
        return PathBuf::from(v);
    }
    match current() {
        Some(Current { test: true, prefix: Some(p), .. }) => broker_socket(p),
        _ => PathBuf::from(crate::broker::client::DEFAULT_SOCKET),
    }
}

/// Move this process to the test instance's tmux server: `TMUX_TMPDIR` set
/// to [`tmux_tmpdir`] (created, mode 0700, refused when another user owns
/// it) and `TMUX` removed, so every tmux command this process and its
/// children run reaches only that server.
fn enter_tmux_namespace(prefix: &str) -> Result<()> {
    use std::os::unix::fs::{MetadataExt, PermissionsExt};
    let dir = tmux_tmpdir(prefix);
    match std::fs::create_dir(&dir) {
        Ok(()) => std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700))?,
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
        Err(e) => return Err(e.into()),
    }
    let meta = std::fs::symlink_metadata(&dir)?;
    if !meta.is_dir() || meta.uid() != crate::node::signer::current_uid() || meta.permissions().mode() & 0o077 != 0 {
        bail!("{} must be a folder of this user with mode 0700", dir.display());
    }
    std::env::set_var("TMUX_TMPDIR", &dir);
    std::env::remove_var("TMUX");
    Ok(())
}

/// True when any of `roots` is marked as a test instance.
pub fn any_marked_test(roots: &[PathBuf]) -> bool {
    roots.iter().any(|r| marked_test(r))
}

/// The folders whose `nucleus.toml` can describe this process: the current
/// folder (where `Settings::load` reads `nucleus.toml`), `NUCLEUS_WORKSPACE_ROOT`
/// from the environment or from the current folder's `.env`, and the
/// checkout of the running binary. Nothing is written to the environment.
pub fn roots_of_this_process() -> Vec<PathBuf> {
    let mut out: Vec<PathBuf> = Vec::new();
    let mut push = |p: PathBuf| {
        if !out.contains(&p) {
            out.push(p);
        }
    };
    if let Ok(cwd) = std::env::current_dir() {
        if let Some(v) = env_file_value(&cwd.join(".env"), "NUCLEUS_WORKSPACE_ROOT") {
            push(PathBuf::from(v));
        }
        push(cwd);
    }
    for r in crate::restore_gate::roots_of_this_process() {
        push(r);
    }
    out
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

/// The deny rules a session starts with: `configured`, plus
/// [`CONNECTOR_DENY`] when `test` is true and the list does not hold it.
pub fn with_connector_deny(configured: &[String], test: bool) -> Vec<String> {
    let mut out = configured.to_vec();
    if test {
        for rule in [CONNECTOR_DENY, MCP_DENY] {
            if !out.iter().any(|r| r == rule) {
                out.push(rule.to_string());
            }
        }
    }
    out
}

/// Every MCP tool, of every server (package 2, change 4): a test instance's
/// sessions use no MCP server, also not a project's `.mcp.json` servers
/// (the Playwright browser with the operator's logins). Claude Code
/// evaluates deny rules before allow rules, and a bare-name glob deny
/// removes the tools from the session.
pub const MCP_DENY: &str = "mcp__*";

/// The allow list a session starts with: in a test instance without any
/// `mcp__` entry (a deny rule wins anyway; this keeps the arguments plain).
pub fn session_allowed_tools(configured: &[String], test: bool) -> Vec<String> {
    if !test {
        return configured.to_vec();
    }
    configured.iter().filter(|r| !r.starts_with("mcp__")).cloned().collect()
}

/// The instance a session belongs to: a test instance when the process's
/// gate admitted one, or when the session's Nucleus state folder, its
/// working folder or a folder of this process is marked. `root` is that
/// test instance's workspace root.
#[derive(Debug, Clone, PartialEq)]
pub struct SessionInstance {
    pub test: bool,
    pub root: Option<PathBuf>,
}

pub fn session_instance(workspace_root: &Path, state_root: Option<&Path>) -> SessionInstance {
    if let Some(c) = current().filter(|c| c.test) {
        return SessionInstance { test: true, root: c.root.clone() };
    }
    let mut roots: Vec<PathBuf> = state_root.map(Path::to_path_buf).into_iter().collect();
    roots.push(workspace_root.to_path_buf());
    roots.extend(roots_of_this_process());
    match roots.into_iter().find(|r| marked_test(r)) {
        Some(r) => SessionInstance { test: true, root: Some(r) },
        None => SessionInstance { test: false, root: None },
    }
}

/// The folder name of a test instance's Claude Code configuration, under its
/// workspace root (package 2, change 5).
pub const CLAUDE_CONFIG_DIR_NAME: &str = "claude-config";

/// `CLAUDE_CONFIG_DIR` for a session: `<root>/claude-config` in a test
/// instance, None in a live one (Claude Code's default `~/.claude`).
pub fn claude_config_dir(workspace_root: &Path, state_root: Option<&Path>) -> Option<PathBuf> {
    let si = session_instance(workspace_root, state_root);
    si.test.then(|| si.root.unwrap_or_else(|| workspace_root.to_path_buf()).join(CLAUDE_CONFIG_DIR_NAME))
}

/// The Claude Code configuration folder the sessions of `workspace_root`
/// use: [`claude_config_dir`], else `$HOME/.claude`. Every reader of
/// transcripts, user skills or the session index goes through it.
pub fn claude_home(workspace_root: &Path) -> PathBuf {
    claude_config_dir(workspace_root, None).unwrap_or_else(|| {
        PathBuf::from(std::env::var("HOME").unwrap_or_default()).join(".claude")
    })
}

/// [`claude_home`] for a reader that has no workspace root at hand: the
/// test instance this process belongs to (its gate, or a marked folder of
/// the process), else `$HOME/.claude`.
pub fn claude_home_of_this_process() -> PathBuf {
    let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("/"));
    claude_home(&cwd)
}

/// `<claude_home>/projects`, where the transcripts are.
pub fn claude_projects_dir(workspace_root: &Path) -> PathBuf {
    claude_home(workspace_root).join("projects")
}

/// The deny rules for a session started with working folder `workspace_root`
/// and Nucleus state folder `state_root`: [`with_connector_deny`], where a
/// test instance is any of those folders, or of [`roots_of_this_process`],
/// that is marked as one.
pub fn session_deny_rules(configured: &[String], workspace_root: &Path, state_root: Option<&Path>) -> Vec<String> {
    with_connector_deny(configured, session_instance(workspace_root, state_root).test)
}

// ── the check ──────────────────────────────────────────────────────────────

/// The state of one outward action.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum State {
    Off,
    /// Written to a local file instead (WhatsApp in a test instance).
    File,
    /// Allowed in a test instance: the backup repository is a local folder
    /// inside the workspace root.
    Scratch,
    /// Allowed in a test instance: nodes work only with other test
    /// instances (`crate::node::sign`, `crate::node::client`).
    TestPeersOnly,
    /// Explicitly allowed one-group exception, rendered ON, never a general live switch.
    TestGroup,
    /// F-F: a row the signer broker's own check does not evaluate (only the
    /// workspace user's processes act on it).
    NotChecked,
    On,
}

impl State {
    pub fn label(self) -> &'static str {
        match self {
            State::Off => "off",
            State::File => "file",
            State::Scratch => "scratch",
            State::TestPeersOnly => "test peers only",
            State::NotChecked => "not checked",
            State::On | State::TestGroup => "ON",
        }
    }
}

#[derive(Debug, Clone)]
pub struct Action {
    pub name: &'static str,
    pub state: State,
    /// The settings that decide the state.
    pub detail: String,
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
    pub test: bool,
    pub actions: Vec<Action>,
    pub paths: Vec<PathRule>,
    /// States that never stop a start ([`StateRow`]).
    pub states: Vec<StateRow>,
    /// Code-owned lines that do not stop a start but name why something
    /// will not work (F-A: no jobs beat with the swarm on).
    pub warnings: Vec<String>,
}

impl Report {
    /// Required checks apply to both instance kinds. Test instances also
    /// check every outward action and isolated path.
    pub fn passes(&self) -> bool {
        self.paths.iter().filter(|p| {
            matches!(p.name, ROOT_KIND | WHATSAPP_SETTINGS_RULE | "Swarm WhatsApp schema Node.js" | "Swarm genesis")
                || PERSONAS.iter().any(|(name, _, _)| *name == p.name)
        }).all(|p| p.ok)
            && (!self.test || (self.actions.iter().all(|a| a.state != State::On) && self.paths.iter().all(|p| p.ok)))
    }

    pub fn render(&self) -> String {
        let mut s = String::new();
        s.push_str(if self.test {
            "Test instance ([instance] test = true)\n"
        } else {
            "Not a test instance ([instance] test is not set)\n"
        });
        s.push_str("\nOutward actions:\n");
        let w = self.actions.iter().map(|a| a.name.len()).max().unwrap_or(0);
        for a in &self.actions {
            s.push_str(&format!("  {:<w$}  {:<15}  {}\n", a.name, a.state.label(), a.detail, w = w));
        }
        s.push_str("\nPaths:\n");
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
        if self.test {
            s.push_str(if self.passes() {
                "\nResult: the test instance may start.\n"
            } else {
                "\nResult: the test instance may NOT start; turn off every unapproved action marked ON and fix every path marked REFUSED; the explicitly confirmed test-group row is the sole ON exception.\n"
            });
        }
        s
    }
}

/// Everything [`report`] decides from, read once from the settings and the
/// environment ([`inputs_from`]); tests build it directly.
#[derive(Debug, Clone)]
pub struct Inputs {
    pub test: bool,
    pub whatsapp_transport: Option<String>,
    pub whatsapp_confirmed: Option<bool>,
    pub whatsapp_group: Option<String>,
    /// `NUCLEUS_WORKSPACE_ROOT`.
    pub workspace_root: PathBuf,
    /// The folder the command runs in.
    pub current_dir: Option<PathBuf>,
    /// `NUCLEUS_TIER2_DIR`; None when unset or empty.
    pub tier2_dir: Option<PathBuf>,
    /// `[obsidian] vault_path`, `~/` expanded.
    pub vault_dir: PathBuf,
    /// `DISCORD_BOT_TOKEN` is set.
    pub discord_token: bool,
    /// `NUCLEUS_NTFY_URL`, `_TOPIC` and `_TOKEN` are all set and valid.
    pub ntfy: bool,
    pub work_enabled: bool,
    pub work_repos: usize,
    /// The remote URL of each `[[work.repos]]` entry (`[work.github]
    /// remote_url` with `{repo}` replaced).
    pub work_remotes: Vec<String>,
    /// Engineers whose repository output is `draft-pr`; Err when the
    /// registry cannot be read.
    pub engineer_draft_prs: std::result::Result<usize, String>,
    pub nodes_enabled: bool,
    pub vault_sync_enabled: bool,
    /// `NUCLEUS_BACKUP_REPOSITORY`.
    pub backup_repository: Option<String>,
    pub backup_hdd_uuid: bool,
    /// The off-site copy's root-owned configuration exists on this machine.
    pub offsite_config_present: bool,
    /// `CF_API_TOKEN` is set in the workspace's `.env` (the DNS script).
    pub dns_token: bool,
    /// `NUCLEUS_GMAIL_ACCOUNT` is set.
    pub gmail_account: bool,
    /// `NUCLEUS_LAUNCHD_PREFIX` ([`instance_prefix`]).
    pub prefix: Option<String>,
    /// `[backup] staging_dir`, `~/` expanded.
    pub backup_staging: PathBuf,
    /// `[nodes] signer_socket` and `[nodes] key_file`.
    pub node_signer_socket: Option<String>,
    pub node_key_file: String,
    /// The login-broker socket this instance would use.
    pub broker_socket: PathBuf,
    /// A start root of the other kind than the workspace root ([`kind_conflict`]).
    pub kind_conflict: Option<String>,
    /// The Claude Code configuration folder of the instance's sessions
    /// (`CLAUDE_CONFIG_DIR`); None for a live instance.
    pub claude_config: Option<PathBuf>,
    /// The command is `node signer` or `node keygen`: the signer rule
    /// applies even with `[nodes] enabled = false` (P2-03).
    pub signer_command: bool,
    /// The service watch (ADR-049 C13): watched services and those whose
    /// target is not on localhost; `Err` when the registry cannot be read.
    pub watch: Result<(usize, usize), String>,
    /// `[swarm] enabled` (ADR-049 S2).
    pub swarm_enabled: bool,
    /// The swarm's warnings ([`swarm_warnings`]), shown, never refusing.
    pub swarm_warnings: Vec<String>,
    /// The decider URL this instance's reporter would use, or why none
    /// (`swarm::report::decider_url`: a test instance only from its own
    /// `.env`).
    pub decider_url: Result<String, String>,
    /// The model list URL of each provider that names one (ADR-049 C6).
    pub model_list_urls: Vec<String>,
    /// Third-runner endpoints, including unreferenced configured providers.
    pub low_cost_endpoints: Vec<String>,
    /// The instance's own folders and files that its settings place
    /// outside the workspace and that are in use, with the setting's name
    /// (review of the first real run, M4): `[work] clones_dir` while work
    /// is configured, `[nodes] clone_roots` while nodes are on, the TOTP
    /// and passkey files the dashboard confirmation names, the swarm report
    /// key while `[swarm]` is on.
    pub own_paths: Vec<(&'static str, PathBuf)>,
    /// The OS user's home folder; None when unknown.
    pub home: Option<PathBuf>,
}

impl Default for Inputs {
    /// Every action off, nothing set.
    fn default() -> Self {
        Inputs {
            test: false,
            whatsapp_transport: None, whatsapp_confirmed: None, whatsapp_group: None,
            workspace_root: PathBuf::new(),
            current_dir: None,
            tier2_dir: None,
            vault_dir: PathBuf::new(),
            discord_token: false,
            ntfy: false,
            work_enabled: false,
            work_repos: 0,
            work_remotes: Vec::new(),
            engineer_draft_prs: Ok(0),
            nodes_enabled: false,
            vault_sync_enabled: false,
            backup_repository: None,
            backup_hdd_uuid: false,
            offsite_config_present: false,
            dns_token: false,
            gmail_account: false,
            prefix: None,
            backup_staging: PathBuf::new(),
            node_signer_socket: None,
            node_key_file: String::new(),
            broker_socket: PathBuf::new(),
            kind_conflict: None,
            claude_config: None,
            signer_command: false,
            watch: Ok((0, 0)),
            swarm_enabled: false,
            swarm_warnings: Vec::new(),
            decider_url: Err(String::new()),
            model_list_urls: Vec::new(),
            low_cost_endpoints: Vec::new(),
            own_paths: Vec::new(),
            home: None,
        }
    }
}

/// The report for `inputs`. Pure.
pub fn report(i: &Inputs) -> Report {
    let on_off = |on: bool| if on { State::On } else { State::Off };
    let mut actions = Vec::new();
    let whatsapp = whatsapp_mode(i.test, i.whatsapp_transport.as_deref(), i.whatsapp_confirmed,
        i.whatsapp_group.as_deref(), i.prefix.as_deref());
    actions.push(match &whatsapp {
        Ok(WhatsAppMode::File) => Action { name: "WhatsApp", state: State::File,
            detail: format!("no connection; the outbound queue is written to {}", whatsapp_file(&i.workspace_root).display()) },
        Ok(WhatsAppMode::Live) => Action { name: "WhatsApp", state: State::On,
            detail: "the bot connects when its job runs".into() },
        Ok(WhatsAppMode::Group(group)) => Action { name: "WhatsApp", state: State::TestGroup,
            detail: format!("only test group {}; explicit real-service confirmation; device auth in {TEST_GROUP_AUTH}", short_test_group(group)) },
        Err(why) => Action { name: "WhatsApp", state: State::On, detail: why.clone() },
    });
    actions.push(Action {
        name: "Claude account connectors",
        state: on_off(!i.test),
        detail: if i.test {
            format!("every session starts with --disallowed-tools {CONNECTOR_DENY}")
        } else {
            "mail, calendar, drive available to every session of the login".into()
        },
    });
    actions.push(Action {
        name: "Mail sweep (gmail-metabolism)",
        state: if i.test { State::Off } else { on_off(i.gmail_account) },
        detail: if i.test {
            "refused at start in a test instance; it works only through the connector tools".into()
        } else {
            format!("NUCLEUS_GMAIL_ACCOUNT {}", set(i.gmail_account))
        },
    });
    actions.push(Action {
        name: "Discord",
        state: on_off(i.discord_token),
        detail: format!("DISCORD_BOT_TOKEN {}", set(i.discord_token)),
    });
    actions.push(Action {
        name: "ntfy",
        state: on_off(i.ntfy),
        detail: format!("NUCLEUS_NTFY_URL/_TOPIC/_TOKEN {}", if i.ntfy { "all set" } else { "not all set" }),
    });
    actions.push(work_action(i));
    actions.push(watch_action(i));
    actions.push(low_cost_action(i));
    actions.push(decider_action(i));
    let (eng_state, eng_detail) = match &i.engineer_draft_prs {
        Ok(0) => (State::Off, "no engineer has output = \"draft-pr\"".to_string()),
        Ok(n) => (State::On, format!("{n} engineer(s) with output = \"draft-pr\"")),
        Err(e) => (State::On, format!("the agent registry cannot be read ({e})")),
    };
    actions.push(Action { name: "Engineer pull requests", state: eng_state, detail: eng_detail });
    actions.push(Action {
        name: "Nodes",
        state: match (i.test, i.nodes_enabled) {
            (_, false) => State::Off,
            (true, true) => State::TestPeersOnly,
            (false, true) => State::On,
        },
        detail: if i.test && i.nodes_enabled {
            "[nodes] enabled = true; requests go to and are accepted from test instances only".into()
        } else {
            format!("[nodes] enabled = {}", i.nodes_enabled)
        },
    });
    actions.push(Action {
        name: "Vault sync",
        state: on_off(i.vault_sync_enabled),
        detail: format!("[vault_sync] enabled = {}", i.vault_sync_enabled),
    });
    let backup_state = match i.backup_repository.as_deref() {
        // The job needs the repository; the HDD UUID alone runs nothing.
        None => State::Off,
        Some(r) if i.test && scratch_repository(&i.workspace_root, r) => State::Scratch,
        Some(_) => State::On,
    };
    actions.push(Action {
        name: "Backup",
        state: backup_state,
        detail: match (i.test, i.backup_repository.as_deref()) {
            (_, None) => format!("NUCLEUS_BACKUP_REPOSITORY unset, NUCLEUS_BACKUP_HDD_UUID {}", set(i.backup_hdd_uuid)),
            (true, Some(r)) => format!(
                "NUCLEUS_BACKUP_REPOSITORY = {r}; a test instance allows only a local folder inside the workspace root"
            ),
            (false, Some(_)) => "NUCLEUS_BACKUP_REPOSITORY set".into(),
        },
    });
    actions.push(Action {
        name: "Off-site copy",
        state: if i.test { State::Off } else { on_off(i.offsite_config_present) },
        detail: format!(
            "`backup offsite run` {}; {} {}",
            if i.test { "is refused in a test instance" } else { "runs where its timer is installed" },
            crate::backup_offsite::DEFAULT_CONFIG,
            if i.offsite_config_present { "exists on this machine (it belongs to the machine's timer, not to this instance)" } else { "does not exist" }
        ),
    });
    actions.push(model_list_action(i));
    actions.push(Action {
        name: "DNS update script",
        state: on_off(i.dns_token),
        detail: format!("CF_API_TOKEN {} in the workspace .env", set(i.dns_token)),
    });

    let mut paths = Vec::new();
    let root = &i.workspace_root;
    paths.push(PathRule { name: WHATSAPP_SETTINGS_RULE, ok: whatsapp.is_ok(),
        detail: whatsapp.as_ref().err().cloned().unwrap_or_else(||"closed by default; group mode requires all explicit settings".into()) });
    if matches!(whatsapp, Ok(WhatsAppMode::Group(_))) {
        paths.push(PathRule { name: "Test WhatsApp device auth", ok: test_group_auth_safe(root),
            detail: format!("{TEST_GROUP_AUTH}; owned private folder in this instance, no linked folders") });
    }
    paths.push(PathRule {
        name: ROOT_KIND,
        ok: i.kind_conflict.is_none(),
        detail: i.kind_conflict.clone().unwrap_or_else(|| "the process's roots are all of one kind".into()),
    });
    paths.push(PathRule {
        name: "Workspace root",
        ok: !i.test || i.current_dir.as_deref().is_some_and(|c| same_dir(c, root)),
        detail: format!(
            "NUCLEUS_WORKSPACE_ROOT = {}; must be the folder the command runs in ({})",
            root.display(),
            i.current_dir.as_deref().map(|c| c.display().to_string()).unwrap_or_else(|| "unknown".into())
        ),
    });
    paths.push(match &i.tier2_dir {
        None => PathRule { name: "Tier-2 memory", ok: !i.test, detail: "NUCLEUS_TIER2_DIR is not set".into() },
        Some(t) => PathRule {
            name: "Tier-2 memory",
            ok: !i.test || inside(root, t),
            detail: format!("NUCLEUS_TIER2_DIR = {}; must be inside the workspace root", t.display()),
        },
    });
    paths.push(PathRule {
        name: "Vault",
        ok: !i.test || inside(root, &i.vault_dir),
        detail: format!("[obsidian] vault_path = {}; must be inside the workspace root", i.vault_dir.display()),
    });
    let prefix_problem = prefix_problem(i.prefix.as_deref());
    paths.push(PathRule {
        name: "Instance prefix",
        ok: !i.test || prefix_problem.is_none(),
        detail: match (&prefix_problem, i.test) {
            (Some(p), true) => p.clone(),
            _ => format!(
                "NUCLEUS_LAUNCHD_PREFIX = {}; tmux server {}, systemd units {}-*",
                i.prefix.as_deref().unwrap_or(DEFAULT_PREFIX),
                if i.test { tmux_tmpdir(i.prefix.as_deref().unwrap_or("")).display().to_string() } else { "the default".into() },
                systemd_unit_prefix(i.prefix.as_deref())
            ),
        },
    });
    if i.backup_repository.is_some() {
        paths.push(PathRule {
            name: "Backup staging",
            ok: !i.test || inside(root, &i.backup_staging),
            detail: format!("[backup] staging_dir = {}; must be inside the workspace root", i.backup_staging.display()),
        });
    }
    if i.nodes_enabled || i.signer_command {
        // P2-03: the exact names the signer setup derives from the prefix,
        // not a substring.
        let n = crate::instance_names::names_for(i.prefix.as_deref(), crate::instance_names::Os::this());
        let socket_ok = i.node_signer_socket.as_deref().is_none_or(|s| s == n.signer_socket);
        let key_ok = expand_tilde(&i.node_key_file) == Path::new(&n.signer_key);
        paths.push(PathRule {
            name: "Node signer",
            ok: !i.test || (socket_ok && key_ok),
            detail: format!(
                "[nodes] signer_socket = {}, key_file = {}; in a test instance they must be {} and {}",
                i.node_signer_socket.as_deref().unwrap_or("unset"),
                i.node_key_file,
                n.signer_socket,
                n.signer_key
            ),
        });
    }
    paths.push(PathRule {
        name: "Claude config",
        ok: !i.test || i.claude_config.as_deref().is_some_and(|c| inside(root, c)),
        detail: match &i.claude_config {
            Some(c) => format!("CLAUDE_CONFIG_DIR of every session = {}; must be inside the workspace root", c.display()),
            None => "the sessions use ~/.claude".into(),
        },
    });
    if i.test {
        let found = shared_path_problems(i);
        paths.push(PathRule {
            name: "Shared folders",
            ok: found.is_empty(),
            detail: if found.is_empty() {
                format!(
                    "{} setting(s) checked; none is in or above a folder the live instance or another tool of this OS \
                     user keeps ({})",
                    i.own_paths.len(),
                    SHARED_FOLDERS.join(", ")
                )
            } else {
                format!("{}; a test instance keeps its own folders", found.join("; "))
            },
        });
    }
    paths.push(PathRule {
        name: "Broker socket",
        ok: !i.test || i.broker_socket != Path::new(crate::broker::client::DEFAULT_SOCKET),
        detail: format!("{}; a test instance never uses the live broker's socket", i.broker_socket.display()),
    });
    if i.signer_command {
        return broker_side(Report { test: i.test, actions, paths, states: Vec::new(), warnings: Vec::new() });
    }
    Report { test: i.test, actions, paths, states: Vec::new(), warnings: i.swarm_warnings.clone() }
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
const BROKER_ROWS: &[&str] = &[ROOT_KIND, "Workspace root", "Instance prefix", "Node signer"];

/// Review nit-1: the path rows the broker does not check, by name (files
/// and settings only the workspace user's processes use). Every other row,
/// a new one included, is evaluated for the broker too (fail closed).
const BROKER_UNCHECKED_ROWS: &[&str] = &[
    WHATSAPP_SETTINGS_RULE,
    "WhatsApp persona",
    "WhatsApp group persona",
    "WhatsApp DM persona",
    "WhatsApp brain-dump persona",
    "Dashboard chat persona",
    "Discord persona",
    "Test WhatsApp device auth",
    "Tier-2 memory",
    "Vault",
    "Backup staging",
    "Claude config",
    "Shared folders",
    "Broker socket",
    "Swarm Linux socket isolation",
    "Swarm WhatsApp schema Node.js",
];

/// F-F: the check of `node signer`, `keygen` and `pubkey`, run as the
/// signer's OS user. The broker sends nothing outward and acts on no file
/// or setting of the workspace user's processes; it signs. So every
/// outward action and every path rule of [`BROKER_UNCHECKED_ROWS`] is shown as
/// "not checked by the broker" (with what it found), never evaluated: the
/// signer user cannot read the workspace user's files, so those rows would
/// fail closed for a reason that is not the broker's. The workspace user's
/// own processes keep the full check (`signer_command` is set only for
/// these commands, started from the signer's root-owned folder).
fn broker_side(mut r: Report) -> Report {
    const NOTE: &str = "not checked by the broker (only the workspace user's processes act on it)";
    for a in &mut r.actions {
        a.state = State::NotChecked;
        a.detail = format!("{NOTE}: {}", a.detail);
    }
    for p in &mut r.paths {
        if BROKER_UNCHECKED_ROWS.contains(&p.name) {
            p.ok = true;
            p.detail = format!("{NOTE}: {}", p.detail);
        }
    }
    for s in &mut r.states {
        s.waiting = false;
        s.detail = format!("{NOTE}: {}", s.detail);
    }
    r
}

/// Rule A (operator decision of 2026-11-23): the state "Swarm confirmed
/// copy" of this node. A node without one waits for the primary's clones
/// and starts as any other node: it is not eligible to be named (its
/// reports say `working = false`, `copy = missing`), never refused.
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


/// The folders under the OS user's home that the live instance or another
/// tool keeps and a test instance must never use (review of the first real
/// run, M4): the live instance's configuration and secrets, its default
/// clones folder (`[work] clones_dir`'s default), Claude Code's and Codex's
/// folders, and the installed hooks.
pub const SHARED_FOLDERS: &[&str] = &["~/.config/nucleus", "~/nucleus-work", "~/.claude", "~/.codex", "~/.local/share/nucleus"];

/// Each of the instance's own paths ([`Inputs::own_paths`]) that is one of
/// [`SHARED_FOLDERS`], inside one, holds one, or is the home folder
/// itself; named with its setting.
fn shared_path_problems(i: &Inputs) -> Vec<String> {
    let Some(home) = i.home.as_deref().and_then(resolve) else { return Vec::new() };
    let shared: Vec<PathBuf> =
        SHARED_FOLDERS.iter().filter_map(|f| resolve(&home.join(f.trim_start_matches("~/")))).collect();
    let mut out = Vec::new();
    for (name, p) in &i.own_paths {
        let Some(r) = resolve(p) else {
            out.push(format!("{name} = {} cannot be resolved", p.display()));
            continue;
        };
        if r == home || r == Path::new("/") {
            out.push(format!("{name} = {} is the home folder or the file-system root", p.display()));
        } else if let Some(f) = shared.iter().find(|f| r.starts_with(f) || f.starts_with(&r)) {
            out.push(format!("{name} = {} is in or holds {}", p.display(), f.display()));
        }
    }
    out
}

/// A backup repository a test instance may use: an absolute local path (no
/// `sftp:` or other remote form, no `..`) strictly inside the workspace
/// root.
/// The work pipeline. A test instance may list work repositories, with the
/// pipeline on or off, only when every repository's remote is a scratch
/// repository inside the workspace root ([`scratch_repository`]). No request
/// reaches GitHub then: the work context enters the test-instance spawn
/// guard (`work::tools::TestInstanceGuard`), which refuses every start of
/// gh and every git command that talks to another remote, and the tick
/// reads no GitHub source (ADR-049 P3; this replaced P2's rule, which also
/// required `[work] enabled = false`). Anything else with work configured
/// is ON, as before.
/// The service watch (ADR-049 C13): in a test instance only targets on
/// localhost count as allowed.
fn low_cost_action(i: &Inputs) -> Action {
    let state = if i.low_cost_endpoints.is_empty() {State::Off}
        else if i.test && i.low_cost_endpoints.iter().all(|e|crate::runner::opencode::local_endpoint(e)) {State::Scratch}
        else {State::On};
    Action {name:"Low-cost providers",state,detail: if state == State::Scratch {"every endpoint is on localhost".into()} else if state == State::Off {"no third-runner provider configured".into()} else {"provider calls enabled; a test instance allows only localhost endpoints".into()}}
}

fn watch_action(i: &Inputs) -> Action {
    let (state, detail) = match &i.watch {
        Ok((0, _)) => (State::Off, "no [[service]] in the private registry".to_string()),
        Ok((n, 0)) if i.test => (State::Scratch, format!("{n} service(s), every target on localhost")),
        Ok((n, far)) if i.test => (State::On, format!("{n} service(s), {far} with a target not on localhost; a test instance checks only localhost")),
        Ok((n, _)) => (State::On, format!("{n} service(s) watched")),
        Err(e) => (State::On, format!("the registry cannot be read ({e})")),
    };
    Action { name: "Service watch", state, detail }
}

/// ADR-049 S2: the decider this instance reports to. A test instance
/// reports only to the test decider its own `.env` names (its answers verify
/// only under the test domain); without one the row is ON and the test
/// instance refuses to start.
fn decider_action(i: &Inputs) -> Action {
    let (state, detail) = match (i.swarm_enabled, i.test, &i.decider_url) {
        (false, _, _) => (State::Off, "[swarm] enabled = false: no reports, every permit given".to_string()),
        (true, true, Ok(_)) => (State::Scratch, "a test decider at NUCLEUS_DECIDER_URL of this instance's .env".to_string()),
        (true, true, Err(e)) => (State::On, format!("no test decider: {e}")),
        (true, false, Ok(_)) => (State::On, "reports to the decider at NUCLEUS_DECIDER_URL".to_string()),
        (true, false, Err(e)) => (State::On, format!("reports fail: {e}")),
    };
    Action { name: "Decider", state, detail }
}

/// ADR-049 C6: the daily read of the providers' model lists. A test
/// instance reads only localhost URLs (`models::check::fetch` refuses the
/// others); a live one only https.
fn model_list_action(i: &Inputs) -> Action {
    let n = i.model_list_urls.len();
    if n == 0 {
        return Action { name: "Model list reader", state: State::Off, detail: "no [models] provider names a model_list source".into() };
    }
    let local = |u: &str| {
        reqwest::Url::parse(u).ok().and_then(|u| u.host_str().map(str::to_string)).is_some_and(|h| matches!(h.as_str(), "localhost" | "127.0.0.1" | "::1" | "[::1]"))
    };
    if i.test {
        let outside = i.model_list_urls.iter().filter(|u| !local(u)).count();
        Action {
            name: "Model list reader",
            state: if outside == 0 { State::Scratch } else { State::Off },
            detail: if outside == 0 {
                format!("{n} source(s), every one a localhost URL")
            } else {
                format!("{outside} of {n} source(s) are not localhost URLs; a test instance reads only localhost lists, so those reads fail")
            },
        }
    } else {
        Action { name: "Model list reader", state: State::On, detail: format!("{n} source(s), read once a day over https") }
    }
}

fn work_action(i: &Inputs) -> Action {
    let configured = i.work_enabled || i.work_repos > 0;
    let scratch = i.test
        && i.work_repos > 0
        && i.work_remotes.len() == i.work_repos
        && i.work_remotes.iter().all(|r| scratch_git_repository(&i.workspace_root, r));
    let state = match (configured, scratch) {
        (false, _) => State::Off,
        (true, true) => State::Scratch,
        (true, false) => State::On,
    };
    let mut detail = format!("[work] enabled = {}, {} [[work.repos]]", i.work_enabled, i.work_repos);
    if scratch {
        detail.push_str("; every remote is a local folder inside the workspace root; gh is never started and git talks only to those remotes");
    } else if i.test && configured {
        detail.push_str(
            "; a test instance allows work only when every [[work.repos]] remote is a local folder inside the workspace root",
        );
    }
    Action { name: "Work pipeline (GitHub)", state, detail }
}

pub fn scratch_repository(workspace_root: &Path, repository: &str) -> bool {
    let r = repository.trim();
    r.starts_with('/') && !r.split('/').any(|c| c == "..") && inside(workspace_root, Path::new(r))
}

/// A work remote of a test instance: a [`scratch_repository`] whose git
/// folder and common folder git's own answers place strictly inside the
/// workspace root, with no links out (review P10-02,
/// `work::tools::verify_local_remote`).
pub fn scratch_git_repository(workspace_root: &Path, repository: &str) -> bool {
    scratch_repository(workspace_root, repository)
        && crate::work::tools::git_pin().is_ok_and(|g| crate::work::tools::verify_local_remote(g, Path::new(repository.trim()), workspace_root).is_ok())
}

fn set(b: bool) -> &'static str {
    if b { "set" } else { "unset" }
}

/// Where the WhatsApp bot of a test instance writes the messages it would
/// send (one JSON object per line).
pub fn whatsapp_file(workspace_root: &Path) -> PathBuf {
    workspace_root.join("memory").join(WHATSAPP_FILE)
}

/// The file name under `memory/`; `messaging/whatsapp/src/file_transport.ts`
/// uses the same name.
pub const WHATSAPP_FILE: &str = "whatsapp-outbound.jsonl";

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

fn expand_tilde(p: &str) -> PathBuf {
    crate::config::expand_home(p)
}

fn same_dir(a: &Path, b: &Path) -> bool {
    matches!((resolve(a), resolve(b)), (Some(a), Some(b)) if a == b)
}

/// [`Inputs`] from loaded settings and this process's environment.
pub fn inputs_from(settings: &crate::config::Settings) -> Inputs {
    let root = settings.identity.workspace_root.clone();
    let env_set = |k: &str| std::env::var(k).ok().is_some_and(|v| !v.trim().is_empty());
    let tier2 = settings.identity.tier2_dir.clone();
    Inputs {
        test: settings.instance.test,
        whatsapp_transport: settings.instance.whatsapp_transport.clone(),
        whatsapp_confirmed: settings.instance.allow_real_whatsapp_to_test_group,
        whatsapp_group: env_file_value(&root.join(".env"), TEST_GROUP_ENV),
        current_dir: std::env::current_dir().ok().map(|c| nearest_root(&c).unwrap_or(c)),
        tier2_dir: (!tier2.as_os_str().is_empty()).then_some(tier2),
        vault_dir: settings.obsidian.vault_dir(),
        discord_token: env_set("DISCORD_BOT_TOKEN"),
        ntfy: settings.ntfy.is_some(),
        work_enabled: settings.work.enabled,
        work_repos: settings.work.repos.len(),
        watch: crate::services::count_targets(&root).map_err(|e| format!("{e:#}")),
        swarm_enabled: settings.swarm.enabled,
        swarm_warnings: swarm_warnings(&root, &settings.swarm),
        decider_url: crate::swarm::report::decider_url(&root, settings.instance.test).map_err(|e| format!("{e:#}")),
        work_remotes: settings.work.repos.iter().map(|r| settings.work.github.remote_url.replace("{repo}", &r.repo)).collect(),
        engineer_draft_prs: engineer_draft_prs(&root, settings),
        nodes_enabled: settings.nodes.enabled,
        vault_sync_enabled: settings.vault_sync.enabled,
        backup_repository: settings.backup.repository.clone(),
        backup_hdd_uuid: settings.backup.hdd_uuid.is_some(),
        offsite_config_present: Path::new(crate::backup_offsite::DEFAULT_CONFIG).exists(),
        dns_token: env_set("CF_API_TOKEN") || env_file_value(&root.join(".env"), "CF_API_TOKEN").is_some(),
        gmail_account: !settings.gmail.account.trim().is_empty(),
        prefix: instance_prefix(&root),
        backup_staging: crate::config::expand_home(&settings.backup.staging_dir),
        node_signer_socket: settings.nodes.signer_socket.clone(),
        node_key_file: settings.nodes.key_file.clone(),
        broker_socket: match std::env::var_os("NUCLEUS_BROKER_SOCKET").filter(|v| !v.is_empty()) {
            Some(v) => PathBuf::from(v),
            None if settings.instance.test => broker_socket(instance_prefix(&root).as_deref().unwrap_or("")),
            None => PathBuf::from(crate::broker::client::DEFAULT_SOCKET),
        },
        kind_conflict: None,
        claude_config: settings.instance.test.then(|| root.join(CLAUDE_CONFIG_DIR_NAME)),
        low_cost_endpoints: settings.models.providers.iter().filter(|p|p.runner == "opencode").map(|p|p.endpoint.clone().unwrap_or_default()).collect(),
        model_list_urls: settings
            .models
            .providers
            .iter()
            .filter_map(|p| p.model_list.as_ref().and_then(crate::models::check::ModelList::source).map(|s| s.url.clone()))
            .collect(),
        signer_command: false,
        own_paths: own_paths(settings),
        home: std::env::var_os("HOME").filter(|h| !h.is_empty()).map(PathBuf::from),
        workspace_root: root,
    }
}

/// The settings' own paths outside the workspace that are in use
/// ([`Inputs::own_paths`]).
fn own_paths(settings: &crate::config::Settings) -> Vec<(&'static str, PathBuf)> {
    let mut out = Vec::new();
    if settings.work.enabled || !settings.work.repos.is_empty() {
        out.push(("[work] clones_dir", settings.work.clones_dir_path()));
    }
    if settings.nodes.enabled {
        out.extend(settings.nodes.clone_root_paths().into_iter().map(|p| ("[nodes] clone_roots", p)));
    }
    let methods = settings.approvals.dashboard.confirmation.to_ascii_lowercase();
    if methods.contains("totp") {
        out.push(("[approvals.dashboard] totp_secret_file", crate::config::expand_home(&settings.approvals.dashboard.totp_secret_file)));
    }
    if methods.contains("passkey") {
        out.push(("[approvals.dashboard] passkey_file", crate::config::expand_home(&settings.approvals.dashboard.passkey_file)));
    }
    if settings.swarm.enabled {
        out.push(("[swarm] key_file", crate::config::expand_home(&settings.swarm.key_file)));
    }
    out
}

fn engineer_draft_prs(root: &Path, settings: &crate::config::Settings) -> std::result::Result<usize, String> {
    let path = root.join("agents.toml");
    let registry = if path.exists() {
        crate::agents::Registry::load_from(&path).map_err(|e| format!("{e:#}"))?
    } else {
        crate::agents::Registry::default()
    };
    let repos: Vec<String> = settings.work.repos.iter().map(|r| r.repo.clone()).collect();
    let profiles = crate::agents::profiles::load(root, &registry, &repos).map_err(|e| format!("{e:#}"))?;
    Ok(profiles
        .iter()
        .filter(|p| p.engineer.as_ref().is_some_and(|e| e.output == crate::agents::profiles::RepoOutput::DraftPr))
        .count())
}

/// The path rule for the kinds of a process's roots.
pub const ROOT_KIND: &str = "Root kind";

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

/// Load the settings and build the report (`nucleus instance check`).
pub fn check(jobs: &[String], dashboard_chat: bool) -> Result<Report> {
    let roots = this_process_roots(&[])?;
    let settings = crate::config::Settings::load()?;
    let mut inputs = inputs_from(&settings);
    inputs.kind_conflict = kind_conflict(&roots);
    let mut report = report(&inputs);
    add_persona_rows(&mut report, &settings.identity, jobs, inputs.discord_token, dashboard_chat);
    if settings.swarm.enabled {
        if cfg!(target_os = "linux") {
            let sockets = crate::sandbox::doctor::linux_swarm_dependencies(&crate::sandbox::doctor::Real);
            report.paths.push(PathRule {
                name: "Swarm Linux socket isolation",
                ok: sockets.is_ok(),
                detail: sockets.unwrap_or_else(|error| format!("{error:#}")),
            });
        }
        // Rule A (operator decision of 2026-11-23): this node's confirmed
        // copy, and whether any node may serve.
        add_copy_state(&mut report, &inputs.workspace_root);
        add_reconciliation_state(&mut report, &settings.swarm);
        let node = crate::swarm::whatsapp_node(&inputs.workspace_root, &settings.swarm);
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
    if let Some(w) = supervisor_warning(&inputs.workspace_root, &settings.nodes.name) {
        report.warnings.push(w);
    }
    prepare_after_check(&report, &inputs.workspace_root)?;
    Ok(report)
}

/// After a passing check of a test instance: create its Claude Code
/// configuration folder ([`ensure_claude_config`]), so the operator can log
/// in into it before the first session starts. Does nothing for a live
/// instance or a failing check.
pub fn prepare_after_check(report: &Report, workspace_root: &Path) -> Result<()> {
    if report.test && report.passes() {
        ensure_claude_config(workspace_root)?;
    }
    Ok(())
}

/// `<root>/claude-config`, created with mode 0700 when it does not exist.
/// An existing one must be a folder, not a symbolic link.
pub fn ensure_claude_config(workspace_root: &Path) -> Result<PathBuf> {
    use std::os::unix::fs::DirBuilderExt;
    let dir = workspace_root.join(CLAUDE_CONFIG_DIR_NAME);
    match std::fs::symlink_metadata(&dir) {
        Ok(m) if m.file_type().is_symlink() => bail!("{} is a symbolic link; not used", dir.display()),
        Ok(m) if !m.is_dir() => bail!("{} exists and is not a folder", dir.display()),
        Ok(_) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            std::fs::DirBuilder::new().mode(0o700).create(&dir)?;
        }
        Err(e) => return Err(e.into()),
    }
    Ok(dir)
}

// ── the start gate ─────────────────────────────────────────────────────────

/// The first two arguments that do not start with `-` and are not the value
/// of a workspace option.
fn positionals(args: &[OsString]) -> (Option<String>, Option<String>) {
    let args: Vec<String> = args.iter().map(|a| a.to_string_lossy().into_owned()).collect();
    let mut out = Vec::new();
    let mut i = 0;
    while i < args.len() {
        let a = &args[i];
        if matches!(a.as_str(), "--workspace-root" | "--workspace" | "--root") {
            i += 2;
            continue;
        }
        if !a.starts_with('-') {
            out.push(a.clone());
        }
        i += 1;
    }
    let mut it = out.into_iter();
    (it.next(), it.next())
}

/// The commands the gate lets through without a check: they only print and
/// can cause no delivery, retry or database write. Every other command is
/// gated.
pub fn exempt(command: &str, args: &[OsString]) -> bool {
    if args.iter().any(|a| a == "--help" || a == "-h") {
        return true;
    }
    matches!(command, "instance" | "help" | "-h" | "--help" | "--version" | "-V" | "version" | "schema-versions")
}

/// F-S (after the third upgrade): the commands of a process that only
/// supervises: every `generations` subcommand but `install` (the window
/// supervisor, its status and answers, the probes an install asks of its
/// rollback target). They run from `generations/supervisor/nucleus`, the
/// rollback target's binary, while a newer build is installed, so they read
/// the settings leniently: a key a newer build added does not stop them.
pub fn only_supervises(command: &str, args: &[OsString]) -> bool {
    command == "generations" && positionals(args).0.as_deref() != Some("install")
}

/// `node serve`: started in its configuration folder, whose `.env` names the
/// workspace (ADR-047), so the working folder is not the workspace root.
/// `node serve`, `node signer` and `node keygen` (package 2, change 1): the
/// daemon and the signer broker run from their root-owned configuration
/// folder, whose `.env` names the workspace (ADR-047), so the working folder
/// is not the workspace root. The kind rule still applies to them, and in a
/// test instance that folder must carry the instance prefix.
pub fn runs_from_its_own_folder(command: &str, args: &[OsString]) -> bool {
    command == "node" && matches!(positionals(args).0.as_deref(), Some("serve" | "signer" | "keygen" | "pubkey"))
}

/// `node signer`, `node keygen` and `node pubkey` (F-G: one rule for the
/// three broker-side commands): run as the signer's own OS user, from its
/// configuration folder.
pub fn runs_as_its_own_user(command: &str, args: &[OsString]) -> bool {
    command == "node" && matches!(positionals(args).0.as_deref(), Some("signer" | "keygen" | "pubkey"))
}

/// Commands a test instance never runs, whatever the check says: the mail
/// sweep works only through the connector tools, and the off-site copy
/// reads a root-owned configuration that no instance setting changes.
pub fn refused_in_test(command: &str, args: &[OsString]) -> Option<&'static str> {
    let (a, b) = positionals(args);
    match command {
        "gmail-metabolism" => Some("the mail sweep works only through the Claude account's connector tools"),
        "backup" if a.as_deref() == Some("offsite") && b.as_deref() == Some("run") => {
            Some("the off-site copy uploads to the real bucket from a root-owned configuration")
        }
        // Review of the first real run, M4: the approvals key and seal are
        // fixed files of the OS user (`~/.config/nucleus`), shared with the
        // live instance; a test seal would replace the live one.
        "approvals" if a.as_deref() == Some("seal") => {
            Some("the approvals seal and key live in ~/.config/nucleus, which the live instance of this OS user uses")
        }
        _ => None,
    }
}

/// What the gate decided for a command that may run.
#[derive(Debug, Clone, PartialEq)]
pub struct Admitted {
    pub test: bool,
    pub prefix: Option<String>,
    pub root: PathBuf,
}

/// The gate's decision from the given facts. `load` loads the settings the
/// command will use and returns the check's inputs; it is called only for
/// a test instance.
pub fn gate(command: &str, args: &[OsString], roots: &Roots, load: &dyn Fn() -> Result<Inputs>) -> Result<Admitted> {
    gate_under(command, args, roots, load, Path::new("/"))
}

/// [`gate`] with the machine's paths under `sysroot` (tests: a scratch folder).
pub fn gate_under(
    command: &str,
    args: &[OsString],
    roots: &Roots,
    load: &dyn Fn() -> Result<Inputs>,
    sysroot: &Path,
) -> Result<Admitted> {
    if let Some(why) = kind_conflict(roots) {
        bail!("`nucleus {command}` does not run: {why}");
    }
    let test = marked_test(&roots.resolved);
    let prefix = instance_prefix(&roots.resolved);
    if !test {
        // The live gate still does not need the complete settings loader,
        // but test-group settings must be refused on both kinds of root.
        whatsapp_mode_at(&roots.resolved)?;
        return Ok(Admitted { test, prefix, root: roots.resolved.clone() });
    }
    if let Some(why) = refused_in_test(command, args) {
        bail!("`nucleus {command}` does not run in a test instance ([instance] test = true): {why}");
    }
    let mut inputs = match load() {
        Ok(i) => i,
        Err(e) => bail!("`nucleus {command}` does not run: this is a test instance and its settings cannot be checked: {e:#}"),
    };
    if !inputs.test {
        bail!(
            "`nucleus {command}` does not run: {} marks a test instance, but the settings this command loads do not \
             ([instance] test); run it from the test instance's workspace root",
            roots.resolved.display()
        );
    }
    if !same_dir(&inputs.workspace_root, &roots.resolved) {
        bail!(
            "`nucleus {command}` does not run: it would use the workspace root {}, but its settings name {} \
             (NUCLEUS_WORKSPACE_ROOT); a test instance uses one root",
            roots.resolved.display(),
            inputs.workspace_root.display()
        );
    }
    if runs_from_its_own_folder(command, args) {
        // The configuration folder is machine-wide: in a test instance it
        // must be exactly the folder the install scripts derive from the
        // prefix (P2-03; crate::instance_names), not a folder that merely
        // contains the prefix's text.
        let folder = roots.starts.first().cloned().unwrap_or_default();
        if let Some(why) = prefix_problem(inputs.prefix.as_deref()) {
            bail!("`nucleus {command}` does not run in this test instance: {why}");
        }
        let n = crate::instance_names::names_for(inputs.prefix.as_deref(), crate::instance_names::Os::this());
        let expected = if runs_as_its_own_user(command, args) { &n.signer_etc } else { &n.node_etc };
        let expected = sysroot.join(expected.trim_start_matches('/'));
        if !same_dir(&folder, &expected) {
            bail!(
                "`nucleus {command}` does not run in this test instance: its configuration folder {} is not the \
                 instance's {} (install it with tools/deploy/install-node-binary.sh or setup-signer-user.sh)",
                folder.display(),
                expected.display()
            );
        }
        inputs.current_dir = Some(inputs.workspace_root.clone());
        inputs.signer_command = runs_as_its_own_user(command, args);
    }
    let report = report(&inputs);
    if !report.passes() {
        bail!("`nucleus {command}` does not run in this test instance:\n\n{}", report.render());
    }
    Ok(Admitted { test, prefix: inputs.prefix.clone(), root: roots.resolved.clone() })
}

/// Run before every command of the `nucleus` binary except [`exempt`] ones
/// (`nucleus/src/main.rs`). Refuses a process whose start and resolved
/// roots differ in kind; in a test instance, runs the check, then moves the
/// process to the instance's own tmux server and records the instance
/// ([`current`]) for the names derived from it.
pub fn start_gate(command: &str, args: &[OsString]) -> Result<()> {
    if exempt(command, args) {
        return Ok(());
    }
    let roots = this_process_roots(args)?;
    let admitted = gate(command, args, &roots, &|| {
        if only_supervises(command, args) {
            // F-S: a supervisor of this build reads a newer build's file.
            let (settings, ignored) = crate::config::Settings::load_lenient()?;
            if !ignored.is_empty() {
                eprintln!("nucleus {command}: nucleus.toml keys this build does not know are ignored: {}", ignored.join(", "));
            }
            Ok(inputs_from(&settings))
        } else {
            Ok(inputs_from(&crate::config::Settings::load()?))
        }
    })?;
    // The signer and keygen run as their own OS user and start no tmux
    // session: the tmux folder belongs to the workspace user.
    if admitted.test && !runs_as_its_own_user(command, args) {
        let prefix = admitted.prefix.as_deref().unwrap_or_default();
        enter_tmux_namespace(prefix)?;
        // The Claude folder exists before the first session, so the
        // operator can log in into it.
        ensure_claude_config(&admitted.root)?;
    }
    let _ = CURRENT.set(Current { test: admitted.test, prefix: admitted.prefix, root: Some(admitted.root) });
    Ok(())
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    pub(crate) fn passing(root: &Path) -> Inputs {
        Inputs {
            test: true,
            workspace_root: root.to_path_buf(),
            current_dir: Some(root.to_path_buf()),
            tier2_dir: Some(root.join("memory/tier2")),
            vault_dir: root.join("vault"),
            engineer_draft_prs: Ok(0),
            prefix: Some(PREFIX.into()),
            backup_staging: root.join("staging"),
            node_key_file: crate::instance_names::names_for(Some(PREFIX), crate::instance_names::Os::this()).signer_key,
            broker_socket: broker_socket(PREFIX),
            claude_config: Some(root.join(CLAUDE_CONFIG_DIR_NAME)),
            ..Inputs::default()
        }
    }

    const PREFIX: &str = "test.nucleus-copy";

    fn root() -> tempfile::TempDir {
        tempfile::tempdir().unwrap()
    }

    /// F-S after the third upgrade: every `generations` subcommand but the
    /// install reads the settings leniently (the supervisor's commands).
    #[test]
    fn reconciliation_agent_runs_are_opt_in_and_visible() {
        for (toml, expected) in [("[swarm]", 0), ("[swarm]\nreconcile_agent_runs = 3", 3)] {
            let settings: crate::config::SwarmConfig = toml::from_str(toml.trim_start_matches("[swarm]")).unwrap();
            assert_eq!(settings.reconcile_agent_runs, expected);
            let mut result = report(&Inputs::default());
            add_reconciliation_state(&mut result, &settings);
            assert!(result.states.iter().any(|row| row.detail == format!("reconcile_agent_runs = {expected}")));
        }
    }

    #[test]
    fn fs_only_the_supervisors_commands_read_the_settings_leniently() {
        let a = |v: &[&str]| v.iter().map(OsString::from).collect::<Vec<_>>();
        for sub in ["supervise", "status", "keep", "rollback-now", "beat-without-supervisor", "supervisor-from-current", "protocol", "accepts-state"] {
            assert!(only_supervises("generations", &a(&[sub, "--root", "/r"])), "{sub}");
        }
        assert!(only_supervises("generations", &a(&["--root", "/r", "supervise", "--dir", "/d"])));
        assert!(!only_supervises("generations", &a(&["install", "--binary", "/b"])));
        assert!(!only_supervises("swarm", &a(&["report"])));
    }

    /// Rule A: a node without a confirmed copy is a state of the swarm,
    /// never a reason to refuse a start (a joiner's daemon receives its
    /// first clone); the row waits, live or test, and the broker does not
    /// evaluate it.
    #[test]
    fn a_node_without_a_confirmed_copy_may_start() {
        let d = root();
        std::fs::write(d.path().join("nucleus.toml"), "[swarm]\nenabled = true\n[nodes]\nname = \"node-j\"\n[instance]\ntest = true\n").unwrap();
        for test in [true, false] {
            let mut r = report(&Inputs { test, ..passing(d.path()) });
            add_copy_state(&mut r, d.path());
            let text = r.render();
            assert!(r.passes(), "{text}");
            assert!(text.contains("Swarm confirmed copy") && text.contains("waiting") && !text.contains("REFUSED"), "{text}");
            assert!(r.warnings.iter().any(|w| w.contains("genesis")), "{text}");
        }
        let mut r = report(&passing(d.path()));
        add_copy_state(&mut r, d.path());
        let b = broker_side(r);
        assert!(b.states.iter().all(|s| s.detail.starts_with("not checked by the broker")), "{:?}", b.states);
    }

    #[test]
    fn instance_check_refuses_only_unavailable_selected_personas() {
        let d = root();
        let mut r = report(&passing(d.path()));
        let identity = crate::config::Identity {
            user_name: "Operator".into(),
            workspace_root: d.path().to_path_buf(),
            tier2_dir: d.path().to_path_buf(),
        };
        add_persona_rows(&mut r, &identity, &["discord".into()], true, false);
        for name in ["WhatsApp persona", "Dashboard chat persona"] {
            let row = r.paths.iter().find(|p| p.name == name).unwrap();
            assert!(row.ok && row.detail.contains("disabled"), "{}", row.detail);
        }
        assert!(!r.paths.iter().find(|p| p.name == "Discord persona").unwrap().ok);
        assert!(!r.passes());
        r.test = false;
        assert!(!r.passes());
    }

    #[test]
    fn instance_check_passes_with_every_action_off() {
        let d = root();
        let r = report(&passing(d.path()));
        assert!(r.passes(), "{}", r.render());
        let wa = r.actions.iter().find(|a| a.name == "WhatsApp").unwrap();
        assert_eq!(wa.state, State::File);
    }

    /// Review of the first real run, M4: a test instance's own folders may
    /// not be, lie in, or hold a folder the live instance or another tool
    /// of the OS user keeps (the default clones folder, ~/.config/nucleus,
    /// ~/.claude, ~/.codex), nor be the home folder.
    #[test]
    fn instance_check_refuses_a_test_path_in_a_shared_folder() {
        let d = root();
        let home = d.path().join("home");
        std::fs::create_dir_all(home.join(".config/nucleus")).unwrap();
        std::fs::create_dir_all(home.join("nucleus-work")).unwrap();
        let ws = d.path().join("ws");
        std::fs::create_dir_all(&ws).unwrap();
        let base = |own: Vec<(&'static str, PathBuf)>| Inputs { home: Some(home.clone()), own_paths: own, ..passing(&ws) };
        let ok = report(&base(vec![
            ("[work] clones_dir", home.join("nucleus-test-work-clones")),
            ("[approvals.dashboard] totp_secret_file", home.join(".config/test.nucleus/operator-totp")),
        ]));
        assert!(ok.passes(), "{}", ok.render());
        for (name, p) in [
            ("[work] clones_dir", home.join("nucleus-work")),
            ("[work] clones_dir", home.join("nucleus-work/sub")),
            ("[nodes] clone_roots", home.clone()),
            ("[work] clones_dir", home.join(".config")),
            ("[approvals.dashboard] totp_secret_file", home.join(".config/nucleus/operator-totp")),
            ("[swarm] key_file", home.join(".config/nucleus/swarm/report.key")),
            ("[work] clones_dir", home.join(".claude/clones")),
        ] {
            let r = report(&base(vec![(name, p.clone())]));
            assert!(!r.passes(), "{name} = {}", p.display());
            let rule = r.paths.iter().find(|x| x.name == "Shared folders").unwrap();
            assert!(!rule.ok && rule.detail.contains(name), "{}", rule.detail);
        }
        // A live instance has no such rule.
        let live = report(&Inputs { test: false, ..base(vec![("[work] clones_dir", home.join("nucleus-work"))]) });
        assert!(!live.paths.iter().any(|x| x.name == "Shared folders"));
    }

    #[test]
    fn instance_check_fails_for_each_action_on() {
        let d = root();
        let cases: Vec<(&str, Box<dyn Fn(&mut Inputs)>)> = vec![
            ("Discord", Box::new(|i| i.discord_token = true)),
            ("ntfy", Box::new(|i| i.ntfy = true)),
            ("Work pipeline (GitHub)", Box::new(|i| i.work_enabled = true)),
            ("Work pipeline (GitHub)", Box::new(|i| i.work_repos = 1)),
            ("Engineer pull requests", Box::new(|i| i.engineer_draft_prs = Ok(1))),
            ("Engineer pull requests", Box::new(|i| i.engineer_draft_prs = Err("broken".into()))),
            ("Vault sync", Box::new(|i| i.vault_sync_enabled = true)),
            ("Backup", Box::new(|i| i.backup_repository = Some("sftp:backup-host:/srv/backups/r".into()))),
            ("Backup", Box::new(|i| i.backup_repository = Some("/elsewhere/restic".into()))),
            ("DNS update script", Box::new(|i| i.dns_token = true)),
        ];
        for (name, set_on) in cases {
            let mut i = passing(d.path());
            set_on(&mut i);
            let r = report(&i);
            assert!(!r.passes(), "{name} ON must fail the check");
            assert_eq!(r.actions.iter().find(|a| a.name == name).unwrap().state, State::On, "{name}");
            // Outside a test instance the same settings only print.
            i.test = false;
            assert!(report(&i).passes(), "{name}: not a test instance");
        }
    }

    #[test]
    fn instance_work_repositories_with_scratch_remotes_are_allowed() {
        let d = root();
        let other = root();
        std::fs::create_dir_all(d.path().join("scratch")).unwrap();
        std::os::unix::fs::symlink(other.path(), d.path().join("scratch/link")).unwrap();
        // Work remotes are real repositories (review P10-02 asks git).
        for r in ["scratch/remote-a.git", "scratch/remote-b.git"] {
            std::process::Command::new("git").args(["init", "-q", "--bare"]).arg(d.path().join(r)).status().unwrap();
        }
        let state = |i: &Inputs| report(i).actions.iter().find(|a| a.name == "Work pipeline (GitHub)").unwrap().state;
        let scratch = |p: &str| d.path().join(p).to_string_lossy().into_owned();
        let mut i = passing(d.path());
        i.work_repos = 2;
        i.work_remotes = vec![scratch("scratch/remote-a.git"), scratch("scratch/remote-b.git")];
        assert_eq!(state(&i), State::Scratch);
        assert!(report(&i).passes(), "{}", report(&i).render());
        // The pipeline on: allowed too (the spawn guard keeps gh off).
        i.work_enabled = true;
        assert_eq!(state(&i), State::Scratch);
        assert!(report(&i).passes());
        // On with no repository at all: nothing to check, ON as before.
        let mut none = passing(d.path());
        none.work_enabled = true;
        assert_eq!(state(&none), State::On);
        // One remote that is not a scratch repository is enough to refuse.
        for r in [
            "https://github.com/acme/widget.git".to_string(),
            other.path().join("remote.git").to_string_lossy().into_owned(),
            scratch("scratch/../../remote.git"),
            scratch("scratch/link/remote.git"),
            "scratch/remote.git".to_string(),
            d.path().to_string_lossy().into_owned(),
        ] {
            i.work_remotes = vec![scratch("scratch/remote-a.git"), r.clone()];
            assert_eq!(state(&i), State::On, "{r}");
            assert!(!report(&i).passes(), "{r}");
        }
        // A remote for every repository.
        i.work_remotes = vec![scratch("scratch/remote-a.git")];
        assert_eq!(state(&i), State::On);
        // Outside a test instance work repositories are ON (and only printed).
        i.work_remotes = vec![scratch("scratch/remote-a.git"), scratch("scratch/remote-b.git")];
        i.test = false;
        assert_eq!(state(&i), State::On);
    }

    #[test]
    fn instance_backup_scratch_repository_inside_the_root_is_allowed() {
        let d = root();
        let other = root();
        let mut i = passing(d.path());
        let state = |i: &Inputs| report(i).actions.iter().find(|a| a.name == "Backup").unwrap().state;
        i.backup_repository = Some(d.path().join("scratch/restic").to_string_lossy().into_owned());
        assert_eq!(state(&i), State::Scratch);
        assert!(report(&i).passes());
        // Remote, outside the root, leaving the root with `..`, relative.
        for r in [
            "sftp:backup-host:/srv/backups/r".to_string(),
            other.path().join("restic").to_string_lossy().into_owned(),
            d.path().join("scratch/../../restic").to_string_lossy().into_owned(),
            "scratch/restic".to_string(),
            d.path().to_string_lossy().into_owned(),
        ] {
            i.backup_repository = Some(r.clone());
            assert_eq!(state(&i), State::On, "{r}");
            assert!(!report(&i).passes(), "{r}");
        }
        // The HDD UUID alone runs nothing.
        i.backup_repository = None;
        i.backup_hdd_uuid = true;
        assert_eq!(state(&i), State::Off);
        // Outside a test instance any repository is ON (and only printed).
        i.test = false;
        i.backup_repository = Some(d.path().join("scratch/restic").to_string_lossy().into_owned());
        assert_eq!(state(&i), State::On);
    }

    #[test]
    fn instance_nodes_are_test_peers_only_in_a_test_instance() {
        let d = root();
        let mut i = passing(d.path());
        i.nodes_enabled = true;
        let r = report(&i);
        assert_eq!(r.actions.iter().find(|a| a.name == "Nodes").unwrap().state, State::TestPeersOnly);
        assert!(r.passes(), "{}", r.render());
        i.test = false;
        assert_eq!(report(&i).actions.iter().find(|a| a.name == "Nodes").unwrap().state, State::On);
    }

    #[test]
    fn instance_check_keeps_connectors_mail_and_offsite_off_in_a_test_instance() {
        let d = root();
        let mut i = passing(d.path());
        i.gmail_account = true;
        i.offsite_config_present = true;
        let r = report(&i);
        assert!(r.passes(), "{}", r.render());
        for name in ["Claude account connectors", "Mail sweep (gmail-metabolism)", "Off-site copy"] {
            assert_eq!(r.actions.iter().find(|a| a.name == name).unwrap().state, State::Off, "{name}");
        }
        i.test = false;
        let r = report(&i);
        for name in ["Claude account connectors", "Mail sweep (gmail-metabolism)", "Off-site copy"] {
            assert_eq!(r.actions.iter().find(|a| a.name == name).unwrap().state, State::On, "{name}");
        }
    }

    #[test]
    fn instance_check_refuses_tier2_unset_or_outside_the_root() {
        let d = root();
        let other = root();
        let mut i = passing(d.path());
        i.tier2_dir = None;
        assert!(!report(&i).passes(), "unset Tier-2 folder");
        i.tier2_dir = Some(other.path().join("memory"));
        assert!(!report(&i).passes(), "Tier-2 folder in another folder");
        i.tier2_dir = Some(d.path().join("memory/../../escape"));
        assert!(!report(&i).passes(), "Tier-2 folder that leaves the root with ..");
        i.tier2_dir = Some(d.path().to_path_buf());
        assert!(!report(&i).passes(), "Tier-2 folder equal to the root");
        i.tier2_dir = Some(d.path().join("memory/tier2"));
        assert!(report(&i).passes());
    }

    #[cfg(unix)]
    #[test]
    fn instance_check_refuses_a_tier2_link_that_leaves_the_root() {
        let d = root();
        let other = root();
        std::os::unix::fs::symlink(other.path(), d.path().join("link")).unwrap();
        let mut i = passing(d.path());
        i.tier2_dir = Some(d.path().join("link/memory"));
        assert!(!report(&i).passes());
    }

    #[cfg(unix)]
    #[test]
    fn instance_check_resolves_links_before_dot_dot() {
        // F5: T/link -> R/child; T/link/../vault is R/vault on disk.
        let (t, r) = (root(), root());
        std::fs::create_dir(r.path().join("child")).unwrap();
        std::os::unix::fs::symlink(r.path().join("child"), t.path().join("link")).unwrap();
        let mut i = passing(t.path());
        i.vault_dir = t.path().join("link/../vault");
        assert!(!report(&i).passes(), "vault through a link and ..");
        i.vault_dir = t.path().join("vault");
        i.tier2_dir = Some(t.path().join("link/../memory"));
        assert!(!report(&i).passes(), "Tier-2 folder through a link and ..");
        assert_eq!(resolve(&t.path().join("link/../x")), Some(r.path().canonicalize().unwrap().join("x")));
        // A missing component followed by .. stays inside.
        assert!(inside(t.path(), &t.path().join("missing/../vault")));
        // A dangling link cannot be resolved: refused.
        std::os::unix::fs::symlink(t.path().join("nowhere"), t.path().join("dangling")).unwrap();
        assert!(!inside(t.path(), &t.path().join("dangling/vault")));
    }

    #[test]
    fn instance_check_refuses_a_vault_outside_the_root() {
        let d = root();
        let other = root();
        let mut i = passing(d.path());
        i.vault_dir = other.path().join("Obsidian");
        assert!(!report(&i).passes());
        i.vault_dir = PathBuf::from("relative/vault");
        assert!(!report(&i).passes());
        i.vault_dir = d.path().join("scratch/vault");
        assert!(report(&i).passes());
    }

    #[test]
    fn instance_check_refuses_another_working_folder() {
        let d = root();
        let other = root();
        let mut i = passing(d.path());
        i.current_dir = Some(other.path().to_path_buf());
        assert!(!report(&i).passes());
    }

    #[test]
    fn instance_marker_is_read_from_nucleus_toml() {
        assert!(!marked_test_text("[claude]\nbinary = \"claude\"\n"));
        assert!(!marked_test_text("[instance]\ntest = false\n"));
        assert!(marked_test_text("[instance]\ntest = true\n"));
        // A broken file or value counts as a test instance.
        assert!(marked_test_text("[instance\n"));
        assert!(marked_test_text("[instance]\ntest = \"yes\"\n"));
        let d = root();
        assert!(!marked_test(d.path()), "no nucleus.toml");
        std::fs::write(d.path().join("nucleus.toml"), "[instance]\ntest = true\n").unwrap();
        assert!(marked_test(d.path()));
    }

    #[test]
    fn instance_connector_deny_is_added_once_in_a_test_instance() {
        let configured = vec!["Bash(rm -rf *)".to_string()];
        assert_eq!(with_connector_deny(&configured, false), configured);
        let t = with_connector_deny(&configured, true);
        assert_eq!(t, vec!["Bash(rm -rf *)".to_string(), CONNECTOR_DENY.to_string(), MCP_DENY.to_string()]);
        assert_eq!(with_connector_deny(&t, true), t);
    }

    #[test]
    fn instance_session_deny_rules_read_the_session_folders() {
        let d = root();
        std::fs::write(d.path().join("nucleus.toml"), "[instance]\ntest = true\n").unwrap();
        let other = root();
        let r = session_deny_rules(&[], other.path(), Some(d.path()));
        assert!(r.contains(&CONNECTOR_DENY.to_string()), "state root marked");
        let r = session_deny_rules(&[], d.path(), None);
        assert!(r.contains(&CONNECTOR_DENY.to_string()), "working folder marked");
    }

    #[test]
    fn instance_gate_covers_every_command_but_the_exempt_ones() {
        let a = |v: &[&str]| v.iter().map(OsString::from).collect::<Vec<_>>();
        for (cmd, args) in [
            ("tasks", a(&["list"])),
            ("tasks", a(&["status", "x"])),
            ("work", a(&["--workspace-root", "/tmp/t", "tick"])),
            ("engineers", a(&["publish"])),
            ("reminders", a(&["add", "--at", "now"])),
            ("dashboard", a(&[])),
            ("approvals", a(&["hook"])),
        ] {
            assert!(!exempt(cmd, &args), "{cmd} {args:?} must be gated");
        }
        for (cmd, args) in [("instance", a(&["check"])), ("schema-versions", a(&[])), ("tasks", a(&["--help"]))] {
            assert!(exempt(cmd, &args), "{cmd} {args:?}");
        }
        assert!(refused_in_test("gmail-metabolism", &a(&[])).is_some());
        assert!(refused_in_test("backup", &a(&["offsite", "run"])).is_some());
        assert!(refused_in_test("backup", &a(&["run"])).is_none());
        assert!(refused_in_test("approvals", &a(&["seal"])).is_some(), "review M4: the seal is the OS user's");
        assert!(refused_in_test("approvals", &a(&["list"])).is_none());
        assert!(runs_from_its_own_folder("node", &a(&["serve"])));
        assert!(!runs_from_its_own_folder("dashboard", &a(&[])));
        assert_eq!(override_root(&a(&["--workspace-root", "/w", "tick"])), Some(PathBuf::from("/w")));
        assert_eq!(override_root(&a(&["tick", "--root=/r"])), Some(PathBuf::from("/r")));
        assert_eq!(positionals(&a(&["--workspace-root", "/w", "tick"])).0.as_deref(), Some("tick"));
    }

    // ── review F1: the shared marker cases ─────────────────────────────────

    #[test]
    fn instance_marker_cases_shared_with_typescript() {
        let table: serde_json::Value =
            serde_json::from_str(include_str!("../fixtures/instance-marker-cases.json")).unwrap();
        let cases = table["cases"].as_array().unwrap();
        assert!(cases.len() >= 20);
        for c in cases {
            let name = c["name"].as_str().unwrap();
            let want = c["test"].as_bool().unwrap();
            let d = root();
            if c["unreadable"].as_bool() == Some(true) {
                std::fs::create_dir(d.path().join("nucleus.toml")).unwrap();
            } else if c["missing"].as_bool() != Some(true) {
                std::fs::write(d.path().join("nucleus.toml"), c["text"].as_str().unwrap()).unwrap();
            }
            assert_eq!(marked_test(d.path()), want, "case {name:?}");
        }
    }

    // ── review F2, F3, F4, F8: the roots and the gate ──────────────────────

    fn marked(dir: &Path, test: bool) {
        std::fs::write(dir.join("nucleus.toml"), format!("[instance]\ntest = {test}\n")).unwrap();
    }

    fn loaded(root: &Path, change: impl Fn(&mut Inputs) + 'static) -> impl Fn() -> Result<Inputs> {
        let root = root.to_path_buf();
        move || {
            let mut i = passing(&root);
            change(&mut i);
            Ok(i)
        }
    }

    #[test]
    fn instance_gate_refuses_a_test_start_with_a_live_root() {
        // F2: started in the test checkout T, NUCLEUS_WORKSPACE_ROOT names
        // the live workspace L.
        let (t, l) = (root(), root());
        marked(t.path(), true);
        marked(l.path(), false);
        let roots = roots_for(&[], t.path(), Some(&l.path().to_string_lossy()), None);
        assert_eq!(roots.resolved, l.path());
        assert!(kind_conflict(&roots).is_some());
        let e = gate("tasks", &[OsString::from("list")], &roots, &loaded(l.path(), |_| {})).unwrap_err();
        assert!(format!("{e:#}").contains("never mixes"), "{e:#}");
        // And the other way round: a live start with a test root.
        let roots = roots_for(&[], l.path(), Some(&t.path().to_string_lossy()), None);
        assert!(gate("tasks", &[OsString::from("list")], &roots, &loaded(t.path(), |_| {})).is_err());
        // One kind: admitted.
        let roots = roots_for(&[], t.path(), Some(&t.path().to_string_lossy()), None);
        assert!(gate("tasks", &[OsString::from("list")], &roots, &loaded(t.path(), |_| {})).unwrap().test);
    }

    #[test]
    fn instance_gate_checks_inspection_commands() {
        // F3: `tasks list` in a test instance whose copied .env still has a
        // Discord token is refused like the daemons.
        let t = root();
        marked(t.path(), true);
        let roots = roots_for(&[], t.path(), Some(&t.path().to_string_lossy()), None);
        let e = gate("tasks", &[OsString::from("list")], &roots, &loaded(t.path(), |i| i.discord_token = true)).unwrap_err();
        assert!(format!("{e:#}").contains("Discord"), "{e:#}");
    }

    #[test]
    fn instance_gate_reads_the_workspace_option() {
        // F4: `work --workspace-root T tick` from an unmarked folder resolves
        // T and runs T's check.
        let (t, elsewhere) = (root(), root());
        marked(t.path(), true);
        let args: Vec<OsString> = vec!["--workspace-root".into(), t.path().into(), "tick".into()];
        let roots = roots_for(&args, elsewhere.path(), None, None);
        assert_eq!(roots.resolved, t.path());
        assert!(!exempt("work", &args));
        let e = gate("work", &args, &roots, &loaded(t.path(), |i| i.work_enabled = true)).unwrap_err();
        assert!(format!("{e:#}").contains("Work pipeline"), "{e:#}");
    }

    #[test]
    fn instance_gate_refuses_settings_of_another_root() {
        let (t, t2) = (root(), root());
        marked(t.path(), true);
        let roots = roots_for(&[], t.path(), Some(&t.path().to_string_lossy()), None);
        let e = gate("tasks", &[OsString::from("list")], &roots, &loaded(t2.path(), |_| {})).unwrap_err();
        assert!(format!("{e:#}").contains("one root"), "{e:#}");
    }

    #[test]
    fn instance_gate_refuses_a_test_node_daemon_on_a_live_workspace() {
        // F8: node serve from its configuration folder C (test), whose .env
        // names the live workspace L.
        // Its folder carries the prefix (package 2: /etc/<prefix>-node).
        let (base, l) = (root(), root());
        let n = crate::instance_names::names_for(Some(PREFIX), crate::instance_names::Os::this());
        let c = base.path().join(n.node_etc.trim_start_matches('/'));
        std::fs::create_dir_all(&c).unwrap();
        marked(&c, true);
        marked(l.path(), false);
        std::fs::write(c.join(".env"), format!("NUCLEUS_WORKSPACE_ROOT={}\n", l.path().display())).unwrap();
        let args = vec![OsString::from("serve")];
        let roots = roots_for(&args, &c, None, None);
        assert_eq!(roots.resolved, l.path());
        assert!(gate_under("node", &args, &roots, &loaded(l.path(), |_| {}), base.path()).is_err());
        // With a test workspace the daemon is admitted from its own folder.
        marked(l.path(), true);
        let roots = roots_for(&args, &c, None, None);
        let admitted = gate_under("node", &args, &roots, &loaded(l.path(), |i| {
            i.current_dir = Some(PathBuf::from("/etc/elsewhere"));
            i.nodes_enabled = true;
        }), base.path());
        assert!(admitted.is_ok(), "{admitted:?}");
    }

    // ── package 2 ───────────────────────────────────────────────────────────

    /// Change 1: the signer and keygen run from their configuration folder,
    /// which must carry the prefix; their workspace must be a test instance.
    #[test]
    fn package2_signer_runs_from_its_test_configuration_folder() {
        let a = |v: &[&str]| v.iter().map(OsString::from).collect::<Vec<_>>();
        let base = root();
        let n = crate::instance_names::names_for(Some(PREFIX), crate::instance_names::Os::this());
        let c = base.path().join(n.signer_etc.trim_start_matches('/'));
        std::fs::create_dir_all(&c).unwrap();
        let l = root();
        marked(&c, true);
        marked(l.path(), true);
        std::fs::write(c.join(".env"), format!("NUCLEUS_WORKSPACE_ROOT={}\n", l.path().display())).unwrap();
        for sub in ["signer", "keygen"] {
            let args = a(&[sub]);
            assert!(runs_from_its_own_folder("node", &args) && runs_as_its_own_user("node", &args));
            let roots = roots_for(&args, &c, None, None);
            let ok = gate_under("node", &args, &roots, &loaded(l.path(), |i| i.current_dir = Some(PathBuf::from("/elsewhere"))), base.path());
            assert!(ok.is_ok(), "{sub}: {ok:?}");
        }
        // Without the change the working-folder rule refused it: a command
        // that is not exempt from that rule still is.
        let roots = roots_for(&[], &c, None, None);
        assert!(gate("tasks", &a(&["list"]), &roots, &loaded(l.path(), |i| i.current_dir = Some(PathBuf::from("/elsewhere")))).is_err());
        // A live workspace is refused.
        marked(l.path(), false);
        let roots = roots_for(&a(&["signer"]), &c, None, None);
        assert!(gate_under("node", &a(&["signer"]), &roots, &loaded(l.path(), |_| {}), base.path()).is_err());
        marked(l.path(), true);
        // P2-03: a folder that only contains the prefix's text, and the live
        // folder, are refused; so is the live socket or key with nodes off.
        for other in [format!("srv/{PREFIX}-signer-x"), "etc/nucleus-signer".to_string()] {
            let o = base.path().join(other);
            std::fs::create_dir_all(&o).unwrap();
            marked(&o, true);
            std::fs::write(o.join(".env"), format!("NUCLEUS_WORKSPACE_ROOT={}\n", l.path().display())).unwrap();
            let roots = roots_for(&a(&["signer"]), &o, None, None);
            let e = gate_under("node", &a(&["signer"]), &roots, &loaded(l.path(), |_| {}), base.path()).unwrap_err();
            assert!(format!("{e:#}").contains("is not the instance's"), "{e:#}");
        }
        let roots = roots_for(&a(&["signer"]), &c, None, None);
        let live = crate::instance_names::names_for(None, crate::instance_names::Os::this());
        let e = gate_under(
            "node",
            &a(&["signer"]),
            &roots,
            &loaded(l.path(), move |i| {
                i.nodes_enabled = false;
                i.node_signer_socket = Some(live.signer_socket.clone());
                i.node_key_file = live.signer_key.clone();
            }),
            base.path(),
        )
        .unwrap_err();
        assert!(format!("{e:#}").contains("Node signer"), "{e:#}");
        // Review nit-1: a row on neither list (a new one) is evaluated for
        // the broker too; the two lists do not overlap.
        let mut i = passing(l.path());
        i.signer_command = true;
        let mut rep = report(&i);
        rep.paths.push(PathRule { name: "A new rule", ok: false, detail: "fails".into() });
        let rep = broker_side(rep);
        assert!(rep.paths.iter().any(|p| p.name == "A new rule" && !p.ok), "a new row is not skipped");
        assert!(BROKER_ROWS.iter().all(|r| !BROKER_UNCHECKED_ROWS.contains(r)));
        // Every row the check makes today is on one of the lists.
        let mut i = passing(l.path());
        i.test = true;
        for p in report(&i).paths {
            assert!(BROKER_ROWS.contains(&p.name) || BROKER_UNCHECKED_ROWS.contains(&p.name), "{} is on neither list", p.name);
        }
    }

    /// F-F, F-F2, F-G (takeover acceptance preparation): the broker-side
    /// commands (`node signer`, `keygen`, `pubkey`) run as the signer's OS
    /// user from its configuration folder. Their check covers what the
    /// broker itself does (its prefix, its signer names, the root kind);
    /// rows about files and settings only the workspace user's processes use
    /// are "not checked by the broker", whatever the signer user can read
    /// (here: a work remote it cannot verify, with the pipeline on and off,
    /// no decider in its copy of the `.env`, a report key it cannot
    /// resolve). The workspace user's own commands keep the full check.
    #[test]
    fn f_f_the_broker_side_commands_check_only_what_the_broker_does() {
        let a = |v: &[&str]| v.iter().map(OsString::from).collect::<Vec<_>>();
        let base = root();
        let n = crate::instance_names::names_for(Some(PREFIX), crate::instance_names::Os::this());
        let c = base.path().join(n.signer_etc.trim_start_matches('/'));
        std::fs::create_dir_all(&c).unwrap();
        let l = root();
        marked(&c, true);
        marked(l.path(), true);
        std::fs::write(c.join(".env"), format!("NUCLEUS_WORKSPACE_ROOT={}\n", l.path().display())).unwrap();
        let ws = l.path().to_path_buf();
        let unreadable = move |work_enabled: bool| {
            let ws = ws.clone();
            move |i: &mut Inputs| {
                i.current_dir = Some(PathBuf::from("/elsewhere"));
                i.work_enabled = work_enabled;
                i.work_repos = 1;
                i.work_remotes = vec![ws.join("scratch-remote-the-signer-cannot-read").display().to_string()];
                i.swarm_enabled = true;
                i.decider_url = Err("NUCLEUS_DECIDER_URL is not set in this test instance's .env".into());
                i.home = Some(ws.clone());
                i.own_paths = vec![("[swarm] key_file", ws.join("no-such-dir/report.key"))];
            }
        };
        for work in [false, true] {
            for sub in ["signer", "keygen", "pubkey"] {
                let args = a(&[sub]);
                assert!(runs_from_its_own_folder("node", &args) && runs_as_its_own_user("node", &args), "{sub}");
                let roots = roots_for(&args, &c, None, None);
                let ok = gate_under("node", &args, &roots, &loaded(l.path(), unreadable(work)), base.path());
                assert!(ok.is_ok(), "{sub}, work {work}: {ok:?}");
            }
            // The rows are named, not hidden.
            let mut i = passing(l.path());
            unreadable(work)(&mut i);
            i.signer_command = true;
            let r = report(&i).render();
            assert!(r.contains("not checked by the broker"), "{r}");
            // The workspace user's own command: refused (fail-closed).
            let roots = roots_for(&[], l.path(), None, None);
            let u = unreadable(work);
            let e = gate("tasks", &a(&["list"]), &roots, &loaded(l.path(), move |i| {
                let cur = i.workspace_root.clone();
                u(i);
                i.current_dir = Some(cur);
            }))
            .unwrap_err();
            let e = format!("{e:#}");
            assert!(e.contains("Work pipeline") && e.contains("Decider") && e.contains("Shared folders"), "work {work}: {e}");
        }
        // The broker's own rows still decide: the live signer's names.
        let live = crate::instance_names::names_for(None, crate::instance_names::Os::this());
        let roots = roots_for(&a(&["pubkey"]), &c, None, None);
        let e = gate_under("node", &a(&["pubkey"]), &roots, &loaded(l.path(), move |i| {
            i.node_key_file = live.signer_key.clone();
        }), base.path()).unwrap_err();
        assert!(format!("{e:#}").contains("Node signer"), "{e:#}");
    }

    /// F-A: with `[swarm]` on, the instance check names why the node can
    /// never report "working" (no generation, or no supervisor binary), as
    /// a warning: the start is not refused for it (`generations install`
    /// itself must run), the reporter refuses to report.
    #[test]
    fn f_a_the_check_names_a_missing_generation() {
        let t = root();
        marked(t.path(), true);
        let mut swarm = crate::config::SwarmConfig::default();
        assert!(swarm_warnings(t.path(), &swarm).is_empty(), "swarm off: nothing");
        swarm.enabled = true;
        let w = swarm_warnings(t.path(), &swarm);
        assert_eq!(w[0], crate::swarm::beat::NO_GENERATION);
        // F-D: the missing sqlite3_rsync pin is named too.
        // F-H: the unset public address is named.
        if std::env::var_os("NUCLEUS_PUBLIC_URL").is_none() {
            assert!(w.iter().any(|l| l.starts_with("NUCLEUS_PUBLIC_URL is not set")), "{w:?}");
        }
        assert!(w.iter().any(|l| l.contains("rsync-not-pinned") && l.contains("sqlite3_rsync")), "{w:?}");
        let mut i = passing(t.path());
        i.swarm_warnings = w;
        let r = report(&i);
        assert!(r.passes());
        let text = r.render();
        assert!(text.contains("Warnings:") && text.contains(crate::swarm::beat::NO_GENERATION), "{text}");
    }

    /// Change 5: the sessions' configuration folder is inside the root.
    #[cfg(unix)]
    #[test]
    fn package2_claude_config_folder_inside_the_root() {
        let t = root();
        marked(t.path(), true);
        assert_eq!(claude_config_dir(t.path(), None), Some(t.path().join(CLAUDE_CONFIG_DIR_NAME)));
        assert_eq!(claude_projects_dir(t.path()), t.path().join("claude-config/projects"));
        let live = root();
        marked(live.path(), false);
        assert_eq!(claude_config_dir(live.path(), None), None);
        assert!(claude_home(live.path()).ends_with(".claude"));
        let mut i = passing(t.path());
        assert!(report(&i).passes());
        i.claude_config = None;
        assert!(!report(&i).passes(), "no config folder in a test instance");
        let other = root();
        std::os::unix::fs::symlink(other.path(), t.path().join("claude-config")).unwrap();
        i.claude_config = Some(t.path().join("claude-config"));
        assert!(!report(&i).passes(), "a config folder that is a link out of the root");
    }

    /// The Claude folder is created (0700) by a passing check of a test
    /// instance, not by a live one or a failing check; a link is refused.
    #[cfg(unix)]
    #[test]
    fn instance_check_creates_the_claude_config_folder() {
        use std::os::unix::fs::PermissionsExt;
        let t = root();
        let dir = t.path().join(CLAUDE_CONFIG_DIR_NAME);
        let mut i = passing(t.path());
        i.discord_token = true;
        prepare_after_check(&report(&i), t.path()).unwrap();
        assert!(!dir.exists(), "a failing check creates nothing");
        let mut live = passing(t.path());
        live.test = false;
        prepare_after_check(&report(&live), t.path()).unwrap();
        assert!(!dir.exists(), "a live instance creates nothing");
        prepare_after_check(&report(&passing(t.path())), t.path()).unwrap();
        assert_eq!(std::fs::metadata(&dir).unwrap().permissions().mode() & 0o777, 0o700);
        prepare_after_check(&report(&passing(t.path())), t.path()).unwrap();
        std::fs::remove_dir(&dir).unwrap();
        let other = root();
        std::os::unix::fs::symlink(other.path(), &dir).unwrap();
        assert!(ensure_claude_config(t.path()).is_err());
    }

    // ── review F7: machine-wide names ──────────────────────────────────────

    #[test]
    fn instance_test_needs_its_own_prefix() {
        assert!(prefix_problem(None).is_some());
        assert!(prefix_problem(Some(DEFAULT_PREFIX)).is_some());
        assert!(prefix_problem(Some("dev.nucleus.test")).is_some());
        assert!(prefix_problem(Some("nucleus-test")).is_some());
        assert!(prefix_problem(Some("t/x")).is_some());
        assert!(prefix_problem(Some(PREFIX)).is_none());
        let t = root();
        marked(t.path(), true);
        let roots = roots_for(&[], t.path(), Some(&t.path().to_string_lossy()), None);
        for p in [None, Some(DEFAULT_PREFIX.to_string())] {
            let e = gate("dashboard", &[], &roots, &loaded(t.path(), move |i| i.prefix = p.clone())).unwrap_err();
            assert!(format!("{e:#}").contains("Instance prefix"), "{e:#}");
        }
        // The live broker socket, a shared staging folder, a live signer key.
        let mut i = passing(t.path());
        i.broker_socket = PathBuf::from(crate::broker::client::DEFAULT_SOCKET);
        assert!(!report(&i).passes());
        let mut i = passing(t.path());
        i.backup_repository = Some(t.path().join("restic").to_string_lossy().into_owned());
        i.backup_staging = PathBuf::from("/tmp/shared-staging");
        assert!(!report(&i).passes());
        let mut i = passing(t.path());
        i.nodes_enabled = true;
        i.node_key_file = "~/.config/nucleus/node-key.pk8".into();
        assert!(!report(&i).passes());
        assert_eq!(systemd_unit_prefix(None), "nucleus");
        assert_eq!(systemd_unit_prefix(Some(DEFAULT_PREFIX)), "nucleus");
        assert_eq!(systemd_unit_prefix(Some("test.copy")), "test-copy");
        assert_eq!(tmux_tmpdir("test.copy"), PathBuf::from("/tmp/test.copy.tmux"));
    }
}

#[cfg(test)]
mod third_runner_tests {
    use super::*;
    #[test]
    fn low_cost_row_allows_only_literal_localhost_in_a_test_instance() {
        let root=tempfile::tempdir().unwrap();
        let mut i=super::tests::passing(root.path());
        assert!(report(&i).passes());
        assert_eq!(low_cost_action(&i).state,State::Off);
        i.low_cost_endpoints=vec!["http://localhost:12345/v1".into(),"http://[::1]:12345/v1".into()];
        assert_eq!(low_cost_action(&i).state,State::Scratch);
        assert!(report(&i).passes());
        i.low_cost_endpoints.push("https://example.com/v1".into());
        assert_eq!(low_cost_action(&i).state,State::On);
        assert!(!report(&i).passes());
        let ws=tempfile::tempdir().unwrap();
        std::fs::write(ws.path().join("nucleus.toml"),"[instance]\ntest=true\n").unwrap();
        assert!(crate::runner::opencode::check_endpoint(ws.path(),"https://example.com/v1").is_err());
        assert!(crate::runner::opencode::check_endpoint(ws.path(),"http://127.0.0.1:12345/v1").is_ok());
    }
}


#[cfg(test)]
mod whatsapp_group_tests {
    use super::*;
    #[test]
    fn shared_whatsapp_transport_cases() {
        let cases: serde_json::Value = serde_json::from_str(include_str!("../fixtures/instance-whatsapp-cases.json")).unwrap();
        for case in cases["cases"].as_array().unwrap() {
            let mut raw = serde_json::json!({"test":case["test"]});
            if let Some(v) = case.get("mode") { raw["whatsapp_transport"] = v.clone(); }
            if let Some(v) = case.get("confirmed") { raw["allow_real_whatsapp_to_test_group"] = v.clone(); }
            let parsed: std::result::Result<InstanceConfig,_> = serde_json::from_value(raw);
            let group = case["group_parts"].as_array().map(|v|v.iter().map(|v|v.as_str().unwrap()).collect::<Vec<_>>().join("@"));
            let result = parsed.map_err(|e|e.to_string()).and_then(|c|whatsapp_mode(c.test,c.whatsapp_transport.as_deref(),c.allow_real_whatsapp_to_test_group,group.as_deref(),case["prefix"].as_str()));
            let got = match result { Ok(WhatsAppMode::Live)=>"whatsapp",Ok(WhatsAppMode::File)=>"file",Ok(WhatsAppMode::Group(_))=>"group",Err(_)=>"refused" };
            assert_eq!(got,case["expected"].as_str().unwrap(),"{}",case["name"]);
        }
    }

    #[test]
    fn group_is_on_only_for_its_one_explicit_test_exception() {
        let t = tempfile::tempdir().unwrap();
        let mut i = super::tests::passing(t.path());
        let group = ["12345", "g.us"].join("@");
        i.whatsapp_transport = Some("group".into()); i.whatsapp_confirmed=Some(true); i.whatsapp_group=Some(group.clone());
        let report = super::report(&i);
        let row=report.actions.iter().find(|a|a.name=="WhatsApp").unwrap();
        assert_eq!(row.state.label(),"ON"); assert_eq!(row.state,State::TestGroup);
        assert!(!row.detail.contains(&group)); assert!(row.detail.contains('…'));
        assert!(report.passes(),"{}",report.render());
        i.discord_token=true; assert!(!super::report(&i).passes(),"no other real-service exception");
        i.discord_token=false; i.test=false; assert!(!super::report(&i).passes(),"live refuses these settings");
        i.test=true; i.whatsapp_confirmed=None; assert!(!super::report(&i).passes());
    }

    #[test]
    fn live_gate_refuses_test_group_settings_and_auth_never_follows_links() {
        let t=tempfile::tempdir().unwrap();
        let group=["12345","g.us"].join("@");
        std::fs::write(t.path().join("nucleus.toml"),"[instance]\ntest=false\n").unwrap();
        std::fs::write(t.path().join(".env"),format!("{TEST_GROUP_ENV}={group}\n")).unwrap();
        let roots=Roots {resolved:t.path().into(),starts:vec![t.path().into()]};
        assert!(gate("tasks",&[],&roots,&||panic!("the live gate needs no complete settings loader")).is_err());
        let other=tempfile::tempdir().unwrap();
        std::os::unix::fs::symlink(other.path(),t.path().join(".nucleus")).unwrap();
        let mut i=super::tests::passing(t.path());
        i.whatsapp_transport=Some("group".into());i.whatsapp_confirmed=Some(true);i.whatsapp_group=Some(group);
        assert!(!report(&i).passes(),"a linked auth parent refuses before a connection");
        std::fs::remove_file(t.path().join(".nucleus")).unwrap();
        std::fs::create_dir_all(t.path().join(TEST_GROUP_AUTH)).unwrap();
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(t.path().join(TEST_GROUP_AUTH),std::fs::Permissions::from_mode(0o700)).unwrap();
        let outside=other.path().join("creds.json");std::fs::write(&outside,"{}").unwrap();
        let credential=t.path().join(TEST_GROUP_AUTH).join("creds.json");
        std::os::unix::fs::symlink(&outside,&credential).unwrap();
        assert!(!report(&i).passes(),"a linked credential also refuses");
        std::fs::remove_file(&credential).unwrap();std::fs::hard_link(&outside,&credential).unwrap();
        assert!(!report(&i).passes(),"a credential must not share the live file's inode");
    }
}

#[cfg(test)]
#[test]
fn shortened_test_group_never_displays_the_whole_short_id() {
    let group_suffix = "@g.us";
    for (id, masked) in [
        ("12345", "…2345"),
        ("123", "…23"),
        ("1", "…"),
        ("123456789012", "123…9012"),
    ] {
        assert_eq!(
            short_test_group(&format!("{id}{group_suffix}")),
            format!("{masked}{group_suffix}")
        );
    }
}
