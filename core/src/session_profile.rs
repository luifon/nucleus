//! Session profiles (ADR-020) — the one place session-spawn posture lives.
//!
//! The hand-rolled `SpawnOptions`/`AskOptions` drift this replaced is
//! recorded in `docs/ADR-020` §"Session substrate". Profiles make those
//! mistakes unrepresentable:
//!
//! - Every one-shot constructor hard-codes `await_turn_complete: true` —
//!   correct for agentic multi-step work, and also *faster* for single-turn
//!   utility asks (`end_turn` returns immediately instead of waiting out the
//!   quiescence window). There is deliberately no override for it.
//! - `permission_mode` + `disallowed_tools` come from [`ProfileContext`],
//!   which borrows the Settings-derived [`ClaudeConfig`] — a call site
//!   cannot reach `Session::spawn` through a profile without the configured
//!   security posture. There's an `extend_disallowed_tools` (add-only), but
//!   no setter.
//! - MCP-gated sessions take their `allowed_tools` as a constructor
//!   argument, so "gated" can't be constructed ungated.
//!
//! Interactive pools keep `await_turn_complete: false` via
//! [`interactive_pool`] — short conversational turns where the legacy
//! quiescent behavior is right and a hung tool shouldn't block `max_wait`.

use crate::claude::PermissionMode;
use crate::claude_session::{
    AskOptions, PoolConfig, Session, SpawnOptions, transcript_ends_with_clean_reply_async,
};
use crate::config::ClaudeConfig;
use crate::runner::RunnerId;
use crate::sandbox::{SandboxSpec, WriteProfile};
use anyhow::{Context, Result};
use std::path::{Path, PathBuf};
use std::time::Duration;

/// Everything a profile derives from the environment. Borrowed so call
/// sites can't forget the Settings-derived posture.
pub struct ProfileContext<'a> {
    pub workspace_root: &'a Path,
    /// `settings.claude` — permission_mode + disallowed_tools.
    pub claude: &'a ClaudeConfig,
    /// Venue-based tmux session name (Rule 7), e.g. `nucleus-gmail`.
    pub tmux_session: &'a str,
    /// Registry agent name for the run-log (ADR-016).
    pub agent_label: &'a str,
}

/// A paired `(SpawnOptions, AskOptions)` with profile-enforced invariants.
pub struct SessionProfile {
    spawn: SpawnOptions,
    ask: AskOptions,
    /// ADR-029 daily-session continuity key; `None` spawns fresh.
    daily_key: Option<String>,
}

fn resolve_permission_mode(claude: &ClaudeConfig) -> Option<PermissionMode> {
    match PermissionMode::parse(&claude.permission_mode) {
        Some(m) => Some(m),
        None => {
            tracing::warn!(
                mode = %claude.permission_mode,
                "unknown claude permission_mode in config — falling back to auto"
            );
            Some(PermissionMode::Auto)
        }
    }
}

/// The write sandbox (ADR-041 layer 2) a profile's sessions get: the
/// Settings-derived `[sandbox]` with the profile's write lists.
fn sandbox_spec(ctx: &ProfileContext, profile: WriteProfile) -> SandboxSpec {
    SandboxSpec { sandbox: ctx.claude.sandbox.clone(), profile }
}

fn base_spawn(ctx: &ProfileContext, write: WriteProfile) -> SpawnOptions {
    SpawnOptions {
        placed_by_primary: false,
            local_review: None,
        recorded_choice: false,
        runner_sandbox: None,
        runner: RunnerId::ClaudeCode,
        provider: None,
        model: None,
        program: None,
        workspace_root: ctx.workspace_root.to_path_buf(),
        append_system_prompt: None,
        permission_mode: resolve_permission_mode(ctx.claude),
        disallowed_tools: ctx.claude.disallowed_tools.clone(),
        allowed_tools: vec![],
        add_dirs: vec![],
        tmux_session: ctx.tmux_session.to_string(),
        window_name: None,
        // Covers process start AND every stdio MCP server coming up. 20s was
        // enough until an npx-launched server had to fetch on a cold cache and
        // three fires in a row died with "TUI did not become ready".
        ready_timeout: Duration::from_secs(60),
        resume_session_id: None,
        agent_label: Some(ctx.agent_label.to_string()),
        env: vec![],
        state_root: None,
        no_tools: false,
        sandbox: Some(sandbox_spec(ctx, write)),
        trust_folder: None,
    }
}

impl SessionProfile {
    /// One-shot, no tools expected (JSON scoring, title generation,
    /// distiller passes). 180s ceiling, 3s quiescence, end_turn-gated.
    pub fn one_shot_utility(ctx: &ProfileContext) -> Self {
        Self {
            spawn: base_spawn(ctx, WriteProfile::Utility),
            ask: AskOptions {
                max_wait: Duration::from_secs(180),
                quiescent_window: Duration::from_secs(3),
                await_turn_complete: true,
            },
            daily_key: None,
        }
    }

    /// One-shot, multi-step tool-using task (skill fires, skill writing).
    /// 300s ceiling, 5s quiescence, end_turn-gated — the model goes quiet
    /// between tool calls; quiescence alone tears it down mid-task (the
    /// daily-report skill-fire failure mode, 2026-05-26).
    pub fn one_shot_agentic(ctx: &ProfileContext) -> Self {
        Self {
            spawn: base_spawn(ctx, WriteProfile::Agentic),
            ask: AskOptions {
                max_wait: Duration::from_secs(300),
                quiescent_window: Duration::from_secs(5),
                await_turn_complete: true,
            },
            daily_key: None,
        }
    }

    /// One-shot gated on specific MCP tools (gmail metabolism, calendar
    /// fire). = agentic + `--allowed-tools` pre-approval. The list is a
    /// required argument, not an override, so "MCP-gated" can't be
    /// constructed ungated.
    pub fn one_shot_mcp(ctx: &ProfileContext, allowed_tools: Vec<String>) -> Self {
        let mut p = Self::one_shot_agentic(ctx);
        p.spawn.allowed_tools = allowed_tools;
        p
    }

    /// One-shot with no tools at all: a model reads the message and answers
    /// in text, and can do nothing else (ADR-036, the work interpreter).
    /// No built-in tool (`--tools ""`), no MCP server, no skill, no
    /// `--add-dir`, no `--allowed-tools`, and `dontAsk` in place of the
    /// configured permission mode, so a tool call that got through anyway
    /// is refused instead of approved. [`SpawnOptions::no_tools`] makes
    /// the argv ignore `add_dirs` and `allowed_tools`, so the chainable
    /// setters cannot widen it. 120s ceiling.
    pub fn one_shot_no_tools(ctx: &ProfileContext) -> Self {
        let mut spawn = base_spawn(ctx, WriteProfile::NoBash);
        spawn.permission_mode = Some(PermissionMode::DontAsk);
        spawn.no_tools = true;
        Self {
            spawn,
            ask: AskOptions {
                max_wait: Duration::from_secs(120),
                quiescent_window: Duration::from_secs(3),
                await_turn_complete: true,
            },
            daily_key: None,
        }
    }

    // ── overrides (chainable). Deliberately absent: await_turn_complete,
    //    and any disallowed_tools *setter* (only the add-only extend). ──

    /// An every-node text-only review. Cannot widen a tool-enabled profile.
    pub fn local_review(mut self, kind: crate::swarm::gate::LocalReview) -> Self {
        assert!(self.spawn.no_tools, "local reviews must have no tools");
        self.spawn.local_review = Some(kind);
        self
    }

    /// Persona / instructions appended to the system prompt.
    pub fn system_prompt(mut self, p: impl Into<String>) -> Self {
        self.spawn.append_system_prompt = Some(p.into());
        self
    }

    /// Package S3, reason (b): the node daemon starts this session for the
    /// primary (only `node::server` calls this).
    pub fn placed_by_primary(mut self) -> Self {
        self.spawn.placed_by_primary = true;
        self
    }

    pub fn window_name(mut self, n: impl Into<String>) -> Self {
        self.spawn.window_name = Some(n.into());
        self
    }

    /// Daily-session continuity (ADR-029): spawn resumes the claude session
    /// recorded for `key` today and the first successful ask records the
    /// session for the rest of the day. A high-frequency or multi-pass job
    /// (the */30 heartbeat, the distiller's two passes, the skill-gap
    /// learner's arms) is then one transcript per local day instead of one
    /// per invocation. Resuming a session that no longer boots falls back to
    /// a fresh spawn and forgets the dead id.
    pub fn daily_session(mut self, key: impl Into<String>) -> Self {
        self.daily_key = Some(key.into());
        self
    }

    pub fn add_dirs(mut self, dirs: Vec<PathBuf>) -> Self {
        self.spawn.add_dirs = dirs;
        self
    }

    pub fn max_wait(mut self, d: Duration) -> Self {
        self.ask.max_wait = d;
        self
    }

    pub fn quiescent_window(mut self, d: Duration) -> Self {
        self.ask.quiescent_window = d;
        self
    }

    pub fn ready_timeout(mut self, d: Duration) -> Self {
        self.spawn.ready_timeout = d;
        self
    }

    /// Set an environment variable for the session's `claude` process and
    /// every tool command it runs (ADR-033: the task worker's role).
    pub fn env(mut self, key: impl Into<String>, value: impl Into<String>) -> Self {
        self.spawn.env.push((key.into(), value.into()));
        self
    }

    /// Keep Nucleus's own files for this session (run-log, daily-session
    /// record) under `root` instead of the working directory. For sessions
    /// that run in another repository (ADR-036 worktrees).
    pub fn state_root(mut self, root: impl Into<PathBuf>) -> Self {
        self.spawn.state_root = Some(root.into());
        self
    }

    /// The folder Nucleus created for this session, whose Claude Code trust
    /// screen the start may confirm ([`crate::runner::trust`]). `None`
    /// leaves every folder unconfirmed.
    pub fn trust_folder(mut self, folder: Option<crate::runner::trust::TrustableFolder>) -> Self {
        self.spawn.trust_folder = folder;
        self
    }

    /// The write lists of another kind of session (ADR-041 layer 2): the
    /// task workers map their [`crate::tasks::WorkerProfile`] here. The
    /// sandbox configuration itself stays the Settings-derived one.
    pub fn sandbox_profile(mut self, profile: WriteProfile) -> Self {
        if let Some(spec) = &mut self.spawn.sandbox {
            spec.profile = profile;
        }
        self
    }

    /// Add tool patterns on top of the Settings denylist (never replaces it).
    pub fn extend_disallowed_tools(mut self, extra: Vec<String>) -> Self {
        self.spawn.disallowed_tools.extend(extra);
        self
    }

    /// The provider link recorded by the dispatcher, carried to the runner.
    pub fn provider(mut self, provider: Option<String>) -> Self {
        self.spawn.provider = provider;
        self
    }

    /// The runner and model the session starts with (ADR-049 §4.2). A run
    /// task's worker sets them from the choice recorded at dispatch
    /// (`crate::models`, package C2).
    pub fn runner_and_model(mut self, runner: crate::runner::RunnerId, model: Option<String>) -> Self {
        self.spawn.runner = runner;
        self.spawn.model = model;
        self.spawn.recorded_choice = true;
        self
    }

    /// Run a runner without a window inside Nucleus's command sandbox
    /// (review C3-03).
    pub fn runner_sandbox(mut self, rs: crate::sandbox::command::RunnerSandbox) -> Self {
        self.spawn.runner_sandbox = Some(rs);
        self
    }

    /// The program binary with the hash it must have right before it
    /// starts (ADR-049 C3: the pinned Codex binary of a windowless task).
    pub fn program(mut self, program: crate::runner::Program) -> Self {
        self.spawn.program = Some(program);
        self
    }

    /// Read-only view of the resolved spawn options (posture comparisons,
    /// ADR-047 review L5). Spawning still goes through [`Self::spawn`].
    pub fn spawn_options(&self) -> &SpawnOptions {
        &self.spawn
    }

    /// The options a profile resolved to. Test-only: production call sites
    /// go through [`Self::spawn`] / [`Self::run_one_shot`] so the daily-session
    /// wiring can't be skipped.
    #[cfg(test)]
    pub fn into_parts(self) -> (SpawnOptions, AskOptions) {
        (self.spawn, self.ask)
    }

    /// Spawn the session this profile describes and hand back the ask
    /// options to use on it. For call sites that manage the lifecycle
    /// themselves (the distiller runs many asks on one session, then closes
    /// it). Honors `daily_session`.
    pub async fn spawn(self) -> Result<(Session, AskOptions)> {
        let label = self.spawn.agent_label.clone().unwrap_or_default();
        let Some(key) = self.daily_key else {
            let session = Session::spawn(self.spawn)
                .await
                .with_context(|| format!("spawning session ({label})"))?;
            return Ok((session, self.ask));
        };
        let root = self.spawn.state_root.clone().unwrap_or_else(|| self.spawn.workspace_root.clone());
        let date = crate::chore_state::today_local();
        let recorded = crate::chore_state::daily_session(&root, &key, &date)
            .await
            .unwrap_or_else(|e| {
                tracing::warn!(key, err = %e, "daily-session lookup failed — spawning fresh");
                None
            });
        let mut session = match recorded {
            Some(id) => {
                let mut opts = self.spawn.clone();
                opts.resume_session_id = Some(id.clone());
                match Session::spawn(opts).await {
                    Ok(s) => s,
                    // Package S3: a start that waited at the send gate keeps
                    // the day's session (nothing is wrong with it).
                    Err(e) if crate::swarm::gate::waits(&e).is_some() => return Err(e),
                    Err(e) => {
                        // The recorded session is dead (transcript gone, TUI
                        // stuck on a prompt we don't handle). Forget it and
                        // continue the day on a fresh one.
                        tracing::warn!(
                            key, session_id = %id, err = %format!("{e:#}"),
                            "resuming today's session failed — spawning fresh"
                        );
                        let _ = crate::chore_state::clear_daily_session(&root, &key).await;
                        Session::spawn(self.spawn)
                            .await
                            .with_context(|| format!("spawning session ({label})"))?
                    }
                }
            }
            None => Session::spawn(self.spawn)
                .await
                .with_context(|| format!("spawning session ({label})"))?,
        };
        session.set_daily_session(key, date);
        Ok((session, self.ask))
    }

    /// spawn → ask → close, with the forensics handles a caller needs
    /// afterwards. The standard shape for every one-shot fire.
    pub async fn run_one_shot(self, message: &str) -> Result<OneShotOutcome> {
        let label = self.spawn.agent_label.clone().unwrap_or_default();
        let (mut session, ask) = self
            .spawn()
            .await
            .with_context(|| format!("spawning one-shot session ({label})"))?;
        let started = chrono::Utc::now();
        let raw = session.ask(message, ask).await;
        let session_id = session.session_id().to_string();
        // ADR-044: read before close(), from the ask's own start (a daily
        // session's transcript holds earlier fires too).
        let turn_started = session.last_turn_started().unwrap_or(started);
        let tool_failures = session.last_turn_tool_failures().await;
        // Capture before close(); the transcript persists after the tmux
        // window dies, so the caller can inspect how the session ended.
        // Profiles start Claude Code sessions, which have one.
        let transcript_path = match session.require_window() {
            Ok((_, t)) => t.to_path_buf(),
            Err(e) => {
                let _ = session.close().await;
                return Err(e);
            }
        };
        let _ = session.close().await;
        let reply = raw.with_context(|| format!("one-shot ask() failed ({label})"))?;
        let ended_clean = transcript_ends_with_clean_reply_async(&transcript_path).await;
        Ok(OneShotOutcome { reply, session_id, transcript_path, ended_clean, turn_started, tool_failures })
    }
}

/// Outcome of [`SessionProfile::run_one_shot`].
pub struct OneShotOutcome {
    pub reply: String,
    pub session_id: String,
    pub transcript_path: PathBuf,
    /// `transcript_ends_with_clean_reply` — the narration-leak guard.
    /// Callers forwarding unattended output to an audience MUST check
    /// this: a session cut off mid-action hands back a stale internal
    /// line ("Let me click…") as `reply`, and forwarding that posts the
    /// model's monologue under the operator's identity (a daily-report fire,
    /// 2026-05-25 and 2026-05-26).
    pub ended_clean: bool,
    /// When the ask's turn started, and the tools whose failed calls in it
    /// no later success answered (ADR-044 §1).
    pub turn_started: chrono::DateTime<chrono::Utc>,
    pub tool_failures: Vec<String>,
}

/// Pool profile for interactive conversational venues (Discord, dashboard
/// chat): returns the `PoolConfig` plus the `AskOptions` every pool turn
/// should use — `await_turn_complete: false`, since these are short
/// interactive turns where quiescence is the right doneness signal and a
/// hung tool shouldn't block up to `max_wait`.
pub fn interactive_pool(
    ctx: &ProfileContext,
    persona: String,
    idle_timeout: Duration,
) -> (PoolConfig, AskOptions) {
    (
        PoolConfig {
            workspace_root: ctx.workspace_root.to_path_buf(),
            append_system_prompt: Some(persona),
            permission_mode: resolve_permission_mode(ctx.claude),
            disallowed_tools: ctx.claude.disallowed_tools.clone(),
            allowed_tools: vec![],
            add_dirs: vec![],
            tmux_session: ctx.tmux_session.to_string(),
            idle_timeout,
            agent_label: Some(ctx.agent_label.to_string()),
            // Chat venues (Discord, the dashboard chat) write where skill
            // fires do.
            sandbox: Some(sandbox_spec(ctx, WriteProfile::Agentic)),
            runner: RunnerId::ClaudeCode,
            model: None,
        },
        AskOptions {
            max_wait: Duration::from_secs(180),
            quiescent_window: Duration::from_secs(3),
            await_turn_complete: false,
        },
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ctx_fixture() -> (PathBuf, ClaudeConfig) {
        (
            PathBuf::from("/tmp/ws"),
            ClaudeConfig {
                binary: "claude".into(),
                permission_mode: "auto".into(),
                disallowed_tools: vec!["Bash(rm *)".into()],
                sandbox: Default::default(),
            },
        )
    }

    #[test]
    fn one_shots_are_end_turn_gated_and_carry_the_denylist() {
        let (ws, claude) = ctx_fixture();
        let ctx = ProfileContext {
            workspace_root: &ws,
            claude: &claude,
            tmux_session: "nucleus-test",
            agent_label: "test",
        };
        for profile in [
            SessionProfile::one_shot_utility(&ctx),
            SessionProfile::one_shot_agentic(&ctx),
            SessionProfile::one_shot_mcp(&ctx, vec!["mcp__x__y".into()]),
        ] {
            let (spawn, ask) = profile.into_parts();
            assert!(ask.await_turn_complete, "one-shots must be end_turn-gated");
            assert_eq!(spawn.disallowed_tools, vec!["Bash(rm *)".to_string()]);
            assert_eq!(spawn.permission_mode, Some(PermissionMode::Auto));
            assert_eq!(spawn.agent_label.as_deref(), Some("test"));
        }
    }

    #[test]
    fn the_no_tools_profile_grants_no_tool_directory_or_skill() {
        let ws = tempfile::tempdir().unwrap();
        // The operator-private tree exists: an ordinary profile adds it.
        std::fs::create_dir_all(crate::skills::private_dir(ws.path())).unwrap();
        let (_, claude) = ctx_fixture();
        let ctx = ProfileContext { workspace_root: ws.path(), claude: &claude, tmux_session: "nucleus-test", agent_label: "test" };
        let (spawn, ask) = SessionProfile::one_shot_no_tools(&ctx)
            .add_dirs(vec![ws.path().join("extra")])
            .into_parts();
        assert!(ask.await_turn_complete);
        let mut spawn = spawn;
        spawn.allowed_tools = vec!["Bash".into(), "mcp__x__y".into()];
        let args = crate::claude_session::build_claude_args("sid", false, &spawn, None);
        let value = |flag: &str| args.windows(2).find(|w| w[0] == flag).map(|w| w[1].clone());
        assert_eq!(value("--tools").as_deref(), Some(""), "{args:?}");
        assert_eq!(value("--permission-mode").as_deref(), Some("dontAsk"), "{args:?}");
        assert!(args.iter().any(|a| a == "--strict-mcp-config"), "{args:?}");
        assert!(args.iter().any(|a| a == "--disable-slash-commands"), "{args:?}");
        for flag in ["--add-dir", "--allowed-tools", "--allowedTools", "--mcp-config", "--dangerously-skip-permissions"] {
            assert!(!args.iter().any(|a| a == flag), "{flag} in {args:?}");
        }
        assert!(!args.iter().any(|a| a.contains("Bash") && a != "Bash(rm *)"), "{args:?}");
        // The ordinary utility profile does add the private tree.
        let (plain, _) = SessionProfile::one_shot_utility(&ctx).into_parts();
        let plain_args = crate::claude_session::build_claude_args("sid", false, &plain, None);
        assert!(plain_args.iter().any(|a| a == "--add-dir"), "{plain_args:?}");
    }

    #[test]
    fn extend_disallowed_tools_is_add_only() {
        let (ws, claude) = ctx_fixture();
        let ctx = ProfileContext {
            workspace_root: &ws,
            claude: &claude,
            tmux_session: "nucleus-test",
            agent_label: "test",
        };
        let (spawn, _) = SessionProfile::one_shot_utility(&ctx)
            .extend_disallowed_tools(vec!["Bash(mv *)".into()])
            .into_parts();
        assert_eq!(spawn.disallowed_tools.len(), 2);
        assert!(spawn.disallowed_tools.contains(&"Bash(rm *)".to_string()));
    }

    #[test]
    fn unknown_permission_mode_falls_back_to_auto() {
        let (ws, mut claude) = ctx_fixture();
        claude.permission_mode = "yolo".into();
        let ctx = ProfileContext {
            workspace_root: &ws,
            claude: &claude,
            tmux_session: "nucleus-test",
            agent_label: "test",
        };
        let (spawn, _) = SessionProfile::one_shot_utility(&ctx).into_parts();
        assert_eq!(spawn.permission_mode, Some(PermissionMode::Auto));
    }

    #[test]
    fn interactive_pool_keeps_quiescent_asks() {
        let (ws, claude) = ctx_fixture();
        let ctx = ProfileContext {
            workspace_root: &ws,
            claude: &claude,
            tmux_session: "nucleus-test",
            agent_label: "test",
        };
        let (cfg, ask) = interactive_pool(&ctx, "persona".into(), Duration::from_secs(60));
        assert!(!ask.await_turn_complete);
        assert_eq!(cfg.disallowed_tools, vec!["Bash(rm *)".to_string()]);
    }
}
