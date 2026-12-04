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
#[cfg(test)]
mod s10_rules_tests;

const USAGE: &str = "\
nucleus — Nucleus services and operator tools

Usage: nucleus <command> [args...]

Services (run by launchd):
  distiller             daily diary distillation pass
  reminders <sub>       time-triggered notifications (due|add|list|show|…)
  skill-gap-learner     transcript sweep + curator (learn|sweep|backfill)
  skill-learner-machine this machine's own sessions, filed with the primary (ADR-049)
  discord               Discord bot daemon
  gmail-metabolism      daily inbox sweep
  vault-check           weekly structural check of the Obsidian vault
  backup <sub>          encrypted daily backup to the homelab (run|status|plan|guard|snapshots|check|restore|offsite)
  news-fetcher          feed pull + profile ranking → widget feed
  dashboard             web dashboard + API
  node <sub>            multi-machine node daemon over the tailnet (serve|keygen|pubkey|caps|check)
  vault-sync <sub>      the vault on every node (run|gate|status|resolve|conflicts|stignore|commit)
  deploy <sub>          job templates from tools/jobs.toml (units)
  instance check        outward actions of this instance; refuses a wrong test instance (ADR-049)
  models show           the table of models per level and the latest choice per level (ADR-049)
  intake --words -      give work in your own words; intake show lists arrivals (ADR-049)
  services check        one pass of the service watch (the services-check job; ADR-049)
  swarm status          this node's role, term and permit; swarm report is the swarm-report job (ADR-049)

Operator tools:
  session-search        FTS5 search over session transcripts
  vault-search          FTS5 search over the Obsidian vault
  session-send          send a message into another agent session
  skills <sub>          skill suggestions (suggestions list|show|accept|…, suggest)
  usage <sub>           token and cost accounting (refresh|report)
  tasks <sub>           background tasks (start|list|status|output|cancel|sweep)
  needs-you <sub>       what waits on you (list|preview)
  work <sub>          issue pipeline (tick|list|show|reply|approve-plan|…)
  home <sub>           shared Home widget feeds (attention|calendar|study|vault)
  needs-me <sub>        actions that need the operator (list|add|edit|…)
  events <sub>          report and list pipeline events (emit|list)
  approvals <sub>       ask-me-first approvals (hook|list|show|allow|deny|rules|tick|…)
  delete-guard <sub>    Bash PreToolUse hook: dry run before deletes (hook|check)
  actions <sub>         Nucleus's own actions from its stores (list|check)
  engineers <sub>       per-repository engineers (list|add|resolve|show|ask|publish|output)
  areas <sub>           area agents (list|run)
  agents <sub>          agent profiles: knowledge, reviews, automatic mode, track record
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
    #[cfg(target_os = "macos")]
    if let Some(result) = nucleus_core::node::signer_caller::early_entry() {
        return result;
    }
    nucleus_core::swarm::gate::bind_process();
    let mut args = std::env::args_os().skip(1);
    if args.next().as_deref() == Some(std::ffi::OsStr::new("approvals"))
        && args.next().as_deref() == Some(std::ffi::OsStr::new("connector-gate"))
        && nucleus_core::swarm::gate::off_before_hooks()
    {
        return Ok(());
    }

    // Keep the forwarded id before the runtime starts a thread.
    nucleus_core::swarm::forward::take_forward_env();
    let result = tokio::runtime::Builder::new_multi_thread().enable_all().build()?.block_on(run_main());
    match result {
        Err(e) if nucleus_core::swarm::gate::waits(&e).is_some() => {
            eprintln!("{e:#}");
            Ok(())
        }
        r => r,
    }
}

async fn run_main() -> Result<()> {
    // ADR-043 (review r3 L1): every store migrates only its registered
    // schema, so a database missing from the registry fails at its first
    // open instead of running without update snapshots.
    nucleus_core::migrate::install_registry(schemas::ALL);
    // ADR-049 S10: the write functions of the stores owned outside core,
    // for a returning node's change records (the node daemon applies them).
    nucleus_core::swarm::changes::register(std::sync::Arc::new(reminders::store::ChangeApplier));
    nucleus_core::swarm::changes::register(std::sync::Arc::new(news_fetcher::store::ChangeApplier));
    nucleus_core::swarm::changes::register(std::sync::Arc::new(nucleus_dashboard::ChatChangeApplier));
    nucleus_core::swarm::changes::register(std::sync::Arc::new(gmail::ChangeApplier));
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

    let approvals_input = if name == "approvals" && argv.len() == 2 && argv.get(1).is_some_and(|a| a == "hook")
        && nucleus_core::swarm::gate::off_before_hooks()
    {
        use std::io::Read;
        let mut input = String::new();
        std::io::stdin().read_to_string(&mut input)?;
        if !nucleus_core::cmd::approvals::hook_needs_approvals(&input) {
            return Ok(());
        }
        Some(input)
    } else {
        None
    };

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
    // ADR-049 S6 (ruling D-S6.1): a control job's command on a node without
    // a control permit exits 0 at once with one log line and writes nothing
    // (every control job is installed and started on every node).
    {
        let args: Vec<String> = argv.iter().skip(1).map(|a| a.to_string_lossy().into_owned()).collect();
        if nucleus_core::swarm::role::control_job_command(&name, &args).is_some() {
            if let Some(root) = nucleus_core::config::Settings::load().ok().and_then(|s| s.workspace_root().ok()) {
                if let Some(line) = nucleus_core::swarm::role::control_job_gate(&root, &name, &args) {
                    eprintln!("{line}");
                    std::process::exit(0);
                }
            }
        }
    }
    // ADR-049 §6 step 2: every command but a few read-only ones resolves its
    // workspace root here; a mix of a test and a live root is refused, and in
    // a test instance the command runs only when `nucleus instance check`
    // passes (core/src/instance.rs start_gate).
    if let Err(e) = nucleus_core::instance::start_gate(&name, &argv[1..]) {
        if status_line {
            print!("{}", nucleus_core::usage::limits::FIXED_TEXT);
            std::process::exit(0);
        }
        return Err(e);
    }
    // ADR-049 S4b (ruling D-S4.1): on a worker, a command of a family that
    // writes a shared database runs on the replica (reading), is forwarded
    // to the primary (its output and exit status come back), or stays
    // refused with its reason (core/src/swarm/forward.rs, TABLE).
    if name != "needs-me" && nucleus_core::swarm::forward::is_family(&name) {
        let args: Vec<String> = argv.iter().skip(1).map(|a| a.to_string_lossy().into_owned()).collect();
        // The workspace the command itself uses; settings that cannot be
        // read leave the command to report it.
        if let Some(root) = nucleus_core::config::Settings::load().ok().and_then(|s| s.workspace_root().ok()) {
            if let Some(code) = nucleus_core::swarm::forward::at_start(&root, &name, &args, family_tree(&name)).await.map_err(anyhow::Error::new)? {
                std::process::exit(code);
            }
        }
    }
    // ADR-049 S4b: one forwarded command on the primary, started by the node
    // daemon with the caller statement in its environment (hidden).
    if name == nucleus_core::swarm::forward::RUN_COMMAND {
        nucleus_core::init_tracing_stderr();
        let ws = nucleus_core::config::Settings::load()?.workspace_root()?;
        return nucleus_core::swarm::forward::run_job(&ws, &std::env::current_exe()?, family_tree).await;
    }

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
            | "work"
            | "events"
            | "skills"
            | "approvals"
            | "actions"
            | "generations"
            | "rollback"
            | "self-test"
            | "schema-versions"
            | "engineers"
            | "areas"
            | "agents"
            | "secrets"
            | "sandbox"
            | "deploy"
            | "instance"
            | "models"
            | "intake"
            | "services"
            | "swarm"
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
        "machine-upkeep" => {
            no_args(&name, &sub, "refresh this machine's session index and usage records (with [swarm] on)")?;
            distiller::machine_upkeep(sub).await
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
        "skill-learner-machine" => skill_gap_learner::run_machine(sub).await,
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
        "work" => nucleus_core::cmd::work::run(sub).await,
        "events" => nucleus_core::cmd::events::run(sub).await,
        "approvals" => match approvals_input {
            Some(input) => nucleus_core::cmd::approvals::run_hook_text(&input, false).await,
            None => nucleus_core::cmd::approvals::run(sub).await,
        },
        "actions" => nucleus_core::cmd::actions::run(sub).await,
        "generations" => generations::run(sub).await,
        "rollback" => generations::run_rollback(sub).await,
        "self-test" => generations::run_self_test(sub, schemas::ALL).await,
        "schema-versions" => {
            no_args(&name, &sub, "print the migration versions of every database as JSON")?;
            generations::print_schema_versions(schemas::ALL)
        }
        "engineers" => nucleus_core::cmd::engineers::run(sub).await,
        "areas" => nucleus_core::cmd::areas::run(sub).await,
        "agents" => nucleus_core::cmd::agents::run(sub).await,
        "node" => nucleus_core::cmd::node::run(sub).await,
        "secrets" => nucleus_core::cmd::secrets::run(sub).await,
        "sandbox" => nucleus_core::cmd::sandbox::run(sub).await,
        "broker" => nucleus_core::cmd::broker::run(sub).await,
        "vault-sync" => nucleus_core::cmd::vault_sync::run(sub).await,
        "deploy" => deploy::run(sub).await,
        "instance" => nucleus_core::cmd::instance::run(sub).await,
        "models" => nucleus_core::cmd::models::run(sub).await,
        "intake" => nucleus_core::cmd::intake::run(sub).await,
        "services" => nucleus_core::cmd::services::run(sub).await,
        "swarm" => nucleus_core::cmd::swarm::run(sub).await,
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

/// The parser of each family a worker forwards or runs on the replica
/// (ADR-049 S4b).
fn family_tree(name: &str) -> Option<clap::Command> {
    Some(match name {
        "reminders" => reminders::command_tree(),
        "needs-me" => nucleus_core::cmd::attention::command_tree(),
        "tasks" => nucleus_core::cmd::tasks::command_tree(),
        "work" => nucleus_core::cmd::work::command_tree(),
        "intake" => nucleus_core::cmd::intake::command_tree(),
        "skills" => nucleus_core::cmd::skills::command_tree(),
        "agents" => nucleus_core::cmd::agents::command_tree(),
        "events" => nucleus_core::cmd::events::command_tree(),
        "services" => nucleus_core::cmd::services::command_tree(),
        "models" => nucleus_core::cmd::models::command_tree(),
        "skill-gap-learner" => skill_gap_learner::command_tree(),
        _ => return None,
    })
}


#[cfg(test)]
mod forward_table_tests {
    /// ADR-049 S4b: every subcommand of every family a worker forwards or
    /// runs on the replica is in the table (core has no reminders parser).
    #[test]
    fn every_subcommand_of_every_family_is_forwarded_local_or_refused() {
        use nucleus_core::swarm::forward::{entry, leaves, FAMILIES, TABLE};
        for (family, _) in FAMILIES {
            let tree = super::family_tree(family).expect("a parser for every family");
            let paths = leaves(&tree);
            let missing: Vec<String> = paths.iter().filter(|p| entry(family, p).is_none()).map(|p| format!("`{family} {}`", p.join(" "))).collect();
            assert!(missing.is_empty(), "neither forwarded, local nor refused on a worker: {}", missing.join(", "));
            for e in TABLE.iter().filter(|e| e.family == *family) {
                let p: Vec<String> = e.path.iter().map(|s| s.to_string()).collect();
                assert!(paths.contains(&p), "the table names `{family} {}`, which does not exist", p.join(" "));
            }
        }
    }
}
