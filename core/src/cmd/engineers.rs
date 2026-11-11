//! `nucleus engineers` — per-repository engineers (ADR-042 §3).
//!
//! Examples:
//!   nucleus engineers list
//!   nucleus engineers add owner/repo [--name n] [--output off|draft-pr|local] [--checkout <dir>]
//!   nucleus engineers resolve [--dir <checkout>]
//!   nucleus engineers show <name>
//!   nucleus engineers context --hook        # the SessionStart hook (reads the hook input)
//!   nucleus engineers install-hook --settings <file> [--hooks-dir <dir>]

use crate::agents::{Registry, pipeline_repos, profiles, repo_key};
use crate::caller;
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
    /// The knowledge context for a session directory. With `--hook`, read
    /// the SessionStart hook input on stdin and print the hook's JSON
    /// output (nothing for a session Nucleus started or a directory
    /// without an engineer); it never fails the session.
    Context {
        #[arg(long)]
        hook: bool,
        #[arg(long)]
        dir: Option<PathBuf>,
    },
    /// Install the SessionStart hook: write the filled script into
    /// `--hooks-dir` and add it to the settings file. Run it yourself; it
    /// changes a machine-wide file.
    InstallHook {
        /// The Claude Code settings file to change.
        #[arg(long)]
        settings: PathBuf,
        /// Where the script goes (default: the settings file's directory
        /// + `/hooks`).
        #[arg(long)]
        hooks_dir: Option<PathBuf>,
        /// The nucleus binary the hook runs (default:
        /// `<workspace>/target/release/nucleus`).
        #[arg(long)]
        bin: Option<PathBuf>,
    },
}

#[derive(Clone, Copy, ValueEnum)]
enum OutputArg {
    Off,
    DraftPr,
    Local,
}

pub async fn run(args: Vec<std::ffi::OsString>) -> Result<()> {
    let cli = Cli::parse_from(args);
    if let Cmd::Context { hook: true, dir } = &cli.cmd {
        // A hook never fails the session: any error prints nothing.
        if let Err(e) = hook_context(dir.clone()).await {
            tracing::debug!("engineers context: {e:#}");
        }
        return Ok(());
    }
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
            if !caller.is_human_terminal() {
                bail!("only the operator at a terminal may add an engineer (caller: {:?}, in a Claude session: {})", caller.role, caller.in_session);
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
            let pool = crate::skill_learner::open(&ws).await?;
            crate::agents::trust::record_registry(&pool, &ws, crate::agents::trust::BY_OPERATOR).await?;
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
        Cmd::Context { dir, .. } => {
            let dir = match dir {
                Some(d) => d,
                None => std::env::current_dir()?,
            };
            match crate::agents::session_hook::context_for(&ws, &registry.profiles, &dir).await? {
                Some(c) => print!("{c}"),
                None => bail!("no engineer knowledge for {}", dir.display()),
            }
            Ok(())
        }
        Cmd::InstallHook { settings: file, hooks_dir, bin } => {
            let caller = caller::detect(&ws).await?;
            if !caller.is_human_terminal() {
                bail!("only the operator at a terminal may install the hook (caller: {:?}, in a Claude session: {})", caller.role, caller.in_session);
            }
            let hooks_dir = hooks_dir.unwrap_or_else(|| file.parent().map(|p| p.join("hooks")).unwrap_or_else(|| PathBuf::from("hooks")));
            let bin = bin.unwrap_or_else(|| ws.join("target/release/nucleus"));
            let r = crate::agents::session_hook::install(&file, &hooks_dir, &ws, &bin)?;
            println!(
                "wrote {}; {}",
                r.script.display(),
                if r.settings_changed { format!("added it to {}", file.display()) } else { format!("{} already had it", file.display()) }
            );
            Ok(())
        }
        Cmd::Show { name } => {
            let Some(p) = registry.profile(&name) else { bail!("there is no profile `{name}`") };
            print!("{}", profiles::read_knowledge(&ws, &p.name)?);
            Ok(())
        }
    }
}

/// `engineers context --hook`: the hook input on stdin, the hook output on
/// stdout.
async fn hook_context(dir: Option<PathBuf>) -> Result<()> {
    use std::io::Read;
    use crate::agents::session_hook;
    if session_hook::skip_reason(std::env::var(crate::proc_tree::ENV_SESSION).ok().as_deref()).is_some() {
        return Ok(());
    }
    let mut raw = String::new();
    std::io::stdin().take(1 << 20).read_to_string(&mut raw)?;
    let input: session_hook::HookInput = serde_json::from_str(&raw).unwrap_or_default();
    let Some(cwd) = dir.or_else(|| input.cwd.map(PathBuf::from)) else { return Ok(()) };
    let settings = crate::config::Settings::load()?;
    let ws = settings.workspace_root()?;
    let registry = Registry::load_workspace(&ws, &pipeline_repos(&settings))?;
    if let Some(c) = session_hook::context_for(&ws, &registry.profiles, &cwd).await? {
        println!("{}", session_hook::hook_output(&c));
    }
    Ok(())
}
