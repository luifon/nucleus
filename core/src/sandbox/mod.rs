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
//!   `[sandbox] enabled` is false they get `{"sandbox":{"enabled":false}}`,
//!   which keeps them unsandboxed when the operator's user settings turn the
//!   sandbox on for his interactive sessions (rollout stage 1).
//! - The operator's interactive sessions get it in the user settings file
//!   through `tools/sandbox/install-sandbox-settings.sh`, which runs
//!   `nucleus sandbox settings --profile interactive`.
//!
//! No path of a particular machine is written here: every path comes from
//! the configuration or the environment at run time.

pub mod collect;
pub mod doctor;

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// The write lists a session gets, by what the session does.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum WriteProfile {
    /// The operator's interactive Claude Code sessions (user settings).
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
    /// The same for the operator's interactive sessions. True during the
    /// trial week: a blocked command can still be retried after the
    /// permission flow, and the violation is recorded either way.
    pub interactive_allow_unsandboxed_commands: bool,
    /// Build tool folders (the cargo and rustup homes, the npm cache, the
    /// sccache cache) for the `interactive` and `code` profiles.
    pub toolchain_write: Vec<String>,
    /// The npm global folder (`$(npm prefix -g)/lib/node_modules`), for the
    /// `interactive` profile only. Empty: none.
    pub npm_global: String,
    pub extra_write: ExtraWrite,
    /// Extra `denyWrite` entries for every profile.
    pub extra_deny: Vec<String>,
}

impl Default for SandboxConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            fail_if_unavailable: true,
            allow_unsandboxed_commands: false,
            interactive_allow_unsandboxed_commands: true,
            toolchain_write: default_toolchain_write(),
            npm_global: String::new(),
            extra_write: ExtraWrite::default(),
            extra_deny: Vec::new(),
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
}

impl Paths {
    /// Paths for this process: `$HOME`, and the delete guard's state folder
    /// from `NUCLEUS_DELETE_GUARD_STATE`, else `$XDG_STATE_HOME`, else
    /// `~/.local/state` (the order of `delete_guard::tokens::default_dir`).
    pub fn from_env(workspace_root: &Path, vault: Option<PathBuf>, tier2: Option<PathBuf>) -> Result<Paths> {
        let home = std::env::var_os("HOME").filter(|h| !h.is_empty()).map(PathBuf::from).context("HOME is not set")?;
        let state = |var: &str| std::env::var_os(var).filter(|v| !v.is_empty()).map(PathBuf::from);
        let delete_guard_state = state("NUCLEUS_DELETE_GUARD_STATE")
            .or_else(|| state("XDG_STATE_HOME").map(|x| x.join("nucleus/delete-guard")))
            .unwrap_or_else(|| home.join(".local/state/nucleus/delete-guard"));
        Paths::new(home, workspace_root.to_path_buf(), vault, tier2, delete_guard_state)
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
        Ok(Paths { home, workspace_root, vault, tier2, delete_guard_state })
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

/// The configuration and the paths: everything a session's settings come
/// from. `Default` is the state without a configuration: off, no lists.
#[derive(Debug, Clone, Default)]
pub struct Sandbox {
    pub config: SandboxConfig,
    pub paths: Option<Paths>,
}

/// `{"sandbox":{"enabled":false}}`, the settings of every Nucleus session
/// while the switch is off. The WhatsApp sessions use the same text
/// (`messaging/whatsapp/src/sandbox.ts`).
pub const OFF_SETTINGS: &str = r#"{"sandbox":{"enabled":false}}"#;

impl Sandbox {
    /// Checks every configured entry against `paths`.
    pub fn new(config: SandboxConfig, paths: Paths) -> Result<Sandbox> {
        let s = Sandbox { config, paths: Some(paths) };
        s.validate()?;
        Ok(s)
    }

    /// The sandbox of [`crate::config::Settings::load`]. With `[sandbox]
    /// enabled` an error (a bad entry, no `HOME`) fails the load: no session
    /// may start without its lists. With the switch off it is logged and the
    /// sandbox stays off without lists, so a mistake in the table does not
    /// stop services that do not use it; `nucleus sandbox` still reports it.
    pub fn for_settings(config: SandboxConfig, workspace_root: &Path, vault: PathBuf, tier2: PathBuf) -> Result<Sandbox> {
        let enabled = config.enabled;
        let built = Paths::from_env(workspace_root, Some(vault), Some(tier2))
            .and_then(|paths| Sandbox::new(config.clone(), paths))
            .context("loading nucleus.toml [sandbox]");
        match built {
            Ok(s) => Ok(s),
            Err(e) if !enabled => {
                tracing::warn!(err = %format!("{e:#}"), "[sandbox] is invalid; Nucleus sessions keep the sandbox off");
                Ok(Sandbox { config, paths: None })
            }
            Err(e) => Err(e),
        }
    }

    /// The sandbox for a `nucleus` command without the full settings: reads
    /// `[sandbox]` and `[obsidian] vault_path` from
    /// `<workspace_root>/nucleus.toml` and `NUCLEUS_TIER2_DIR` from the
    /// environment. A missing file gives the defaults.
    pub fn load_for_workspace(workspace_root: &Path) -> Result<Sandbox> {
        #[derive(Deserialize, Default)]
        struct Obsidian {
            #[serde(default)]
            vault_path: Option<String>,
        }
        #[derive(Deserialize, Default)]
        struct Partial {
            #[serde(default)]
            sandbox: SandboxConfig,
            #[serde(default)]
            obsidian: Obsidian,
        }
        let path = workspace_root.join("nucleus.toml");
        let partial: Partial = match std::fs::read_to_string(&path) {
            Ok(text) => toml::from_str(&text).with_context(|| format!("reading {}", path.display()))?,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Partial::default(),
            Err(e) => return Err(e).with_context(|| format!("reading {}", path.display())),
        };
        let vault = partial.obsidian.vault_path.as_deref().map(crate::config::expand_home);
        let tier2 = std::env::var_os("NUCLEUS_TIER2_DIR").filter(|v| !v.is_empty()).map(PathBuf::from);
        Sandbox::new(partial.sandbox, Paths::from_env(workspace_root, vault, tier2)?)
    }

    fn validate(&self) -> Result<()> {
        let Some(paths) = &self.paths else { return Ok(()) };
        let c = &self.config;
        let mut entries: Vec<(&str, &String)> = Vec::new();
        entries.extend(c.toolchain_write.iter().map(|e| ("toolchain_write", e)));
        if !c.npm_global.is_empty() {
            entries.push(("npm_global", &c.npm_global));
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
                allow.extend(c.toolchain_write.iter().cloned());
                if !c.npm_global.is_empty() {
                    allow.push(c.npm_global.clone());
                }
            }
            WriteProfile::Agentic => nucleus_state(&mut allow),
            WriteProfile::Code => allow.extend(c.toolchain_write.iter().cloned()),
            WriteProfile::Utility | WriteProfile::NoBash => {}
        }
        allow.extend(c.extra_write.for_profile(profile).iter().cloned());
        WriteLists { allow_write: dedup(allow), deny_write: dedup(self.deny_entries(paths)) }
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
        // The hooks and configuration of every git repository a profile can
        // write into: the operator's git commands run them unsandboxed.
        let mut repos = vec![ws.clone(), crate::skills::private_dir(ws)];
        repos.extend(paths.vault.iter().cloned());
        for r in repos {
            if r.join(".git").is_dir() {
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
        let on = self.paths.is_some() && (!profile.is_bot() || self.config.enabled);
        if !on {
            return serde_json::json!({ "sandbox": { "enabled": false } });
        }
        let allow_unsandboxed = if profile.is_bot() {
            self.config.allow_unsandboxed_commands
        } else {
            self.config.interactive_allow_unsandboxed_commands
        };
        let lists = self.lists(profile);
        serde_json::json!({
            "sandbox": {
                "enabled": true,
                "failIfUnavailable": self.config.fail_if_unavailable,
                "allowUnsandboxedCommands": allow_unsandboxed,
                "filesystem": {
                    "allowWrite": lists.allow_write,
                    "denyWrite": lists.deny_write,
                }
            }
        })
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
