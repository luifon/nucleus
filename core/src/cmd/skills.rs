//! `nucleus skills` — skill suggestions from the terminal (ADR-038).
//!
//! The skill-gap learner files suggestions (a new skill, or a change to a
//! personal skill) instead of writing skills; the operator
//! reads and decides them here or on the dashboard. A session that finds a
//! loaded skill wrong or incomplete files a patch suggestion with
//! `nucleus skills suggest`.
//!
//! Who may do what is decided from the process tree (`crate::caller`), not
//! from arguments: only the operator (a terminal or a Claude Code session he
//! started, not reacting to an agent message) may accept, reject or edit; a
//! suggestion only waits for him, so any session may file one.
//!
//! Examples:
//!   nucleus skills suggestions list
//!   nucleus skills suggestions show 12
//!   nucleus skills suggestions accept 12 --draft <sha256 printed by show>
//!   nucleus skills suggestions reject 12 --reason "too narrow"
//!   nucleus skills suggestions edit 12 --file draft.md
//!   nucleus skills revert 3            # undo automatic edit 3 (ADR-042)
//!   nucleus skills uses --profile engineer-acme --days 30
//!   nucleus skills record-use < hook.json   # run by the Skill hook only
//!   nucleus skills suggest --kind patch --name some-skill --base <sha256> \
//!     --rationale "step 3 uses the old flag" --file - <<'EOF'
//!   …full SKILL.md…
//!   EOF
//!   nucleus skills suggest --kind patch --name some-skill --base <sha256> \
//!     --rationale "step 3 uses the old flag" --edits - <<'EOF'
//!   [{"old": "3. Run it with --old-flag.", "new": "3. Run it with --new-flag."},
//!    {"append_to_section": "# Failure modes", "new": "- The flag is refused: check the version."}]
//!   EOF

use crate::caller::{self, Caller, Role};
use crate::skill_learner::{
    self,
    skill_text::SkillEdit,
    suggestions::{
        self, BaseState, EvidenceSource, NewEvidence, NewSuggestion, SuggestionKind, SuggestionOrigin, SuggestionStatus,
    },
};
use crate::skills::LibraryRoots;
use anyhow::{Context, Result, bail};
use clap::{Parser, Subcommand, ValueEnum};
use std::io::Read;
use std::path::Path;

#[derive(Parser)]
#[command(name = "skills", about = "Skill suggestions: list, show, accept, reject, edit, file (ADR-038)")]
struct Cli {
    // No --workspace-root: the caller check reads the caller's transcript
    // under the configured workspace, and a second spelling of the same
    // directory would make that check look in the wrong place.
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Read and decide the suggestions.
    Suggestions {
        #[command(subcommand)]
        cmd: SuggestionsCmd,
    },
    /// File a suggestion: a new skill, or a change to a personal skill (a
    /// full file or edits). Prints its id.
    Suggest {
        #[arg(long, value_enum)]
        kind: KindArg,
        /// The new skill's name, or the personal skill to replace.
        #[arg(long)]
        name: String,
        /// Why the library should change.
        #[arg(long)]
        rationale: String,
        /// The full proposed SKILL.md; `-` reads it from stdin.
        #[arg(long, required_unless_present = "edits", conflicts_with = "edits")]
        file: Option<String>,
        /// Patch only: a JSON array of edits of the live SKILL.md instead of
        /// a full file; `-` reads it from stdin. Each edit is
        /// `{"old": "<text that occurs exactly once>", "new": "<replacement>"}`
        /// or `{"append_to_section": "<heading line>", "new": "<lines>"}`;
        /// they apply in order, and one that does not apply refuses all.
        #[arg(long)]
        edits: Option<String>,
        /// Patch only, required: the SHA-256 of the SKILL.md you read before
        /// writing the draft (`shasum -a 256 <path>`). The suggestion is
        /// refused if the skill changed since, so a draft never replaces a
        /// version its author did not see.
        #[arg(long)]
        base: Option<String>,
        /// The session the evidence comes from. Only the operator may name
        /// one; a session's own id is taken from its process.
        #[arg(long)]
        session: Option<String>,
        /// A short excerpt of the session that shows the need (repeatable).
        #[arg(long = "quote")]
        quotes: Vec<String>,
        /// A rejected suggestion for the same skill this one argues past.
        #[arg(long, requires = "why_new")]
        overrides_rejected: Option<i64>,
        /// What is new since that rejection.
        #[arg(long)]
        why_new: Option<String>,
    },
    /// Undo an automatic edit of a skill or a knowledge file (ADR-042 §6):
    /// restore the text it replaced and turn automatic mode off for that
    /// target. The id is the one in the automatic-edit digest.
    Revert { id: i64 },
    /// The record of skill use (ADR-049 §4.4): per skill and profile, the
    /// distinct sessions, days and tasks with a use and the last use in the
    /// window; then the last use recorded by the hook and the recorder's
    /// failures in the last 7 days.
    Uses {
        /// Only this profile (agent label). `operator` covers every Claude
        /// session Nucleus did not start: your own, and Orca or other
        /// automated sessions in the workspace. `unknown`: sessions that
        /// could not be identified.
        #[arg(long)]
        profile: Option<String>,
        #[arg(long, default_value_t = 30)]
        days: u32,
        #[arg(long)]
        json: bool,
    },
    /// Record one use of a skill. Run by the `Skill` PostToolUse hook
    /// (`tools/stamp-skill-last-used.py`) with the hook payload on stdin.
    /// Prints nothing. Exit 0, or one of the `skill_learner::uses::EXIT_*`
    /// codes, which the script writes to the failure log by kind. `main`
    /// ends the process after `RECORD_DEADLINE`, start gates included.
    #[command(hide = true)]
    RecordUse {
        /// The instance root (the `--settings` hook of a Nucleus session,
        /// ADR-049 C4): the record goes there and its failures are logged
        /// there. Without it the workspace comes from the settings.
        #[arg(long)]
        workspace: Option<std::path::PathBuf>,
    },
}

/// The recorder's process ends after this long (exit
/// `uses::EXIT_DEADLINE`), counted from the start of `main`: a thread
/// started there calls `process::exit`, so the start gates and every
/// synchronous call are covered too.
pub const RECORD_DEADLINE: std::time::Duration = std::time::Duration::from_secs(3);
/// The most of the hook payload the recorder reads.
const RECORD_MAX_PAYLOAD: u64 = 1024 * 1024;

#[derive(Subcommand)]
enum SuggestionsCmd {
    /// List suggestions (pending by default).
    List {
        #[arg(long, value_enum, default_value = "pending")]
        status: StatusArg,
        #[arg(long)]
        json: bool,
    },
    /// Show one suggestion with its draft and evidence.
    Show {
        id: i64,
        #[arg(long)]
        json: bool,
    },
    /// Write the draft into the personal skill tree and mark it accepted.
    Accept {
        id: i64,
        /// The draft hash `show` printed: accept writes only the draft you
        /// read, and is refused when it was edited or revised since.
        #[arg(long = "draft")]
        draft_hash: String,
    },
    /// Reject a pending suggestion. Later reviews see the reason.
    Reject {
        id: i64,
        #[arg(long)]
        reason: Option<String>,
    },
    /// Replace the draft of a pending suggestion; `--file -` reads stdin.
    Edit {
        id: i64,
        #[arg(long)]
        file: String,
    },
}

#[derive(Clone, Copy, ValueEnum)]
enum KindArg {
    Create,
    Patch,
}

#[derive(Clone, Copy, ValueEnum)]
enum StatusArg {
    Pending,
    Accepted,
    Rejected,
    Superseded,
    All,
}

fn read_text(file: &str) -> Result<String> {
    if file == "-" {
        let mut s = String::new();
        std::io::stdin().read_to_string(&mut s).context("reading stdin")?;
        return Ok(s);
    }
    std::fs::read_to_string(file).with_context(|| format!("reading {file}"))
}

/// Accept, reject and edit change the skill library or the operator's
/// decisions: the operator only, never a turn reacting to an agent message.
fn require_operator(caller: &Caller, what: &str) -> Result<()> {
    if caller.role != Role::Operator {
        bail!("only the operator may {what} a suggestion (caller: {:?})", caller.role);
    }
    if caller.inbound_hop > 0 {
        bail!("this turn is reacting to an agent message; {what} the suggestion from a turn of your own");
    }
    Ok(())
}

pub async fn run(args: Vec<std::ffi::OsString>) -> Result<()> {
    let cli = Cli::parse_from(args);
    if let Cmd::RecordUse { workspace } = &cli.cmd {
        // Called inside every session's tool call: bounded and silent; the
        // exit code names the failure for the hook script's log, and with
        // `--workspace` the binary writes the failure line itself (no
        // script runs in a Nucleus session's hook).
        let ws = workspace.clone().filter(|w| w.is_absolute() && w.join("memory").is_dir());
        let failed = |code: i32, kind: &str| -> ! {
            if let Some(w) = &ws {
                skill_learner::uses::log_failure(w, kind);
            }
            std::process::exit(code)
        };
        if workspace.is_some() && ws.is_none() {
            std::process::exit(skill_learner::uses::EXIT_SETTINGS);
        }
        match tokio::time::timeout(RECORD_DEADLINE, record_use(ws.clone())).await {
            Ok(Ok(_)) => return Ok(()),
            Ok(Err(f)) => failed(f.code(), f.kind()),
            // A blocking read may still run; do not wait for it.
            Err(_) => failed(skill_learner::uses::EXIT_DEADLINE, "deadline"),
        }
    }
    let settings = crate::config::Settings::load().context("loading settings")?;
    let ws = settings.workspace_root()?;
    let roots = LibraryRoots::for_workspace(&ws);
    match cli.cmd {
        Cmd::Suggestions { cmd } => suggestions_cmd(&ws, &roots, cmd).await,
        Cmd::Revert { id } => {
            let caller = caller::detect(&ws).await?;
            if !caller.is_human_terminal() {
                bail!("only the operator at a terminal may revert an automatic edit (caller: {:?}, in a Claude session: {})", caller.role, caller.in_session);
            }
            let pool = skill_learner::open(&ws).await?;
            println!("{}", skill_learner::auto_edit::revert(&ws, &pool, id).await?);
            Ok(())
        }
        Cmd::RecordUse { .. } => Ok(()),
        Cmd::Uses { profile, days, json } => {
            let Some(pool) = skill_learner::open_read_only(&ws).await? else {
                println!("no record of skill use yet ({} does not exist)", skill_learner::DB_PATH);
                return Ok(());
            };
            let since = (chrono::Utc::now() - chrono::Duration::days(days.into()))
                .to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
            let (lines, unknown) = skill_learner::uses::uses(&pool, profile.as_deref(), &since).await?;
            let health = skill_learner::uses::health(Some(&pool), &ws, chrono::Utc::now()).await?;
            if json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&serde_json::json!({ "uses": lines, "unknown_skill_uses": unknown, "record": health }))?
                );
                return Ok(());
            }
            if lines.is_empty() {
                println!("no recorded skill use in the last {days} days");
            }
            for l in &lines {
                println!(
                    "{:<32} {:<8} {:<24} days {:>3}  sessions {:>4}  tasks {:>3}  last {}",
                    l.skill, l.tree, l.agent_label, l.days, l.sessions, l.tasks, l.last_used
                );
            }
            if unknown > 0 {
                println!("uses of names that are not a skill of the two trees: {unknown}");
            }
            println!(
                "last use recorded by the hook: {}; recorder failures in the last 7 days: {} ({})",
                health.last_hook_use.as_deref().unwrap_or("none"),
                health.failures_7d,
                skill_learner::uses::FAILURE_LOG
            );
            Ok(())
        }
        Cmd::Suggest { kind, name, rationale, file, edits, base, session, quotes, overrides_rejected, why_new } => {
            let base = match (kind, base) {
                (KindArg::Patch, None) => {
                    bail!("a patch needs --base <sha256 of the SKILL.md you read before drafting>")
                }
                (KindArg::Create, Some(_)) => bail!("--base is for patches"),
                (_, b) => b.map(|b| b.trim().to_lowercase()),
            };
            let caller = caller::detect(&ws).await?;
            if let Role::Unknown(reason) = &caller.role {
                bail!("cannot tell who is calling ({reason}); refusing to file a suggestion");
            }
            let session_id = match (session, &caller.role) {
                (Some(s), Role::Operator) => Some(s),
                (Some(_), _) => bail!("--session is for the operator; a session files under its own id"),
                (None, _) => caller.session_id.clone(),
            };
            let draft = match (file, edits) {
                (Some(file), None) => read_text(&file)?,
                (None, Some(edits)) => {
                    if !matches!(kind, KindArg::Patch) {
                        bail!("--edits is for patches; a new skill needs --file with the whole SKILL.md");
                    }
                    let edits: Vec<SkillEdit> = serde_json::from_str(&read_text(&edits)?)
                        .context("--edits must be a JSON array of {\"old\", \"new\"} or {\"append_to_section\", \"new\"} objects")?;
                    let (draft, live) = suggestions::draft_from_edits(&roots, &name, &edits)
                        .map_err(|problems| anyhow::anyhow!("the edits do not apply: {}", problems.join("; ")))?;
                    if base.as_deref() != Some(live.as_str()) {
                        bail!("the skill `{name}` changed after you read it (its SHA-256 is no longer --base); read it again");
                    }
                    draft
                }
                _ => bail!("give either --file or --edits"),
            };
            let pool = skill_learner::open(&ws).await?;
            // ADR-049 C10 rule 4: whether this suggestion may apply by
            // itself is decided by the caller's kind from the process tree,
            // never by an argument or this command's environment.
            let tasks = skill_learner::provenance::tasks_store(&ws).await;
            let from = skill_learner::provenance::caller_kind(&caller, tasks.as_ref(), &ws).await;
            let s = NewSuggestion {
                kind: match kind {
                    KindArg::Create => SuggestionKind::Create,
                    KindArg::Patch => SuggestionKind::Patch,
                },
                name,
                draft,
                rationale,
                origin: SuggestionOrigin::Manual,
                expected_base: base,
                overrides_rejected,
                why_new,
                evidence: vec![NewEvidence {
                    session_id,
                    source: EvidenceSource::Manual,
                    agent: caller.agent.clone(),
                    note: String::new(),
                    quotes,
                    session_kind: from.kind,
                    agent_message: from.agent_message,
                }],
                retires: vec![],
            };
            let id = suggestions::create(&pool, &ws, &roots, &s).await?;
            let auto = settings.agents.auto_apply_private_skills && s.kind == SuggestionKind::Patch;
            let next = if auto && skill_learner::provenance::allows_auto(std::slice::from_ref(&from)) {
                "The learner's next run applies it when its checks and the second review pass; otherwise it waits for the operator"
            } else {
                "It waits for the operator"
            };
            println!("filed suggestion #{id} ({} {}). {next}: nucleus skills suggestions show {id}", s.kind.as_str(), s.name);
            Ok(())
        }
    }
}

/// One hook call: read the payload, identify the session from the process
/// tree, and store one row (or one unknown-skill count) through the store's
/// owner.
async fn record_use(workspace: Option<std::path::PathBuf>) -> std::result::Result<skill_learner::uses::Recorded, RecordFailure> {
    use skill_learner::uses;
    let payload = tokio::task::spawn_blocking(|| {
        let mut payload = String::new();
        std::io::stdin().take(RECORD_MAX_PAYLOAD).read_to_string(&mut payload).map(|_| payload)
    })
    .await
    .map_err(|_| RecordFailure::Payload)?
    .map_err(|_| RecordFailure::Payload)?;
    let fields = uses::parse_hook(&payload);
    if !fields.is_skill {
        return Ok(uses::Recorded::NotASkillCall);
    }
    let ws = match workspace {
        Some(w) => w,
        None => crate::config::Settings::load().and_then(|s| s.workspace_root()).map_err(|_| RecordFailure::Settings)?,
    };
    let origin = tokio::task::spawn_blocking(crate::proc_tree::origin).await.map_err(|_| RecordFailure::Write)?;
    let who = uses::who(&origin, fields.session_id.as_deref());
    let roots = LibraryRoots::for_workspace(&ws);
    let pool = skill_learner::open(&ws).await.map_err(|_| RecordFailure::Store)?;
    uses::record(&pool, &roots, &fields, &who).await.map_err(|_| RecordFailure::Write)
}

/// Why `record-use` failed, as an exit code (no text: the error could name
/// a skill or a path).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RecordFailure {
    Payload,
    Settings,
    Store,
    Write,
}

impl RecordFailure {
    fn kind(self) -> &'static str {
        match self {
            Self::Payload => "payload",
            Self::Settings => "settings",
            Self::Store => "store",
            Self::Write => "write",
        }
    }
    fn code(self) -> i32 {
        use skill_learner::uses::{EXIT_PAYLOAD, EXIT_SETTINGS, EXIT_STORE, EXIT_WRITE};
        match self {
            Self::Payload => EXIT_PAYLOAD,
            Self::Settings => EXIT_SETTINGS,
            Self::Store => EXIT_STORE,
            Self::Write => EXIT_WRITE,
        }
    }
}

async fn suggestions_cmd(ws: &Path, roots: &LibraryRoots, cmd: SuggestionsCmd) -> Result<()> {
    match cmd {
        SuggestionsCmd::List { status, json } => {
            let Some(pool) = skill_learner::open_read_only(ws).await? else {
                if json {
                    println!("[]");
                } else {
                    println!("no suggestions yet");
                }
                return Ok(());
            };
            let statuses: Vec<SuggestionStatus> = match status {
                StatusArg::Pending => vec![SuggestionStatus::Pending],
                StatusArg::Accepted => vec![SuggestionStatus::Accepted],
                StatusArg::Rejected => vec![SuggestionStatus::Rejected],
                StatusArg::Superseded => vec![SuggestionStatus::Superseded],
                StatusArg::All => vec![],
            };
            let rows = suggestions::list(&pool, &statuses).await?;
            if json {
                println!("{}", serde_json::to_string_pretty(&rows)?);
                return Ok(());
            }
            if rows.is_empty() {
                println!("no suggestions");
            }
            for s in &rows {
                println!(
                    "#{:<4} {:<10} {:<7} {:<8} {:<34} {} evidence  {}",
                    s.id,
                    s.status.as_str(),
                    s.kind.as_str(),
                    s.origin.as_str(),
                    s.name,
                    s.evidence_count,
                    s.created_at.get(..10).unwrap_or("")
                );
                println!("      {}", one_line(&s.rationale, 110));
                if let Some(r) = &s.reject_reason {
                    println!("      rejected: {}", one_line(r, 100));
                }
            }
            Ok(())
        }
        SuggestionsCmd::Show { id, json } => {
            let pool = skill_learner::open_read_only(ws).await?.context("there are no suggestions yet")?;
            let s = suggestions::get(&pool, id).await?.with_context(|| format!("there is no suggestion #{id}"))?;
            if json {
                println!("{}", serde_json::to_string_pretty(&s)?);
                return Ok(());
            }
            println!("#{} {} {} — {} ({}, filed {})", s.id, s.kind.as_str(), s.name, s.status.as_str(), s.origin.as_str(), s.created_at);
            if let Some(r) = &s.reject_reason {
                println!("rejected: {r}");
            }
            if let Some(n) = s.superseded_by {
                println!("superseded by #{n}");
            }
            if let (Some(o), Some(w)) = (s.overrides_rejected, &s.why_new) {
                println!("argues past rejected #{o}: {w}");
            }
            if s.edited {
                println!("draft edited by the operator");
            }
            if !s.retires.is_empty() {
                println!("accept also moves these merged skills to .archive/: {}", s.retires.join(", "));
            }
            println!("\nrationale: {}\n", s.rationale);
            // The stored provenance is information, not proof (C10 fix round:
            // sessions can write the files it is read from).
            println!("evidence (source kinds as recorded, not verified):");
            for e in &s.evidence {
                println!(
                    "  - {} {}{} · {}{}{}",
                    e.source.as_str(),
                    e.session_id.as_deref().unwrap_or("(no session)"),
                    e.agent.as_deref().map(|a| format!(" [{a}]")).unwrap_or_default(),
                    e.session_kind.as_str(),
                    match e.agent_message {
                        Some(true) => ", read an agent message",
                        Some(false) => "",
                        None => ", agent messages not checked",
                    },
                    if e.note.is_empty() { String::new() } else { format!(": {}", e.note) }
                );
                for q in &e.quotes {
                    println!("      > {}", one_line(q, 200));
                }
            }
            if let Some(live) = suggestions::live_skill(roots, &s) {
                let state = match live.state {
                    BaseState::Unchanged => "unchanged since the suggestion",
                    BaseState::Changed => "CHANGED since the suggestion; accept will refuse it",
                    BaseState::Missing => "MISSING; accept will refuse it",
                };
                println!("\nlive skill {}: {state}", live.path);
            }
            println!("\n----- draft SKILL.md -----\n{}", s.draft);
            println!("----- end of draft -----\ndraft hash: {}", skill_learner::content_hash(s.draft.as_bytes()));
            if s.status == SuggestionStatus::Pending {
                println!("accept this draft: nucleus skills suggestions accept {} --draft {}", s.id, skill_learner::content_hash(s.draft.as_bytes()));
            }
            Ok(())
        }
        SuggestionsCmd::Accept { id, draft_hash } => {
            let caller = caller::detect(ws).await?;
            require_operator(&caller, "accept")?;
            let pool = skill_learner::open(ws).await?;
            // The operator's terminal accepts as the operator; his session
            // accepts through the session path (the store records which).
            let out = if caller.is_human_terminal() {
                suggestions::accept(&pool, ws, roots, id, &draft_hash).await?
            } else {
                suggestions::accept_by_session(&pool, ws, roots, id, &draft_hash).await?
            };
            println!("accepted #{id}: wrote {}", out.path);
            for r in &out.retired {
                println!("retired {} → .archive/{}", r.name, r.archived_as);
            }
            if !out.superseded.is_empty() {
                let ids: Vec<String> = out.superseded.iter().map(|i| format!("#{i}")).collect();
                println!("superseded the other pending suggestions for {}: {}", out.name, ids.join(", "));
            }
            Ok(())
        }
        SuggestionsCmd::Reject { id, reason } => {
            require_operator(&caller::detect(ws).await?, "reject")?;
            let pool = skill_learner::open(ws).await?;
            suggestions::reject(&pool, id, reason.as_deref()).await?;
            println!("rejected #{id}");
            Ok(())
        }
        SuggestionsCmd::Edit { id, file } => {
            require_operator(&caller::detect(ws).await?, "edit")?;
            let draft = read_text(&file)?;
            let pool = skill_learner::open(ws).await?;
            suggestions::edit(&pool, ws, roots, id, &draft).await?;
            println!("replaced the draft of #{id}");
            Ok(())
        }
    }
}

/// `s` on one line, cut to `max` characters.
fn one_line(s: &str, max: usize) -> String {
    let flat: String = s.split_whitespace().collect::<Vec<_>>().join(" ");
    if flat.chars().count() <= max {
        return flat;
    }
    let mut out: String = flat.chars().take(max.saturating_sub(1)).collect();
    out.push('…');
    out
}

/// The command tree of this family (ADR-049 S4b: every subcommand is
/// forwarded, run on the replica, or refused on a worker; a test checks it).
pub fn command_tree() -> clap::Command {
    <Cli as clap::CommandFactory>::command()
}
