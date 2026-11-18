//! The test instance (ADR-049 §6 step 2).
//!
//! A test instance is a complete Nucleus instance that runs on another
//! machine with a copy of the live databases. It must act on nothing real.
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
//! - every long-running entry point of the `nucleus` binary runs [`check`]
//!   at start and refuses to start when it fails ([`start_gate`], called by
//!   `nucleus/src/main.rs` before the command runs). The WhatsApp bot runs
//!   `nucleus instance check` itself (`messaging/whatsapp/src/instance.ts`);
//! - the WhatsApp bot opens no connection and writes the messages it would
//!   send to a file (`messaging/whatsapp/src/file_transport.ts`).
//!
//! Whether a folder is a test instance is read from its `nucleus.toml`
//! ([`marked_test`]). A file that exists but cannot be read or parsed counts
//! as a test instance: the guards then apply, and `Settings::load` refuses
//! the file anyway.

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
    match toml::from_str::<toml::Value>(text) {
        Ok(v) => match v.get("instance").and_then(|i| i.get("test")) {
            None => false,
            Some(toml::Value::Boolean(b)) => *b,
            // A value of another type is a broken setting: guard.
            Some(_) => true,
        },
        Err(_) => true,
    }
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

fn env_file_value(path: &Path, key: &str) -> Option<String> {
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
    if test && !out.iter().any(|r| r == CONNECTOR_DENY) {
        out.push(CONNECTOR_DENY.to_string());
    }
    out
}

/// The deny rules for a session started with working folder `workspace_root`
/// and Nucleus state folder `state_root`: [`with_connector_deny`], where a
/// test instance is any of those folders, or of [`roots_of_this_process`],
/// that is marked as one.
pub fn session_deny_rules(configured: &[String], workspace_root: &Path, state_root: Option<&Path>) -> Vec<String> {
    let mut roots = roots_of_this_process();
    roots.push(workspace_root.to_path_buf());
    if let Some(s) = state_root {
        roots.push(s.to_path_buf());
    }
    with_connector_deny(configured, any_marked_test(&roots))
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
    On,
}

impl State {
    pub fn label(self) -> &'static str {
        match self {
            State::Off => "off",
            State::File => "file",
            State::Scratch => "scratch",
            State::TestPeersOnly => "test peers only",
            State::On => "ON",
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

#[derive(Debug, Clone)]
pub struct Report {
    pub test: bool,
    pub actions: Vec<Action>,
    pub paths: Vec<PathRule>,
}

impl Report {
    /// False only in a test instance with an action ON or a path refused.
    pub fn passes(&self) -> bool {
        !self.test || (self.actions.iter().all(|a| a.state != State::On) && self.paths.iter().all(|p| p.ok))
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
        let w = self.paths.iter().map(|p| p.name.len()).max().unwrap_or(0);
        for p in &self.paths {
            s.push_str(&format!("  {:<w$}  {:<7}  {}\n", p.name, if p.ok { "ok" } else { "REFUSED" }, p.detail, w = w));
        }
        if self.test {
            s.push_str(if self.passes() {
                "\nResult: the test instance may start.\n"
            } else {
                "\nResult: the test instance may NOT start; turn off every action marked ON and fix every path marked REFUSED.\n"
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
}

impl Default for Inputs {
    /// Every action off, nothing set.
    fn default() -> Self {
        Inputs {
            test: false,
            workspace_root: PathBuf::new(),
            current_dir: None,
            tier2_dir: None,
            vault_dir: PathBuf::new(),
            discord_token: false,
            ntfy: false,
            work_enabled: false,
            work_repos: 0,
            engineer_draft_prs: Ok(0),
            nodes_enabled: false,
            vault_sync_enabled: false,
            backup_repository: None,
            backup_hdd_uuid: false,
            offsite_config_present: false,
            dns_token: false,
            gmail_account: false,
        }
    }
}

/// The report for `inputs`. Pure.
pub fn report(i: &Inputs) -> Report {
    let on_off = |on: bool| if on { State::On } else { State::Off };
    let mut actions = Vec::new();
    actions.push(Action {
        name: "WhatsApp",
        state: if i.test { State::File } else { State::On },
        detail: if i.test {
            format!("no connection; the outbound queue is written to {}", whatsapp_file(&i.workspace_root).display())
        } else {
            "the bot connects when its job runs".into()
        },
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
    let work_on = i.work_enabled || i.work_repos > 0;
    actions.push(Action {
        name: "Work pipeline (GitHub)",
        state: on_off(work_on),
        detail: format!("[work] enabled = {}, {} [[work.repos]]", i.work_enabled, i.work_repos),
    });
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
    actions.push(Action {
        name: "DNS update script",
        state: on_off(i.dns_token),
        detail: format!("CF_API_TOKEN {} in the workspace .env", set(i.dns_token)),
    });

    let mut paths = Vec::new();
    let root = &i.workspace_root;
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
    Report { test: i.test, actions, paths }
}

/// A backup repository a test instance may use: an absolute local path (no
/// `sftp:` or other remote form, no `..`) strictly inside the workspace
/// root.
pub fn scratch_repository(workspace_root: &Path, repository: &str) -> bool {
    let r = repository.trim();
    r.starts_with('/') && !r.split('/').any(|c| c == "..") && inside(workspace_root, Path::new(r))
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

/// `path` lexically without `.` and `..` (a `..` above the start is kept).
fn normalize(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for c in path.components() {
        match c {
            Component::CurDir => {}
            Component::ParentDir => {
                if !out.pop() {
                    out.push("..");
                }
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

/// `path` with links resolved as far as it exists: the longest existing
/// ancestor is canonicalized and the rest appended.
fn resolve(path: &Path) -> PathBuf {
    let path = normalize(path);
    let mut existing = path.as_path();
    let mut rest: Vec<&std::ffi::OsStr> = Vec::new();
    loop {
        if let Ok(c) = existing.canonicalize() {
            let mut out = c;
            for r in rest.iter().rev() {
                out.push(r);
            }
            return out;
        }
        match (existing.parent(), existing.file_name()) {
            (Some(p), Some(n)) => {
                rest.push(n);
                existing = p;
            }
            _ => return path,
        }
    }
}

/// True when `path` is an absolute path strictly inside `root` (after links
/// are resolved as far as the paths exist).
pub fn inside(root: &Path, path: &Path) -> bool {
    if !path.is_absolute() || !root.is_absolute() {
        return false;
    }
    let (root, path) = (resolve(root), resolve(path));
    path != root && path.starts_with(&root)
}

fn same_dir(a: &Path, b: &Path) -> bool {
    resolve(a) == resolve(b)
}

/// [`Inputs`] from loaded settings and this process's environment.
pub fn inputs_from(settings: &crate::config::Settings) -> Inputs {
    let root = settings.identity.workspace_root.clone();
    let env_set = |k: &str| std::env::var(k).ok().is_some_and(|v| !v.trim().is_empty());
    let tier2 = settings.identity.tier2_dir.clone();
    Inputs {
        test: settings.instance.test,
        current_dir: std::env::current_dir().ok(),
        tier2_dir: (!tier2.as_os_str().is_empty()).then_some(tier2),
        vault_dir: settings.obsidian.vault_dir(),
        discord_token: env_set("DISCORD_BOT_TOKEN"),
        ntfy: settings.ntfy.is_some(),
        work_enabled: settings.work.enabled,
        work_repos: settings.work.repos.len(),
        engineer_draft_prs: engineer_draft_prs(&root, settings),
        nodes_enabled: settings.nodes.enabled,
        vault_sync_enabled: settings.vault_sync.enabled,
        backup_repository: settings.backup.repository.clone(),
        backup_hdd_uuid: settings.backup.hdd_uuid.is_some(),
        offsite_config_present: Path::new(crate::backup_offsite::DEFAULT_CONFIG).exists(),
        dns_token: env_set("CF_API_TOKEN") || env_file_value(&root.join(".env"), "CF_API_TOKEN").is_some(),
        gmail_account: !settings.gmail.account.trim().is_empty(),
        workspace_root: root,
    }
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

/// Load the settings and build the report.
pub fn check() -> Result<Report> {
    let settings = crate::config::Settings::load()?;
    Ok(report(&inputs_from(&settings)))
}

// ── the start gate ─────────────────────────────────────────────────────────

/// The first two arguments that do not start with `-`.
fn positionals(args: &[OsString]) -> (Option<String>, Option<String>) {
    let mut it = args.iter().map(|a| a.to_string_lossy().into_owned()).filter(|a| !a.starts_with('-'));
    (it.next(), it.next())
}

/// True for the long-running entry points: every `nucleus` command a job of
/// `tools/jobs.toml` runs, plus `backup offsite run` and `broker serve`.
/// `args` are the command's arguments after its name.
pub fn is_entry_point(command: &str, args: &[OsString]) -> bool {
    let (a, b) = positionals(args);
    match command {
        "discord" | "dashboard" | "distiller" | "news-fetcher" | "gmail-metabolism" | "skill-gap-learner"
        | "vault-check" => true,
        "reminders" => a.as_deref() == Some("due"),
        "work" => a.as_deref() == Some("tick"),
        "backup" => a.as_deref() == Some("run") || (a.as_deref() == Some("offsite") && b.as_deref() == Some("run")),
        "vault-sync" => a.as_deref() == Some("run"),
        "node" => a.as_deref() == Some("serve"),
        "broker" => a.as_deref() == Some("serve"),
        _ => false,
    }
}

/// `node serve`: started in its configuration folder, not in the workspace.
pub fn runs_from_its_own_folder(command: &str, args: &[OsString]) -> bool {
    command == "node" && positionals(args).0.as_deref() == Some("serve")
}

/// Entry points a test instance never runs, whatever the check says: the
/// mail sweep works only through the connector tools, and the off-site copy
/// reads a root-owned configuration that no instance setting changes.
pub fn refused_in_test(command: &str, args: &[OsString]) -> Option<&'static str> {
    let (a, b) = positionals(args);
    match command {
        "gmail-metabolism" => Some("the mail sweep works only through the Claude account's connector tools"),
        "backup" if a.as_deref() == Some("offsite") && b.as_deref() == Some("run") => {
            Some("the off-site copy uploads to the real bucket from a root-owned configuration")
        }
        _ => None,
    }
}

/// Run before every command of the `nucleus` binary. Does nothing unless
/// the command is a long-running entry point ([`is_entry_point`]) and this
/// process belongs to a test instance ([`roots_of_this_process`]); then the
/// command starts only when the check passes.
pub fn start_gate(command: &str, args: &[OsString]) -> Result<()> {
    if !is_entry_point(command, args) || !any_marked_test(&roots_of_this_process()) {
        return Ok(());
    }
    if let Some(why) = refused_in_test(command, args) {
        bail!("`nucleus {command}` does not run in a test instance ([instance] test = true): {why}");
    }
    let settings = match crate::config::Settings::load() {
        Ok(s) => s,
        Err(e) => bail!("`nucleus {command}` does not start: this is a test instance and its settings cannot be checked: {e:#}"),
    };
    let mut inputs = inputs_from(&settings);
    if runs_from_its_own_folder(command, args) {
        // The node daemon runs from its root-owned configuration folder,
        // whose `.env` names the workspace (ADR-047): the working-folder
        // rule does not apply to it.
        inputs.current_dir = Some(inputs.workspace_root.clone());
    }
    let report = report(&inputs);
    if !report.test {
        // A folder of this process is marked, but the settings this process
        // loads are not: a mix of two workspaces.
        bail!(
            "`nucleus {command}` does not start: a nucleus.toml of this process marks a test instance, but the \
             settings it loads do not ([instance] test); run it from the test instance's workspace root"
        );
    }
    if !report.passes() {
        bail!("`nucleus {command}` does not start in this test instance:\n\n{}", report.render());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn passing(root: &Path) -> Inputs {
        Inputs {
            test: true,
            workspace_root: root.to_path_buf(),
            current_dir: Some(root.to_path_buf()),
            tier2_dir: Some(root.join("memory/tier2")),
            vault_dir: root.join("vault"),
            engineer_draft_prs: Ok(0),
            ..Inputs::default()
        }
    }

    fn root() -> tempfile::TempDir {
        tempfile::tempdir().unwrap()
    }

    #[test]
    fn instance_check_passes_with_every_action_off() {
        let d = root();
        let r = report(&passing(d.path()));
        assert!(r.passes(), "{}", r.render());
        let wa = r.actions.iter().find(|a| a.name == "WhatsApp").unwrap();
        assert_eq!(wa.state, State::File);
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
        assert_eq!(t, vec!["Bash(rm -rf *)".to_string(), CONNECTOR_DENY.to_string()]);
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
    fn instance_entry_points() {
        let a = |v: &[&str]| v.iter().map(OsString::from).collect::<Vec<_>>();
        assert!(is_entry_point("dashboard", &a(&[])));
        assert!(is_entry_point("reminders", &a(&["due"])));
        assert!(!is_entry_point("reminders", &a(&["add", "--at", "now"])));
        assert!(is_entry_point("work", &a(&["tick"])));
        assert!(!is_entry_point("work", &a(&["list"])));
        assert!(is_entry_point("backup", &a(&["run", "--scheduled"])));
        assert!(is_entry_point("backup", &a(&["offsite", "run"])));
        assert!(!is_entry_point("backup", &a(&["status"])));
        assert!(is_entry_point("node", &a(&["serve"])));
        assert!(is_entry_point("vault-sync", &a(&["run"])));
        assert!(!is_entry_point("instance", &a(&["check"])));
        assert!(refused_in_test("gmail-metabolism", &a(&[])).is_some());
        assert!(refused_in_test("backup", &a(&["offsite", "run"])).is_some());
        assert!(refused_in_test("backup", &a(&["run"])).is_none());
        assert!(runs_from_its_own_folder("node", &a(&["serve"])));
        assert!(!runs_from_its_own_folder("dashboard", &a(&[])));
    }
}
