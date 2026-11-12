//! Agent registry — the single source of truth for every Nucleus agent.
//!
//! See ADR-016. Loaded from `agents.toml` at the workspace root. Unlike
//! `nucleus.toml` (gitignored, operator-tweaked tunables), `agents.toml` is
//! canonical system topology — identical for everyone who clones the repo —
//! so it's committed directly with no `.example` template. It contains no
//! identifiers: venue-based names, relative paths, and `dev.nucleus.*`
//! labels only (Rule 1 / Rule 7).
//!
//! The registry is *hand-edited*: adding or removing an agent means editing
//! `agents.toml`. There is no daemon maintaining it (ADR-015 discipline —
//! config is files, not UI). Per-instance, per-chat-key, and per-contract
//! skill-fires are NOT registry entries; they're discovered at runtime from
//! the session DBs and the run-log index. The registry describes the fixed
//! set of agents, not their individual executions.

pub mod private_git;
pub mod profiles;
pub mod profile_task;
pub mod knowledge_review;
pub mod refs;
pub mod repo_output;
pub mod repo_sessions;
pub mod repo_key;
pub mod session_hook;
pub mod track_record;
pub mod trust;
pub mod evidence;
pub mod worklog;

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::path::Path;

/// Descriptive grouping for an agent. A *tag*, not a schema discriminator —
/// every agent is the same `Agent` record regardless of class; this just
/// drives how `/agents` groups tiles and frames liveness.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize, ts_rs::TS)]
#[ts(export)]
#[serde(rename_all = "kebab-case")]
pub enum AgentClass {
    /// Long-lived, operator-facing, hosts a Claude session pool (rotates).
    Conversational,
    /// launchd-cron domain job that drives Claude for a specific task.
    Scheduled,
    /// Reads other agents' output to improve the system (distiller;
    /// skill-gap learner).
    Maintenance,
    /// Host process / scheduler with no operator persona of its own.
    Infra,
    /// On-demand, short-lived; spawned by another agent (skill/calendar fires).
    Ephemeral,
}

/// How an agent is launched — determines how liveness is probed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize, ts_rs::TS)]
#[ts(export)]
#[serde(rename_all = "kebab-case")]
pub enum Launch {
    /// launchd KeepAlive daemon — liveness = PID present in `launchctl list`.
    LaunchdDaemon,
    /// launchd scheduled one-shot — liveness = last exit code (0 = idle-ok).
    LaunchdCron,
    /// Runs inside another long-lived process (e.g. the chat pool inside the
    /// dashboard daemon) — liveness tracks the host.
    InProcess,
    /// Spawned on demand by another agent — liveness = live tmux window, if any.
    OnDemand,
}

/// An optional behavior a fixed agent carries *internally* (Layer A in
/// ADR-016 — capabilities live inside agents; maintenance *agents* are
/// separate registry entries).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize, ts_rs::TS)]
#[ts(export)]
#[serde(rename_all = "snake_case")]
pub enum Capability {
    /// Daily 04:00 session rotation (summarize → diary → respawn).
    Rotates,
}

/// One agent. A uniform record — optional fields are present or absent per
/// the agent's shape rather than switching the record type.
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct Agent {
    /// Venue-based identity (Rule 7). Unique. Usually matches `diary_key`.
    pub name: String,
    pub class: AgentClass,
    pub launch: Launch,
    /// Host runtime — informational, for display. e.g. "rust", "node".
    #[serde(default)]
    pub runtime: Option<String>,
    /// launchd label, if launchd-launched. Liveness probe key.
    #[serde(default)]
    pub launchd_label: Option<String>,
    /// tmux session this agent owns/drives, if it hosts a Claude session.
    /// Presence means it has a run-log transcript index.
    #[serde(default)]
    pub tmux_session: Option<String>,
    /// Informational cron expression. The real schedule is in the plist.
    #[serde(default)]
    pub schedule: Option<String>,
    /// Raw stdout/err path (launchd agents). tmux agents add a runs.jsonl
    /// index under `memory/logs/<name>/` instead.
    #[serde(default)]
    pub log_path: Option<String>,
    /// `memory/diaries/<diary_key>/`, if the agent journals.
    #[serde(default)]
    pub diary_key: Option<String>,
    /// Conversational venue for `resolve_persona()` → display_name.
    #[serde(default)]
    pub persona_venue: Option<String>,
    /// Internal capabilities (Layer A). Default none.
    #[serde(default)]
    pub capabilities: Vec<Capability>,
    /// Future-reserved agents ship disabled.
    #[serde(default = "default_true")]
    pub enabled: bool,
}

/// The repositories of the ADR-036 pipeline (`[[work.repos]]`), when it is
/// enabled.
pub fn pipeline_repos(settings: &crate::config::Settings) -> Vec<String> {
    if !settings.work.enabled {
        return vec![];
    }
    settings.work.repos.iter().map(|r| r.repo.clone()).collect()
}

fn default_true() -> bool {
    true
}

impl Agent {
    pub fn has_capability(&self, c: Capability) -> bool {
        self.capabilities.contains(&c)
    }

    /// True if this agent drives a Claude session whose raw output is
    /// captured via the transcript run-log index (vs a launchd log file).
    pub fn is_claude_tmux(&self) -> bool {
        self.tmux_session.is_some()
    }
}

/// The parsed registry. Wraps `Vec<Agent>` from the `[[agent]]` array.
#[derive(Debug, Clone, Deserialize, Serialize, Default)]
pub struct Registry {
    #[serde(default, rename = "agent")]
    pub agents: Vec<Agent>,
    /// Every agent profile (ADR-042): the venue agents above, and the
    /// engineers and areas of the private registry. Filled by
    /// [`Registry::load_workspace`]; empty after [`Registry::load_from`].
    #[serde(skip)]
    pub profiles: Vec<profiles::Profile>,
}

impl Registry {
    /// Load and validate from an explicit path.
    pub fn load_from(path: impl AsRef<Path>) -> Result<Self> {
        let path = path.as_ref();
        let raw = std::fs::read_to_string(path)
            .with_context(|| format!("reading agent registry {}", path.display()))?;
        let registry: Registry = toml::from_str(&raw)
            .with_context(|| format!("parsing agent registry {}", path.display()))?;
        registry.validate()?;
        Ok(registry)
    }

    /// Load `agents.toml` and the private registry under `.nucleus/` of
    /// `workspace_root` into one list ([`Registry::profiles`]). Every
    /// repository of `pipeline_repos` (`owner/name`, the ADR-036
    /// `[[work.repos]]`) gets an engineer when no registry entry names it.
    /// A missing private registry leaves only the venue agents and the
    /// pipeline engineers.
    pub fn load_workspace(workspace_root: &Path, pipeline_repos: &[String]) -> Result<Self> {
        let mut registry = Self::load_from(workspace_root.join("agents.toml"))?;
        registry.profiles = profiles::load(workspace_root, &registry, pipeline_repos)?;
        Ok(registry)
    }

    /// [`Registry::load_workspace`] with the pipeline repositories of the
    /// workspace's settings.
    pub fn load_for_settings(settings: &crate::config::Settings) -> Result<Self> {
        let ws = settings.workspace_root()?;
        Self::load_workspace(&ws, &pipeline_repos(settings))
    }

    /// The profile named `name`.
    pub fn profile(&self, name: &str) -> Option<&profiles::Profile> {
        self.profiles.iter().find(|p| p.name == name)
    }

    /// Look up an agent by name.
    pub fn get(&self, name: &str) -> Option<&Agent> {
        self.agents.iter().find(|a| a.name == name)
    }

    /// Iterate only the enabled agents (future-reserved entries are skipped).
    pub fn enabled(&self) -> impl Iterator<Item = &Agent> {
        self.agents.iter().filter(|a| a.enabled)
    }

    /// Structural invariants. Surfaces config typos at load time rather than
    /// as confusing runtime behavior in the dashboard.
    fn validate(&self) -> Result<()> {
        let mut seen = HashSet::new();
        for agent in &self.agents {
            if !seen.insert(agent.name.as_str()) {
                anyhow::bail!("duplicate agent name in registry: {}", agent.name);
            }
            let launchd_launched = matches!(
                agent.launch,
                Launch::LaunchdDaemon | Launch::LaunchdCron
            );
            if launchd_launched && agent.launchd_label.is_none() {
                anyhow::bail!(
                    "agent `{}` is launchd-launched but has no launchd_label",
                    agent.name
                );
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write_tmp(contents: &str) -> std::path::PathBuf {
        // A timestamp suffix alone is NOT collision-safe: two parallel tests
        // can land on the same nanosecond (macOS clock resolution) and
        // overwrite each other's fixture — observed as a flaky
        // rejects_launchd_agent_without_label parsing another test's
        // registry. The atomic counter disambiguates deterministically.
        static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let p = std::env::temp_dir().join(format!(
            "nucleus-agents-{}-{}-{}.toml",
            std::process::id(),
            SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::write(&p, contents).unwrap();
        p
    }

    #[test]
    fn parses_a_representative_registry() {
        let p = write_tmp(
            r#"
[[agent]]
name = "discord"
class = "conversational"
launch = "launchd-daemon"
runtime = "rust"
launchd_label = "dev.nucleus.discord"
tmux_session = "nucleus-discord"
log_path = "memory/discord.log"
diary_key = "discord"
persona_venue = "discord"
capabilities = ["rotates"]

[[agent]]
name = "distiller"
class = "maintenance"
launch = "launchd-cron"
launchd_label = "dev.nucleus.distiller"
tmux_session = "nucleus-distiller"
schedule = "0 4 * * *"
log_path = "memory/distiller.log"
diary_key = "distiller"

[[agent]]
name = "skill-gap-learner"
class = "maintenance"
launch = "launchd-cron"
launchd_label = "dev.nucleus.skill-gap-learner"
enabled = false
"#,
        );
        let reg = Registry::load_from(&p).unwrap();
        let _ = std::fs::remove_file(&p);

        assert_eq!(reg.agents.len(), 3);

        let discord = reg.get("discord").expect("discord present");
        assert_eq!(discord.class, AgentClass::Conversational);
        assert_eq!(discord.launch, Launch::LaunchdDaemon);
        assert!(discord.has_capability(Capability::Rotates));
        assert!(discord.is_claude_tmux());
        assert!(discord.enabled, "enabled defaults to true");

        // enabled=false agents are excluded from .enabled()
        let enabled: Vec<_> = reg.enabled().map(|a| a.name.as_str()).collect();
        assert!(enabled.contains(&"discord"));
        assert!(enabled.contains(&"distiller"));
        assert!(!enabled.contains(&"skill-gap-learner"));
    }

    #[test]
    fn rejects_duplicate_names() {
        let p = write_tmp(
            r#"
[[agent]]
name = "discord"
class = "conversational"
launch = "in-process"

[[agent]]
name = "discord"
class = "infra"
launch = "in-process"
"#,
        );
        let err = Registry::load_from(&p).unwrap_err();
        let _ = std::fs::remove_file(&p);
        assert!(err.to_string().contains("duplicate agent name"), "got: {err}");
    }

    #[test]
    fn rejects_launchd_agent_without_label() {
        let p = write_tmp(
            r#"
[[agent]]
name = "news-fetcher"
class = "scheduled"
launch = "launchd-cron"
"#,
        );
        let err = Registry::load_from(&p).unwrap_err();
        let _ = std::fs::remove_file(&p);
        assert!(err.to_string().contains("no launchd_label"), "got: {err}");
    }

    #[test]
    fn the_real_registry_parses_and_is_consistent() {
        // Guards against typos in the committed agents.toml. Path is relative
        // to the crate dir under `cargo test`, so climb to the workspace root.
        let path = Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .unwrap()
            .join("agents.toml");
        let reg = Registry::load_from(&path).expect("committed agents.toml must parse");
        assert!(!reg.agents.is_empty());
        // Every conversational agent resolves a persona venue + rotates.
        for a in reg.agents.iter().filter(|a| a.class == AgentClass::Conversational) {
            assert!(
                a.persona_venue.is_some(),
                "conversational agent {} needs persona_venue",
                a.name
            );
            assert!(
                a.has_capability(Capability::Rotates),
                "conversational agent {} should rotate",
                a.name
            );
        }
    }
}
