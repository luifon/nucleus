//! `nucleus sandbox` — the Claude Code write sandbox (ADR-041 layer 2).
//!
//!   nucleus sandbox settings --profile <p>   # the settings object, as JSON
//!   nucleus sandbox settings --user-fallback # the user-level fallback, or {}
//!   nucleus sandbox show [--profile <p>]     # the write lists, for review
//!   nucleus sandbox collect [--days N]       # violations → allowWrite proposals
//!   nucleus sandbox doctor                   # can this machine run the sandbox?
//!
//! None of them changes a file. `settings --profile interactive` is what
//! `tools/sandbox/install-sandbox-settings.sh` writes into
//! `~/.config/nucleus/sandbox/interactive.json`, which
//! `tools/claude-wrapper.zsh` passes as `--settings`. The hidden
//! `replace-file` is the installer's compare-and-replace of the user
//! settings file (`crate::sandbox::replace`). The workspace is `--workspace`, else
//! `NUCLEUS_WORKSPACE_ROOT` (after reading `.env` in the current folder),
//! else the current folder.

use crate::sandbox::{Sandbox, WriteProfile, collect, doctor, replace};
use anyhow::{Context, Result, bail};
use clap::{Parser, Subcommand};
use std::path::PathBuf;

#[derive(Parser)]
#[command(name = "sandbox", about = "Claude Code write sandbox (ADR-041 layer 2): per-profile write lists, violations, machine check")]
struct Cli {
    /// The Nucleus workspace (default: NUCLEUS_WORKSPACE_ROOT, else the
    /// current folder).
    #[arg(long, global = true)]
    workspace: Option<PathBuf>,
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Print the settings object a session of this profile gets (compact
    /// JSON). Nucleus profiles honour `[sandbox] enabled`: while it is
    /// false they print {"sandbox":{"enabled":false}}.
    Settings {
        /// interactive, utility, agentic, code or no-bash.
        #[arg(long, required_unless_present = "user_fallback", conflicts_with = "user_fallback")]
        profile: Option<String>,
        /// Print the user-level fallback the installer merges into the user
        /// settings file (`[sandbox] user_fallback`), or {} when it is off.
        #[arg(long)]
        user_fallback: bool,
        /// Print the profile's full settings even while the switch is off.
        #[arg(long)]
        as_if_enabled: bool,
        /// Print the whole `--settings` value of a session that runs in the
        /// workspace with this profile (ADR-049 C4): the sandbox plus, when
        /// the session cannot write this binary, the status line, the
        /// skill-use hook and the file-tool deny rules. The WhatsApp bot
        /// uses it, so the program is the binary it runs.
        #[arg(long, conflicts_with_all = ["user_fallback", "as_if_enabled"])]
        session: bool,
    },
    /// Print the write lists of every profile (or one), whatever the switch.
    Show {
        #[arg(long)]
        profile: Option<String>,
        #[arg(long)]
        json: bool,
    },
    /// Read the sandbox violations in the session transcripts of the last
    /// days and propose allowWrite entries. Reads only.
    Collect {
        /// How many days back to read.
        #[arg(long, default_value_t = 7)]
        days: u32,
        /// The profile the proposals are for.
        #[arg(long, default_value = "interactive")]
        profile: String,
        /// The transcripts folder (default ~/.claude/projects).
        #[arg(long)]
        projects_dir: Option<PathBuf>,
        /// Also read the sessions Nucleus spawned (its run logs list them).
        #[arg(long)]
        include_bots: bool,
        /// Also read `Read-only file system` errors (always on Linux, where
        /// the sandbox reports no violations itself).
        #[arg(long)]
        error_text: bool,
        /// Read only the sessions started in this folder.
        #[arg(long)]
        project: Option<PathBuf>,
        #[arg(long)]
        json: bool,
    },
    /// Put NEW at TARGET only if TARGET still has the content of
    /// --expect-sha256 (or does not exist, with --expect-absent); the
    /// previous content goes to BACKUP. Exit 3 when TARGET changed.
    #[command(hide = true)]
    ReplaceFile {
        #[arg(long, conflicts_with = "expect_absent", required_unless_present = "expect_absent")]
        expect_sha256: Option<String>,
        #[arg(long)]
        expect_absent: bool,
        new: PathBuf,
        target: PathBuf,
        backup: PathBuf,
    },
    /// Check this machine for what the sandbox needs (Seatbelt on macOS;
    /// bubblewrap, socat and user namespaces on Linux). Installs nothing.
    /// Exits 1 when a requirement is missing.
    Doctor {
        #[arg(long)]
        json: bool,
    },
}

fn workspace(cli: &Option<PathBuf>) -> Result<PathBuf> {
    if let Some(w) = cli {
        return Ok(w.clone());
    }
    let _ = dotenvy::dotenv();
    match std::env::var_os("NUCLEUS_WORKSPACE_ROOT").filter(|v| !v.is_empty()) {
        Some(w) => Ok(PathBuf::from(w)),
        None => std::env::current_dir().context("reading the current folder"),
    }
}

fn profile(s: &str) -> Result<WriteProfile> {
    WriteProfile::parse(s).with_context(|| {
        let names: Vec<&str> = WriteProfile::ALL.iter().map(|p| p.as_str()).collect();
        format!("unknown profile {s:?}; one of: {}", names.join(", "))
    })
}

pub async fn run(args: Vec<std::ffi::OsString>) -> Result<()> {
    let cli = Cli::parse_from(args);
    let ws = workspace(&cli.workspace)?;
    if !ws.is_absolute() {
        bail!("the workspace must be an absolute path: {}", ws.display());
    }
    match cli.cmd {
        Cmd::Settings { user_fallback: true, .. } => {
            let sb = Sandbox::load_for_workspace(&ws)?;
            match sb.user_fallback_value() {
                Some(v) => println!("{v}"),
                None => println!("{{}}"),
            }
        }
        Cmd::Settings { profile: p, as_if_enabled, session, .. } => {
            if session && cfg!(target_os = "linux") && crate::config::load_swarm(&ws)?.0.enabled {
                crate::sandbox::doctor::linux_swarm_dependencies(&crate::sandbox::doctor::Real)?;
            }
            let p = profile(p.as_deref().unwrap_or_default())?;
            // A bot profile follows the spawn rule (an invalid table with the
            // switch off gives the off settings, as in `Settings::load`); the
            // interactive profile and --as-if-enabled need a valid table.
            let mut sb = if p.is_bot() && !as_if_enabled {
                Sandbox::load_for_spawn(&ws)?
            } else {
                Sandbox::load_for_workspace(&ws)?
            };
            if as_if_enabled {
                sb.config.enabled = true;
                sb.config.interactive_enabled = true;
            }
            if !p.is_bot() && !sb.config.interactive_enabled && !session {
                println!("{{}}");
                return Ok(());
            }
            if session {
                let root = crate::session_settings::instance_root(&ws);
                let program = crate::session_settings::program();
                let claude_dir = crate::instance::claude_config_dir(&ws, Some(&root))
                    .or_else(|| std::env::var_os("CLAUDE_CONFIG_DIR").filter(|dir| !dir.is_empty()).map(PathBuf::from))
                    .unwrap_or_else(|| crate::instance::claude_home(&root));
                anyhow::ensure!(!sb.has_swarm_network() || claude_dir.is_absolute(),
                    "swarm-session-policy: CLAUDE_CONFIG_DIR must be absolute");
                sb.check_swarm_claude_policy(&claude_dir)?;
                let built = crate::session_settings::build(crate::session_settings::Session {
                    sandbox: Some(sb.settings_value(p)),
                    program: program.as_deref(),
                    root: &root,
                    cwd: &ws,
                    no_tools: false,
                    claude_dir: Some(&claude_dir),
                });
                anyhow::ensure!(!sb.has_swarm_network() || built.added,
                    "swarm-session-hook-required: this Claude session can change the connector gate executable");
                println!("{}", built.settings.unwrap_or_else(|| sb.settings_json(p)));
                return Ok(());
            }
            println!("{}", sb.settings_json(p));
        }
        Cmd::Show { profile: p, json } => {
            let sb = Sandbox::load_for_workspace(&ws)?;
            let profiles = match p {
                Some(p) => vec![profile(&p)?],
                None => WriteProfile::ALL.to_vec(),
            };
            if json {
                let map: serde_json::Map<String, serde_json::Value> = profiles
                    .iter()
                    .map(|p| (p.as_str().to_string(), serde_json::to_value(sb.lists(*p)).unwrap_or_default()))
                    .collect();
                println!("{}", serde_json::Value::Object(map));
            } else {
                println!("[sandbox] enabled = {} (Nucleus sessions; the interactive profile is installed separately)\n", sb.config.enabled);
                println!("Every profile can also write its working folder, the temp folder and its --add-dir folders, except where denyWrite says otherwise.\n");
                for p in profiles {
                    let l = sb.lists(p);
                    println!("{}:", p.as_str());
                    println!("  allowWrite (besides the working folder, the temp folder and --add-dir folders):");
                    if l.allow_write.is_empty() {
                        println!("    (none)");
                    }
                    for e in &l.allow_write {
                        println!("    {e}");
                    }
                    println!("  denyWrite:");
                    for e in &l.deny_write {
                        println!("    {e}");
                    }
                    println!();
                }
            }
        }
        Cmd::ReplaceFile { expect_sha256, expect_absent: _, new, target, backup } => {
            let expect = match expect_sha256 {
                Some(h) => replace::Expect::Sha256(h),
                None => replace::Expect::Absent,
            };
            match replace::replace(&new, &target, &expect, &backup)? {
                replace::Outcome::Replaced => {}
                replace::Outcome::Changed => {
                    eprintln!("{} changed since it was read; not replaced", target.display());
                    std::process::exit(3);
                }
            }
        }
        Cmd::Collect { days, profile: p, projects_dir, include_bots, error_text, project, json } => {
            let p = profile(&p)?;
            let sb = Sandbox::load_for_workspace(&ws)?;
            let projects_dir = match projects_dir {
                Some(d) => d,
                None => {
                    let home = sb.paths.as_ref().map(|p| p.home.clone()).context("HOME is not set")?;
                    if crate::instance::session_instance(&ws, None).test {
                        crate::instance::claude_projects_dir(&ws)
                    } else {
                        home.join(".claude/projects")
                    }
                }
            };
            let opts = collect::Options {
                projects_dir,
                since: chrono::Utc::now() - chrono::Duration::days(i64::from(days)),
                exclude_sessions: if include_bots { Default::default() } else { collect::bot_session_ids(&ws) },
                error_text: error_text || cfg!(target_os = "linux"),
                project: project.as_deref().map(crate::claude_session::project_dir_name),
            };
            let violations = collect::collect(&opts)?;
            let report = collect::propose(&violations, &sb, p);
            if json {
                println!("{}", serde_json::to_string_pretty(&report)?);
            } else {
                print_report(&report, violations.len(), days);
            }
        }
        Cmd::Doctor { json } => {
            let sb = Sandbox::load_for_workspace(&ws).ok();
            let mut checks = doctor::run(&doctor::Real, sb.as_ref());
            // Repository commands (package "sandboxed commands"): whether a
            // command sandbox can be set up and applies on this machine.
            let (ok, detail, fix) = crate::sandbox::command::doctor_line().await;
            checks.push(doctor::Check {
                name: "command-sandbox".into(),
                status: if ok { doctor::Status::Ok } else { doctor::Status::Missing },
                detail,
                fix,
            });
            // Linux: repositories whose commands have the network reach the
            // host's abstract unix sockets.
            // The settings of the workspace the doctor runs for, not of the
            // folder the process started in.
            let work = match crate::sandbox::command::workspace_work_settings(&ws) {
                Ok(w) => w,
                Err(e) => {
                    checks.push(doctor::Check {
                        name: "command-sandbox-settings".into(),
                        status: doctor::Status::Warn,
                        detail: format!("{e:#}"),
                        fix: None,
                    });
                    None
                }
            };
            if work.is_none() {
                checks.push(doctor::Check {
                    name: "command-sandbox-settings".into(),
                    status: doctor::Status::Info,
                    detail: format!("no [work] repositories checked: {} has no readable nucleus.toml", ws.display()),
                    fix: None,
                });
            }
            if let Some(work) = work {
                checks.push(doctor::Check {
                    name: "command-sandbox-settings".into(),
                    status: doctor::Status::Info,
                    detail: format!("{} repositories from {}", work.repos.len(), ws.join("nucleus.toml").display()),
                    fix: None,
                });
                let open: Vec<String> = work.repos.iter().filter(|r| r.sandbox_network).map(|r| r.repo.clone()).collect();
                if let Some(w) = crate::sandbox::command::network_warning(&open) {
                    checks.push(doctor::Check { name: "command-sandbox-network".into(), status: doctor::Status::Warn, detail: w, fix: None });
                }
                // Review S-09: one repository's unsandboxed commands stop
                // merges for every repository.
                if let Some(w) = work.merge_blocked_by_unsandboxed() {
                    checks.push(doctor::Check { name: "command-sandbox-unsandboxed".into(), status: doctor::Status::Warn, detail: w, fix: None });
                }
                // Review S-03: whether each repository's programs start
                // inside the sandbox, and which paths to add when not.
                for line in crate::sandbox::command::program_probes(&work, &ws).await {
                    checks.push(line);
                }
            }
            if json {
                println!("{}", serde_json::to_string_pretty(&checks)?);
            } else {
                for c in &checks {
                    let tag = match c.status {
                        doctor::Status::Ok => "ok     ",
                        doctor::Status::Missing => "MISSING",
                        doctor::Status::Warn => "warn   ",
                        doctor::Status::Info => "info   ",
                    };
                    println!("{tag} {}: {}", c.name, c.detail);
                    if let Some(f) = &c.fix {
                        if c.status != doctor::Status::Ok {
                            println!("        fix (not run): {f}");
                        }
                    }
                }
            }
            if !doctor::passed(&checks) {
                std::process::exit(1);
            }
        }
    }
    Ok(())
}

fn print_report(r: &collect::Report, total: usize, days: u32) {
    println!("{total} sandbox violation(s) in the last {days} day(s); proposals for the {} profile.\n", r.profile);
    if r.proposals.is_empty() {
        println!("No allowWrite entry to propose.");
    } else {
        println!("Proposed allowWrite entries:");
        for p in &r.proposals {
            let weak = if p.error_text_only { " (from error text only: check it)" } else { "" };
            println!("  {}  — {} denied write(s){weak}", p.entry, p.count);
            for e in &p.examples {
                println!("      {e}");
            }
        }
    }
    let section = |title: &str, m: &std::collections::BTreeMap<String, usize>| {
        if !m.is_empty() {
            println!("\n{title}");
            for (k, n) in m {
                println!("  {n:>4}  {k}");
            }
        }
    };
    section("Denied on purpose (denyWrite), not proposed:", &r.denied_on_purpose);
    section("Already covered, or protected by Claude Code itself:", &r.covered);
    section("Other denials (network, Unix sockets, reads), for information:", &r.other);
    if let Some(t) = &r.toml {
        println!("\nTo accept them, put this in nucleus.toml and run tools/sandbox/install-sandbox-settings.sh again:\n\n{t}");
    }
}
