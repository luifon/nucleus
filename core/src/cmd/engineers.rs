//! `nucleus engineers` — per-repository engineers (ADR-042 §3).
//!
//! Examples:
//!   nucleus engineers list
//!   nucleus engineers add owner/repo [--name n] [--output off|draft-pr|local] [--checkout <dir>]
//!   nucleus engineers resolve [--dir <checkout>]
//!   nucleus engineers show <name>

use crate::agents::{Registry, pipeline_repos, profiles, repo_key};
use crate::caller::{self, Role};
use anyhow::{Context, Result, bail};
use clap::{Parser, Subcommand, ValueEnum};
use std::path::PathBuf;

#[derive(Parser)]
#[command(name = "engineers", about = "Per-repository engineers (ADR-042)")]
struct Cli {
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// List every engineer.
    List {
        #[arg(long)]
        json: bool,
    },
    /// Give a repository an engineer (written to the private registry).
    Add {
        /// `owner/name` on GitHub.
        repo: String,
        /// Profile name (default: the repository name in kebab-case).
        #[arg(long)]
        name: Option<String>,
        /// What Nucleus writes into the repository.
        #[arg(long, value_enum, default_value = "off")]
        output: OutputArg,
        /// A checkout of the repository: its root commit is stored too, so
        /// a checkout without the GitHub remote finds the engineer.
        #[arg(long)]
        checkout: Option<PathBuf>,
    },
    /// Print the engineer of a checkout (default: the current directory).
    Resolve {
        #[arg(long)]
        dir: Option<PathBuf>,
    },
    /// Print an engineer's knowledge file.
    Show { name: String },
}

#[derive(Clone, Copy, ValueEnum)]
enum OutputArg {
    Off,
    DraftPr,
    Local,
}

pub async fn run(args: Vec<std::ffi::OsString>) -> Result<()> {
    let cli = Cli::parse_from(args);
    let settings = crate::config::Settings::load().context("loading settings")?;
    let ws = settings.workspace_root()?;
    let repos = pipeline_repos(&settings);
    let registry = Registry::load_workspace(&ws, &repos)?;
    match cli.cmd {
        Cmd::List { json } => {
            let engineers: Vec<&profiles::Profile> =
                registry.profiles.iter().filter(|p| p.kind == profiles::ProfileKind::Engineer).collect();
            if json {
                println!("{}", serde_json::to_string_pretty(&engineers)?);
                return Ok(());
            }
            for p in engineers {
                let e = p.engineer.as_ref().expect("engineer");
                println!(
                    "{:<24} {:<40} output={:<8} source={:?}",
                    p.name,
                    e.github.as_deref().or(e.root_commit.as_deref()).unwrap_or("-"),
                    e.output.as_str(),
                    p.source
                );
            }
            Ok(())
        }
        Cmd::Add { repo, name, output, checkout } => {
            let caller = caller::detect(&ws).await?;
            if caller.role != Role::Operator || caller.inbound_hop > 0 {
                bail!("only the operator may add an engineer (caller: {:?})", caller.role);
            }
            let checkout_path = match &checkout {
                Some(d) => Some(d.canonicalize().with_context(|| format!("{} is not a directory", d.display()))?.to_string_lossy().into_owned()),
                None => None,
            };
            let root_commit = match checkout {
                Some(dir) => {
                    let keys = repo_key::resolve(&dir).await?;
                    if !keys.github.is_empty() && !keys.github.iter().any(|g| g.eq_ignore_ascii_case(&repo)) {
                        bail!("{} is a checkout of {}, not {repo}", dir.display(), keys.github.join(", "));
                    }
                    keys.root_commits.first().cloned()
                }
                None => None,
            };
            let p = profiles::add_engineer(
                &ws,
                &registry,
                &repos,
                &profiles::NewEngineer {
                    github: repo,
                    name,
                    output: match output {
                        OutputArg::Off => profiles::RepoOutput::Off,
                        OutputArg::DraftPr => profiles::RepoOutput::DraftPr,
                        OutputArg::Local => profiles::RepoOutput::Local,
                    },
                    root_commit,
                    checkout: checkout_path,
                },
            )?;
            println!("added engineer `{}` (agent label {})", p.name, p.agent_label);
            Ok(())
        }
        Cmd::Resolve { dir } => {
            let dir = match dir {
                Some(d) => d,
                None => std::env::current_dir()?,
            };
            let keys = repo_key::resolve(&dir).await?;
            match profiles::engineer_for_keys(&registry.profiles, &keys) {
                Some(p) => println!("{}", p.name),
                None => bail!("no engineer for {}", dir.display()),
            }
            Ok(())
        }
        Cmd::Show { name } => {
            let Some(p) = registry.profile(&name) else { bail!("there is no profile `{name}`") };
            print!("{}", profiles::read_knowledge(&ws, &p.name)?);
            Ok(())
        }
    }
}
