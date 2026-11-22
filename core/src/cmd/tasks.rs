//! `nucleus tasks` — the background-task CLI (ADR-033). The chat sessions
//! call it to start work that should not hold the conversation, and to
//! answer the operator's questions about that work; the operator can use it
//! directly too.
//!
//! What a caller may do depends on who it is (`crate::caller`): the operator
//! sees every task; a WhatsApp chat session starts tasks for its own chat
//! (the origin comes from its scope token, not from arguments) and sees only
//! those; a background worker may not use this CLI; a session whose current
//! turn is reacting to an agent message may not start or cancel tasks.
//!
//! Examples:
//!   nucleus tasks start --title "Rebuild the report" --requested-by operator \
//!     --brief - <<'EOF'
//!   …full brief…
//!   EOF
//!   nucleus tasks list
//!   nucleus tasks status 3f2a
//!   nucleus tasks output 3f2a
//!   nucleus tasks cancel 3f2a

use crate::caller::{self, Caller, Role};
use crate::tasks::{self, NewTask, Scope, Task};
use anyhow::{bail, Context, Result};
use clap::{Parser, Subcommand};
use std::io::Read;
use std::path::PathBuf;

#[derive(Parser)]
#[command(name = "tasks", about = "Background tasks: start, inspect, cancel (ADR-033)")]
struct Cli {
    /// Workspace root (defaults to NUCLEUS_WORKSPACE_ROOT from settings).
    #[arg(long, global = true)]
    workspace_root: Option<PathBuf>,
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Create a task and start its worker. Prints the task id.
    Start {
        /// Short name shown in lists and in the result message.
        #[arg(long)]
        title: String,
        /// The full instructions for the worker. `-` reads them from stdin.
        #[arg(long, conflicts_with = "brief_file")]
        brief: Option<String>,
        /// Read the brief from this file.
        #[arg(long)]
        brief_file: Option<PathBuf>,
        /// Where the task came from and where its result goes:
        /// whatsapp-dm | discord-home | cli | dashboard (pipeline is the work
        /// pipeline's own and refused here). A chat
        /// session's origin is set by its scope and cannot be given here.
        #[arg(long)]
        origin: Option<String>,
        /// Venue-specific pointer back to the request; for whatsapp-dm, the
        /// chat the result goes to (default: the operator's DM chat).
        #[arg(long)]
        origin_ref: Option<String>,
        /// model | operator | pipeline | cli.
        #[arg(long, default_value = "cli")]
        requested_by: String,
        /// Free-form task kind (general, research, report, implementation…).
        #[arg(long, default_value = "general")]
        kind: String,
        /// Parent task id (full or prefix).
        #[arg(long)]
        parent: Option<String>,
        /// Reference to attach, as `rel=target` (repeatable), e.g. `issue=org/repo#12`.
        #[arg(long = "link")]
        links: Vec<String>,
        /// Pin the task to a node (ADR-047; needs `[nodes] enabled`).
        /// Operator only.
        #[arg(long)]
        host: Option<String>,
        /// What the task needs from its node, e.g.
        /// `os:linux,toolchain:cargo,repo:nucleus,login:gh,app:Mail,ram:8192`;
        /// `needs:db`, `needs:vault`, `needs:mac` keep it on the control plane
        /// or the Mac. Without any, the task runs on the control plane
        /// (ADR-047; needs `[nodes] enabled`). Operator only.
        #[arg(long)]
        requires: Option<String>,
    },
    /// List tasks, newest first.
    List {
        /// Include finished tasks (default: queued and running only, plus the
        /// last 10 finished).
        #[arg(long)]
        all: bool,
        #[arg(long, default_value_t = 30)]
        limit: i64,
        #[arg(long)]
        json: bool,
    },
    /// Show one task: state, timings, progress log.
    Status {
        id: String,
        #[arg(long)]
        json: bool,
    },
    /// Print the result (or, while running, the latest progress).
    Output { id: String },
    /// Stop a task. Queued tasks stop at once; running tasks within seconds.
    Cancel { id: String },
    /// Mark tasks whose worker is gone as interrupted and report them.
    Sweep,
    /// Internal: the detached worker process for one task. Needs the
    /// one-time run token `tasks start` writes to its stdin.
    #[command(hide = true)]
    Run {
        id: String,
        #[arg(long)]
        adopt: bool,
    },
}

/// What the caller may do, from `crate::caller` (pure; tested below).
fn authorize(caller: &Caller, cmd: &Cmd) -> Result<Scope> {
    if matches!(cmd, Cmd::Run { .. }) {
        bail!("`tasks run` is internal: the worker `tasks start` launches runs it");
    }
    let scope = match &caller.role {
        Role::Worker { .. } => bail!(
            "background task workers cannot use the tasks CLI: do the work in this session; \
             the result is delivered automatically (ADR-033)"
        ),
        Role::UnscopedChat => bail!(
            "this chat session has no valid task scope (only the WhatsApp DM chat sessions may \
             use background tasks, and a scope ends with its session)"
        ),
        Role::Session { kind } => bail!(
            "this Nucleus session ({kind}) cannot use background tasks: only the operator and \
             the WhatsApp DM chat sessions can (ADR-033)"
        ),
        Role::Detached => {
            if !matches!(cmd, Cmd::Sweep) {
                bail!(
                    "the tasks CLI refuses a process with no terminal and no session (only \
                     `tasks sweep` runs detached); run it from a terminal"
                );
            }
            Scope::Operator
        }
        Role::Unknown(reason) => bail!("the tasks CLI cannot identify its caller: {reason}"),
        Role::Operator => Scope::Operator,
        Role::Chat { origin, chat } => {
            if matches!(cmd, Cmd::Sweep) {
                bail!("`tasks sweep` is maintenance; a chat session cannot run it");
            }
            Scope::Origin { origin: origin.clone(), origin_ref: chat.clone() }
        }
    };
    if caller.inbound_hop > 0 && matches!(cmd, Cmd::Start { .. } | Cmd::Cancel { .. }) {
        bail!(
            "this turn is reacting to a message from another agent (hop:{}); starting or \
             cancelling a task needs a request from the operator — ask the operator",
            caller.inbound_hop
        );
    }
    Ok(scope)
}

/// Start a task that runs as an agent profile (ADR-042: a question to an
/// engineer, an area agent's session), with the same caller rules as
/// `tasks start`: the operator, or a WhatsApp DM chat session for its own
/// chat (the origin comes from its scope), never from a turn that reacts to
/// an agent message. The worker's folder, posture and knowledge come from
/// `t`, which code built from the trusted registry, never from arguments.
pub async fn start_profile_task(
    ws: &std::path::Path,
    settings: &crate::config::Settings,
    t: crate::agents::profile_task::ProfileTask,
    requested_by: &str,
) -> Result<Task> {
    let caller = caller::detect(ws).await?;
    let probe = Cmd::Start {
        title: t.title.clone(),
        brief: None,
        brief_file: None,
        origin: None,
        origin_ref: None,
        requested_by: requested_by.into(),
        kind: t.kind.into(),
        parent: None,
        links: vec![],
        host: None,
        requires: None,
    };
    let scope = authorize(&caller, &probe)?;
    if let Scope::Origin { .. } = &scope {
        let lids = crate::whatsapp_queue::accepted_operator_lids(&ws.join(crate::whatsapp_queue::WHATSAPP_DB_PATH)).await;
        profile_scope_allowed(&scope, crate::whatsapp_queue::allowed_dm_digits().first().map(String::as_str), &lids)?;
    }
    let (origin, origin_ref) = match &scope {
        Scope::Operator => ("cli".to_string(), None),
        Scope::Origin { origin, origin_ref } => (origin.clone(), Some(origin_ref.clone())),
    };
    if matches!(scope, Scope::Origin { .. }) && !matches!(requested_by, "operator" | "model") {
        bail!("--requested-by must be operator or model");
    }
    let pool = tasks::open(ws).await?;
    let swept = tasks::sweep_for_settings(ws, &pool, settings).await?;
    tasks::close_remote_sessions(settings, &swept).await;
    let task = tasks::create(
        &pool,
        NewTask {
            kind: t.kind.into(),
            title: t.title,
            brief: t.brief,
            origin,
            origin_ref,
            parent_id: None,
            requested_by: requested_by.into(),
            links: vec![],
            workdir: Some(t.workdir),
            profile: t.worker,
            agent: Some(t.agent),
            host_pin: None,
            // The knowledge stays on the control plane.
            requirements: crate::node::placement::Requirements { control_plane: true, ..Default::default() },
        },
        &scope,
    )
    .await?;
    tasks::launch_worker(ws, &pool, &task.id).await?;
    Ok(task)
}

/// Engineer questions and area sessions carry the operator's private
/// knowledge, and their result goes back to the chat that asked (review
/// M2). From a chat, only the operator's own identity may start one (the
/// `isOperatorId` rule: his phone digits or one of his LIDs); another
/// allowed contact's DM is refused in code, whatever its session was told.
pub(crate) fn profile_scope_allowed(scope: &Scope, operator_phone: Option<&str>, operator_lids: &[String]) -> Result<()> {
    match scope {
        Scope::Operator => Ok(()),
        Scope::Origin { origin, origin_ref }
            if origin == "whatsapp-dm" && crate::whatsapp_queue::is_operator_chat_in(origin_ref, operator_phone, operator_lids) =>
        {
            Ok(())
        }
        Scope::Origin { .. } => bail!(
            "only the operator may ask an engineer or start an area agent; this chat is not the operator's own DM"
        ),
    }
}

fn task_command_permit(ws: &std::path::Path) -> Result<crate::swarm::gate::Permit> {
    use crate::swarm::gate::{act, Action, ActionKind};
    act(ws, &Action { kind: ActionKind::TaskCommand, max: std::time::Duration::from_secs(10) })
}

/// Entry point for `nucleus tasks`. `args` includes argv[0].
pub async fn run(args: Vec<std::ffi::OsString>) -> Result<()> {
    let cli = Cli::parse_from(args);
    let settings = crate::config::Settings::load().context("loading settings")?;
    let ws = match cli.workspace_root {
        Some(p) => p,
        None => settings.workspace_root()?,
    };

    if let Cmd::Run { id, adopt } = &cli.cmd {
        // The detached worker itself: `launch_worker` wrote its one-time run
        // token to stdin. Without the token the task is refused.
        let mut token = String::new();
        std::io::stdin().read_line(&mut token).context("reading the run token")?;
        if *adopt {
            return tasks::run_adopted(&settings, &ws, id, &token).await;
        }
        return tasks::run_worker(&settings, &ws, id, &token).await;
    }

    let caller = caller::detect(&ws).await?;
    let scope = authorize(&caller, &cli.cmd)?;

    let pool = tasks::open(&ws).await?;
    // Every operator-facing command first settles tasks whose worker died
    // and retries unfinished deliveries, so what it prints is true.
    let swept = tasks::sweep_for_settings(&ws, &pool, &settings).await?;
    tasks::close_remote_sessions(&settings, &swept).await;

    match cli.cmd {
        Cmd::Start { title, brief, brief_file, origin, origin_ref, requested_by, kind, parent, links, host, requires } => {
            refuse_pipeline_task(origin.as_deref(), &kind)?;
            let requirements = match &requires {
                Some(spec) => crate::node::placement::Requirements::parse(spec)?,
                None => Default::default(),
            };
            check_placement_args(&scope, settings.nodes.enabled, host.as_deref(), &requirements)?;
            let requirements = declared_requirements(&scope, requirements);
            let (origin, origin_ref) = match &scope {
                Scope::Operator => (origin.unwrap_or_else(|| "cli".into()), origin_ref),
                Scope::Origin { origin: o, origin_ref: r } => {
                    if origin.as_deref().is_some_and(|x| x != o) || origin_ref.as_deref().is_some_and(|x| x != r) {
                        bail!("the origin of a chat session's task is its own chat; drop --origin/--origin-ref");
                    }
                    (o.clone(), Some(r.clone()))
                }
            };
            if matches!(scope, Scope::Origin { .. }) && !matches!(requested_by.as_str(), "operator" | "model") {
                bail!("--requested-by must be operator or model");
            }
            let brief = match (brief, brief_file) {
                (Some(b), _) if b == "-" => {
                    let mut s = String::new();
                    std::io::stdin().read_to_string(&mut s).context("reading the brief from stdin")?;
                    s
                }
                (Some(b), _) => b,
                (None, Some(f)) => std::fs::read_to_string(&f)
                    .with_context(|| format!("reading {}", f.display()))?,
                (None, None) => bail!("give the brief with --brief <text>, --brief - or --brief-file <path>"),
            };
            let links = links
                .iter()
                .map(|l| {
                    l.split_once('=')
                        .map(|(r, t)| (r.trim().to_string(), t.trim().to_string()))
                        .with_context(|| format!("--link {l:?} must look like rel=target"))
                })
                .collect::<Result<Vec<_>>>()?;
            let _permit = task_command_permit(&ws)?;
            let task = tasks::create(
                &pool,
                NewTask {
                    kind,
                    title,
                    brief,
                    origin,
                    origin_ref,
                    parent_id: parent,
                    requested_by,
                    links,
                    // The CLI never sets these: a chat session must not
                    // choose where a worker runs or relax its posture.
                    workdir: None,
                    profile: tasks::WorkerProfile::Agentic,
                    agent: None,
                    host_pin: host,
                    requirements,
                },
                &scope,
            )
            .await?;
            let _permit = task_command_permit(&ws)?;
            tasks::launch_worker(&ws, &pool, &task.id).await?;
            println!(
                "started task {} — {:?}. Result goes to {} when it finishes. \
                 Check it with: nucleus tasks status {}",
                task.short_id(),
                task.title,
                task.origin,
                task.short_id()
            );
        }
        Cmd::List { all, limit, json } => {
            let mut rows = tasks::list(&pool, !all, limit, &scope).await?;
            if !all {
                let recent: Vec<Task> = tasks::list(&pool, false, 10, &scope)
                    .await?
                    .into_iter()
                    .filter(|t| t.status().is_terminal())
                    .collect();
                rows.extend(recent);
            }
            if json {
                println!("{}", serde_json::to_string_pretty(&rows)?);
            } else if rows.is_empty() {
                println!("no tasks");
            } else {
                for t in &rows {
                    println!("{}", line(t));
                }
            }
        }
        Cmd::Status { id, json } => {
            let t = tasks::get(&pool, &id, &scope).await?;
            let ev = tasks::events(&pool, &t.id).await?;
            let links = tasks::links(&pool, &t.id).await?;
            if json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(
                        &serde_json::json!({ "task": t, "events": ev, "links": links })
                    )?
                );
            } else {
                println!("{}", line(&t));
                println!("kind {} · origin {} · requested by {}", t.kind, t.origin, t.requested_by);
                println!("created {} · started {} · finished {}",
                    t.created_at,
                    t.started_at.as_deref().unwrap_or("-"),
                    t.finished_at.as_deref().unwrap_or("-"));
                if let Some(h) = &t.host {
                    println!("runs on node {h}");
                } else if let Some(h) = &t.host_pin {
                    println!("pinned to node {h}");
                }
                if let Some(w) = &t.tmux_window {
                    println!("session window {w} in tmux session {}", settings.tasks.tmux_session);
                }
                for l in &links {
                    println!("link {} = {}", l.rel, l.target);
                }
                if let Some(e) = &t.error {
                    println!("error: {e}");
                }
                if t.delivered_at.is_none() {
                    if let Some(at) = &t.delivery_failed_at {
                        println!(
                            "delivery given up {at} (not sent again): {}",
                            t.delivery_error.as_deref().unwrap_or("no reason recorded")
                        );
                    }
                }
                println!("\nlog:");
                for e in ev.iter().rev().take(15).collect::<Vec<_>>().into_iter().rev() {
                    println!("  {} {:<16} {}", e.at, e.kind, e.message.replace('\n', " "));
                }
            }
        }
        Cmd::Output { id } => {
            let t = tasks::get(&pool, &id, &scope).await?;
            match (&t.result, t.status().is_terminal()) {
                (Some(r), _) => {
                    // ADR-044: the code-written notes on the result follow it.
                    let notes: Vec<String> = tasks::result_notes(&pool, &t.id).await?.into_iter().collect();
                    println!("{}", crate::checked_output::notes::with_notes(r, &notes));
                }
                (None, true) => println!(
                    "task {} ended as {} with no result{}",
                    t.short_id(),
                    t.status,
                    t.error.as_deref().map(|e| format!(": {e}")).unwrap_or_default()
                ),
                (None, false) => {
                    let ev = tasks::events(&pool, &t.id).await?;
                    match ev.iter().rev().find(|e| e.kind == "progress") {
                        Some(p) => println!("task {} is {}; latest progress ({}):\n{}", t.short_id(), t.status, p.at, p.message),
                        None => println!("task {} is {}; no progress text yet", t.short_id(), t.status),
                    }
                }
            }
        }
        Cmd::Cancel { id } => {
            let _permit = task_command_permit(&ws)?;
            let t = tasks::request_cancel(&ws, &pool, &settings.tasks, &id, &scope).await?;
            println!("task {} cancelled", t.short_id());
        }
        Cmd::Sweep => {
            for t in &swept {
                println!("interrupted: {}", line(t));
            }
            if swept.is_empty() {
                println!("no tasks without a worker");
            }
        }
        Cmd::Run { .. } => unreachable!(),
    }
    Ok(())
}

/// `--host` and `--requires` choose where a worker runs: the operator only
/// (a chat session must not choose that), and only with nodes enabled.
fn check_placement_args(
    scope: &Scope,
    nodes_enabled: bool,
    host: Option<&str>,
    requirements: &crate::node::placement::Requirements,
) -> Result<()> {
    if host.is_none() && requirements.is_empty() {
        return Ok(());
    }
    if !matches!(scope, Scope::Operator) {
        bail!("--host and --requires are for the operator; a chat session's task runs where Nucleus places it");
    }
    if !nodes_enabled {
        bail!("--host and --requires need [nodes] enabled = true in nucleus.toml (ADR-047); every task runs on this machine");
    }
    Ok(())
}

/// What a task declares about where it may run. A chat session's task
/// (review H1) works from a conversation whose reminders, tasks and notes
/// live on the control plane: it needs the databases and the vault, so it
/// never leaves the control plane, whatever free capacity a node has.
fn declared_requirements(
    scope: &Scope,
    given: crate::node::placement::Requirements,
) -> crate::node::placement::Requirements {
    match scope {
        Scope::Operator => given,
        Scope::Origin { .. } => crate::node::placement::Requirements { control_plane: true, vault: true, ..given },
    }
}

fn line(t: &Task) -> String {
    let dur = duration(t).map(|d| format!(" · {d}")).unwrap_or_default();
    format!("{} {:<11} {}{}", t.short_id(), t.status, t.title, dur)
}

fn duration(t: &Task) -> Option<String> {
    let start = chrono::DateTime::parse_from_rfc3339(t.started_at.as_deref()?).ok()?;
    let end = match t.finished_at.as_deref() {
        Some(f) => chrono::DateTime::parse_from_rfc3339(f).ok()?,
        None => chrono::Utc::now().fixed_offset(),
    };
    let secs = (end - start).num_seconds().max(0);
    Some(if secs >= 3600 {
        format!("{}h{:02}m", secs / 3600, (secs % 3600) / 60)
    } else {
        format!("{}m{:02}s", secs / 60, secs % 60)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_operators_own_chat_may_start_a_profile_task() {
        let phone = Some("5511999990000");
        let lids = vec!["123456789012345".to_string()];
        let chat = |r: &str| Scope::Origin { origin: "whatsapp-dm".into(), origin_ref: r.into() };
        assert!(profile_scope_allowed(&Scope::Operator, phone, &lids).is_ok());
        assert!(profile_scope_allowed(&chat("5511999990000@s.whatsapp.net"), phone, &lids).is_ok());
        assert!(profile_scope_allowed(&chat("123456789012345@lid"), phone, &lids).is_ok());
        // Another allowed contact's DM is refused in code (review M2).
        assert!(profile_scope_allowed(&chat("5511888880000@s.whatsapp.net"), phone, &lids).is_err());
        assert!(profile_scope_allowed(&chat("999999999999999@lid"), phone, &lids).is_err());
        // A LID is never matched by phone digits, a group never counts, and
        // without a configured operator nobody is the operator.
        assert!(profile_scope_allowed(&chat("123456789012345@s.whatsapp.net"), phone, &lids).is_err());
        assert!(profile_scope_allowed(&chat("5511999990000-1@g.us"), phone, &lids).is_err());
        assert!(profile_scope_allowed(&chat("5511999990000@s.whatsapp.net"), None, &[]).is_err());
        let other = Scope::Origin { origin: "discord-home".into(), origin_ref: "5511999990000".into() };
        assert!(profile_scope_allowed(&other, phone, &lids).is_err());
    }

    fn caller(role: Role, hop: u8) -> Caller {
        Caller { role, agent: None, session_id: None, inbound_hop: hop, in_session: false, forwarded_from: None }
    }

    fn start() -> Cmd {
        Cmd::Start {
            title: "t".into(),
            brief: Some("b".into()),
            brief_file: None,
            origin: None,
            origin_ref: None,
            requested_by: "model".into(),
            kind: "general".into(),
            parent: None,
            links: vec![],
            host: None,
            requires: None,
        }
    }

    #[test]
    fn placement_flags_are_for_the_operator_with_nodes_on() {
        use crate::node::placement::Requirements;
        let none = Requirements::default();
        let req = Requirements::parse("os:linux").unwrap();
        let chat = Scope::Origin { origin: "whatsapp-dm".into(), origin_ref: "x".into() };
        assert!(check_placement_args(&Scope::Operator, false, None, &none).is_ok());
        assert!(check_placement_args(&chat, false, None, &none).is_ok());
        assert!(check_placement_args(&Scope::Operator, false, Some("homelab"), &none).is_err());
        assert!(check_placement_args(&Scope::Operator, false, None, &req).is_err());
        assert!(check_placement_args(&chat, true, Some("homelab"), &none).is_err());
        assert!(check_placement_args(&chat, true, None, &req).is_err());
        assert!(check_placement_args(&Scope::Operator, true, Some("homelab"), &req).is_ok());
    }

    /// Review H1: a chat session's task declares the control plane's
    /// databases and vault; the operator's keeps what he gave.
    #[test]
    fn a_chat_task_declares_the_control_plane() {
        use crate::node::placement::Requirements;
        let chat = Scope::Origin { origin: "whatsapp-dm".into(), origin_ref: "x".into() };
        let r = declared_requirements(&chat, Requirements::default());
        assert!(r.control_plane && r.vault && r.only_control_plane());
        assert!(declared_requirements(&Scope::Operator, Requirements::default()).is_empty());
        let op = Requirements::parse("os:linux").unwrap();
        assert_eq!(declared_requirements(&Scope::Operator, op.clone()), op);
    }

    #[test]
    fn authorization_by_caller() {
        let chat = Role::Chat { origin: "whatsapp-dm".into(), chat: "5511999999999@s.whatsapp.net".into() };
        assert_eq!(authorize(&caller(Role::Operator, 0), &start()).unwrap(), Scope::Operator);
        assert_eq!(
            authorize(&caller(chat.clone(), 0), &start()).unwrap(),
            Scope::Origin { origin: "whatsapp-dm".into(), origin_ref: "5511999999999@s.whatsapp.net".into() }
        );
        assert!(authorize(&caller(chat.clone(), 0), &Cmd::Sweep).is_err());
        assert!(authorize(&caller(chat.clone(), 0), &Cmd::Run { id: "abcd".into(), adopt: false }).is_err());
        assert!(authorize(&caller(Role::Worker { task_id: None }, 0), &Cmd::List { all: true, limit: 5, json: false }).is_err());
        assert!(authorize(&caller(Role::UnscopedChat, 0), &Cmd::List { all: true, limit: 5, json: false }).is_err());
        // A turn reacting to an agent message may read, not start or cancel.
        assert!(authorize(&caller(chat.clone(), 1), &start()).is_err());
        assert!(authorize(&caller(chat.clone(), 1), &Cmd::Cancel { id: "abcd".into() }).is_err());
        assert!(authorize(&caller(chat, 1), &Cmd::Status { id: "abcd".into(), json: false }).is_ok());
        assert!(authorize(&caller(Role::Operator, 1), &start()).is_err());
        // `tasks run` is never authorized by role: only the run token opens it.
        assert!(authorize(&caller(Role::Operator, 0), &Cmd::Run { id: "abcd".into(), adopt: false }).is_err());
        // Other Nucleus sessions, detached and unidentified processes never
        // fall back to the operator.
        let list = || Cmd::List { all: true, limit: 5, json: false };
        assert!(authorize(&caller(Role::Session { kind: "agent".into() }, 0), &start()).is_err());
        assert!(authorize(&caller(Role::Session { kind: "agent".into() }, 0), &list()).is_err());
        assert!(authorize(&caller(Role::Detached, 0), &start()).is_err());
        assert!(authorize(&caller(Role::Detached, 0), &list()).is_err());
        assert_eq!(authorize(&caller(Role::Detached, 0), &Cmd::Sweep).unwrap(), Scope::Operator);
        assert!(authorize(&caller(Role::Unknown("x".into()), 0), &list()).is_err());
        assert!(authorize(&caller(Role::Unknown("x".into()), 0), &Cmd::Sweep).is_err());
    }
}

/// Only the work pipeline creates pipeline tasks (origin `pipeline`, kinds
/// `work-*`): the signer broker signs a node's clone routes for such a task
/// (ADR-049 P8 fix round, L2), so the CLI refuses them for every caller.
pub fn refuse_pipeline_task(origin: Option<&str>, kind: &str) -> Result<()> {
    if origin == Some("pipeline") {
        bail!("only the work pipeline starts tasks with origin pipeline; choose another origin");
    }
    if kind.starts_with("work-") {
        bail!("task kinds starting with work- belong to the work pipeline; choose another kind");
    }
    Ok(())
}

#[cfg(test)]
mod pipeline_task_tests {
    /// P8 fix round (L2): the CLI never starts a pipeline task.
    #[test]
    fn the_cli_refuses_pipeline_tasks() {
        assert!(super::refuse_pipeline_task(Some("pipeline"), "general").is_err());
        assert!(super::refuse_pipeline_task(Some("cli"), "work-build").is_err());
        assert!(super::refuse_pipeline_task(None, "work-review").is_err());
        assert!(super::refuse_pipeline_task(Some("cli"), "general").is_ok());
        assert!(super::refuse_pipeline_task(None, "report").is_ok());
    }
}

/// The command tree of this family (ADR-049 S4b: every subcommand is
/// forwarded, run on the replica, or refused on a worker; a test checks it).
pub fn command_tree() -> clap::Command {
    <Cli as clap::CommandFactory>::command()
}
