//! `nucleus` — the single binary every Nucleus service runs as (ADR-030).
//!
//! There used to be nine executables. macOS ties a privacy grant to the exact
//! code hash of the binary it was given to, so each `cargo build --release`
//! invalidated every grant and the next unattended run re-prompted — on
//! 2026-09-09 that left the distiller blocked on a dialog for five hours while
//! the operator slept. One binary, signed with a stable identity
//! (`tools/build.sh`), means one grant that survives rebuilds.
//!
//! Each subcommand is a library crate exposing `run(args)`. This file only
//! dispatches: it takes argv, hands the tail to the matching crate, and does
//! nothing else. Service behaviour belongs in the service crate.

use anyhow::{Result, bail};
use std::ffi::OsString;

mod schemas;
mod stores;
const USAGE: &str = "\
nucleus — Nucleus services and operator tools

Usage: nucleus <command> [args...]

Services (run by launchd):
  distiller             daily diary distillation pass
  reminders <sub>       time-triggered notifications (due|add|list|show|…)
  skill-gap-learner     transcript sweep + curator (learn|sweep|backfill)
  discord               Discord bot daemon
  gmail-metabolism      daily inbox sweep
  vault-check           weekly structural check of the Obsidian vault
  backup <sub>          encrypted daily backup to the homelab (run|status|plan|guard|snapshots|check|restore|offsite)
  news-fetcher          feed pull + profile ranking → widget feed
  dashboard             web dashboard + API
  vault-sync <sub>      regenerate credential exclusions (stignore)
  deploy <sub>          job templates from tools/jobs.toml (units)
  instance check        outward actions of this instance; refuses a wrong test instance (ADR-049)
  models show           the table of models per level and the latest choice per level (ADR-049)

Operator tools:
  session-search        FTS5 search over session transcripts
  vault-search          FTS5 search over the Obsidian vault
  session-send          send a message into another agent session
  skills <sub>          skill suggestions (suggestions list|show|accept|…, suggest)
  usage <sub>           token and cost accounting (refresh|report)
  tasks <sub>           background tasks (start|list|status|output|cancel|sweep)
  needs-you <sub>       what waits on you (list|preview)
  home <sub>           shared Home widget feeds (attention|calendar|study|vault)
  needs-me <sub>        actions that need the operator (list|add|edit|…)
  operator-auth <sub>   dashboard operator authentication
  delete-guard <sub>    Bash PreToolUse hook: dry run before deletes (hook|check)
  agents <sub>          learned skill edits and reviewer trust
  secrets <sub>         credential cleanup scan, read-only (scan|cleanup)
  sandbox <sub>         Claude Code write sandbox lists (settings|show|collect|doctor)
  broker <sub>          login broker (serve|status|unlock|lock|login)

Updates (ADR-043):
  generations <sub>     kept builds and the check window (install|supervise|status|keep|rollback-now)
  rollback              install the previous generation again
  self-test             check this build without writing to the databases
  schema-versions       the migration versions of every database, as JSON
  stores migrate        open and migrate the workspace databases
  --version             print the version

Every command accepts --help.
";

/// Reject arguments for a subcommand that accepts none, and answer `--help`
/// instead of starting the service.
fn no_args(name: &str, sub: &[OsString], what: &str) -> Result<()> {
    let extra: Vec<String> = sub.iter().skip(1).map(|a| a.to_string_lossy().into_owned()).collect();
    if extra.is_empty() {
        return Ok(());
    }
    if extra.iter().any(|a| a == "-h" || a == "--help") {
        println!("nucleus {name} — {what}\n\nTakes no arguments.");
        std::process::exit(0);
    }
    bail!("nucleus {name} takes no arguments (got: {})", extra.join(" "));
}

fn main() -> Result<()> {
    tokio::runtime::Builder::new_multi_thread().enable_all().build()?.block_on(run_main())
}

async fn run_main() -> Result<()> {
    // ADR-043 (review r3 L1): every store migrates only its registered
    // schema, so a database missing from the registry fails at its first
    // open instead of running without update snapshots.
    nucleus_core::migrate::install_registry(schemas::ALL);
    let mut argv: Vec<OsString> = std::env::args_os().collect();
    if argv.len() < 2 {
        print!("{USAGE}");
        std::process::exit(2);
    }
    let cmd = argv.remove(1);
    let name = cmd.to_string_lossy().to_string();

    if name == "stores" {
        return stores::run(argv).await;
    }
    // This recovery command verifies and uses the private checkpoint before
    // consulting the installed tree, which may have an unreadable config.
    if name == "generations" && argv.get(1).is_some_and(|arg| arg == "return-previous") {
        return generations::run(argv).await;
    }

    // Read by the install and by every check round of the window (ADR-043):
    // no tracing setup, no settings, no I/O.
    if matches!(name.as_str(), "--version" | "-V" | "version") {
        println!("nucleus {}", env!("CARGO_PKG_VERSION"));
        return Ok(());
    }

    // `skills record-use` runs inside a session's tool call (the `Skill`
    // hook): its whole run, start gates included, ends after the deadline.
    if name == "skills" && argv.get(1).is_some_and(|a| a == "record-use") {
        // The `--settings` hook names the instance root: the deadline's
        // failure line goes there (a real, absolute folder with `memory/`).
        let ws = argv
            .iter()
            .position(|a| a == "--workspace")
            .and_then(|i| argv.get(i + 1))
            .map(std::path::PathBuf::from)
            .filter(|w| w.is_absolute() && w.join("memory").is_dir());
        std::thread::spawn(move || {
            std::thread::sleep(nucleus_core::cmd::skills::RECORD_DEADLINE);
            if let Some(w) = &ws {
                nucleus_core::skill_learner::uses::log_failure(w, "deadline");
            }
            std::process::exit(nucleus_core::skill_learner::uses::EXIT_DEADLINE);
        });
    }
    // `usage limit-reading` is the status line command of every session
    // Nucleus starts (ADR-049 C4): the same, with its own deadline. Its
    // stdout is the status line, so it prints its fixed text when ended.
    let status_line = name == "usage" && argv.get(1).is_some_and(|a| a == "limit-reading");
    if status_line {
        nucleus_core::usage::limits::end_group_on_term();
        std::thread::spawn(|| {
            std::thread::sleep(nucleus_core::usage::limits::DEADLINE);
            nucleus_core::usage::limits::end_operator_group();
            print!("{}", nucleus_core::usage::limits::FIXED_TEXT);
            std::process::exit(0);
        });
    }

    // ADR-043 §4: while a rollback restores database snapshots, no command
    // that can write to them runs (the rollback and the checks still do).

    let roots = nucleus_core::restore_gate::roots_of_this_process();
    if let Err(e) = nucleus_core::restore_gate::check(&name, &roots) {
        // ADR-049 C1 fix round M2: a task worker refused by the install
        // gate records it, so the sweep marks its task as stopped by an
        // install and the run starts its step again.
        if name == "tasks" && argv.get(1).is_some_and(|a| a == "run") && nucleus_core::tasks::stopped_by_install(&e) {
            if let Some(id) = argv.get(2).map(|a| a.to_string_lossy().into_owned()) {
                for root in &roots {
                    nucleus_core::tasks::note_stopped_by_install(root, &id);
                }
            }
        }
        // ADR-049 C4: a refused status line command still prints a status
        // line.
        if status_line {
            print!("{}", nucleus_core::usage::limits::FIXED_TEXT);
            std::process::exit(0);
        }
        return Err(e);
    }
    nucleus_core::instance::configure_root(&argv[1..])?;

    // Rebuild argv for the subcommand as `nucleus <cmd>` + the rest, so clap's
    // usage line reads the way the operator typed it.
    let mut sub: Vec<OsString> = vec![OsString::from(format!("nucleus {name}"))];
    sub.extend(argv.into_iter().skip(1));

    // The delete guard (ADR-041) is a Claude Code hook: its stdout is the
    // hook's JSON answer, so it runs before any logging is set up and never
    // logs.
    if name == "delete-guard" {
        std::process::exit(delete_guard::run(sub));
    }

    // Operator tools print their result on stdout; their logs go to stderr.
    if status_line || matches!(
        name.as_str(),
        "tasks"
            | "home"
            | "needs-me"
            | "session-send"
            | "session-search"
            | "skills"
            | "operator-auth"
            | "generations"
            | "rollback"
            | "self-test"
            | "schema-versions"
            | "agents"
            | "secrets"
            | "sandbox"
            | "deploy"
            | "instance"
            | "models"
    ) {
        nucleus_core::init_tracing_stderr();
    } else {
        nucleus_core::init_tracing();
    }

    match name.as_str() {
        // Services that take no arguments. Without this guard a typo or a
        // `--help` silently STARTS them: `nucleus distiller --help` ran a full
        // distillation pass, because the crate ignores argv.
        "distiller" => {
            no_args(&name, &sub, "run one daily diary distillation pass")?;
            distiller::run(sub).await
        }
        "discord" => {
            no_args(&name, &sub, "run the Discord bot daemon")?;
            discord::run(sub).await
        }
        "news-fetcher" => news_fetcher::run(sub).await,
        "dashboard" => {
            no_args(&name, &sub, "serve the web dashboard and its API")?;
            nucleus_dashboard::run(sub).await
        }
        "reminders" => reminders::run(sub).await,
        "needs-you" => reminders::needs_you::run(sub).await,
        "skill-gap-learner" => skill_gap_learner::run(sub).await,
        "gmail-metabolism" => gmail::run(sub).await,
        "session-search" => nucleus_core::cmd::session_search::run(sub).await,
        "vault-search" => nucleus_core::cmd::vault_search::run(sub).await,
        "vault-check" => vault_check::run(sub).await,
        "backup" => backup::run(sub).await,
        "session-send" => nucleus_core::cmd::session_send::run(sub).await,
        "skills" => nucleus_core::cmd::skills::run(sub).await,
        "usage" => nucleus_core::cmd::usage::run(sub).await,
        "home" => nucleus_core::cmd::home::run(sub).await,
        "needs-me" => nucleus_core::cmd::attention::run(sub).await,
        "tasks" => nucleus_core::cmd::tasks::run(sub).await,
        "operator-auth" => nucleus_core::cmd::operator_auth::run(sub).await,
        "generations" => generations::run(sub).await,
        "rollback" => generations::run_rollback(sub).await,
        "self-test" => generations::run_self_test(sub, schemas::ALL).await,
        "schema-versions" => {
            no_args(&name, &sub, "print the migration versions of every database as JSON")?;
            generations::print_schema_versions(schemas::ALL)
        }
        "agents" => nucleus_core::cmd::agents::run(sub).await,
        "secrets" => nucleus_core::cmd::secrets::run(sub).await,
        "sandbox" => nucleus_core::cmd::sandbox::run(sub).await,
        "broker" => nucleus_core::cmd::broker::run(sub).await,
        "vault-sync" => nucleus_core::cmd::vault_sync::run(sub).await,
        "deploy" => deploy::run(sub).await,
        "instance" => nucleus_core::cmd::instance::run(sub).await,
        "models" => nucleus_core::cmd::models::run(sub).await,
        "-h" | "--help" | "help" => {
            print!("{USAGE}");
            Ok(())
        }
        other => {
            eprint!("{USAGE}");
            bail!("unknown command: {other}");
        }
    }
}
