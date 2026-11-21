//! `nucleus agents` — agent profiles (ADR-042): knowledge suggestions, the
//! knowledge reviews, automatic mode, the track record.
//!
//! Who may do what is decided from the process tree (`crate::caller`):
//! accept, reject, edit, turning automatic mode on, reverts, retirements and
//! approving a changed file are the operator's at a terminal
//! ([`Caller::is_human_terminal`]). A Claude session, also one the operator
//! started, is a model that may have read outside text: it may file a
//! knowledge suggestion, only for the profile it runs as (a Nucleus session)
//! or for the engineer of the checkout it runs in (a session the operator
//! started), and never decide one (ADR-042 §6.6). The operator at a
//! terminal files for any profile.
//!
//! Examples:
//!   nucleus agents list
//!   nucleus agents knowledge list
//!   nucleus agents knowledge show 4
//!   nucleus agents knowledge accept 4 --draft <sha256 printed by show>
//!   nucleus agents knowledge reject 4 --reason "too narrow"
//!   nucleus agents knowledge suggest --profile widget --base <sha256> --rationale "…" --file -
//!   nucleus agents knowledge draft widget --checkout ~/src/widget
//!   nucleus agents knowledge size-review widget [--checkout <dir>]
//!   nucleus agents reviews        # every review that is due

use crate::agents::{Registry, knowledge_review, pipeline_repos, profiles::Profile};
use crate::caller::{self, Caller, Role};
use crate::skill_learner::{
    self,
    knowledge::{self, KnowledgeKind, KnowledgeOrigin, KnowledgeSource, NewKnowledgeEvidence, NewKnowledgeSuggestion, SuggestionStatus},
};
use anyhow::{Context, Result, bail};
use clap::{Parser, Subcommand, ValueEnum};
use std::io::Read;
use std::path::{Path, PathBuf};

#[derive(Parser)]
#[command(name = "agents", about = "Agent profiles: knowledge, reviews, automatic mode, track record (ADR-042)")]
struct Cli {
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// List every profile (venue, engineer, area).
    List {
        #[arg(long)]
        json: bool,
    },
    /// Knowledge suggestions and reviews.
    Knowledge {
        #[command(subcommand)]
        cmd: KnowledgeCmd,
    },
    /// Run every knowledge review that is due (work-log reviews, size
    /// reviews).
    Reviews,
    #[command(flatten)]
    Later(super::agents_more::MoreCmd),
}

#[derive(Subcommand)]
enum KnowledgeCmd {
    List {
        #[arg(long, value_enum, default_value = "pending")]
        status: StatusArg,
    },
    Show {
        id: i64,
        #[arg(long)]
        json: bool,
    },
    /// Write the draft into the profile's knowledge file.
    Accept {
        id: i64,
        #[arg(long = "draft")]
        draft_hash: String,
    },
    Reject {
        id: i64,
        #[arg(long)]
        reason: Option<String>,
    },
    /// Accept a profile's automatic knowledge as it is (ADR-049 C10 fix
    /// round): it moves into the accepted knowledge file, which every
    /// session of the profile and your own sessions load.
    AcceptAuto { profile: String },
    /// Replace the draft of a pending suggestion; `--file -` reads stdin.
    Edit {
        id: i64,
        #[arg(long)]
        file: String,
    },
    /// File a change to a profile's knowledge file (the whole new file).
    Suggest {
        #[arg(long)]
        profile: String,
        /// SHA-256 of the knowledge file you read (`shasum -a 256`; the hash
        /// of an empty text when there is none).
        #[arg(long)]
        base: String,
        #[arg(long)]
        rationale: String,
        /// The full proposed knowledge file; `-` reads stdin.
        #[arg(long)]
        file: String,
        #[arg(long = "quote")]
        quotes: Vec<String>,
    },
    /// Draft the first knowledge file of a profile from a checkout.
    Draft {
        profile: String,
        #[arg(long)]
        checkout: Option<PathBuf>,
    },
    /// Run the size review of a profile now.
    SizeReview {
        profile: String,
        #[arg(long)]
        checkout: Option<PathBuf>,
    },
}

#[derive(Clone, Copy, ValueEnum)]
enum StatusArg {
    Pending,
    Accepted,
    Rejected,
    Superseded,
    All,
}

pub(super) fn read_text(file: &str) -> Result<String> {
    if file == "-" {
        let mut s = String::new();
        std::io::stdin().read_to_string(&mut s).context("reading stdin")?;
        return Ok(s);
    }
    std::fs::read_to_string(file).with_context(|| format!("reading {file}"))
}

pub(super) fn require_operator(caller: &Caller, what: &str) -> Result<()> {
    if caller.role != Role::Operator {
        bail!("only the operator may {what} (caller: {:?})", caller.role);
    }
    if caller.inbound_hop > 0 {
        bail!("this turn is reacting to an agent message; {what} from a turn of your own");
    }
    Ok(())
}

/// The operator at a terminal, with no Claude session in the process tree.
pub(super) fn require_human(caller: &Caller, what: &str) -> Result<()> {
    require_operator(caller, what)?;
    if !caller.is_human_terminal() {
        bail!(
            "only the operator at a terminal may {what}: a Claude session (also one the operator started) may file \
             suggestions but not decide them. Run the command in a terminal"
        );
    }
    Ok(())
}

/// The agent label the caller runs as: a worker's task's label, else the
/// label its session started with.
pub(super) async fn caller_label(ws: &Path, caller: &Caller) -> Result<Option<String>> {
    if let Role::Worker { task_id: Some(id) } = &caller.role {
        let pool = crate::tasks::open_read_only(ws).await?;
        let label: Option<Option<String>> =
            sqlx::query_scalar("SELECT agent_label FROM tasks WHERE id = ?1").bind(id).fetch_optional(&pool).await?;
        return Ok(label.flatten());
    }
    Ok(caller.agent.clone())
}

/// ADR-042 §6.6: the operator at a terminal files for any profile; a
/// Nucleus session only for the profile it runs as; a session the operator
/// started only for the engineer of the checkout it runs in
/// (`cwd_engineer`, resolved by code from the session's directory).
pub fn may_file_for(caller: &Caller, caller_label: Option<&str>, cwd_engineer: Option<&str>, profile: &Profile) -> std::result::Result<(), String> {
    if caller.inbound_hop > 0 {
        return Err("this turn is reacting to an agent message; file from a turn of your own".into());
    }
    match &caller.role {
        Role::Operator if caller.is_human_terminal() => Ok(()),
        Role::Operator if cwd_engineer == Some(profile.name.as_str()) => Ok(()),
        Role::Operator => Err(format!(
            "a session the operator started may file only for the engineer of the repository it runs in ({}); the target is `{}`",
            cwd_engineer.unwrap_or("none here"),
            profile.name
        )),
        Role::Unknown(why) => Err(format!("cannot tell who is calling ({why})")),
        Role::Detached => Err("a detached process may not file a knowledge suggestion".into()),
        _ if caller_label == Some(profile.agent_label.as_str()) => Ok(()),
        _ => Err(format!(
            "a session may change only its own profile's knowledge; this session runs as {} and the target is `{}`",
            caller_label.unwrap_or("no profile"),
            profile.name
        )),
    }
}

pub(super) struct Env {
    pub ws: PathBuf,
    pub settings: crate::config::Settings,
    pub registry: Registry,
}

pub(super) fn env() -> Result<Env> {
    let settings = crate::config::Settings::load().context("loading settings")?;
    let ws = settings.workspace_root()?;
    let registry = Registry::load_workspace(&ws, &pipeline_repos(&settings))?;
    Ok(Env { ws, settings, registry })
}

pub(super) fn profile<'a>(e: &'a Env, name: &str) -> Result<&'a Profile> {
    e.registry.profile(name).with_context(|| format!("there is no profile `{name}`"))
}

pub async fn run(args: Vec<std::ffi::OsString>) -> Result<()> {
    let cli = Cli::parse_from(args);
    let e = env()?;
    match cli.cmd {
        Cmd::List { json } => {
            if json {
                println!("{}", serde_json::to_string_pretty(&e.registry.profiles)?);
            } else {
                for p in &e.registry.profiles {
                    println!("{:<24} {:<9} {:<28} {:?}", p.name, p.kind.as_str(), p.agent_label, p.source);
                }
            }
            Ok(())
        }
        Cmd::Knowledge { cmd } => knowledge_cmd(&e, cmd).await,
        Cmd::Reviews => {
            let pool = skill_learner::open(&e.ws).await?;
            let model = knowledge_review::SessionModel { claude: e.settings.claude.clone(), workspace_root: e.ws.clone(), local_machine: false };
            for line in knowledge_review::run_due(&e.ws, &pool, &e.settings.agents, &e.registry.profiles, &model).await {
                println!("{line}");
            }
            Ok(())
        }
        Cmd::Later(cmd) => super::agents_more::run(&e, cmd).await,
    }
}

async fn knowledge_cmd(e: &Env, cmd: KnowledgeCmd) -> Result<()> {
    let pool = skill_learner::open(&e.ws).await?;
    let limit = e.settings.agents.knowledge_max_chars;
    match cmd {
        KnowledgeCmd::List { status } => {
            let statuses = match status {
                StatusArg::Pending => vec![SuggestionStatus::Pending],
                StatusArg::Accepted => vec![SuggestionStatus::Accepted],
                StatusArg::Rejected => vec![SuggestionStatus::Rejected],
                StatusArg::Superseded => vec![SuggestionStatus::Superseded],
                StatusArg::All => vec![],
            };
            for s in knowledge::list(&pool, &statuses).await? {
                println!("#{:<5} {:<9} {:<8} {:<20} {}", s.id, s.status.as_str(), s.kind.as_str(), s.profile, s.rationale);
            }
            Ok(())
        }
        KnowledgeCmd::Show { id, json } => {
            let s = knowledge::get(&pool, id).await?.with_context(|| format!("there is no knowledge suggestion #{id}"))?;
            let p = e.registry.profile(&s.profile);
            let r = knowledge::review(&pool, &e.ws, limit, p, id).await?.context("vanished")?;
            if json {
                println!("{}", serde_json::to_string_pretty(&r)?);
                return Ok(());
            }
            println!(
                "#{} {} {} for `{}` ({}), {} of {} characters\nrationale: {}\ndraft hash: {}",
                r.suggestion.id,
                r.suggestion.status.as_str(),
                r.suggestion.kind.as_str(),
                r.suggestion.profile,
                r.suggestion.origin.as_str(),
                r.draft_chars,
                r.limit_chars,
                r.suggestion.rationale,
                r.draft_hash
            );
            for b in &r.accept_blockers {
                println!("accept is refused: {b}");
            }
            println!("\n--- live ---\n{}\n--- draft ---\n{}", r.live, r.suggestion.draft);
            Ok(())
        }
        KnowledgeCmd::Accept { id, draft_hash } => {
            require_human(&caller::detect(&e.ws).await?, "accept a knowledge suggestion")?;
            let s = knowledge::get(&pool, id).await?.with_context(|| format!("there is no knowledge suggestion #{id}"))?;
            let p = profile(e, &s.profile)?;
            let a = knowledge::accept(&pool, &e.ws, limit, p, id, &draft_hash, knowledge::DecidedBy::Operator).await?;
            println!("accepted #{id}: wrote {}{}", a.path, a.commit.map(|c| format!(" (commit {c})")).unwrap_or_default());
            if let Some(eng) = p.engineer.as_ref().filter(|e| e.output == crate::agents::profiles::RepoOutput::DraftPr) {
                println!(
                    "`{}` has output draft-pr: this text will be proposed in {} as a draft pull request, which may be public. \
                     Nothing is pushed before you approve the request (ADR-040) that shows the exact files and diff.",
                    p.name,
                    eng.github.as_deref().unwrap_or("its repository")
                );
            }
            Ok(())
        }
        KnowledgeCmd::AcceptAuto { profile: name } => {
            require_human(&caller::detect(&e.ws).await?, "accept automatic knowledge")?;
            let p = profile(e, &name)?;
            match knowledge::accept_automatic(&pool, &e.ws, limit, p).await? {
                Some(c) => println!("accepted the automatic knowledge of `{name}` (commit {c})"),
                None => println!("`{name}` has no automatic knowledge"),
            }
            Ok(())
        }
        KnowledgeCmd::Reject { id, reason } => {
            require_human(&caller::detect(&e.ws).await?, "reject a knowledge suggestion")?;
            knowledge::reject(&pool, id, reason.as_deref()).await?;
            println!("rejected #{id}");
            Ok(())
        }
        KnowledgeCmd::Edit { id, file } => {
            require_human(&caller::detect(&e.ws).await?, "edit a knowledge suggestion")?;
            let s = knowledge::get(&pool, id).await?.with_context(|| format!("there is no knowledge suggestion #{id}"))?;
            let p = profile(e, &s.profile)?;
            knowledge::edit(&pool, &e.ws, limit, p, id, &read_text(&file)?).await?;
            println!("replaced the draft of #{id}");
            Ok(())
        }
        KnowledgeCmd::Suggest { profile: name, base, rationale, file, quotes } => {
            let caller = caller::detect(&e.ws).await?;
            let p = profile(e, &name)?;
            let label = caller_label(&e.ws, &caller).await?;
            let cwd_engineer = match std::env::current_dir() {
                Ok(dir) if caller.role == Role::Operator && !caller.is_human_terminal() => {
                    let keys = crate::agents::repo_key::resolve(&dir).await.unwrap_or_default();
                    crate::agents::profiles::engineer_for_keys(&e.registry.profiles, &keys).map(|p| p.name.clone())
                }
                _ => None,
            };
            may_file_for(&caller, label.as_deref(), cwd_engineer.as_deref(), p).map_err(anyhow::Error::msg)?;
            let (live, _) = knowledge::live(&e.ws, p)?;
            let kind = if live.trim().is_empty() { KnowledgeKind::First } else { KnowledgeKind::Change };
            // Only the operator at a terminal files as himself; a session's
            // filing is a session's, with its transcript as the evidence that
            // code verifies before an automatic edit.
            let human = caller.is_human_terminal();
            let origin = if human { KnowledgeOrigin::Manual } else { KnowledgeOrigin::Session };
            let id = knowledge::create(
                &pool,
                &e.ws,
                limit,
                p,
                &NewKnowledgeSuggestion {
                    profile: p.name.clone(),
                    kind,
                    draft: read_text(&file)?,
                    rationale,
                    origin,
                    expected_base: Some(base.trim().to_lowercase()),
                    evidence: vec![NewKnowledgeEvidence {
                        source: if human { KnowledgeSource::Manual } else { KnowledgeSource::Transcript },
                        reference: caller.session_id.clone(),
                        note: String::new(),
                        quotes,
                    }],
                },
            )
            .await?;
            println!("filed knowledge suggestion #{id} for `{}`. The operator decides it: nucleus agents knowledge show {id}", p.name);
            Ok(())
        }
        KnowledgeCmd::Draft { profile: name, checkout } => {
            require_operator(&caller::detect(&e.ws).await?, "start a first-knowledge draft")?;
            let p = profile(e, &name)?;
            let dir = knowledge_review::checkout_of(p, checkout.as_deref()).context("give --checkout <a checkout of the repository>")?;
            let model = knowledge_review::SessionModel { claude: e.settings.claude.clone(), workspace_root: e.ws.clone(), local_machine: false };
            println!("{:?}", knowledge_review::first_draft(&e.ws, &pool, &e.settings.agents, p, &dir, &model).await?);
            Ok(())
        }
        KnowledgeCmd::SizeReview { profile: name, checkout } => {
            require_operator(&caller::detect(&e.ws).await?, "start a size review")?;
            let p = profile(e, &name)?;
            let dir = knowledge_review::checkout_of(p, checkout.as_deref());
            let model = knowledge_review::SessionModel { claude: e.settings.claude.clone(), workspace_root: e.ws.clone(), local_machine: false };
            println!("{:?}", knowledge_review::size_review(&e.ws, &pool, &e.settings.agents, p, dir.as_deref(), &model).await?);
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn caller(role: Role, in_session: bool) -> Caller {
        Caller { role, agent: None, session_id: None, inbound_hop: 0, in_session, forwarded_from: None }
    }

    #[test]
    fn a_session_files_only_for_its_own_profile() {
        let p = crate::agents::worklog::tests_support::engineer("widget");
        assert!(may_file_for(&caller(Role::Operator, false), None, None, &p).is_ok());
        let worker = caller(Role::Worker { task_id: Some("t".into()) }, true);
        assert!(may_file_for(&worker, Some("engineer-widget"), None, &p).is_ok());
        assert!(may_file_for(&worker, Some("engineer-other"), None, &p).is_err());
        assert!(may_file_for(&worker, None, None, &p).is_err());
        assert!(may_file_for(&caller(Role::Session { kind: "x".into() }, true), Some("whatsapp"), None, &p).is_err());
        assert!(may_file_for(&caller(Role::Detached, false), Some("engineer-widget"), None, &p).is_err());
    }

    /// Review H1: a Claude session the operator started (role Operator,
    /// a claude ancestor) may not decide suggestions or change automatic
    /// mode, and files only for the engineer of the checkout it runs in.
    #[test]
    fn a_session_the_operator_started_cannot_decide_and_files_only_for_its_checkout() {
        let p = crate::agents::worklog::tests_support::engineer("widget");
        let op_session = caller(Role::Operator, true);
        for what in ["accept a knowledge suggestion", "edit a knowledge suggestion", "turn automatic mode on", "retire a profile"] {
            let e = require_human(&op_session, what).unwrap_err();
            assert!(e.to_string().contains("at a terminal"), "{e}");
        }
        assert!(require_human(&caller(Role::Operator, false), "accept").is_ok());
        assert!(may_file_for(&op_session, None, Some("widget"), &p).is_ok());
        assert!(may_file_for(&op_session, None, Some("gadget"), &p).is_err(), "another repository's engineer");
        assert!(may_file_for(&op_session, None, None, &p).is_err(), "outside any engineer's checkout");
        let reacting = Caller { inbound_hop: 1, ..caller(Role::Operator, false) };
        assert!(may_file_for(&reacting, None, None, &p).is_err());
    }
}

/// The command tree of this family (ADR-049 S4b: every subcommand is
/// forwarded, run on the replica, or refused on a worker; a test checks it).
pub fn command_tree() -> clap::Command {
    <Cli as clap::CommandFactory>::command()
}
