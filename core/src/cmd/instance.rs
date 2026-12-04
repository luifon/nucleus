//! `nucleus instance check` — the outward actions of this instance and
//! their state (ADR-049 §6 step 2, `crate::instance`).
//!
//! Prints every outward action as off, file or ON, and the path rules of a
//! test instance. Exits 1 in a test instance when an action is ON or a path
//! is refused; outside a test instance it only prints. Run it from the
//! workspace root (where `nucleus.toml` and `.env` are).

use anyhow::Result;
use clap::{Parser, Subcommand};

#[derive(Parser)]
#[command(name = "instance", about = "This instance's outward actions and the test-instance check (ADR-049)")]
struct Cli {
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Print every outward action with its state; exit 1 in a test instance
    /// when one is ON or a path rule is refused.
    Check {
        /// Exact install selection. With no list, use the full job selection.
        #[arg(long, value_delimiter = ',')]
        jobs: Vec<String>,
        /// Also require the optional dashboard chat persona.
        #[arg(long)]
        dashboard_chat: bool,
    },
    /// Print the swarm and node switches for the job installers.
    JobSwitches {
        #[arg(long)]
        workspace_root: std::path::PathBuf,
    },
    /// Print the machine-wide names of this workspace's instance as
    /// `KEY=value` lines (for the install scripts; ADR-049 package 2). A
    /// test instance whose prefix is missing or invalid, or whose names
    /// already exist on the machine without its install marker, is refused
    /// (exit 2).
    Names {
        /// The workspace (default NUCLEUS_WORKSPACE_ROOT, else the current folder).
        #[arg(long)]
        workspace_root: Option<std::path::PathBuf>,
        /// linux or macos (default: this system).
        #[arg(long)]
        os: Option<String>,
        /// Read the machine under this folder instead of / (tests).
        #[arg(long, default_value = "/")]
        sysroot: std::path::PathBuf,
        /// The home folder whose user units and agents are checked (default $HOME).
        #[arg(long)]
        home: Option<std::path::PathBuf>,
        /// Skip the broad user LaunchAgents scan when the caller checks
        /// its own exact destinations or writes no LaunchAgents.
        #[arg(long, hide = true)]
        skip_user_launch_agents: bool,
    },
}

pub async fn run(args: Vec<std::ffi::OsString>) -> Result<()> {
    let cli = Cli::parse_from(args);
    match cli.cmd {
        Cmd::JobSwitches { workspace_root } => {
            let (swarm, _, _) = crate::config::load_swarm(&workspace_root)?;
            let (nodes, _) = crate::config::load_vault_sync(&workspace_root)?;
            println!("{} {}", swarm.enabled, nodes.enabled);
            Ok(())
        }
        Cmd::Names { workspace_root, os, sysroot, home, skip_user_launch_agents } => {
            let root = workspace_root
                .or_else(|| std::env::var_os("NUCLEUS_WORKSPACE_ROOT").map(Into::into))
                .unwrap_or(std::env::current_dir()?);
            let os = match os.as_deref() {
                None => crate::instance_names::Os::this(),
                Some(s) => crate::instance_names::Os::parse(s).ok_or_else(|| anyhow::anyhow!("--os must be linux or macos"))?,
            };
            let home = home.or_else(|| std::env::var_os("HOME").map(Into::into)).unwrap_or_default();
            match names_lines(&root, os, &sysroot, &home, skip_user_launch_agents) {
                Ok(lines) => {
                    print!("{lines}");
                    Ok(())
                }
                Err(why) => {
                    eprintln!("nucleus instance names: {why}");
                    std::process::exit(2);
                }
            }
        }
        Cmd::Check { jobs, dashboard_chat } => {
            // A refused nucleus.toml (a broken rule of the table of models,
            // ADR-049 C2, or any other setting) is a finding of the check:
            // printed with its rule's text, exit 1.
            let mut report = match crate::instance::check(&jobs, dashboard_chat) {
                Ok(r) => r,
                Err(e) => {
                    println!("{}", settings_refused(&e));
                    std::process::exit(1);
                }
            };
            // The decider's URL, reachability and certificate (only with
            // the swarm on; a network probe, so not part of the start gate).
            crate::swarm::decider_tls::add_to(&mut report).await;
            print!("{}", report.render());
            if !report.passes() {
                std::process::exit(1);
            }
            Ok(())
        }
    }
}

/// The check's line for a settings file the load refused.
fn settings_refused(e: &anyhow::Error) -> String {
    format!("Settings refused: nucleus.toml does not load: {e:#}")
}

/// The `instance names` answer for `root`: the live names, or a test
/// instance's names after the prefix rule and the machine check.
pub fn names_lines(
    root: &std::path::Path,
    os: crate::instance_names::Os,
    sysroot: &std::path::Path,
    home: &std::path::Path,
    skip_user_launch_agents: bool,
) -> std::result::Result<String, String> {
    use crate::instance_names as n;
    let test = crate::instance::marked_test(root);
    let prefix = crate::instance::instance_prefix(root).filter(|p| p != n::DEFAULT_PREFIX);
    if test {
        if let Some(why) = n::test_prefix_problem(prefix.as_deref()) {
            return Err(format!("{} is a test instance: {why}", root.display()));
        }
        let names = n::names_for(prefix.as_deref(), os);
        let machine = n::RealMachine { root: sysroot.to_path_buf() };
        let found = if skip_user_launch_agents {
            n::machine_collisions_scoped(&names, &machine, home, false)
        } else {
            n::machine_collisions(&names, &machine, home)
        };
        if !found.is_empty() {
            return Err(format!("these names exist and are not this instance's: {}", found.join("; ")));
        }
        return Ok(names.shell_lines("test"));
    }
    if let Some(p) = prefix.as_deref() {
        if let Some(why) = n::pattern_problem(p) {
            return Err(why);
        }
    }
    Ok(n::names_for(prefix.as_deref(), os).shell_lines("live"))
}

#[cfg(test)]
mod settings_tests {
    /// ADR-049 C2: a refused table of models is reported by its rule.
    #[test]
    fn a_refused_table_is_reported_with_its_rule() {
        let table: crate::models::ModelsConfig = toml::from_str("[[level]]\nlevel = \"hard\"\nuse = [{ provider = \"p\" }]\n").unwrap();
        let e = anyhow::Error::new(table.validate().unwrap_err()).context("loading nucleus.toml");
        let line = super::settings_refused(&e);
        assert!(line.starts_with("Settings refused: nucleus.toml does not load: loading nucleus.toml: models-level-missing:"), "{line}");
    }
}
