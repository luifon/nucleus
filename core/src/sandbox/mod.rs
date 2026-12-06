//! ADR-041 layer 2: the Claude Code write sandbox.
//!
//! Claude Code's sandboxed Bash (Seatbelt on macOS, bubblewrap on Linux)
//! lets a command and every process it starts write only to the working
//! folder, the per-user temp folder, the `--add-dir` folders and the paths in
//! `sandbox.filesystem.allowWrite`; `sandbox.filesystem.denyWrite` removes
//! paths inside those. This module decides both lists for every kind of
//! session ([`WriteProfile`]) from the configuration (`[sandbox]` of
//! `nucleus.toml`, the workspace root, the vault and Tier-2 paths), and
//! renders the settings object Claude Code reads:
//!
//! - Nucleus sessions get it through `--settings` at spawn
//!   (`crate::claude_session::build_claude_args`, ADR-020 profiles). While
//!   `[sandbox] enabled` is false they get `{"sandbox":{"enabled":false}}`.
//! - The operator's interactive sessions get it through `--settings` too:
//!   `tools/sandbox/install-sandbox-settings.sh` writes the output of
//!   `nucleus sandbox settings --profile interactive` to
//!   [`INTERACTIVE_SETTINGS_FILE`], and the `claude` function of
//!   `tools/claude-wrapper.zsh` passes that file's object at each start.
//!
//! The user settings file holds no `allowWrite` list. Claude Code merges
//! array settings across every scope a session loads, so a list there would
//! reach every session, the narrow bot profiles included. It holds the
//! user-level fallback ([`Sandbox::user_fallback_value`], `[sandbox]
//! user_fallback`, on by default): the sandbox on, with the `denyWrite` list
//! every profile has, for the sessions no launcher passes `--settings` to.
//!
//! No path of a particular machine is written here: every path comes from
//! the configuration or the environment at run time.

pub mod collect;
pub mod command;
pub mod doctor;
pub mod replace;

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// The store of the commands a reminder may run (ADR-041 fix round M7):
/// in every profile's `denyWrite` list, written only by the `reminders`
/// CLI from the operator's terminal and by the tick.
pub const REMINDER_COMMANDS_DB_PATH: &str = "memory/reminder-commands.db";

/// The private folders of runner processes without a window (ADR-049 C3
/// fix round, review C3-01, C3-03): in every profile's `denyWrite` list, so
/// no session or builder can place or change a file in another run's
/// folder.
pub const RUNNER_PRIVATE_DIR: &str = "memory/runner-private";

/// Names in the workspace root that tools load or run when they exist
/// (Claude Code instructions and settings, cargo and rustup configuration,
/// shell and package-manager hooks, git attributes and submodules, build
/// files). An `agentic` session gets each denied whether or not it exists,
/// so it cannot create one (review M4); `agentic_workspace_write` cannot
/// name one, and an `allowWrite` entry cannot be inside one.
pub const AGENTIC_DENIED_ROOT_NAMES: &[&str] = &[
    "CLAUDE.md",
    "CLAUDE.local.md",
    ".claude",
    ".mcp.json",
    ".cargo",
    "rust-toolchain",
    "rust-toolchain.toml",
    "Cargo.toml",
    "Cargo.lock",
    "build.rs",
    "target",
    ".envrc",
    ".direnv",
    ".env.local",
    ".npmrc",
    ".yarnrc",
    ".yarnrc.yml",
    ".pnpmfile.cjs",
    "package.json",
    ".tool-versions",
    "mise.toml",
    ".mise.toml",
    ".python-version",
    ".nvmrc",
    ".node-version",
    ".git",
    ".gitmodules",
    ".gitattributes",
    ".gitignore",
    ".pre-commit-config.yaml",
    "Makefile",
    "justfile",
    "flake.nix",
    "shell.nix",
    ".vscode",
    ".idea",
    // Other agents' instructions and configuration (review round 2 N5):
    // Cursor (`.cursor/mcp.json` starts MCP servers as commands, rules),
    // Codex (`AGENTS.md`, `AGENTS.override.md`, `.codex`), Windsurf, Gemini.
    ".cursor",
    ".cursorrules",
    "AGENTS.md",
    "AGENTS.override.md",
    ".codex",
    ".windsurf",
    ".windsurfrules",
    "GEMINI.md",
    ".gemini",
];

/// The entries of `.nucleus/` an `agentic` session may write (review M7):
/// the agents' registry, knowledge and work logs (`agents/`) and the
/// private repository's objects and refs (`.git`, without its hooks and
/// configuration). Every other entry is denied; `.claude` (the private
/// skills and settings, which sessions and reminder commands run) is
/// denied whether or not it exists.
pub const AGENTIC_PRIVATE_WRITE: &[&str] = &["agents"];

/// The write lists a session gets, by what the session does.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum WriteProfile {
    /// The operator's interactive Claude Code sessions (the `claude`
    /// function of `tools/claude-wrapper.zsh`, [`INTERACTIVE_SETTINGS_FILE`]).
    Interactive,
    /// One-shot sessions that answer in text and are not expected to write
    /// (`SessionProfile::one_shot_utility`: scoring, titles, distiller
    /// passes).
    Utility,
    /// Skill fires, chat sessions and agentic workers
    /// (`one_shot_agentic`, `one_shot_mcp`, `interactive_pool`, the
    /// WhatsApp sessions, `WorkerProfile::Agentic`): the vault, Nucleus
    /// `memory/`, `.nucleus/` and Tier-2 memory.
    Agentic,
    /// The issue pipeline's implementation worker (`WorkerProfile::Code`):
    /// its clone (the working folder) and the build tool folders only.
    Code,
    /// Sessions without Bash (`one_shot_no_tools`, `WorkerProfile::ReadOnly`):
    /// no extra folder.
    NoBash,
}

impl WriteProfile {
    pub const ALL: [WriteProfile; 5] =
        [Self::Interactive, Self::Utility, Self::Agentic, Self::Code, Self::NoBash];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Interactive => "interactive",
            Self::Utility => "utility",
            Self::Agentic => "agentic",
            Self::Code => "code",
            Self::NoBash => "no-bash",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|p| p.as_str() == s)
    }

    /// Whether the profile belongs to a Nucleus-spawned session, which the
    /// `[sandbox] enabled` switch governs.
    pub fn is_bot(self) -> bool {
        self != Self::Interactive
    }
}

/// Operator additions to a profile's `allowWrite` list. Each entry is an
/// absolute path or a `~/` path; the `collect` helper proposes them.
#[derive(Debug, Clone, Default, Deserialize, Serialize, PartialEq)]
#[serde(default, deny_unknown_fields)]
pub struct ExtraWrite {
    pub interactive: Vec<String>,
    pub utility: Vec<String>,
    pub agentic: Vec<String>,
    pub code: Vec<String>,
}

impl ExtraWrite {
    pub fn for_profile(&self, p: WriteProfile) -> &[String] {
        match p {
            WriteProfile::Interactive => &self.interactive,
            WriteProfile::Utility => &self.utility,
            WriteProfile::Agentic => &self.agentic,
            WriteProfile::Code => &self.code,
            WriteProfile::NoBash => &[],
        }
    }
}

/// `[sandbox]` of `nucleus.toml`.
#[derive(Debug, Clone, Deserialize, Serialize, PartialEq)]
#[serde(default, deny_unknown_fields)]
pub struct SandboxConfig {
    /// Render an interactive profile for the operator's own sessions.
    pub interactive_enabled: bool,
    /// Nucleus sessions run sandboxed with their profile's lists. Off by
    /// default; while off they are started with `sandbox.enabled: false`.
    pub enabled: bool,
    /// `sandbox.failIfUnavailable`: Claude Code exits at start instead of
    /// running commands unsandboxed when the sandbox cannot start.
    pub fail_if_unavailable: bool,
    /// `sandbox.allowUnsandboxedCommands` for Nucleus sessions. False: a
    /// command the sandbox blocks cannot be retried outside it, and the
    /// sandbox is admin-required (repository settings cannot loosen it).
    pub allow_unsandboxed_commands: bool,
    /// Exact package registry hosts allowed to Nucleus sessions in swarm mode.
    pub swarm_build_domains: Vec<String>,
    /// The same for the operator's interactive sessions. True during the
    /// trial week: a blocked command can still be retried after the
    /// permission flow, and the violation is recorded either way.
    pub interactive_allow_unsandboxed_commands: bool,
    /// Build tool folders (the cargo and rustup homes, the npm cache, the
    /// sccache cache) for the `interactive` and `code` profiles. The folders
    /// named by `CARGO_HOME`, `RUSTUP_HOME`, `CARGO_TARGET_DIR`,
    /// `SCCACHE_DIR` and `npm_config_cache` in the environment of the
    /// process that renders the settings are added to them
    /// ([`Paths::tool_dirs`]).
    pub toolchain_write: Vec<String>,
    /// The npm global prefix (`npm prefix -g`) for the `interactive`
    /// profile: its `lib/node_modules`, `bin` and `share/man` folders become
    /// writable. It must be a folder below the home folder; a system prefix
    /// (`/usr/local`, `/opt/homebrew`) is refused, because writing its `bin`
    /// would let a sandboxed command replace programs that run unsandboxed
    /// later. Empty: global installs are not part of the sandboxed workflow.
    pub npm_prefix: String,
    pub extra_write: ExtraWrite,
    /// Extra `denyWrite` entries for every profile.
    pub extra_deny: Vec<String>,
    /// The user-level fallback (ADR-041 open question 6): the installer
    /// puts `sandbox.enabled: true`, `failIfUnavailable: true`, the
    /// interactive `allowUnsandboxedCommands` value and the `denyWrite` list
    /// every profile has into the user settings file, so a session that no
    /// launcher gives `--settings` (a deep link, the desktop app, an IDE
    /// extension, bash) runs sandboxed to its working folder and the temp
    /// folder. On by default; `false` makes the installer remove it.
    pub user_fallback: bool,
    /// Top-level entries of the workspace the `agentic` profile may write
    /// besides `memory/` and `.nucleus/` (ADR-041 open question 7). Every
    /// other entry of the workspace root (the source folders, `target/`,
    /// `.git`, `generations/`, …) is in that profile's `denyWrite`. Names
    /// only (`news`), no path.
    pub agentic_workspace_write: Vec<String>,
}

impl Default for SandboxConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            interactive_enabled: true,
            swarm_build_domains: Vec::new(),
            fail_if_unavailable: true,
            allow_unsandboxed_commands: false,
            interactive_allow_unsandboxed_commands: true,
            toolchain_write: default_toolchain_write(),
            npm_prefix: String::new(),
            extra_write: ExtraWrite::default(),
            extra_deny: Vec::new(),
            user_fallback: true,
            agentic_workspace_write: Vec::new(),
        }
    }
}

/// The cargo and rustup homes, the npm cache and sccache's cache folder.
pub fn default_toolchain_write() -> Vec<String> {
    let sccache = if cfg!(target_os = "macos") { "~/Library/Caches/Mozilla.sccache" } else { "~/.cache/sccache" };
    ["~/.cargo", "~/.rustup", "~/.npm", sccache].iter().map(|s| s.to_string()).collect()
}

/// The machine paths the lists are built from.
#[derive(Debug, Clone, PartialEq)]
pub struct Paths {
    pub home: PathBuf,
    pub workspace_root: PathBuf,
    /// `[obsidian] vault_path`, expanded.
    pub vault: Option<PathBuf>,
    /// `NUCLEUS_TIER2_DIR`.
    pub tier2: Option<PathBuf>,
    /// The delete guard's token store (ADR-041 layer 1), resolved as the
    /// guard resolves it.
    pub delete_guard_state: PathBuf,
    /// Build tool folders named in the environment ([`TOOL_DIR_VARS`]),
    /// each with the variable it came from.
    pub tool_dirs: Vec<(String, PathBuf)>,
    /// ADR-040's protected files for the effective `[approvals]` settings
    /// (`crate::approvals::seal::Protected`): the TOTP secret and its
    /// sidecars wherever `totp_secret_file` points, the hook folder, the
    /// key, the seal and the approved copies.
    pub protected: Vec<PathBuf>,
    /// Review DA-1: the folders of the approvals secrets, denied to Claude
    /// Code's own file tools (Read, Grep, Glob) in every session Nucleus
    /// starts.
    pub secret_dirs: Vec<PathBuf>,
}

/// Environment variables that move a build tool's folder away from its
/// default, and so add a write location for the `interactive` and `code`
/// profiles.
pub const TOOL_DIR_VARS: [&str; 6] =
    ["CARGO_HOME", "RUSTUP_HOME", "CARGO_TARGET_DIR", "SCCACHE_DIR", "npm_config_cache", "NPM_CONFIG_CACHE"];

/// Where the installer writes the interactive settings object, relative to
/// the home folder. It is under `~/.config/nucleus`, which every profile's
/// `denyWrite` holds and ADR-040's hook protects.
pub const INTERACTIVE_SETTINGS_FILE: &str = ".config/nucleus/sandbox/interactive.json";

impl Paths {
    /// Paths for this process: `$HOME`, and the delete guard's state folder
    /// from `NUCLEUS_DELETE_GUARD_STATE`, else `$XDG_STATE_HOME`, else
    /// `~/.local/state` (the order of `delete_guard::tokens::default_dir`).
    pub fn from_env(workspace_root: &Path, vault: Option<PathBuf>, tier2: Option<PathBuf>) -> Result<Paths> {
        let home = std::env::var_os("HOME").filter(|h| !h.is_empty()).map(PathBuf::from).context("HOME is not set")?;
        let state = |var: &str| std::env::var_os(var).filter(|v| !v.is_empty()).map(PathBuf::from);
        let delete_guard_state = crate::instance::claude_config_dir(workspace_root, None)
            .map(|dir| dir.join("delete-guard-state"))
            .or_else(|| state("NUCLEUS_DELETE_GUARD_STATE"))
            .or_else(|| state("XDG_STATE_HOME").map(|x| x.join("nucleus/delete-guard")))
            .unwrap_or_else(|| home.join(".local/state/nucleus/delete-guard"));
        let tool_dirs = TOOL_DIR_VARS.iter().filter_map(|v| state(v).map(|p| (v.to_string(), p))).collect();
        Ok(Paths::new(home, workspace_root.to_path_buf(), vault, tier2, delete_guard_state)?.with_tool_dirs(tool_dirs))
    }

    /// The build tool folders from the environment (see [`TOOL_DIR_VARS`]).
    /// A relative one is kept and refused by [`Sandbox::new`].
    pub fn with_tool_dirs(mut self, dirs: Vec<(String, PathBuf)>) -> Paths {
        self.tool_dirs = dirs;
        self
    }

    /// ADR-040's protected files for `approvals` (the effective settings,
    /// seal overlay applied).
    pub fn with_approvals(mut self, ws: &Path, approvals: &crate::config::ApprovalsConfig) -> Paths {
        let p = crate::approvals::seal::Protected::for_workspace(ws, approvals);
        let mut v = p.no_write;
        v.extend(p.no_read);
        self.protected = v;
        self.secret_dirs = p.secret_dirs;
        self
    }

    pub fn new(
        home: PathBuf,
        workspace_root: PathBuf,
        vault: Option<PathBuf>,
        tier2: Option<PathBuf>,
        delete_guard_state: PathBuf,
    ) -> Result<Paths> {
        for (what, p) in [("HOME", Some(&home)), ("the workspace root", Some(&workspace_root)), ("the vault path", vault.as_ref()), ("NUCLEUS_TIER2_DIR", tier2.as_ref()), ("the delete guard state folder", Some(&delete_guard_state))] {
            if let Some(p) = p {
                if !p.is_absolute() {
                    bail!("sandbox: {what} must be an absolute path, got {}", p.display());
                }
            }
        }
        Ok(Paths { home, workspace_root, vault, tier2, delete_guard_state, tool_dirs: Vec::new(), protected: Vec::new(), secret_dirs: Vec::new() })
    }
}

/// A profile's two lists, in the form Claude Code reads (absolute paths
/// and `~/` paths), without duplicates, in a stable order.
#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct WriteLists {
    #[serde(rename = "allowWrite")]
    pub allow_write: Vec<String>,
    #[serde(rename = "denyWrite")]
    pub deny_write: Vec<String>,
}

pub(crate) fn require_swarm_sandbox(config: &SandboxConfig) -> Result<()> {
    anyhow::ensure!(config.enabled, "swarm-session-sandbox-required: set [sandbox] enabled = true");
    for domain in &config.swarm_build_domains {
        let exact_dns_name = domain.len() <= 253 && domain.rsplit_once('.').is_some_and(|(_, tld)| tld.bytes().any(|b| b.is_ascii_alphabetic())) &&
            domain.split('.').all(|label| !label.is_empty() && label.len() <= 63
                && label.as_bytes()[0].is_ascii_alphanumeric()
                && label.as_bytes()[label.len() - 1].is_ascii_alphanumeric()
                && label.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-'));
        anyhow::ensure!(exact_dns_name && domain.parse::<std::net::IpAddr>().is_err(),
            "swarm-session-registry-domain: expected an exact DNS host, got {domain:?}");
    }
    Ok(())
}

fn check_swarm_policy_value(value: &serde_json::Value, registry_domains: &[String]) -> Result<()> {
    use serde_json::Value;
    anyhow::ensure!(value.is_object(), "Claude settings must be an object");
    let enabled = |path: &str| value.pointer(path).is_some_and(|v| v != &Value::Bool(false));
    let populated = |path: &str| value.pointer(path).is_some_and(|v| !v.as_array().is_some_and(Vec::is_empty));
    anyhow::ensure!(value.pointer("/env/CLAUDE_CODE_EXPERIMENTAL_AGENT_TEAMS").is_none_or(|v| v.as_str() == Some("0")),
        "Claude settings can launch independent agent team sessions");
    anyhow::ensure!(!enabled("/disableAllHooks") && !enabled("/allowManagedHooksOnly"),
        "Claude settings disable the installed approval and connector hook");
    anyhow::ensure!(!populated("/sandbox/excludedCommands") && !enabled("/sandbox/allowUnsandboxedCommands")
        && !enabled("/sandbox/allowAppleEvents") && !enabled("/sandbox/allowNestedUserNamespaces")
        && !enabled("/sandbox/enableWeakerNestedSandbox") && !enabled("/sandbox/enableWeakerNetworkIsolation")
        && !enabled("/sandbox/filesystem/disabled")
        && value.pointer("/sandbox/enabled") != Some(&Value::Bool(false))
        && value.pointer("/sandbox/failIfUnavailable") != Some(&Value::Bool(false)),
        "Claude settings permit tool execution outside the required sandbox");
    anyhow::ensure!(!enabled("/sandbox/network/allowAllUnixSockets")
        && !populated("/sandbox/network/allowUnixSockets") && !populated("/sandbox/network/allowMachLookup")
        && !enabled("/sandbox/network/allowLocalBinding")
        && value.pointer("/sandbox/network/strictAllowlist") != Some(&Value::Bool(false))
        && value.pointer("/sandbox/network/httpProxyPort").is_none() && value.pointer("/sandbox/network/socksProxyPort").is_none(),
        "Claude settings open an additional network or IPC path");
    anyhow::ensure!(!populated("/sandbox/filesystem/allowRead"),
        "Claude settings can reopen a protected IPC path");
    if let Some(domains) = value.pointer("/sandbox/network/allowedDomains") {
        anyhow::ensure!(domains.as_array().is_some_and(|domains| domains.iter().all(|d|
            d.as_str().is_some_and(|d| registry_domains.iter().any(|registry| registry.eq_ignore_ascii_case(d))))),
            "Claude settings add a host outside the configured package registries");
    }
    if let Some(rules) = value.pointer("/permissions/allow").and_then(Value::as_array) {
        anyhow::ensure!(!rules.iter().filter_map(Value::as_str).any(|r| r.starts_with("WebFetch(")),
            "Claude settings include a WebFetch domain rule that can widen the sandbox");
    }
    Ok(())
}

/// Runtime IPC directories and socket paths which are outside the session
/// sandbox. Preserve both the configured spelling and its resolved alias.
fn swarm_ipc_paths(workspace: &Path) -> Vec<String> {
    let uid = crate::node::signer::current_uid();
    let runtime = format!("/run/user/{uid}");
    let mut paths = vec![
        PathBuf::from(format!("/tmp/tmux-{uid}")),
        PathBuf::from(format!("/private/tmp/tmux-{uid}")),
        PathBuf::from("/run/tmux"),
        PathBuf::from("/var/run/tmux"),
        PathBuf::from("/tmp/ssh-*"),
        PathBuf::from("/private/tmp/ssh-*"),
        PathBuf::from("/tmp/.docker"),
        PathBuf::from(&runtime),
        PathBuf::from(format!("/var{runtime}")),
        PathBuf::from("/run/docker.sock"),
        PathBuf::from("/var/run/docker.sock"),
        PathBuf::from("/run/podman"),
        PathBuf::from("/var/run/podman"),
        PathBuf::from("/run/containerd"),
        PathBuf::from("/var/run/containerd"),
        PathBuf::from("/run/crio"),
        PathBuf::from("/var/run/crio"),
        PathBuf::from("/run/dbus"),
        PathBuf::from("/var/run/dbus"),
        PathBuf::from(crate::broker::client::DEFAULT_SOCKET),
        crate::instance::broker_socket_of_this_process(),
    ];
    let prefix = crate::instance::instance_prefix(workspace);
    if let Some(prefix) = prefix.as_deref() {
        paths.push(crate::instance::tmux_tmpdir(prefix));
        paths.push(crate::instance::broker_socket(prefix));
    }
    let names = crate::instance_names::names_for(prefix.as_deref(), crate::instance_names::Os::this());
    for socket in [Path::new(crate::broker::client::DEFAULT_SOCKET), Path::new(&names.signer_socket)] {
        if let Some(dir) = socket.parent() {
            paths.push(dir.to_path_buf());
        }
    }
    for key in ["TMUX_TMPDIR", "SSH_AUTH_SOCK", "XDG_RUNTIME_DIR"] {
        if let Some(path) = std::env::var_os(key).map(PathBuf::from).filter(|p| p.is_absolute()) {
            // TMUX_TMPDIR may be a general-purpose temp directory.
            paths.push(if key == "TMUX_TMPDIR" { path.join(format!("tmux-{uid}")) } else { path });
        }
    }
    if let Ok(tmux) = std::env::var("TMUX") {
        if let Some(path) = tmux.split(',').next().map(PathBuf::from).filter(|p| p.is_absolute()) {
            paths.push(path);
        }
    }
    for (key, scheme) in [
        ("DOCKER_HOST", "unix://"),
        ("CONTAINER_HOST", "unix://"),
        ("CONTAINERD_ADDRESS", "unix://"),
        ("DBUS_SESSION_BUS_ADDRESS", "unix:path="),
        ("DBUS_SYSTEM_BUS_ADDRESS", "unix:path="),
    ] {
        if let Ok(value) = std::env::var(key) {
            for address in value.split(';') {
                if let Some(path) = address.strip_prefix(scheme).and_then(|p| p.split(',').next()).map(PathBuf::from).filter(|p| p.is_absolute()) {
                    paths.push(path);
                }
            }
        }
    }
    let aliases = paths.iter().filter_map(|p| p.canonicalize().ok()).collect::<Vec<_>>();
    paths.extend(aliases);
    dedup(paths.iter().map(|p| path_str(p)).collect())
}

/// The configuration and the paths: everything a session's settings come
/// from. `Default` is the state without a configuration: off, no lists.
#[derive(Debug, Clone, Default)]
pub struct Sandbox {
    pub config: SandboxConfig,
    pub paths: Option<Paths>,
    swarm_network: bool,
}

/// `{"sandbox":{"enabled":false}}`, the settings of every Nucleus session
/// while the switch is off. The WhatsApp sessions use the same text
/// (`messaging/whatsapp/src/sandbox.ts`).
pub const OFF_SETTINGS: &str = r#"{"sandbox":{"enabled":false}}"#;

impl Sandbox {
    pub(crate) fn with_swarm_network(mut self, enabled: bool) -> Result<Self> {
        if enabled {
            require_swarm_sandbox(&self.config)?;
            anyhow::ensure!(self.paths.is_some(), "swarm-session-sandbox-unavailable");
        }
        self.swarm_network = enabled;
        Ok(self)
    }

    /// User and administrator settings may merge network lists into CLI
    /// settings. Refuse known wider policy before invoking Claude Code.
    pub(crate) fn check_swarm_claude_policy(&self, claude_dir: &Path) -> Result<()> {
        if !self.swarm_network {
            return Ok(());
        }
        let managed = Path::new(if cfg!(target_os = "macos") {
            "/Library/Application Support/ClaudeCode"
        } else {
            "/etc/claude-code"
        });
        let mut paths = vec![claude_dir.join("settings.json"), managed.join("managed-settings.json")];
        let dropins = managed.join("managed-settings.d");
        match std::fs::read_dir(&dropins) {
            Ok(entries) => for entry in entries {
                let path = entry?.path();
                if path.extension().is_some_and(|ext| ext == "json") {
                    paths.push(path);
                }
            },
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e).context("swarm-session-policy: reading managed settings"),
        }
        for path in paths {
            let raw = match std::fs::read_to_string(&path) {
                Ok(raw) => raw,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
                Err(e) => return Err(e).with_context(|| format!("swarm-session-policy: reading {}", path.display())),
            };
            let value = serde_json::from_str::<serde_json::Value>(&raw)
                .with_context(|| format!("swarm-session-policy: parsing {}", path.display()))?;
            check_swarm_policy_value(&value, &self.config.swarm_build_domains)
                .with_context(|| format!("swarm-session-policy: {}", path.display()))?;
        }
        Ok(())
    }

    pub(crate) fn has_swarm_network(&self) -> bool {
        self.swarm_network
    }

    /// Checks every configured entry against `paths`.
    pub fn new(config: SandboxConfig, paths: Paths) -> Result<Sandbox> {
        let s = Sandbox { config, paths: Some(paths), swarm_network: false };
        s.validate()?;
        Ok(s)
    }

    /// The sandbox of [`crate::config::Settings::load`]. With `[sandbox]
    /// enabled` an error (a bad entry, no `HOME`) fails the load: no session
    /// may start without its lists. With the switch off it is logged and the
    /// sandbox stays off without lists, so a mistake in the table does not
    /// stop services that do not use it; `nucleus sandbox` still reports it.
    pub fn for_settings(
        config: SandboxConfig,
        workspace_root: &Path,
        vault: PathBuf,
        tier2: PathBuf,
        approvals: &crate::config::ApprovalsConfig,
    ) -> Result<Sandbox> {
        Self::lenient(config, workspace_root, Some(vault), Some(tier2), approvals)
    }

    /// [`Self::for_settings`] with optional vault and Tier-2 paths.
    fn lenient(
        config: SandboxConfig,
        workspace_root: &Path,
        vault: Option<PathBuf>,
        tier2: Option<PathBuf>,
        approvals: &crate::config::ApprovalsConfig,
    ) -> Result<Sandbox> {
        let enabled = config.enabled;
        let built = Paths::from_env(workspace_root, vault, tier2)
            .map(|p| p.with_approvals(workspace_root, approvals))
            .and_then(|paths| Sandbox::new(config.clone(), paths))
            .context("loading nucleus.toml [sandbox]");
        match built {
            Ok(s) => Ok(s),
            Err(e) if !enabled => {
                tracing::warn!(err = %format!("{e:#}"), "[sandbox] is invalid; Nucleus sessions keep the sandbox off");
                Ok(Sandbox { config, paths: None, swarm_network: false })
            }
            Err(e) => Err(e),
        }
    }

    /// The sandbox for a `nucleus` command without the full settings: reads
    /// `[sandbox]` and `[obsidian] vault_path` from
    /// `<workspace_root>/nucleus.toml`, the effective `[approvals]`
    /// (`crate::config::load_approvals`), and `NUCLEUS_TIER2_DIR` from the
    /// environment. A missing file gives the defaults.
    pub fn load_for_workspace(workspace_root: &Path) -> Result<Sandbox> {
        let (config, vault, tier2, approvals, swarm) = Self::read_workspace(workspace_root)?;
        Sandbox::new(config, Paths::from_env(workspace_root, vault, tier2)?.with_approvals(workspace_root, &approvals))?
            .with_swarm_network(swarm)
    }

    /// The sandbox a session spawned by another program gets (`nucleus
    /// sandbox settings --profile <bot profile>`, the WhatsApp sessions):
    /// the rule of [`Self::for_settings`]. A `nucleus.toml` that is not
    /// valid TOML, or an invalid `[sandbox]` with the switch on, is an
    /// error; an invalid table with the switch off gives the off settings.
    pub fn load_for_spawn(workspace_root: &Path) -> Result<Sandbox> {
        let (config, vault, tier2, approvals, swarm) = Self::read_workspace(workspace_root)?;
        Self::lenient(config, workspace_root, vault, tier2, &approvals)?
            .with_swarm_network(swarm)
    }

    #[allow(clippy::type_complexity)]
    fn read_workspace(
        workspace_root: &Path,
    ) -> Result<(SandboxConfig, Option<PathBuf>, Option<PathBuf>, crate::config::ApprovalsConfig, bool)> {
        #[derive(Deserialize, Default)]
        struct Obsidian {
            #[serde(default)]
            vault_path: Option<String>,
        }
        #[derive(Deserialize, Default)]
        struct Swarm {
            #[serde(default)]
            enabled: bool,
        }
        #[derive(Deserialize, Default)]
        struct Partial {
            #[serde(default)]
            sandbox: SandboxConfig,
            #[serde(default)]
            obsidian: Obsidian,
            #[serde(default)]
            swarm: Swarm,
        }
        let path = workspace_root.join("nucleus.toml");
        let partial: Partial = match std::fs::read_to_string(&path) {
            Ok(text) => toml::from_str(&text).with_context(|| format!("reading {}", path.display()))?,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Partial::default(),
            Err(e) => return Err(e).with_context(|| format!("reading {}", path.display())),
        };
        let vault = partial.obsidian.vault_path.as_deref().map(crate::config::expand_home);
        let tier2 = std::env::var_os("NUCLEUS_TIER2_DIR").filter(|v| !v.is_empty()).map(PathBuf::from);
        let approvals = crate::config::load_approvals(workspace_root);
        Ok((partial.sandbox, vault, tier2, approvals, partial.swarm.enabled))
    }

    fn validate(&self) -> Result<()> {
        let Some(paths) = &self.paths else { return Ok(()) };
        let c = &self.config;
        // Values that would turn the sandbox off or let a command leave it
        // are refused, not obeyed: the keys exist so that a configuration
        // that names them is read, and only their safe value is accepted.
        if !c.fail_if_unavailable {
            bail!("[sandbox] fail_if_unavailable = false is refused: a session whose sandbox cannot start would run its commands unsandboxed");
        }
        if c.allow_unsandboxed_commands {
            bail!("[sandbox] allow_unsandboxed_commands = true is refused: a Nucleus session could run a blocked command outside the sandbox");
        }
        let mut entries: Vec<(&str, &String)> = Vec::new();
        entries.extend(c.toolchain_write.iter().map(|e| ("toolchain_write", e)));
        if !c.npm_prefix.is_empty() {
            check_entry(&c.npm_prefix, &paths.home).with_context(|| format!("[sandbox] npm_prefix: {:?}", c.npm_prefix))?;
            let prefix = expand_entry(&c.npm_prefix, &paths.home);
            if !prefix.starts_with(&paths.home) || prefix == paths.home || c.npm_prefix.ends_with("/**") {
                bail!(
                    "[sandbox] npm_prefix: {:?} must be a folder below the home folder (`npm config set prefix ~/.npm-global`); \
                     a system prefix stays outside the sandboxed workflow",
                    c.npm_prefix
                );
            }
        }
        for (var, dir) in &paths.tool_dirs {
            let e = path_str(dir);
            check_entry(&e, &paths.home).with_context(|| format!("environment {var}={e:?}"))?;
        }
        for p in WriteProfile::ALL {
            entries.extend(c.extra_write.for_profile(p).iter().map(|e| ("extra_write", e)));
        }
        for (key, e) in &entries {
            check_entry(e, &paths.home).with_context(|| format!("[sandbox] {key}: {e:?}"))?;
        }
        for e in &c.extra_deny {
            check_syntax(e).with_context(|| format!("[sandbox] extra_deny: {e:?}"))?;
        }
        for e in &c.agentic_workspace_write {
            if e.is_empty() || e == "." || e == ".." || e.contains(['/', '\\', '*', '?', '[']) {
                bail!("[sandbox] agentic_workspace_write: {e:?} must be the name of one entry of the workspace root, without a path or wildcard");
            }
            if AGENTIC_DENIED_ROOT_NAMES.contains(&e.as_str())
                || e == "memory"
                || e == crate::skills::PRIVATE_DIR
                || e == crate::instance::CLAUDE_CONFIG_DIR_NAME
            {
                bail!("[sandbox] agentic_workspace_write: {e:?} is a name tools load or run, or Nucleus state; it stays denied to agentic sessions");
            }
        }
        // Review M4, M5: an agentic `allowWrite` entry inside a name that
        // stays denied would have no effect; refuse it instead.
        let ws = &paths.workspace_root;
        for e in c.extra_write.for_profile(WriteProfile::Agentic) {
            let p = expand_entry(e, &paths.home);
            if let Some(n) = AGENTIC_DENIED_ROOT_NAMES
                .iter()
                .chain(std::iter::once(&crate::instance::CLAUDE_CONFIG_DIR_NAME))
                .find(|n| p.starts_with(ws.join(n)))
            {
                bail!("[sandbox] extra_write.agentic: {e:?} is inside {n:?}, which stays denied to agentic sessions");
            }
            if p == *ws {
                bail!("[sandbox] extra_write.agentic: {e:?} is the workspace itself; name its entries in agentic_workspace_write");
            }
        }
        Ok(())
    }

    /// The lists of `profile`. Empty without paths.
    pub fn lists(&self, profile: WriteProfile) -> WriteLists {
        let Some(paths) = &self.paths else { return WriteLists::default() };
        let c = &self.config;
        let ws = &paths.workspace_root;
        let mut allow: Vec<String> = Vec::new();
        let nucleus_state = |allow: &mut Vec<String>| {
            allow.push(path_str(&ws.join("memory")));
            allow.push(path_str(&crate::skills::private_dir(ws)));
            if let Some(v) = &paths.vault {
                allow.push(path_str(v));
            }
            if let Some(t) = &paths.tier2 {
                allow.push(path_str(t));
            }
        };
        match profile {
            WriteProfile::Interactive => {
                nucleus_state(&mut allow);
                allow.extend(self.build_dirs(paths));
                allow.extend(self.npm_prefix_dirs(paths));
            }
            WriteProfile::Agentic => {
                // The explicit list (review M7): `memory/`, the private
                // tree's entries in AGENTIC_PRIVATE_WRITE, the vault and
                // Tier-2 memory.
                allow.push(path_str(&ws.join("memory")));
                let private = crate::skills::private_dir(ws);
                allow.extend(AGENTIC_PRIVATE_WRITE.iter().map(|n| path_str(&private.join(n))));
                if let Some(v) = &paths.vault {
                    allow.push(path_str(v));
                }
                if let Some(t) = &paths.tier2 {
                    allow.push(path_str(t));
                }
            }
            WriteProfile::Code => allow.extend(self.build_dirs(paths)),
            WriteProfile::Utility | WriteProfile::NoBash => {}
        }
        allow.extend(c.extra_write.for_profile(profile).iter().cloned());
        let mut deny = self.deny_entries(paths);
        deny.extend(Self::forbidden_trees(paths, profile).iter().map(|p| path_str(p)));
        if profile == WriteProfile::Agentic {
            deny.extend(self.agentic_workspace_denies(paths, &allow).iter().map(|p| path_str(p)));
        }
        WriteLists { allow_write: dedup(allow), deny_write: dedup(deny) }
    }

    /// `toolchain_write` and the build tool folders of the environment.
    fn build_dirs(&self, paths: &Paths) -> Vec<String> {
        let mut v = self.config.toolchain_write.clone();
        v.extend(paths.tool_dirs.iter().map(|(_, p)| path_str(p)));
        v
    }

    /// The folders an `npm install -g` writes below `npm_prefix`.
    fn npm_prefix_dirs(&self, paths: &Paths) -> Vec<String> {
        if self.config.npm_prefix.is_empty() {
            return Vec::new();
        }
        let prefix = expand_entry(&self.config.npm_prefix, &paths.home);
        ["lib/node_modules", "bin", "share/man"].iter().map(|s| path_str(&prefix.join(s))).collect()
    }

    /// The Nucleus state a profile must not write, denied whole. Claude Code
    /// makes the working folder and every `--add-dir` folder writable
    /// whatever `allowWrite` says, and these sessions start in the
    /// workspace (utility sessions) or get the vault and `.nucleus/` added
    /// to read skills and notes; a `denyWrite` entry takes precedence over
    /// both. The `code` worker's working folder is its clone under `[work]
    /// clones_dir`, outside all of these.
    pub fn forbidden_trees(paths: &Paths, profile: WriteProfile) -> Vec<PathBuf> {
        match profile {
            WriteProfile::Interactive | WriteProfile::Agentic => Vec::new(),
            WriteProfile::Utility | WriteProfile::Code | WriteProfile::NoBash => {
                let mut v = vec![paths.workspace_root.clone(), crate::skills::private_dir(&paths.workspace_root)];
                v.extend(paths.vault.iter().cloned());
                v.extend(paths.tier2.iter().cloned());
                v
            }
        }
    }

    /// What an `agentic` session must not write in the workspace (ADR-041
    /// open question 7, fix round M4, M5, M7). Claude Code makes the
    /// working folder (the workspace) and every `--add-dir` folder
    /// (`.nucleus/`) writable whatever the lists say, and a deny takes
    /// precedence, so a deny of the workspace would also deny `memory/`.
    /// The writable part is therefore an explicit list, and everything
    /// else that exists is denied:
    ///
    /// - every entry of the workspace root except `memory/`, `.nucleus/` and
    ///   the names in `agentic_workspace_write`;
    /// - every name of [`AGENTIC_DENIED_ROOT_NAMES`], whether or not it
    ///   exists, so a session cannot create one;
    /// - for an `allowWrite` path inside the workspace (`ws/a/b`), only that
    ///   path is exempt: every other entry of `ws/a` is denied (review M5);
    /// - every entry of `.nucleus/` except [`AGENTIC_PRIVATE_WRITE`], and
    ///   `.nucleus/.claude` whether or not it exists.
    ///
    /// The folders are read at each render (each spawn). Claude Code's
    /// lists cannot deny a name that is not known at the spawn without
    /// denying the folder, so a new entry with another name can still be
    /// created in the workspace root, in `.nucleus/` and in a folder on the
    /// way to an `allowWrite` path; no tool loads such a name. A folder that
    /// cannot be read is denied whole (the workspace: also `memory/`), so
    /// the session's writes fail where they would otherwise reach the
    /// source. A workspace that does not exist gives nothing.
    fn agentic_workspace_denies(&self, paths: &Paths, allow: &[String]) -> Vec<PathBuf> {
        let ws = &paths.workspace_root;
        let private = crate::skills::private_dir(ws);
        let mut keep: Vec<std::ffi::OsString> = vec!["memory".into(), crate::skills::PRIVATE_DIR.into()];
        keep.extend(self.config.agentic_workspace_write.iter().map(std::ffi::OsString::from));
        let allowed: Vec<PathBuf> = allow.iter().map(|e| expand_entry(e.trim_end_matches("/**"), &paths.home)).collect();
        if let Err(e) = std::fs::metadata(ws) {
            if e.kind() == std::io::ErrorKind::NotFound {
                return Vec::new();
            }
        }
        let mut out = Vec::new();
        if deny_except(ws, &|n| keep.iter().any(|k| k == n), &allowed, &mut out).is_err() {
            tracing::warn!(workspace = %ws.display(), "sandbox: the workspace cannot be read; agentic sessions get it denied whole");
            return vec![ws.clone()];
        }
        out.extend(AGENTIC_DENIED_ROOT_NAMES.iter().map(|n| ws.join(n)));
        // ADR-049 package 2 fix round, P2-09: a test instance's own Claude
        // folder (CLAUDE_CONFIG_DIR of its sessions), whether or not it
        // exists yet: settings, hooks, login and trust state.
        if crate::instance::marked_test(ws) {
            out.push(ws.join(crate::instance::CLAUDE_CONFIG_DIR_NAME));
        }
        if private.is_dir() && deny_except(&private, &|n| AGENTIC_PRIVATE_WRITE.iter().any(|k| std::ffi::OsStr::new(k) == n), &allowed, &mut out).is_err() {
            out.push(private.clone());
        }
        out.push(private.join(".claude"));
        out.sort();
        out.dedup();
        out
    }

    /// The `denyWrite` list, the same for every profile: files whose change
    /// would undo a protection or run code outside the sandbox later.
    fn deny_entries(&self, paths: &Paths) -> Vec<String> {
        let home = &paths.home;
        let ws = &paths.workspace_root;
        let mut deny: Vec<PathBuf> = vec![
            // Claude Code settings: the hooks of ADR-040 and ADR-041 and this
            // sandbox's own settings.
            home.join(".claude/settings.json"),
            home.join(".claude/settings.local.json"),
            ws.join(".claude/settings.json"),
            ws.join(".claude/settings.local.json"),
            // ADR-040 key, seal and approved copies, and the delete guard's
            // configuration (all under ~/.config/nucleus).
            home.join(".config/nucleus"),
            // The delete guard's token store and the installed hooks.
            paths.delete_guard_state.clone(),
            home.join(".local/share/nucleus/hooks"),
            // ADR-040's store and the shared authorization epoch.
            ws.join(crate::approvals::APPROVALS_DB_PATH),
            ws.join(format!("{}-wal", crate::approvals::APPROVALS_DB_PATH)),
            ws.join(format!("{}-shm", crate::approvals::APPROVALS_DB_PATH)),
            ws.join(format!("{}-journal", crate::approvals::APPROVALS_DB_PATH)),
            ws.join(crate::authz_epoch::EPOCH_PATH),
            // The commands reminders may run outside the sandbox (review M7).
            ws.join(REMINDER_COMMANDS_DB_PATH),
            ws.join(format!("{REMINDER_COMMANDS_DB_PATH}-wal")),
            ws.join(format!("{REMINDER_COMMANDS_DB_PATH}-shm")),
            ws.join(format!("{REMINDER_COMMANDS_DB_PATH}-journal")),
            // The runner processes' private folders (review C3-03).
            ws.join(RUNNER_PRIVATE_DIR),
            // The takeover half's per-machine state (ADR-049 S2): the stored
            // decider answer, the reporter's record, a promise, the job
            // runs. A session that could write it could change a node's
            // permit or self-check.
            ws.join(crate::swarm::SWARM_DIR),
            // Its clone and candidate record (review L4): the signer trusts
            // the recorded candidates.
            ws.join(crate::swarm::store::DB_PATH),
            ws.join(format!("{}-wal", crate::swarm::store::DB_PATH)),
            ws.join(format!("{}-shm", crate::swarm::store::DB_PATH)),
            ws.join(format!("{}-journal", crate::swarm::store::DB_PATH)),
            // The workspace configuration (ADR-040 refuses writes to it until
            // the settings are sealed).
            ws.join("nucleus.toml"),
            ws.join(".env"),
            // The machine-wide commit guard and git's global configuration:
            // git runs hooks and configured programs from them outside the
            // sandbox.
            home.join(".config/commit-guard"),
            home.join(".config/git"),
            home.join(".gitconfig"),
        ];
        // ADR-040's own list for the effective settings: the TOTP secret and
        // its sidecars wherever `totp_secret_file` points.
        deny.extend(paths.protected.iter().cloned());
        // ADR-049 package 2 fix round, P2-09: a test instance's own Claude
        // folder holds its sessions' settings, hooks, login and trust state;
        // no profile may change them (named whether or not they exist).
        if crate::instance::marked_test(ws) {
            let c = ws.join(crate::instance::CLAUDE_CONFIG_DIR_NAME);
            for n in ["settings.json", "settings.local.json", "hooks", ".credentials.json", ".claude.json", "sandbox-interactive.json", "delete-guard.toml"] {
                deny.push(c.join(n));
            }
        }
        if self.swarm_network {
            deny.push(ws.join(crate::session_index::SESSION_STARTS));
            deny.push(crate::instance::claude_projects_dir(ws).join(crate::session_index::PROJECT_MACHINES));
        }
        // The hooks and configuration of every git repository a profile can
        // write into: the operator's git commands run them unsandboxed.
        let mut repos = vec![ws.clone(), crate::skills::private_dir(ws)];
        repos.extend(paths.vault.iter().cloned());
        let private = crate::skills::private_dir(ws);
        for r in repos {
            if r == private {
                // Review C10R-2: the whole .git of the private tree (Nucleus
                // runs git there with the operator's rights).
                deny.push(r.join(".git"));
            } else if r.join(".git").is_dir() {
                deny.push(r.join(".git/hooks"));
                deny.push(r.join(".git/config"));
            }
        }
        let mut out: Vec<String> = deny.iter().map(|p| path_str(p)).collect();
        out.extend(self.config.extra_deny.iter().cloned());
        out
    }

    /// The `sandbox` settings object for `profile`. A bot profile while the
    /// switch is off, or without paths, gives `{"enabled": false}`.
    pub fn settings_value(&self, profile: WriteProfile) -> serde_json::Value {
        let mut v = self.sandbox_value(profile);
        // Review DA-1: Claude Code's own file tools never read the folders of
        // the approvals secrets, sandbox on or off (a `Read` rule also
        // applies to Grep and Glob; `//` makes the path absolute).
        let deny: Vec<String> = self.paths.iter().flat_map(|p| p.secret_dirs.iter()).map(|d| format!("Read(/{}/**)", d.display())).collect();
        if !deny.is_empty() {
            v["permissions"] = serde_json::json!({ "deny": dedup(deny) });
        }
        v
    }

    fn sandbox_value(&self, profile: WriteProfile) -> serde_json::Value {
        let secret_dirs: Vec<_> = self.paths.iter().flat_map(|paths| paths.secret_dirs.iter()).map(|dir| path_str(dir)).collect();
        let protect_secrets = profile.is_bot() && !secret_dirs.is_empty();
        let enabled = if profile.is_bot() {
            // 2026-12-05: the operator's switch decides. Forcing the sandbox
            // on whenever a secrets folder exists kept it on with `[sandbox]
            // enabled = false` and cut the WhatsApp session off from Orca and
            // tmux.
            let _ = protect_secrets;
            self.config.enabled
        } else {
            self.config.interactive_enabled
        };
        let on = self.paths.is_some() && enabled;
        if !on {
            return serde_json::json!({ "sandbox": { "enabled": false } });
        }
        // `validate` refuses the weakening values; the constants are the
        // only values a bot session can get.
        let allow_unsandboxed = if profile.is_bot() { false } else { self.config.interactive_allow_unsandboxed_commands };
        let lists = self.lists(profile);
        let mut value = serde_json::json!({
            "sandbox": {
                "enabled": true,
                "failIfUnavailable": true,
                "allowUnsandboxedCommands": allow_unsandboxed,
                "filesystem": {
                    "allowWrite": lists.allow_write,
                    "denyWrite": lists.deny_write,
                }
            }
        });
        let mut deny_read = secret_dirs;
        if self.swarm_network && profile.is_bot() {
            if let Some(paths) = &self.paths {
                deny_read.extend(swarm_ipc_paths(&paths.workspace_root));
            }
        }
        if (protect_secrets || self.swarm_network && profile.is_bot()) && !deny_read.is_empty() {
            value["sandbox"]["filesystem"]["denyRead"] = serde_json::json!(dedup(deny_read));
        }
        if self.swarm_network && profile.is_bot() {
            // Agent is local only with the experimental cross-session teams off.
            value["env"] = serde_json::json!({ "CLAUDE_CODE_EXPERIMENTAL_AGENT_TEAMS": "0" });
            value["sandbox"]["network"] = serde_json::json!({
                "allowedDomains": self.config.swarm_build_domains,
                "strictAllowlist": true,
            });
        }
        value
    }

    /// The user-level fallback the installer merges into the user settings
    /// file (ADR-041 open question 6), or `None` when `[sandbox]
    /// user_fallback` is false or there are no paths. It holds no
    /// `allowWrite`: an array there is merged into every session, so it
    /// would widen the narrow profiles (review R1). Its `denyWrite` is the
    /// list every profile has already, so merged into a session it narrows
    /// nothing that session could write. Its scalars are below every
    /// `--settings`: Nucleus sessions and the `claude` function keep their
    /// own values. `allowUnsandboxedCommands` is always false (review L4).
    pub fn user_fallback_value(&self) -> Option<serde_json::Value> {
        let paths = self.paths.as_ref()?;
        if !self.config.user_fallback {
            return None;
        }
        Some(serde_json::json!({
            "sandbox": {
                "enabled": true,
                "failIfUnavailable": true,
                // Review L4: never the interactive value. The sessions the
                // fallback reaches are the least known ones (Orca workers,
                // deep links, other launchers), often in bypass-permissions
                // mode, where `dangerouslyDisableSandbox` would rerun a
                // refused command unsandboxed without a prompt.
                "allowUnsandboxedCommands": false,
                "filesystem": { "denyWrite": dedup(self.deny_entries(paths)) },
            }
        }))
    }

    /// [`Self::settings_value`] as compact JSON, the `--settings` argument.
    pub fn settings_json(&self, profile: WriteProfile) -> String {
        self.settings_value(profile).to_string()
    }
}

/// The sandbox a spawned session gets: the shared configuration and its
/// profile. Rendered into `--settings` by `build_claude_args`.
#[derive(Debug, Clone)]
pub struct SandboxSpec {
    pub sandbox: Arc<Sandbox>,
    pub profile: WriteProfile,
}

impl SandboxSpec {
    pub fn settings_arg(&self) -> String {
        self.sandbox.settings_json(self.profile)
    }
}

/// Push every entry of `dir` that is not kept by name and holds no
/// `allowed` path; descend into an entry on the way to an `allowed` path
/// and deny its other entries (review M5: an allowed path exempts only
/// itself). An entry that is exactly an `allowed` path is left out. An
/// error reading `dir` is returned; a folder below it that cannot be read
/// is denied whole.
fn deny_except(dir: &Path, keep: &dyn Fn(&std::ffi::OsStr) -> bool, allowed: &[PathBuf], out: &mut Vec<PathBuf>) -> std::io::Result<()> {
    for entry in std::fs::read_dir(dir)? {
        let name = entry?.file_name();
        if keep(&name) {
            continue;
        }
        let p = dir.join(&name);
        if allowed.contains(&p) {
            continue;
        }
        if allowed.iter().any(|a| a.starts_with(&p)) {
            let is_dir = std::fs::symlink_metadata(&p).map(|m| m.is_dir()).unwrap_or(false);
            if !is_dir || deny_except(&p, &|_| false, allowed, out).is_err() {
                out.push(p);
            }
            continue;
        }
        out.push(p);
    }
    Ok(())
}

fn path_str(p: &Path) -> String {
    p.to_string_lossy().into_owned()
}

fn dedup(v: Vec<String>) -> Vec<String> {
    let mut seen = std::collections::HashSet::new();
    v.into_iter().filter(|e| seen.insert(e.clone())).collect()
}

/// The form every configured entry must have: an absolute path or a `~/`
/// path (a relative entry in user settings would resolve under
/// `~/.claude`), no `..` segment, and no wildcard except a trailing `/**`
/// (the only one bubblewrap honours in the write lists).
fn check_syntax(e: &str) -> Result<()> {
    if !(e.starts_with('/') || e.starts_with("~/")) {
        bail!("must be an absolute path or start with ~/");
    }
    let body = e.strip_suffix("/**").unwrap_or(e);
    if body.contains(['*', '?', '[']) {
        bail!("only a trailing /** wildcard works in the Linux write lists");
    }
    if body.split('/').any(|seg| seg == "..") {
        bail!("must not contain a .. segment");
    }
    Ok(())
}

/// [`check_syntax`], and an `allowWrite` entry must not be the file system
/// root, the home folder or a folder above it.
fn check_entry(e: &str, home: &Path) -> Result<()> {
    check_syntax(e)?;
    let body = e.strip_suffix("/**").unwrap_or(e).trim_end_matches('/');
    let resolved = match body.strip_prefix("~") {
        Some(rest) => home.join(rest.trim_start_matches('/')),
        None if body.is_empty() => PathBuf::from("/"),
        None => PathBuf::from(body),
    };
    if home.starts_with(&resolved) {
        bail!("covers the home folder; name the folder the tool writes to instead");
    }
    Ok(())
}

/// Expand a leading `~/` of a list entry against `home`.
pub fn expand_entry(e: &str, home: &Path) -> PathBuf {
    let body = e.strip_suffix("/**").unwrap_or(e);
    match body.strip_prefix("~/") {
        Some(rest) => home.join(rest),
        None if body == "~" => home.to_path_buf(),
        None => PathBuf::from(body),
    }
}

#[cfg(test)]
mod tests;
