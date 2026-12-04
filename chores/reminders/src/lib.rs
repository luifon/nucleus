//! reminders — universal time-triggered notifications (ADR-006).
//!
//! This crate is both the `nucleus reminders` subcommand ([`run`]) and the
//! data layer the nucleus-dashboard reminders surface imports. `store` is
//! public so the dashboard shares the exact schema, helpers and invariants
//! the CLI uses, with no SQL-shaped drift.
//!
//! Subcommands:
//!   add      schedule a reminder (--at xor --cron, --channels c1,c2,…)
//!   list     show reminders (active/pending by default)
//!   show     full detail for one reminder including channels + history
//!   cancel   terminate a reminder
//!   pause    temporarily disable; optional --until for auto-resume
//!   resume   reactivate a paused reminder
//!   history  query the per-fire audit log
//!   due      polling tick — run from launchd every minute

pub mod commands;
pub mod needs_you;
pub mod store;


use anyhow::{Context, Result, anyhow, bail};
use chrono::{DateTime, Local, Utc};
use clap::{Parser, Subcommand};
use nucleus_core::{
    config::{self, Settings},
    diary, discord_sdk,
    session_profile::{ProfileContext, SessionProfile},
};
use std::path::Path;
use std::time::Duration;

const AGENT_NAME: &str = "reminders";
pub const DB_PATH: &str = "memory/reminders.db";

#[derive(Parser)]
#[command(name = "reminders", about = "Nucleus scheduled reminders")]
struct Cli {
    #[command(subcommand)]
    command: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Schedule a reminder. Choose ONE of --at (one-shot) or --cron (recurring),
    /// and ONE of --body (post text) or --system-prompt (spawn a Claude session
    /// at fire time and orchestrate skills — ADR-008).
    Add {
        /// Short human-friendly name (≤60 chars recommended). Shown in
        /// the nucleus-dashboard /cron + /reminders surfaces. Optional
        /// for --body reminders (the body itself is descriptive enough),
        /// strongly recommended for --system-prompt reminders (the
        /// prompt reads as instructions, not as a label). ADR-015.
        #[arg(long)]
        title: Option<String>,
        /// One-shot fire time: `now` (due at the next tick; pair it with
        /// --condition to watch until the condition holds), RFC3339 with
        /// offset, or local ISO without offset (interpreted in NUCLEUS_TZ).
        #[arg(long, conflicts_with = "cron")]
        at: Option<String>,
        /// Standard 5-field cron expression, evaluated in NUCLEUS_TZ.
        #[arg(long, conflicts_with = "at")]
        cron: Option<String>,
        /// Text body posted at fire time. Mutually exclusive with --system-prompt.
        #[arg(long, conflicts_with = "system_prompt")]
        body: Option<String>,
        /// Instruction sent at fire time to a freshly-spawned one-shot Claude
        /// session. The session has all skills auto-loaded (Claude Code native);
        /// orchestrate them by referencing a skill or describing the task.
        /// Mutually exclusive with --body.
        #[arg(long = "system-prompt", conflicts_with = "body")]
        system_prompt: Option<String>,
        /// Comma-separated channels. For --body: delivery targets (default:
        /// discord-home). For --system-prompt: outer-error alert destinations
        /// (default: [reminders].default_channels in nucleus.toml, falling
        /// back to discord-home if unset).
        #[arg(long, value_delimiter = ',')]
        channels: Vec<String>,
        /// ADR-024 condition watcher: shell command run (sh -c) at each due
        /// tick. Exit 0 = fire; non-zero = skip silently and advance (cron)
        /// or keep watching every tick (one-shot). Optional stdout JSON
        /// {"context": "..."} is appended to the fire payload.
        #[arg(long)]
        condition: Option<String>,
        /// 'while-true' (default): fire on every truthy evaluation.
        /// 'change': fire only on a false→true transition.
        #[arg(long = "condition-mode", requires = "condition")]
        condition_mode: Option<String>,
        /// Seconds the watcher may run before it counts as broken
        /// (default: 15). Raise it for a watcher that reads the vault or
        /// hits the network; leave it alone for one that only shells out.
        #[arg(long = "condition-timeout", requires = "condition")]
        condition_timeout: Option<u64>,
        /// Shell command run when a --system-prompt fire gives up. Its stdout
        /// is delivered in place of a bare failure alert, so a broken session
        /// costs formatting rather than the whole message. Use it whenever
        /// the content has a deterministic source the fire merely dresses up.
        #[arg(long = "fallback-cmd", requires = "system_prompt")]
        fallback_cmd: Option<String>,
        /// ADR-049 C12: the agent (an engineer or area profile) whose task
        /// each fire becomes, through intake's rule for scheduled jobs,
        /// instead of a skill-fire session. Its allowed list must contain
        /// the kind the rule starts (task for an area, reply for an engineer).
        #[arg(long, requires = "system_prompt")]
        agent: Option<String>,
    },
    /// Record the condition and fallback commands reminder ID holds now so
    /// the tick runs them (ADR-041 M7). From the operator's terminal (no
    /// Claude session in its process tree) they are recorded at once; from
    /// a session each unrecorded one files an approval request (ADR-040).
    /// With --all-existing (terminal only): list every unrecorded command of
    /// every active or paused reminder, ask for confirmation, record them.
    #[command(group(clap::ArgGroup::new("target").required(true).args(["id", "all_existing"])))]
    Authorize {
        #[arg(value_name = "ID")]
        id: Option<i64>,
        #[arg(long = "all-existing")]
        all_existing: bool,
        /// Confirm the entire displayed list with one answer.
        #[arg(long, requires = "all_existing", conflicts_with = "id")]
        bulk: bool,
    },
    /// Set the condition watcher command of reminder ID (empty string
    /// clears it). From a session the new command waits for the operator's
    /// approval before the tick runs it (ADR-041 M7).
    SetCondition {
        #[arg(value_name = "ID")]
        id: i64,
        #[arg(value_name = "COMMAND")]
        command: String,
    },
    /// Set the fallback command of skill-fire reminder ID (empty string
    /// clears it). From a session the new command waits for the operator's
    /// approval before the tick runs it (ADR-041 M7).
    #[command(name = "set-fallback-cmd")]
    SetFallback {
        #[arg(value_name = "ID")]
        id: i64,
        #[arg(value_name = "COMMAND")]
        command: String,
    },
    /// Set (or clear with empty string) the title on an existing reminder.
    SetTitle {
        #[arg(value_name = "ID")]
        id: i64,
        #[arg(value_name = "TITLE")]
        title: String,
    },
    /// List reminders (active/pending by default).
    List {
        #[arg(long)]
        include_fired: bool,
        #[arg(long)]
        include_cancelled: bool,
    },
    /// Full detail for one reminder, including channels + recent fires.
    Show {
        #[arg(value_name = "ID")]
        id: i64,
    },
    /// Cancel a reminder.
    Cancel {
        #[arg(value_name = "ID")]
        id: i64,
    },
    /// Pause a reminder. With --until, auto-resumes at that time.
    Pause {
        #[arg(value_name = "ID")]
        id: i64,
        #[arg(long)]
        until: Option<String>,
    },
    /// Resume a paused reminder.
    Resume {
        #[arg(value_name = "ID")]
        id: i64,
    },
    /// Query the fire history.
    History {
        #[arg(long)]
        days: Option<i64>,
        #[arg(long)]
        channel: Option<String>,
        #[arg(long)]
        reminder: Option<i64>,
    },
    /// Polling tick — find due reminders and deliver them.
    Due,
}

/// Entry point for the `nucleus reminders` subcommand. `args` is the full
/// argv for the subcommand, argv[0] included, so clap renders usage under
/// the right name.
pub async fn run(args: Vec<std::ffi::OsString>) -> Result<()> {
    nucleus_core::init_tracing();
    let settings = Settings::load().context("loading settings")?;
    let workspace_root = settings.workspace_root()?;

    let cli = Cli::parse_from(args);
    match cli.command {
        Cmd::Add {
            title,
            at,
            cron,
            body,
            system_prompt,
            channels,
            condition,
            condition_mode,
            condition_timeout,
            fallback_cmd,
            agent,
        } => {
            let recommendation = channels.iter().any(|c| c == store::CHANNEL_MODEL_RECOMMENDATION);
            let caller = if agent.is_some() || recommendation { Some(nucleus_core::caller::detect(&workspace_root).await?) } else { None };
            let req = AddRequest::new(
                AddFields { title, at, cron, body, system_prompt, channels, condition, condition_mode, condition_timeout, fallback_cmd, agent },
                caller.as_ref(),
            )?;
            add(&settings, &workspace_root, req).await
        }
        Cmd::Authorize { id: Some(id), .. } => authorize(&settings, &workspace_root, id).await,
        Cmd::Authorize { id: None, bulk, .. } => authorize_all_existing(&workspace_root, bulk).await,
        Cmd::SetCondition { id, command } => {
            set_command(&settings, &workspace_root, id, commands::Kind::Condition, &command).await
        }
        Cmd::SetFallback { id, command } => {
            set_command(&settings, &workspace_root, id, commands::Kind::Fallback, &command).await
        }
        Cmd::SetTitle { id, title } => set_title(&workspace_root, id, &title).await,
        Cmd::List { include_fired, include_cancelled } => {
            list(&workspace_root, include_fired, include_cancelled).await
        }
        Cmd::Show { id } => show(&workspace_root, id).await,
        Cmd::Cancel { id } => cancel(&workspace_root, id).await,
        Cmd::Pause { id, until } => pause(&workspace_root, id, until.as_deref()).await,
        Cmd::Resume { id } => resume(&workspace_root, id).await,
        Cmd::History { days, channel, reminder } => {
            history(&workspace_root, days, channel.as_deref(), reminder).await
        }
        Cmd::Due => {
            let r = due(&settings, &workspace_root).await;
            // ADR-049 S2: the self-check's evidence that the tick runs.
            if r.is_ok() {
                nucleus_core::swarm::beat::record(&workspace_root, nucleus_core::swarm::beat::Beat::RemindersTick);
            }
            r
        }
    }
}

fn schedule_permit(workspace_root: &Path) -> Result<nucleus_core::swarm::gate::Permit> {
    use nucleus_core::swarm::gate::{act, Action, ActionKind};
    act(workspace_root, &Action { kind: ActionKind::ReminderSchedule, max: Duration::from_secs(10) })
}

async fn open_pool(workspace_root: &Path) -> Result<sqlx::SqlitePool> {
    let pool = store::open(&workspace_root.join(DB_PATH)).await?;
    store::seed_default_reminders(&pool).await?;
    Ok(pool)
}

/// Review C12-03: who may add an agent fire (`--agent`): the operator at his
/// own terminal (no Claude session in the process tree, no agent message
/// read).
pub fn agent_fire_caller(c: &nucleus_core::caller::Caller) -> Result<()> {
    if !c.is_human_terminal() {
        bail!("--agent gives another agent a task with that agent's permissions; only the operator adds it from his own terminal (ask him)");
    }
    Ok(())
}

/// The arguments of `reminders add`.
pub struct AddFields {
    pub title: Option<String>,
    pub at: Option<String>,
    pub cron: Option<String>,
    pub body: Option<String>,
    pub system_prompt: Option<String>,
    pub channels: Vec<String>,
    pub condition: Option<String>,
    pub condition_mode: Option<String>,
    pub condition_timeout: Option<u64>,
    pub fallback_cmd: Option<String>,
    pub agent: Option<String>,
}

/// A checked `reminders add` request (review B-02): built only by
/// [`AddRequest::new`], which refuses an agent fire unless `caller` is the
/// operator at his own terminal, so `add` cannot run without the check.
pub struct AddRequest(AddFields);

impl AddRequest {
    pub fn new(fields: AddFields, caller: Option<&nucleus_core::caller::Caller>) -> Result<AddRequest> {
        if fields.agent.is_some() {
            agent_fire_caller(caller.context("an agent fire needs its caller checked")?)?;
        }
        // Review C6R-3: the model comparison's channel, only from the
        // operator's terminal and only for a skill-fire.
        if fields.channels.iter().any(|c| c == store::CHANNEL_MODEL_RECOMMENDATION) {
            let c = caller.context("the model-recommendation channel needs its caller checked")?;
            if !c.is_human_terminal() {
                bail!("the model-recommendation channel files the model comparison's answer; only the operator adds such a reminder from his own terminal");
            }
            if fields.system_prompt.is_none() {
                bail!("the model-recommendation channel takes a skill-fire (--system-prompt), not --body");
            }
        }
        Ok(AddRequest(fields))
    }
}

async fn add(settings: &Settings, workspace_root: &Path, req: AddRequest) -> Result<()> {
    let f = &req.0;
    let (title, at, cron, body, system_prompt) = (f.title.as_deref(), f.at.as_deref(), f.cron.as_deref(), f.body.as_deref(), f.system_prompt.as_deref());
    let (condition, condition_mode, condition_timeout, fallback_cmd, agent) =
        (f.condition.as_deref(), f.condition_mode.as_deref(), f.condition_timeout, f.fallback_cmd.as_deref(), f.agent.as_deref());
    let channels = f.channels.clone();
    // ADR-041 M7: who sets a command decides whether it is recorded at once
    // (the operator's terminal) or waits for his approval.
    let setter = if condition.is_some() || fallback_cmd.is_some() {
        Some(commands::Setter::detect(workspace_root).await?)
    } else {
        None
    };
    // ADR-024: validate the watcher args before touching the DB.
    let condition = match (condition, condition_mode) {
        (None, _) => None,
        (Some(cmd), mode) => {
            if cmd.trim().is_empty() {
                bail!("--condition cannot be empty");
            }
            let mode = mode.unwrap_or("while-true");
            if !matches!(mode, "while-true" | "change") {
                bail!("--condition-mode must be 'while-true' or 'change', got {mode:?}");
            }
            if let Some(t) = condition_timeout {
                // A tick runs every minute, so a watcher that can outlive one
                // would stack against the next tick's lock.
                if t == 0 || t > 55 {
                    bail!("--condition-timeout must be between 1 and 55 seconds, got {t}");
                }
            }
            Some((cmd, mode))
        }
    };

    // Resolve the body/system_prompt XOR. clap's `conflicts_with` already
    // rejects the (Some,Some) case at parse time; we still need the
    // (None,None) guard because we dropped the body default.
    let (body_stored, system_prompt_stored) = match (body, system_prompt) {
        (Some(b), None) => {
            if b.trim().is_empty() {
                bail!("--body cannot be empty");
            }
            (b.to_string(), None)
        }
        (None, Some(sp)) => {
            if sp.trim().is_empty() {
                bail!("--system-prompt cannot be empty");
            }
            // body NOT NULL in the schema; store empty for system-prompt
            // reminders. The system_prompt column is the source of truth.
            (String::new(), Some(sp.to_string()))
        }
        (Some(_), Some(_)) => unreachable!("clap conflicts_with prevents this"),
        (None, None) => bail!("must provide --body (text post) or --system-prompt (skill fire)"),
    };

    // Channel resolution. For body-based, default to discord-home. For
    // system-prompt-based, fall back to settings.reminders.default_channels,
    // and if that is empty too, still require discord-home so outer-error
    // alerts have somewhere to land (per Slice-3 channel semantics).
    let channels = if !channels.is_empty() {
        channels
    } else if system_prompt_stored.is_some() && !settings.reminders.default_channels.is_empty() {
        settings.reminders.default_channels.clone()
    } else {
        vec![store::CHANNEL_DISCORD_HOME.to_string()]
    };

    let pool = open_pool(workspace_root).await?;

    let (cron_expr, next_fire_at, one_shot) = match (at, cron) {
        (Some(_), Some(_)) => bail!("--at and --cron are mutually exclusive"),
        (None, None) => bail!("must provide --at (one-shot) or --cron (recurring)"),
        (Some(at_str), None) => {
            let at_local = store::parse_at(at_str)?;
            let (c, when_utc) = store::one_shot_cron(at_local);
            (c, when_utc, true)
        }
        (None, Some(c)) => {
            let tz = store::nucleus_tz();
            let next = store::next_match_utc(c, Utc::now(), tz)
                .map_err(|e| anyhow!("--cron rejected: {e}"))?;
            (c.to_string(), next, false)
        }
    };

    let _permit = schedule_permit(workspace_root)?;
    let id = store::insert_with_channels(
        &pool,
        title.filter(|t| !t.trim().is_empty()),
        &body_stored,
        &cron_expr,
        one_shot,
        next_fire_at,
        &channels,
        "user",
        system_prompt_stored.as_deref(),
        condition,
        condition_timeout.map(|t| t as i64),
        fallback_cmd,
    )
    .await?;
    // ADR-049 C12 (D12.3), C12 fix round (review C12-03): an agent fire,
    // added only from the operator's terminal (checked above), so its text
    // is his request. A process that writes reminders.db directly is
    // outside what this check covers (ADR-033).
    if let Some(agent) = agent {
        store::set_agent(&pool, id, agent, "operator").await?;
    }
    // ADR-041 M7: record the commands (the operator's terminal) or file
    // their approval requests. A reminder whose commands could be neither
    // recorded nor requested because of an error is cancelled, not left
    // with a command nobody was asked about.
    let mut reports = Vec::new();
    if let Some(setter) = &setter {
        let env = commands::ApprovalsEnv { cfg: &settings.approvals, public_url: settings.public_urls.nucleus.as_deref() };
        let wanted = [(commands::Kind::Condition, condition.map(|(c, _)| c)), (commands::Kind::Fallback, fallback_cmd)];
        for (kind, cmd) in wanted {
            let Some(cmd) = cmd else { continue };
            match commands::set(workspace_root, &env, setter, id, kind, cmd).await {
                Ok(s) => reports.push(commands::report(id, kind, cmd, &s)),
                Err(e) => {
                    // Also removes a command of the other kind recorded
                    // just before (review round 3 F3).
                    let _ = commands::cancel_with_commands(workspace_root, &pool, id).await;
                    return Err(e.context(format!(
                        "reminder #{id} was cancelled: its {} command could be neither recorded nor sent for approval",
                        kind.as_str()
                    )));
                }
            }
        }
    }
    let local = next_fire_at.with_timezone(&Local);
    let kind = if system_prompt_stored.is_some() { "skill-fire" } else { "body" };
    tracing::info!(
        id = id,
        kind = kind,
        next_fire_local = %local.format("%Y-%m-%d %H:%M %Z"),
        cron = %cron_expr,
        one_shot = one_shot,
        channels = ?channels,
        payload_len = system_prompt_stored.as_deref().map(str::len).unwrap_or(body_stored.len()),
        "reminder scheduled"
    );
    // Print id on stdout so callers can capture it; what happened to the
    // commands goes to stderr.
    println!("{}", id);
    for r in reports {
        eprintln!("{r}");
    }
    Ok(())
}

/// `reminders authorize <id>` (ADR-041 M7): for each command reminder `id`
/// holds that is not recorded, record it (the operator's terminal) or file
/// its approval request (a session).
async fn authorize(settings: &Settings, workspace_root: &Path, id: i64) -> Result<()> {
    let pool = open_pool(workspace_root).await?;
    let r = store::get(&pool, id).await?.ok_or_else(|| anyhow!("no reminder #{id}"))?;
    if r.condition_cmd.is_none() && r.fallback_cmd.is_none() {
        println!("reminder #{id} has no condition or fallback command; nothing to record");
        return Ok(());
    }
    let setter = commands::Setter::detect(workspace_root).await?;
    let env = commands::ApprovalsEnv { cfg: &settings.approvals, public_url: settings.public_urls.nucleus.as_deref() };
    let cmds = commands::open(workspace_root).await?;
    for kind in [commands::Kind::Condition, commands::Kind::Fallback] {
        let Some(c) = kind.of(&r) else { continue };
        if cmds.is_recorded(id, kind, c).await? {
            println!("reminder #{id}: the {} command is already recorded", kind.as_str());
            continue;
        }
        let _permit = schedule_permit(workspace_root)?;
        let s = commands::set(workspace_root, &env, &setter, id, kind, c).await?;
        println!("{}", commands::report(id, kind, c, &s));
    }
    cmds.close().await;
    Ok(())
}

/// `reminders authorize --all-existing` (ADR-041 M7), the one-time step at
/// install: from the operator's terminal only, list every command that is
/// not recorded, ask on the terminal, record the listed ones.
async fn authorize_all_existing(workspace_root: &Path, bulk: bool) -> Result<()> {
    let caller = nucleus_core::caller::detect(workspace_root).await?;
    if !caller.is_human_terminal() {
        bail!(
            "reminders authorize --all-existing: only the operator's terminal (no Claude session in the process tree) may \
             record every existing command at once (ADR-041 M7); a session uses `reminders authorize <id>`, which asks \
             the operator"
        );
    }
    use std::io::{BufReader, Write};
    let mut tty = std::fs::OpenOptions::new().read(true).write(true).open("/dev/tty")
        .context("opening the controlling terminal for reminder authorization")?;
    verify_authorization_terminal(&tty, &std::io::stdin(), &std::io::stdout())?;
    let mut input = BufReader::new(tty.try_clone()?);

    let pool = open_pool(workspace_root).await?;
    let cmds = commands::open(workspace_root).await?;
    let items = commands::unrecorded(&pool, &cmds).await?;
    if items.is_empty() {
        println!("every command of an active or paused reminder is recorded; nothing to do");
        return Ok(());
    }
    let mut approved = Vec::new();
    let group_size = if bulk { items.len() } else { 1 };
    for group in items.chunks(group_size) {
        tty.write_all(commands::listing(group).as_bytes())?;
        write!(tty, "\nRecord these {} command(s) as yours? Type yes to record: ", group.len())?;
        tty.flush()?;
        if confirm_authorization(&mut input)? {
            approved.extend_from_slice(group);
        }
    }
    if approved.is_empty() {
        println!("nothing recorded");
        return Ok(());
    }
    let _permit = schedule_permit(workspace_root)?;
    for line in commands::all_existing(&pool, &cmds, &approved).await? {
        println!("{line}");
    }
    cmds.close().await;
    Ok(())
}

fn verify_authorization_terminal(
    tty: &std::fs::File,
    input: &impl std::os::fd::AsRawFd,
    output: &impl std::os::fd::AsRawFd,
) -> Result<()> {
    use std::os::fd::AsRawFd;
    // The controlling terminal and both standard descriptors must belong
    // to this foreground process group. tcgetpgrp rejects redirected FDs.
    let foreground = unsafe { libc::getpgrp() };
    for fd in [tty.as_raw_fd(), input.as_raw_fd(), output.as_raw_fd()] {
        if unsafe { libc::tcgetpgrp(fd) } != foreground {
            bail!("reminder authorization requires stdin and stdout on the same foreground controlling terminal");
        }
    }
    Ok(())
}

fn confirm_authorization(input: &mut impl std::io::BufRead) -> Result<bool> {
    let mut line = String::new();
    if input.read_line(&mut line)? == 0 {
        bail!("the reminder authorization terminal closed before confirmation");
    }
    Ok(line.trim() == "yes")
}

/// `reminders set-condition|set-fallback-cmd <id> <command>` (ADR-041 M7):
/// change a reminder's command; the new one is recorded (the operator's
/// terminal) or waits for his approval (a session). An empty command
/// clears it.
async fn set_command(settings: &Settings, workspace_root: &Path, id: i64, kind: commands::Kind, command: &str) -> Result<()> {
    let pool = open_pool(workspace_root).await?;
    let r = store::get(&pool, id).await?.ok_or_else(|| anyhow!("no reminder #{id}"))?;
    if r.status == "cancelled" {
        bail!("reminder #{id} is cancelled");
    }
    let cmd = Some(command).filter(|c| !c.trim().is_empty());
    let _permit = schedule_permit(workspace_root)?;
    let updated = match kind {
        commands::Kind::Condition => store::set_condition_cmd(&pool, id, cmd).await?,
        commands::Kind::Fallback => store::set_fallback_cmd(&pool, id, cmd).await?,
    };
    if updated == 0 {
        bail!("reminder #{id} has no {} command to set (a fallback needs a --system-prompt reminder)", kind.as_str());
    }
    let Some(cmd) = cmd else {
        let cmds = commands::open(workspace_root).await?;
        cmds.forget(id, kind).await?;
        cmds.close().await;
        println!("reminder #{id}: the {} command is cleared", kind.as_str());
        return Ok(());
    };
    let setter = commands::Setter::detect(workspace_root).await?;
    let env = commands::ApprovalsEnv { cfg: &settings.approvals, public_url: settings.public_urls.nucleus.as_deref() };
    let s = commands::set(workspace_root, &env, &setter, id, kind, cmd).await?;
    println!("{}", commands::report(id, kind, cmd, &s));
    Ok(())
}

async fn list(
    workspace_root: &Path,
    include_fired: bool,
    include_cancelled: bool,
) -> Result<()> {
    let pool = open_pool(workspace_root).await?;
    let rows = store::list_all(&pool, include_fired, include_cancelled).await?;
    if rows.is_empty() {
        println!("(no reminders)");
        return Ok(());
    }
    for r in rows {
        let next = r
            .next_fire_at
            .as_deref()
            .and_then(|s| DateTime::parse_from_rfc3339(s).ok())
            .map(|d| d.with_timezone(&Local).format("%Y-%m-%d %H:%M").to_string())
            .unwrap_or_else(|| "—".to_string());
        let kind = if r.one_shot { "once" } else { "cron" };
        let extra = match r.status.as_str() {
            "paused" => match r.paused_until.as_deref() {
                Some(u) => format!(" [paused until {}]", u),
                None => " [paused]".to_string(),
            },
            "fired" => " [fired]".to_string(),
            "cancelled" => " [cancelled]".to_string(),
            _ => String::new(),
        };
        let channels = store::channels_for(&pool, r.id).await?;
        let ch: Vec<&str> = channels.iter().map(|c| c.channel.as_str()).collect();
        // 🪄 prefix marks system-prompt (skill-fire) reminders so it's
        // visually obvious which fires will spawn a Claude session.
        // Title (if set) takes precedence as the display name; the
        // body/system_prompt becomes the secondary line.
        let payload_display = match (r.title.as_deref(), r.system_prompt.as_deref()) {
            (Some(t), Some(_)) => format!("🪄 {}", t),
            (Some(t), None)    => t.to_string(),
            (None, Some(sp))   => format!("🪄 {}", truncate(sp, 60)),
            (None, None)       => r.body.clone(),
        };
        println!(
            "#{:<4} {}  [{}] {:>5}  ({})  {}{}",
            r.id,
            next,
            ch.join(","),
            kind,
            r.cron,
            payload_display,
            extra
        );
    }
    Ok(())
}

async fn show(workspace_root: &Path, id: i64) -> Result<()> {
    let pool = open_pool(workspace_root).await?;
    let r = store::get(&pool, id)
        .await?
        .ok_or_else(|| anyhow!("#{} not found", id))?;
    let local_next = r
        .next_fire_at
        .as_deref()
        .and_then(|s| DateTime::parse_from_rfc3339(s).ok())
        .map(|d| d.with_timezone(&Local).format("%Y-%m-%d %H:%M %Z").to_string())
        .unwrap_or_else(|| "—".into());

    println!("#{}  status={}  one_shot={}", r.id, r.status, r.one_shot);
    match r.system_prompt.as_deref() {
        Some(sp) => println!("  🪄 system_prompt: {}", sp),
        None => println!("  body: {}", r.body),
    }
    println!("  cron: {}", r.cron);
    if let Some(cmd) = r.condition_cmd.as_deref() {
        println!(
            "  ⛩ condition [{}]: {}  (last eval: {} at {})",
            r.condition_mode.as_deref().unwrap_or("while-true"),
            cmd,
            match r.condition_state {
                Some(true) => "true",
                Some(false) => "false",
                None => "never",
            },
            r.condition_checked_at.as_deref().unwrap_or("—"),
        );
        println!(
            "     timeout: {}s{}",
            r.condition_timeout_secs.unwrap_or(DEFAULT_CONDITION_TIMEOUT_SECS as i64),
            if r.condition_timeout_secs.is_some() { "" } else { " (default)" },
        );
    }
    println!("  next_fire: {}  (utc: {})",
        local_next,
        r.next_fire_at.as_deref().unwrap_or("—"));
    if let Some(l) = r.last_fired_at.as_deref() {
        println!("  last_fired: {}", l);
    }
    if let Some(p) = r.paused_until.as_deref() {
        println!("  paused_until: {}", p);
    }
    println!("  created: {} by {}", r.created_at, r.created_by);
    println!("  channels:");
    let chs = store::channels_for(&pool, r.id).await?;
    if chs.is_empty() {
        println!("    (none)");
    }
    for c in chs {
        println!(
            "    - {:12}  status={:8}  attempts={}{}",
            c.channel,
            c.status,
            c.attempts,
            c.last_error
                .as_deref()
                .map(|e| format!("  err={e}"))
                .unwrap_or_default()
        );
    }
    println!("  recent fires:");
    let fires = store::fire_history(&pool, Some(30), None, Some(r.id)).await?;
    if fires.is_empty() {
        println!("    (none)");
    }
    for f in fires.iter().take(10) {
        let outcome = if f.success { "ok " } else { "ERR" };
        let extra = if f.success {
            f.msg_id.clone().unwrap_or_default()
        } else {
            f.error.clone().unwrap_or_default()
        };
        println!(
            "    {}  {}  {:12}  {}  {}",
            f.fired_at, outcome, f.channel, f.id, extra
        );
    }
    Ok(())
}

async fn set_title(workspace_root: &Path, id: i64, title: &str) -> Result<()> {
    let pool = open_pool(workspace_root).await?;
    let stored = if title.trim().is_empty() { None } else { Some(title) };
    let _permit = schedule_permit(workspace_root)?;
    let rows = store::set_title(&pool, id, stored).await?;
    if rows == 0 {
        bail!("#{} not found", id);
    }
    match stored {
        Some(t) => println!("#{} title set to {:?}", id, t),
        None => println!("#{} title cleared", id),
    }
    Ok(())
}

async fn cancel(workspace_root: &Path, id: i64) -> Result<()> {
    let pool = open_pool(workspace_root).await?;
    // A cancelled reminder keeps no recorded command: a later change of its
    // row back to `active` runs nothing (review round 2 N9).
    let _permit = schedule_permit(workspace_root)?;
    let cancelled = commands::cancel_with_commands(workspace_root, &pool, id).await?;
    if cancelled {
        tracing::info!(id = id, "cancelled reminder");
        println!("cancelled #{}", id);
    } else {
        bail!("#{} not found (or already fired/cancelled)", id);
    }
    Ok(())
}

async fn pause(workspace_root: &Path, id: i64, until: Option<&str>) -> Result<()> {
    let pool = open_pool(workspace_root).await?;
    let until_utc = match until {
        Some(u) => Some(store::parse_at(u)?.with_timezone(&Utc)),
        None => None,
    };
    let _permit = schedule_permit(workspace_root)?;
    let ok = store::pause(&pool, id, until_utc).await?;
    if !ok {
        bail!("#{} not found (or not active/pending)", id);
    }
    match until_utc {
        Some(u) => println!(
            "paused #{} (auto-resumes {})",
            id,
            u.with_timezone(&Local).format("%Y-%m-%d %H:%M %Z")
        ),
        None => println!("paused #{} (indefinitely)", id),
    }
    Ok(())
}

async fn resume(workspace_root: &Path, id: i64) -> Result<()> {
    let pool = open_pool(workspace_root).await?;
    let _permit = schedule_permit(workspace_root)?;
    let ok = store::resume(&pool, id).await?;
    if !ok {
        bail!("#{} not found or not paused", id);
    }
    println!("resumed #{}", id);
    Ok(())
}

async fn history(
    workspace_root: &Path,
    days: Option<i64>,
    channel: Option<&str>,
    reminder: Option<i64>,
) -> Result<()> {
    let pool = open_pool(workspace_root).await?;
    let rows = store::fire_history(&pool, days, channel, reminder).await?;
    if rows.is_empty() {
        println!("(no fires recorded)");
        return Ok(());
    }
    for f in rows {
        let local = DateTime::parse_from_rfc3339(&f.fired_at)
            .map(|d| d.with_timezone(&Local).format("%Y-%m-%d %H:%M").to_string())
            .unwrap_or(f.fired_at.clone());
        let outcome = if f.success { "ok " } else { "ERR" };
        let extra = if f.success {
            f.msg_id.unwrap_or_default()
        } else {
            f.error.unwrap_or_default()
        };
        println!(
            "{}  #{:<4} {}  {:12}  {}",
            local, f.reminder_id, outcome, f.channel, extra
        );
    }
    Ok(())
}

async fn due(settings: &Settings, workspace_root: &Path) -> Result<()> {
    // Serialize ticks against the next minute's launchd run (see `TickLock`).
    let lock_path = workspace_root.join("memory/reminders-tick.lock");
    let _lock = match TickLock::try_acquire(lock_path)? {
        Some(l) => l,
        None => {
            tracing::info!("another reminders-tick is in progress; skipping this tick");
            return Ok(());
        }
    };

    // ADR-045 §4: a locked login broker with a waiting consumer becomes a
    // "what needs you" item and one WhatsApp alert. A machine without a
    // broker socket has nothing to check; a failure never stops the tick.
    let socket = nucleus_core::instance::broker_socket_of_this_process();
    match tokio::time::timeout(std::time::Duration::from_secs(10), nucleus_core::broker::alert::check(workspace_root, &socket)).await {
        Ok(Err(e)) => tracing::warn!("locked-broker check: {e:#}"),
        Err(_) => tracing::warn!("locked-broker check: no answer within 10 s"),
        Ok(Ok(_)) => {}
    }
    // ADR-045 §6: a login step from the operator's working session reaches
    // WhatsApp after the chat minutes without an answer.
    if let Err(e) = nucleus_core::broker::steps::tick(
        workspace_root,
        settings.approvals.chat_whatsapp_after_minutes,
        nucleus_core::config::logins_url_of(workspace_root).as_deref(),
    )
    .await
    {
        tracing::warn!("login-step notices: {e:#}");
    }

    let pool = open_pool(workspace_root).await?;
    let now = Utc::now();

    // ADR-041 M7: record the commands the operator approved since the last
    // tick, before any condition is evaluated. A failure never stops the
    // tick (unrecorded commands stay gated).
    match commands::record_granted(workspace_root, &pool).await {
        Ok(lines) => {
            for l in lines {
                tracing::info!("reminder commands: {l}");
            }
        }
        Err(e) => tracing::warn!(err = %format!("{e:#}"), "recording approved reminder commands failed"),
    }

    let resumed = store::auto_resume_paused(&pool, now).await?;
    if resumed > 0 {
        tracing::info!(count = resumed, "auto-resumed paused reminders");
    }

    // ADR-046: the daily "what needs you" message, when it is due.
    needs_you::daily_tick(settings, workspace_root, &pool).await;

    let work = store::due_with_channels(&pool, now).await?;
    if !work.is_empty() {
        tracing::info!(count = work.len(), "delivering due reminders");
    }
    // Review S2-01r: the reminders tick is a control tick: its permit is
    // checked before each reminder, and the tick ends when it does not
    // cover one more (the reminders stay due).
    let tick = match nucleus_core::swarm::gate::control_permit(workspace_root) {
        Ok(p) => p,
        Err(why) => {
            tracing::info!("reminders tick: no control permit: {}", why.text());
            return Ok(());
        }
    };

    let mention = settings
        .discord
        .allowed_user_ids
        .first()
        .map(|id| format!("<@{}> ", id))
        .unwrap_or_default();

    // Each reminder (its condition, its channel sends, its skill-fire, its
    // fallback) is one unit (ADR-049 S6); each send takes its own permit
    // too (package S3).
    for (reminder, channels) in tick.units(work, "reminders tick") {
        match commands_authorized(workspace_root, &reminder).await {
            Ok(true) => {}
            Ok(false) => {
                tracing::debug!(id = reminder.id, "reminder waits for command authorization");
                continue;
            }
            Err(err) => {
                tracing::warn!(id = reminder.id, %err, "checking reminder command authorization failed");
                continue;
            }
        }
        if channels.is_empty() {
            if let Err(err) = store::advance_after_fire(&pool, reminder.id).await {
                tracing::warn!(id = reminder.id, %err, "closing completed reminder occurrence failed");
            }
            continue;
        }
        let fired_at = Utc::now();
        let slot = fire_slot(
            reminder.next_fire_at.as_deref(),
            fired_at,
            nucleus_core::claude_session::nucleus_tz(),
        ).to_string();

        // ADR-024 condition gate: a watcher command decides whether this
        // due tick actually fires. Gated ticks are success-neutral (no
        // channel fires, no retry burn); the evaluation is recorded in
        // place on the reminder row.
        let mut reminder = reminder;
        if let Some(cmd) = reminder.condition_cmd.clone() {
            let timeout_secs = reminder
                .condition_timeout_secs
                .and_then(|s| u64::try_from(s).ok())
                .filter(|s| *s > 0)
                .unwrap_or(DEFAULT_CONDITION_TIMEOUT_SECS);
            // Retry once before writing the watch off. A cron reminder whose
            // watcher breaks advances to its next match, so a single slow
            // tick costs a whole day's fire — that is how a 2026-08-24 daily
            // nudge went missing. A watcher is a cheap subprocess; running it
            // twice is far cheaper than losing the delivery.
            let mut eval = run_condition(workspace_root, reminder.id, &cmd, timeout_secs).await;
            // Package S3: the condition waited at the send gate; the
            // reminder is not evaluated this tick (not a broken watcher).
            if eval.as_ref().err().is_some_and(condition_waits) {
                continue;
            }
            if let Err(e) = &eval {
                tracing::warn!(
                    id = reminder.id,
                    err = %format!("{e:#}"),
                    "condition watcher failed; retrying once"
                );
                eval = run_condition(workspace_root, reminder.id, &cmd, timeout_secs).await;
                if eval.as_ref().err().is_some_and(condition_waits) {
                    continue;
                }
            }
            match eval {
                Ok(eval) => {
                    let prev = reminder.condition_state;
                    store::record_condition_eval(&pool, reminder.id, eval.truthy).await?;
                    if !condition_should_fire(reminder.condition_mode.as_deref(), eval.truthy, prev)
                    {
                        tracing::debug!(
                            id = reminder.id,
                            truthy = eval.truthy,
                            "condition gated; not firing"
                        );
                        if let Err(e) = store::advance_after_gate(&pool, reminder.id).await {
                            tracing::warn!(id = reminder.id, err = %e, "advance_after_gate failed");
                        }
                        continue;
                    }
                    if let Some(ctx) = eval.context {
                        // Hand the watcher's evidence to the fire so the
                        // session doesn't re-derive it.
                        //
                        // A skill-fire needs the label: the spawned session
                        // reads the text as evidence rather than as part of
                        // its instructions. A --body reminder goes straight
                        // to the operator, where the label is noise, so the
                        // context is appended bare.
                        match reminder.system_prompt.as_mut() {
                            Some(sp) => sp.push_str(&format!("\n\n[condition context] {ctx}")),
                            None => reminder.body.push_str(&format!("\n\n{ctx}")),
                        }
                    }
                }
                Err(e) => {
                    // A broken watch IS a failure (unlike a gated tick):
                    // record it, then stop the bleeding — cron advances to
                    // its next match; a one-shot would re-fail every tick
                    // forever, so it gets paused for the operator to fix.
                    let err = format!("condition failed: {e:#}");
                    tracing::warn!(id = reminder.id, err = %err, "condition watcher broken");
                    store::record_channel_fire(
                        &pool,
                        reminder.id,
                        "condition",
                        fired_at,
                        store::FireOutcome { success: false, msg_id: None, error: Some(&err) },
                    )
                    .await?;
                    // A broken watcher silences the reminder for as long as it
                    // stays broken, so the operator has to hear about it. Same
                    // escalating ladder as a failed fire: 1st, 2nd, 4th, 8th
                    // occurrence in a row, overriding the cooldown.
                    let streak = store::bump_failure_streak(&pool, reminder.id)
                        .await
                        .unwrap_or(0);
                    let cooled =
                        alert_cooldown_active(reminder.last_alerted_at.as_deref(), fired_at);
                    if alert_on_streak(streak) || !cooled {
                        let alert_reminder = store::Reminder {
                            body: format!(
                                "⚠️ Reminder #{} watcher broken ({} in a row) — the reminder is \
                                 not firing: {}",
                                reminder.id,
                                streak,
                                truncate(&err, 200)
                            ),
                            ..reminder.clone()
                        };
                        for ch in &channels {
                            let _ = deliver(
                                settings,
                                workspace_root,
                                &mention,
                                &alert_reminder,
                                &ch.channel,
                            )
                            .await;
                        }
                        let _ = store::record_alerted(&pool, reminder.id).await;
                    }
                    if reminder.one_shot {
                        let _ = store::pause(&pool, reminder.id, None).await;
                    } else if let Err(e) = store::advance_after_gate(&pool, reminder.id).await {
                        tracing::warn!(id = reminder.id, err = %e, "advance_after_gate failed");
                    }
                    continue;
                }
            }
        }

        // ADR-043 review H6: a channel whose earlier attempt started and
        // recorded no outcome may have been delivered; it is held for the
        // operator, never attempted again. The rest are marked as started
        // (committed) before any external action.
        let interrupted = store::interrupted_channels(&pool, reminder.id).await?;
        for ch in &interrupted {
            tracing::warn!(id = reminder.id, channel = %ch, "earlier attempt interrupted before its receipt; held");
            store::hold_interrupted(&pool, reminder.id, ch, fired_at).await?;
        }
        let channels: Vec<store::ChannelRow> = channels.into_iter().filter(|c| !interrupted.contains(&c.channel)).collect();
        if channels.is_empty() {
            if let Err(e) = store::advance_after_fire(&pool, reminder.id).await {
                tracing::warn!(id = reminder.id, err = %e, "advance_after_fire failed");
            }
            continue;
        }
        let names: Vec<String> = channels.iter().map(|c| c.channel.clone()).collect();
        store::begin_attempts(&pool, reminder.id, &names, fired_at).await?;

        if reminder.system_prompt.is_some() {
            // Skill-fire: spawn one session, then forward its reply to
            // each channel as the actual user-visible output. The
            // session has no built-in posting tool, so the reminders
            // worker is the bridge (see persona.md for the contract).
            // A reminder flagged daily_session resumes one claude session
            // per local day instead of spawning a fresh one each tick (the
            // heartbeat, */30, was 29 transcripts/day in `claude --resume`).
            // The continuity itself is core's ADR-029 chore state, keyed
            // `reminder-<id>`; see deliver_skill_fire.
            let fire = deliver_skill_fire(settings, workspace_root, &reminder, &channels).await;
            match fire {
                Ok(SkillFireResult { msg_id, reply, .. }) if is_silent_reply(&reply) => {
                    // Reply-gated delivery (ADR-026): the session judged
                    // there is nothing worth the operator's attention.
                    // Record a successful fire on every channel, deliver
                    // nothing anywhere.
                    tracing::info!(
                        id = reminder.id,
                        msg = %msg_id,
                        "skill-fire ok — silent reply, delivery suppressed"
                    );
                    let silent_msg_id = format!("{}|silent", msg_id);
                    // Review C6R-4: a comparison that found nothing to
                    // recommend is recorded too (files nothing).
                    if channels.iter().any(|c| c.channel == store::CHANNEL_MODEL_RECOMMENDATION) {
                        if let Err(e) = nucleus_core::models::check::record_comparison(workspace_root).await {
                            tracing::warn!(id = reminder.id, error = %e, "recording the model comparison failed");
                        }
                    }
                    for ch in &channels {
                        store::record_channel_fire(
                            &pool,
                            reminder.id,
                            &ch.channel,
                            fired_at,
                            store::FireOutcome {
                                success: true,
                                msg_id: Some(&silent_msg_id),
                                error: None,
                            },
                        )
                        .await?;
                    }
                    let _ = store::clear_failure_streak(&pool, reminder.id).await;
                    let _ = diary::record_observation(
                        workspace_root,
                        AGENT_NAME,
                        "fired",
                        &format!("reminder #{} skill-fire → silent (HEARTBEAT_OK)", reminder.id),
                        diary::Tag::Routine,
                    );
                }
                Ok(SkillFireResult { msg_id, reply, .. }) => {
                    tracing::info!(
                        id = reminder.id,
                        msg = %msg_id,
                        reply_chars = reply.chars().count(),
                        "skill-fire ok"
                    );
                    // Forward the whole reply. `deliver` splits it into
                    // per-channel messages at channel-safe sizes; nothing is
                    // truncated and no ellipsis is added (operator demand
                    // 2026-10-15: never deliver content by halves).
                    let forward_reminder = store::Reminder {
                        body: reply,
                        ..reminder.clone()
                    };
                    for ch in &channels {
                        // Best-effort forward; if a channel rejects we
                        // still mark the channel sent (the fire itself
                        // succeeded — channel-level forward issues are
                        // a separate failure mode and we log them).
                        let forward = deliver(
                            settings,
                            workspace_root,
                            &mention,
                            &forward_reminder,
                            &ch.channel,
                        )
                        .await;
                        // The skill-fire session succeeded; the forward to
                        // this channel may or may not have. We preserve the
                        // skill-fire:xxx prefix in msg_id either way so the
                        // session-log → reminder_fires join still works, but
                        // success must reflect the FORWARD outcome — a
                        // failed channel delivery is not a successful fire
                        // for that channel, even if the underlying session
                        // produced a reply.
                        // Package S3: the forward waited at the send gate; the
                        // channel stays pending, no attempt counted.
                        if let Err(e) = &forward {
                            if nucleus_core::swarm::gate::waits(e).is_some() {
                                tracing::info!(id = reminder.id, channel = %ch.channel, "skill-fire forward waits at the send gate");
                                store::withdraw_attempt(&pool, reminder.id, &ch.channel).await?;
                                continue;
                            }
                        }
                        let (recorded_msg_id, forward_err) = match forward {
                            Ok(fw_msg) => (format!("{}|fwd:{}", msg_id, fw_msg), None),
                            Err(e) => {
                                // {:#} keeps the whole anyhow chain — the
                                // outer context alone ("deliver to …") is
                                // useless for triage.
                                let err_str = format!("{e:#}");
                                tracing::warn!(
                                    id = reminder.id,
                                    channel = %ch.channel,
                                    err = %err_str,
                                    "skill-fire reply forward failed"
                                );
                                (
                                    format!("{}|fwd-err:{}", msg_id, truncate(&err_str, 80)),
                                    Some(err_str),
                                )
                            }
                        };
                        store::record_channel_fire_with_filing(
                            &pool,
                            reminder.id,
                            &ch.channel,
                            fired_at,
                            store::FireOutcome {
                                success: forward_err.is_none(),
                                msg_id: Some(&recorded_msg_id),
                                error: forward_err.as_deref(),
                            },
                            forward_err.is_none().then_some(slot.as_str()),
                        )
                        .await?;
                    }
                    let _ = store::clear_failure_streak(&pool, reminder.id).await;
                    let _ = diary::record_observation(
                        workspace_root,
                        AGENT_NAME,
                        "fired",
                        &format!(
                            "reminder #{} skill-fire → {}",
                            reminder.id,
                            channels
                                .iter()
                                .map(|c| c.channel.as_str())
                                .collect::<Vec<_>>()
                                .join(",")
                        ),
                        diary::Tag::Routine,
                    );
                }
                // Package S3: the session's start or prompt waited at the send
                // gate. Not a failure: no streak, no alert, no fallback; every
                // channel stays pending with no attempt counted.
                Err(e) if nucleus_core::swarm::gate::waits(&e).is_some() => {
                    tracing::info!(id = reminder.id, wait = %format!("{e:#}"), "skill-fire waits at the send gate");
                    for ch in &channels {
                        store::withdraw_attempt(&pool, reminder.id, &ch.channel).await?;
                    }
                }
                Err(e) => {
                    // {:#} keeps the whole anyhow chain — persisting only
                    // the outer context ("fire session for reminder #N")
                    // made 2026-07-18's failure untriageable after the fact.
                    let err = format!("{e:#}");
                    tracing::warn!(
                        id = reminder.id,
                        err = %err,
                        "skill-fire failed"
                    );
                    // A failed session start is reported by its named reason
                    // in code-owned English (ADR-049 package "runner"), not
                    // by the first 200 characters of the error chain.
                    let alert_reason = fire_failure_reason(&e);
                    // A start that only the operator can fix (review M5):
                    // no retry, and one notice per problem: the fire that
                    // recorded it alerts, later fires do not (the
                    // needs-you list keeps the problem until a start passes).
                    let standing = nucleus_core::runner::start_problems::is_standing(&e);
                    let first_of_problem = nucleus_core::runner::start_problems::observed(&e).is_none_or(|o| o.first);
                    // Outer-error alert (ADR-008 failure handling layer 2),
                    // gated by `alert_on_this_attempt`: alert only the
                    // channels this failure exhausts; record every failure
                    // regardless.
                    let cooled = alert_cooldown_active(reminder.last_alerted_at.as_deref(), fired_at);
                    // Count the occurrence once, before the per-channel loop.
                    let streak = store::bump_failure_streak(&pool, reminder.id)
                        .await
                        .unwrap_or(0);
                    // The cooldown alone went silent for 85 minutes while the
                    // heartbeat was down (2026-08-24). A streak on the ladder
                    // alerts even inside the cooldown window, so a long outage
                    // keeps reporting itself at a widening interval.
                    let escalating = alert_on_streak(streak);
                    // Deterministic fallback: when the fire gives up, run the
                    // reminder's fallback command and deliver its stdout in
                    // place of a bare alert. A skill-fire usually formats and
                    // annotates content that a plain script already produces,
                    // so a dead session should cost the polish, not the
                    // message (2026-08-28: a day of scheduled reports was lost while
                    // the data script kept working).
                    'give_up: {
                    let giving_up = standing || channels.iter().any(|c| alert_on_this_attempt(c.attempts));
                    let fallback = if giving_up {
                        // S3 fix round, L-2: a fallback that waits at the send
                        // gate is no bare alert: every channel stays pending
                        // with no attempt counted, and no alert is recorded.
                        let f = match run_recorded_fallback(workspace_root, reminder.id, reminder.fallback_cmd.as_deref()).await {
                            Ok(f) => f,
                            Err(e) => {
                                tracing::info!(id = reminder.id, wait = %format!("{e:#}"), "the fallback waits at the send gate");
                                for ch in &channels {
                                    store::withdraw_attempt(&pool, reminder.id, &ch.channel).await?;
                                }
                                break 'give_up;
                            }
                        };
                        match &f {
                            Some(c) => tracing::info!(
                                id = reminder.id,
                                bytes = c.len(),
                                "fallback produced content — delivering it instead of a bare alert"
                            ),
                            None => tracing::info!(
                                id = reminder.id,
                                "no usable fallback — sending the plain failure alert"
                            ),
                        }
                        f
                    } else {
                        None
                    };
                    let mut alerted = false;
                    for ch in &channels {
                        let attempt = ch.attempts + 1;
                        // Two different things share this branch, and only one
                        // of them is an alert.
                        //
                        // Fallback content IS the operator's message — the
                        // whole reason the feature exists — so it ships on
                        // every give-up. Letting the alert cooldown swallow it
                        // would recreate the silent loss it was built to
                        // prevent: on a bad day the streak leaves the 1-2-4-8
                        // ladder, lands inside the 2h window, and the content
                        // would be computed and thrown away.
                        //
                        // The bare ⚠️ alert stays deduped, since a repeated
                        // "it failed again" carries nothing new.
                        let send = sends_on_failure(
                            Failure { standing, first_of_problem, prior_attempts: ch.attempts },
                            fallback.is_some(),
                            cooled,
                            escalating,
                        );
                        let mut filing_slot = None;
                        if send {
                            let body = match &fallback {
                                Some(content) => format!(
                                    "⚠️ Reminder #{} — the session failed; raw content below \
                                     (no formatting or analysis):\n\n{content}",
                                    reminder.id
                                ),
                                None if standing => format!(
                                    "⚠️ Reminder #{} fire failed: {} No retry; later fires that fail the same \
                                     way send no alert until a session starts again (the needs-you list keeps it).",
                                    reminder.id, alert_reason
                                ),
                                None => format!(
                                    "⚠️ Reminder #{} fire failed (attempt {}/{}, giving up; \
                                     {} in a row): {}",
                                    reminder.id,
                                    attempt,
                                    store::MAX_ATTEMPTS,
                                    streak,
                                    alert_reason
                                ),
                            };
                            let alert_reminder = store::Reminder { body, ..reminder.clone() };
                            let sent = deliver(
                                settings,
                                workspace_root,
                                &mention,
                                &alert_reminder,
                                &ch.channel,
                            )
                            .await;
                            // L-2: an alert that waited is not sent: no attempt,
                            // no cooldown.
                            if sent.as_ref().err().is_some_and(|e| nucleus_core::swarm::gate::waits(e).is_some()) {
                                store::withdraw_attempt(&pool, reminder.id, &ch.channel).await?;
                                continue;
                            }
                            // Fallback content is the reminder's content, so
                            // the operator was asked; file its series.
                            if fallback.is_some() && sent.is_ok() {
                                filing_slot = Some(slot.as_str());
                            }
                            alerted = true;
                        }
                        if standing {
                            store::exhaust_attempts(&pool, reminder.id, &ch.channel).await?;
                        }
                        store::record_channel_fire_with_filing(
                            &pool,
                            reminder.id,
                            &ch.channel,
                            fired_at,
                            store::FireOutcome {
                                success: false,
                                msg_id: None,
                                error: Some(&err),
                            },
                            filing_slot,
                        )
                        .await?;
                    }
                    if alerted {
                        let _ = store::record_alerted(&pool, reminder.id).await;
                    }
                    }
                }
            }
        } else {
            // Body-based: deliver per-channel (unchanged from ADR-006).
            for ch in channels {
                match deliver(settings, workspace_root, &mention, &reminder, &ch.channel).await {
                    Ok(msg_id) => {
                        store::record_channel_fire_with_filing(
                            &pool,
                            reminder.id,
                            &ch.channel,
                            fired_at,
                            store::FireOutcome {
                                success: true,
                                msg_id: Some(&msg_id),
                                error: None,
                            },
                            Some(&slot),
                        )
                        .await?;
                        tracing::info!(
                            id = reminder.id,
                            channel = %ch.channel,
                            msg = %msg_id,
                            "fired"
                        );
                        let _ = diary::record_observation(
                            workspace_root,
                            AGENT_NAME,
                            "fired",
                            &format!(
                                "reminder #{} ({}c) → {}",
                                reminder.id,
                                reminder.body.len(),
                                ch.channel
                            ),
                            diary::Tag::Routine,
                        );
                    }
                    // Package S3: waited at the send gate; pending, no attempt.
                    Err(e) if nucleus_core::swarm::gate::waits(&e).is_some() => {
                        tracing::info!(id = reminder.id, channel = %ch.channel, "deliver waits at the send gate");
                        store::withdraw_attempt(&pool, reminder.id, &ch.channel).await?;
                    }
                    Err(e) => {
                        let err = format!("{e:#}");
                        store::record_channel_fire(
                            &pool,
                            reminder.id,
                            &ch.channel,
                            fired_at,
                            store::FireOutcome {
                                success: false,
                                msg_id: None,
                                error: Some(&err),
                            },
                        )
                        .await?;
                        tracing::warn!(
                            id = reminder.id,
                            channel = %ch.channel,
                            err = %err,
                            "deliver failed; per-channel retry will pick it up"
                        );
                    }
                }
            }
        }
        // Either advances the schedule (all channels terminal) or
        // leaves next_fire_at alone for the next tick to retry the
        // still-pending ones.
        if let Err(e) = store::advance_after_fire(&pool, reminder.id).await {
            tracing::warn!(id = reminder.id, err = %e, "advance_after_fire failed");
        }
    }

    // ADR-051 recurring series, after delivery so a slow ledger never
    // delays a reminder. Ledger errors are logged; pending filings stay in
    // reminders.db and are retried on the next tick.
    if let Err(why) = tick.covers_unit() {
        tracing::info!("reminders tick: recurring series wait: {}", why.text());
        return Ok(());
    }
    file_pending_series(&pool, workspace_root).await;
    if let Err(e) = materialize_series(workspace_root, Utc::now()).await {
        tracing::warn!(err = %format!("{e:#}"), "recurring series pass failed");
    }
    Ok(())
}

/// File the ADR-051 schedule series whose filing day has arrived.
async fn materialize_series(workspace_root: &Path, now: DateTime<Utc>) -> Result<()> {
    let db = nucleus_core::attention::open(workspace_root).await?;
    let zone = nucleus_core::claude_session::nucleus_tz();
    let pass = nucleus_core::attention::series::materialize(&db, now, zone).await?;
    if !pass.filed.is_empty() {
        tracing::info!(count = pass.filed.len(), "recurring series filed tasks");
    }
    for failed in pass.failed {
        tracing::warn!(series = %failed.series, err = %failed.error, "recurring series failed");
    }
    Ok(())
}

/// The local day of the slot this fire serves: the scheduled time when the
/// row has one, else the fire time. A retry of the same slot gives the same
/// day, so the ledger files the occurrence once.
fn fire_slot(next_fire_at: Option<&str>, fired_at: DateTime<Utc>, zone: chrono_tz::Tz) -> chrono::NaiveDate {
    next_fire_at
        .and_then(|value| DateTime::parse_from_rfc3339(value).ok())
        .map(|value| value.to_utc())
        .unwrap_or(fired_at)
        .with_timezone(&zone)
        .date_naive()
}

/// File the ledger tasks of every recorded fire not filed yet. A failure
/// stays pending and is retried on the next tick; it is logged on the
/// 1st, 2nd, 4th, 8th… failed attempt.
async fn file_pending_series(pool: &sqlx::SqlitePool, workspace_root: &Path) {
    let pending = match store::pending_series_filings(pool).await {
        Ok(rows) if rows.is_empty() => return,
        Ok(rows) => rows,
        Err(e) => {
            tracing::warn!(err = %format!("{e:#}"), "reading pending series filings failed");
            return;
        }
    };
    let db = match nucleus_core::attention::open(workspace_root).await {
        Ok(db) => Some(db),
        Err(e) => {
            tracing::warn!(err = %format!("{e:#}"), "opening the attention ledger failed");
            None
        }
    };
    for (reminder_id, slot, attempts) in pending {
        let result = match (&db, chrono::NaiveDate::parse_from_str(&slot, "%Y-%m-%d")) {
            (None, _) => Err(anyhow!("attention ledger unavailable")),
            (_, Err(e)) => Err(anyhow!("stored slot {slot:?} is not a date: {e}")),
            (Some(db), Ok(day)) => {
                nucleus_core::attention::series::reminder_fired(db, reminder_id, day).await
            }
        };
        let error = match &result {
            Ok(filed) => {
                if !filed.is_empty() {
                    tracing::info!(id = reminder_id, count = filed.len(), %slot, "reminder fire filed series tasks");
                }
                None
            }
            Err(e) => {
                let attempt = attempts + 1;
                if attempt & (attempt - 1) == 0 {
                    tracing::warn!(id = reminder_id, %slot, attempt, err = %format!("{e:#}"), "filing the reminder's series failed; will retry");
                }
                Some(format!("{e:#}"))
            }
        };
        if let Err(e) = store::finish_series_filing(pool, reminder_id, &slot, error.as_deref()).await {
            tracing::warn!(id = reminder_id, err = %format!("{e:#}"), "updating the series filing failed");
        }
    }
}

/// Spawn a one-shot Claude session, send the reminder's stored
/// `system_prompt` as the first `ask()` payload, and return a synthetic
/// `msg_id` (`skill-fire:<session-id>`). Mirrors the calendar fire
/// pattern (`deliver_calendar`) but stays at the reminders layer — no
/// per-channel iteration; one session per fire.
async fn deliver_skill_fire(
    settings: &Settings,
    workspace_root: &Path,
    r: &store::Reminder,
    channels: &[store::ChannelRow],
) -> Result<SkillFireResult> {
    let system_prompt = r
        .system_prompt
        .as_deref()
        .ok_or_else(|| anyhow!("reminder #{} has no system_prompt", r.id))?;

    // ADR-049 C12 (D12.3): a fire with an agent becomes that agent's task
    // through intake's rule for scheduled jobs; the channels get a
    // code-owned line, the task's result is on the dashboard.
    if let Some(agent) = r.agent.as_deref() {
        let fire = format!("reminder:{}:{}", r.id, Utc::now().format("%Y%m%dT%H%M"));
        let text_by = r.text_by.as_deref().unwrap_or("session");
        let arrival = nucleus_core::intake::record_scheduled(workspace_root, &fire, agent, system_prompt, text_by).await?;
        let link = settings.public_urls.nucleus.as_deref().map(|u| format!(" {}/needs-you", u.trim_end_matches('/'))).unwrap_or_default();
        return Ok(SkillFireResult {
            msg_id: format!("intake:arrival-{arrival}"),
            reply: format!("Reminder #{}: its work went to the agent {agent} (intake arrival #{arrival}); the task's result is on the dashboard.{link}", r.id),
        });
    }

    let persona_path = workspace_root.join("chores/reminders/persona.md");
    let persona = tokio::fs::read_to_string(&persona_path)
        .await
        .with_context(|| format!("reading {}", persona_path.display()))?;
    let persona = config::substitute(&persona, &settings.identity);

    let routing: Vec<&str> = channels.iter().map(|c| c.channel.as_str()).collect();
    let local_now = Local::now().format("%Y-%m-%d %H:%M %Z");
    let ask_payload = format!(
        "[reminder #{} fire — {}]\n\
         Default output routing (if the instruction below doesn't specify\n\
         and your task needs to post results somewhere): {}\n\n\
         {}",
        r.id,
        local_now,
        routing.join(", "),
        system_prompt,
    );

    // ADR-020: SessionProfile::one_shot_agentic carries the posture this
    // path needs — Settings disallowed_tools, await_turn_complete (the model
    // goes quiet between tool calls; quiescence alone tore the session down
    // mid-task, the daily-report skill-fire failures, 2026-05-26), 300s ceiling
    // for Playwright-driven skills. Bounded by the per-tick file lock so we
    // don't overlap. No allowed_tools pre-approval at this layer — each
    // skill's own `allowed-tools` frontmatter handles tool gating.
    let profile = SessionProfile::one_shot_agentic(&ProfileContext {
        workspace_root,
        claude: &settings.claude,
        tmux_session: "nucleus-reminders-fire",
        agent_label: "reminders-fire",
    })
    .system_prompt(persona)
    .window_name(format!("fire-{}", r.id))
    // The reminder is this fire's automation identity: a saved approval
    // rule (ADR-040 §3) binds to it, not to the shared `reminders-fire` label.
    .env(nucleus_core::proc_tree::ENV_AUTOMATION, format!("reminder:{}", r.id));
    let profile = if r.daily_session {
        profile.daily_session(format!("reminder-{}", r.id))
    } else {
        profile
    };
    let outcome = profile
        .run_one_shot(&ask_payload)
    .await
    .with_context(|| format!("fire session for reminder #{}", r.id))?;

    if outcome.reply.trim().is_empty() {
        bail!("session returned an empty reply (treated as failure)");
    }

    // Durable guard against the narration-leak failure mode. `ask()` returns
    // the last assistant *text* block regardless of what followed it, so a
    // session that crashed or was cut off mid-action hands back a stale
    // mid-process line ("Let me click…", "I accidentally opened…") instead of
    // a finished deliverable — and we'd forward THAT to the operator as their
    // report (a daily-report skill-fire did, 2026-05-26). Only forward when
    // the session ended on a clean assistant text turn; otherwise fail into
    // the ⚠️ alert path so the operator gets a "fire failed" notice, never
    // a leaked internal monologue.
    if !outcome.ended_clean {
        bail!(
            "session ended mid-action (last assistant output was a tool call, not a \
             final reply) — suppressing forward to avoid leaking narration as the post"
        );
    }

    // Second half of the narration guard: even a clean final text block can
    // carry thinking-out-loud ABOVE the deliverable ("Pesquisa concluída —
    // compondo a mensagem final." posted to WhatsApp, 2026-07-18). The persona
    // requires the post to start at a `===POST===` marker line; strip the
    // marker and anything before it. No marker → forward as-is (the contract
    // is belt, this is suspenders — never fail a fire over formatting).
    let reply = strip_post_marker(&outcome.reply);
    if reply.len() != outcome.reply.trim().len() {
        tracing::info!(
            reminder_id = r.id,
            stripped_chars = outcome.reply.trim().len().saturating_sub(reply.len()),
            "stripped pre-marker narration from skill-fire reply"
        );
    }
    // ADR-044: after the post is cut (so nothing above the marker reaches
    // a channel), code adds its notes: tool failures the post does not
    // mention, statements about Nucleus's actions no store confirms. The
    // session never writes these itself.
    let reply = if is_silent_reply(&reply) {
        reply
    } else {
        nucleus_core::checked_output::check_reply(
            workspace_root,
            &settings.checked_output,
            &nucleus_core::checked_output::ListScope::Operator,
            &reply,
            &outcome.tool_failures,
            outcome.turn_started,
        )
        .await
    };

    // A sweep that found nothing is bookkeeping; a reply with content is
    // what the distiller should see.
    let _ = diary::record_observation(
        workspace_root,
        AGENT_NAME,
        "skill-fire",
        &format!("reminder #{}: {}", r.id, truncate(&reply, 200)),
        if is_silent_reply(&reply) { diary::Tag::Routine } else { diary::Tag::Observation },
    );

    Ok(SkillFireResult {
        msg_id: format!("skill-fire:{}", outcome.session_id),
        reply,
    })
}

/// Marker the fire persona puts at the start of the ready-to-send post.
const POST_MARKER: &str = "===POST===";

/// Return everything after the first line that IS the marker (trimmed line
/// equality, so narration merely *mentioning* the marker inline doesn't
/// truncate the post). Without a marker, the trimmed reply passes through
/// unchanged.
fn strip_post_marker(reply: &str) -> String {
    let mut before = true;
    let mut out: Vec<&str> = Vec::new();
    for line in reply.lines() {
        if before && line.trim() == POST_MARKER {
            before = false;
            continue;
        }
        if !before {
            out.push(line);
        }
    }
    let body = out.join("\n");
    let body = body.trim();
    // Marker missing OR marker with an empty body → pass the trimmed original
    // through; a fire must never be emptied by formatting.
    if body.is_empty() {
        reply.trim().to_string()
    } else {
        body.to_string()
    }
}

/// Per-message split sizes by channel. A reminder body longer than the
/// channel's size is split into several messages (see `split_message`), never
/// truncated. Discord's hard limit is 2000; stay below it to leave room for
/// the "🔔 **Reminder:** " prefix added in `deliver()`. WhatsApp and ntfy
/// accept far larger bodies; the size only keeps each message readable.
const DISCORD_PART_CHARS: usize = 1800;
const WHATSAPP_PART_CHARS: usize = 3500;
/// ntfy's limit is a byte count (`nucleus_core::ntfy` caps at 4000 bytes);
/// stay under it with room for credential redaction, and split by bytes.
const NTFY_PART_BYTES: usize = 3500;

/// Outcome of a successful skill-fire spawn. The msg_id is what gets
/// written into reminder_fires; the reply is what the worker forwards
/// to the channels as the actual user-visible output.
struct SkillFireResult {
    msg_id: String,
    reply: String,
}

/// Best-effort serialization of `reminders due` ticks via a lockfile
/// in `memory/`. Skill-fire reminders can take minutes; the launchd
/// plist ticks every 60s, so without serialization a long fire would
/// be re-picked-up by the next tick (its channel rows are still
/// 'pending') and a duplicate session would spawn.
///
/// Stale-lock recovery: if the lockfile is older than `STALE_AFTER` we
/// assume the prior process crashed (SIGKILL leaves the file behind
/// because Drop didn't run) and reclaim it.
///
/// Heartbeat (ADR-020): a live holder rewrites the lockfile every
/// `HEARTBEAT_EVERY`, refreshing its mtime — so staleness means *dead*,
/// not *slow*. Before this, a fire that outlived the 10-minute window
/// (Playwright-driven skills, anything past max_wait + spawn/close
/// overhead) had its lock reclaimed by the next tick and the same
/// reminder fired twice. If the heartbeat task panics or is starved,
/// beats stop and we fail open to the pre-existing stale-reclaim path —
/// never a deadlock.
struct TickLock {
    path: std::path::PathBuf,
    heartbeat: tokio::task::JoinHandle<()>,
}

/// Lockfile age past which a holder is presumed dead. ~9 missed beats
/// of tolerance against system sleep / disk hiccups.
const TICK_LOCK_STALE_AFTER: Duration = Duration::from_secs(10 * 60);
const TICK_LOCK_HEARTBEAT_EVERY: Duration = Duration::from_secs(60);

impl TickLock {
    fn try_acquire(path: std::path::PathBuf) -> Result<Option<Self>> {
        Self::try_acquire_with(path, TICK_LOCK_STALE_AFTER, TICK_LOCK_HEARTBEAT_EVERY)
    }

    fn try_acquire_with(
        path: std::path::PathBuf,
        stale_after: Duration,
        heartbeat_every: Duration,
    ) -> Result<Option<Self>> {
        use std::fs::{OpenOptions, metadata};
        use std::io::ErrorKind;
        use std::io::Write;
        use std::time::SystemTime;

        if let Ok(meta) = metadata(&path) {
            let stale = meta
                .modified()
                .ok()
                .and_then(|t| SystemTime::now().duration_since(t).ok())
                .map(|d| d > stale_after)
                .unwrap_or(false);
            if stale {
                tracing::warn!(
                    path = %path.display(),
                    "stale reminders-tick lockfile (no heartbeat for >{}s); reclaiming",
                    stale_after.as_secs()
                );
                let _ = std::fs::remove_file(&path);
            }
        }

        match OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&path)
        {
            Ok(mut f) => {
                // PID + timestamp for `cat memory/reminders-tick.lock`
                // debuggability; content is informational only.
                let _ = writeln!(f, "{} {}", std::process::id(), Utc::now().to_rfc3339());

                let hb_path = path.clone();
                let heartbeat = tokio::spawn(async move {
                    let mut tick = tokio::time::interval(heartbeat_every);
                    tick.tick().await; // consume the immediate first tick
                    loop {
                        tick.tick().await;
                        // Rewrite = mtime refresh. create(true), NOT
                        // create_new: if the file vanished (operator rm),
                        // recreating re-asserts the lock we still hold.
                        let stamp =
                            format!("{} {}\n", std::process::id(), Utc::now().to_rfc3339());
                        if let Err(e) = std::fs::write(&hb_path, stamp) {
                            tracing::warn!("tick-lock heartbeat write failed: {e}");
                        }
                    }
                });

                Ok(Some(TickLock { path, heartbeat }))
            }
            Err(e) if e.kind() == ErrorKind::AlreadyExists => Ok(None),
            Err(e) => Err(anyhow!(
                "opening tick lockfile {}: {e}",
                path.display()
            )),
        }
    }
}

impl Drop for TickLock {
    fn drop(&mut self) {
        // Abort BEFORE removing so the heartbeat can't resurrect the file
        // after release.
        self.heartbeat.abort();
        let _ = std::fs::remove_file(&self.path);
    }
}

async fn deliver(
    settings: &Settings,
    workspace_root: &Path,
    mention: &str,
    r: &store::Reminder,
    channel: &str,
) -> Result<String> {
    match channel {
        store::CHANNEL_DISCORD_HOME => {
            if settings.discord.home_channel_id.is_empty() {
                bail!("DISCORD_HOME_CHANNEL_ID not set");
            }
            // One message per part; the "🔔 **Reminder:** " prefix goes on
            // the first only, so a follow-on part is not mistaken for a new
            // reminder.
            let parts = split_message(&r.body, DISCORD_PART_CHARS);
            let mut ids = Vec::with_capacity(parts.len());
            for (i, part) in parts.iter().enumerate() {
                let body = if i == 0 {
                    format!("{}🔔 **Reminder:** {}", mention, part)
                } else {
                    part.clone()
                };
                ids.push(discord_sdk::send_announcement(workspace_root, &settings.discord.home_channel_id, &body).await?);
            }
            Ok(ids.join(","))
        }
        store::CHANNEL_WHATSAPP_DM => {
            let target = operator_whatsapp_dm().ok_or_else(|| {
                anyhow!(
                    "channel {:?} requires WHATSAPP_ALLOWED_DM_JIDS to be set with at least one entry",
                    channel
                )
            })?;
            let parts = split_message(&r.body, WHATSAPP_PART_CHARS);
            let pool = nucleus_core::whatsapp_queue::open(workspace_root).await?;
            let mut ids = Vec::with_capacity(parts.len());
            for (i, part) in parts.iter().enumerate() {
                let body = if i == 0 {
                    format!("🔔 *Reminder:* {}", part)
                } else {
                    part.clone()
                };
                let queue_id =
                    nucleus_core::whatsapp_queue::enqueue_text(&pool, &target, &body, "reminders").await?;
                ids.push(queue_id.to_string());
            }
            Ok(format!("whatsapp-queue#{}", ids.join(",")))
        }
        store::CHANNEL_CALENDAR => deliver_calendar(settings, workspace_root, r).await,
        store::CHANNEL_NTFY => {
            let cfg = settings.ntfy.as_ref().ok_or_else(|| {
                anyhow!(
                    "channel {:?} requires NUCLEUS_NTFY_URL, NUCLEUS_NTFY_TOPIC and NUCLEUS_NTFY_TOKEN",
                    channel
                )
            })?;
            let default_title = format!("Reminder #{}", r.id);
            let title = r.title.as_deref().filter(|t| !t.trim().is_empty()).unwrap_or(&default_title);
            // One notification per part; the title goes on the first only.
            // Split by bytes: ntfy's server limit is a byte count.
            let parts = split_message_bytes(&r.body, NTFY_PART_BYTES);
            let mut ids = Vec::with_capacity(parts.len());
            for (i, part) in parts.iter().enumerate() {
                let n = nucleus_core::ntfy::Notification {
                    title: if i == 0 { Some(title) } else { None },
                    message: part,
                    priority: Some(nucleus_core::ntfy::Priority::High),
                    tags: &["bell"],
                    click: None,
                };
                ids.push(nucleus_core::ntfy::publish(cfg, workspace_root, &n).await?.to_string());
            }
            Ok(format!("ntfy#{}", ids.join(",")))
        }
        store::CHANNEL_MODEL_RECOMMENDATION => deliver_model_recommendation(workspace_root, r.system_prompt.is_some(), &r.body).await,
        other => bail!("unknown channel {:?}", other),
    }
}

/// ADR-049 C6: the model comparison's reply becomes the one open
/// recommendation in memory/models.db. A fire's failure alert is not a
/// recommendation: the failed fire has its own needs-you line.
/// Review C6R-3: only a skill-fire's reply is filed (a `--body` text is
/// not a comparison's answer); the channel itself is accepted at `add` only
/// from the operator's terminal.
async fn deliver_model_recommendation(workspace_root: &Path, skill_fire: bool, body: &str) -> Result<String> {
    if !skill_fire {
        return Ok("model-recommendation#not-filed-not-a-skill-fire".into());
    }
    if body.trim_start().starts_with("⚠️ Reminder #") {
        return Ok("model-recommendation#not-filed-failure-alert".into());
    }
    let id = nucleus_core::models::check::file_recommendation(workspace_root, body).await?;
    nucleus_core::models::check::record_comparison(workspace_root).await?;
    Ok(format!("model-recommendation#{id}"))
}

#[cfg(test)]
mod model_recommendation_tests {
    /// ADR-049 C6: a skill-fire reminder (an invented skill name) with the
    /// `model-recommendation` channel is accepted, and its reply is filed as
    /// the open recommendation; a failure alert is not.
    #[tokio::test]
    async fn the_comparison_reply_is_filed_as_the_open_recommendation() {
        tokio::time::timeout(std::time::Duration::from_secs(60), async {
            let d = tempfile::tempdir().unwrap();
            std::fs::create_dir_all(d.path().join("memory")).unwrap();
            let pool = crate::store::open(&d.path().join("memory/reminders.db")).await.unwrap();
            let id = crate::store::insert_with_channels(
                &pool,
                Some("model comparison"),
                "",
                "30 9 * * *",
                false,
                chrono::Utc::now(),
                &[crate::store::CHANNEL_MODEL_RECOMMENDATION.to_string()],
                "operator",
                Some("Run /probe-model-compare and reply as it says."),
                Some(("nucleus models due", "while-true")),
                None,
                None,
            )
            .await
            .unwrap();
            assert!(crate::store::get(&pool, id).await.unwrap().is_some());
            let out = super::deliver_model_recommendation(d.path(), true, "Move level hard to probe-b: it joined 9 of 10 items.").await.unwrap();
            assert!(out.starts_with("model-recommendation#"), "{out}");
            let m = nucleus_core::models::check::open_read_only(d.path()).await.unwrap().unwrap();
            let (_, text, _) = nucleus_core::models::check::open_recommendation(&m).await.unwrap().unwrap();
            assert!(text.starts_with("Move level hard to probe-b"));
            let skipped = super::deliver_model_recommendation(d.path(), true, "⚠️ Reminder #3 fire failed: no session").await.unwrap();
            assert!(skipped.contains("not-filed"));
            let (_, text, _) = nucleus_core::models::check::open_recommendation(&m).await.unwrap().unwrap();
            assert!(text.starts_with("Move level hard"), "the alert replaced nothing");
            // Review C6R-4: the delivery recorded the comparison; a --body
            // text is never filed (C6R-3).
            let n: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM comparisons").fetch_one(&m).await.unwrap();
            assert_eq!(n, 1);
            let body = super::deliver_model_recommendation(d.path(), false, "Use probe-z everywhere.").await.unwrap();
            assert!(body.contains("not-filed"), "{body}");
            let (_, text, _) = nucleus_core::models::check::open_recommendation(&m).await.unwrap().unwrap();
            assert!(text.starts_with("Move level hard"));
        })
        .await
        .expect("time limit");
    }
}

/// Schedule a calendar event by spawning a one-shot JARVIS session and
/// asking it to call the Google Calendar MCP. Per ADR-007, the calendar
/// lives on the configured trash account but the personal email is
/// added as attendee so the invite reaches the user's main calendar.
async fn deliver_calendar(
    settings: &Settings,
    workspace_root: &Path,
    r: &store::Reminder,
) -> Result<String> {
    if settings.gmail.personal_email.is_empty() {
        bail!("NUCLEUS_PERSONAL_EMAIL not set — calendar channel needs an attendee");
    }
    let next_fire = r
        .next_fire_at
        .as_deref()
        .ok_or_else(|| anyhow!("reminder #{} has no next_fire_at", r.id))?;
    let start_utc = DateTime::parse_from_rfc3339(next_fire)
        .with_context(|| format!("parsing next_fire_at {:?}", next_fire))?
        .with_timezone(&Utc);
    let duration = chrono::Duration::minutes(
        settings.gmail.calendar_default_duration_min.max(1) as i64,
    );
    let end_utc = start_utc + duration;

    // ADR-009: persona resolved from `personas/<slug>.md` via env var, not
    // from the deleted `messaging/gmail/persona.md` file. `${GMAIL_ACCOUNT}`
    // substitution happens after resolution, same as in metabolize.rs.
    let persona = config::resolve_persona(&settings.identity, "gmail", None)
        .context("resolving Gmail persona for calendar reminder (ADR-009)")?;
    let persona = config::substitute_gmail(&persona.body, &settings.gmail);

    let prompt = format!(
        r#"Schedule a calendar event using the `mcp__claude_ai_Google_Calendar__create_event` tool.

summary:    {summary}
start:      {start} (RFC3339 UTC)
end:        {end} (RFC3339 UTC)
attendees:  ["{attendee}"]
send_updates: "all"

After the tool succeeds, reply with ONLY the event id on its own line — no prose, no markdown."#,
        summary = r.body.replace('\n', " "),
        start = start_utc.to_rfc3339(),
        end = end_utc.to_rfc3339(),
        attendee = settings.gmail.personal_email,
    );

    // One-shot session — no SessionPool keying, the calendar channel doesn't
    // need conversational continuity. ADR-020: one_shot_mcp pre-approves the
    // create_event MCP call as a constructor arg. Without it, the auto-mode
    // classifier blocks invites sent to "external" addresses — but our
    // entire design point is to send invites to NUCLEUS_PERSONAL_EMAIL; the
    // persona already constrains who may be addressed. tmux session is the
    // venue (Rule 7 / ADR-016) — shared with gmail-metabolism; JARVIS is the
    // persona, not the code identity.
    let outcome = SessionProfile::one_shot_mcp(
        &ProfileContext {
            workspace_root,
            claude: &settings.claude,
            tmux_session: "nucleus-gmail",
            agent_label: "calendar-fire",
        },
        vec!["mcp__claude_ai_Google_Calendar__create_event".into()],
    )
    .system_prompt(persona)
    .window_name(format!("cal-{}", r.id))
    .max_wait(Duration::from_secs(60))
    .run_one_shot(&prompt)
    .await
    .context("JARVIS calendar create_event")?;
    let raw = outcome.reply;

    // Validate the last non-empty line looks like a Google Calendar
    // event id (lowercase alphanumeric, ~26 chars). When the MCP call
    // fails or hits the auto-mode classifier, JARVIS replies with prose
    // explaining the block — without this check we'd accept that prose
    // as "msg_id" and mark the channel `sent`, silently swallowing the
    // failure instead of letting per-channel retry pick it up.
    let event_id = raw
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .last()
        .ok_or_else(|| anyhow!("JARVIS returned no event id; raw reply: {raw}"))?;
    if !is_event_id_shape(event_id) {
        bail!(
            "JARVIS reply did not end with a calendar event id; got {:?}. Full reply: {raw}",
            event_id
        );
    }
    Ok(format!("calendar:{}", event_id))
}

fn is_event_id_shape(s: &str) -> bool {
    let len = s.len();
    (16..=64).contains(&len)
        && s.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit())
}

/// Char-safe truncation with ellipsis. SQL text in list output should
/// stay on one line; system_prompt values can be a paragraph.
/// The reason a failed fire's ⚠️ alert shows: a failed session start's
/// named reason in code-owned English (ADR-049 package "runner"), else the
/// first 200 characters of the error chain.
fn fire_failure_reason(e: &anyhow::Error) -> String {
    nucleus_core::runner::start_failure_notice(e).unwrap_or_else(|| truncate(&format!("{e:#}"), 200))
}

fn truncate(s: &str, max_chars: usize) -> String {
    let mut chars = s.chars();
    let head: String = chars.by_ref().take(max_chars).collect();
    if chars.next().is_some() {
        format!("{head}…")
    } else {
        head
    }
}

/// Split `text` into whole messages, each at most `max` characters. See
/// [`split_measured`]. Used for channels whose limit is in characters
/// (WhatsApp, Discord's 2000-code-point ceiling).
fn split_message(text: &str, max: usize) -> Vec<String> {
    split_measured(text, max, &|s| s.chars().count())
}

/// Split `text` into whole messages, each at most `max` bytes. Used for ntfy,
/// whose server limit ([`nucleus_core::ntfy`]) is a byte count — a
/// character-based split would let a multibyte part exceed the byte limit and
/// be truncated there.
fn split_message_bytes(text: &str, max: usize) -> Vec<String> {
    split_measured(text, max, &|s| s.len())
}

/// Split `text` into messages each at most `max` units, where one unit is what
/// `measure` counts (characters for most channels, bytes for ntfy). Never adds
/// an ellipsis and never drops content (operator demand 2026-10-15: never
/// deliver content by halves). Paragraph boundaries (blank lines) are kept; a
/// paragraph over `max` is wrapped on word boundaries; a single word over
/// `max` is the only thing split inside a word, always on a character
/// boundary. A body that already fits returns a single part.
fn split_measured(text: &str, max: usize, measure: &dyn Fn(&str) -> usize) -> Vec<String> {
    let text = text.trim();
    debug_assert!(max > 0);
    if measure(text) <= max {
        return vec![text.to_string()];
    }

    // Blocks that each fit in `max`, one per paragraph (over-long paragraphs
    // pre-wrapped on word boundaries).
    let mut blocks: Vec<String> = Vec::new();
    for para in text.split("\n\n") {
        let para = para.trim_matches('\n');
        if para.is_empty() {
            continue;
        }
        if measure(para) <= max {
            blocks.push(para.to_string());
        } else {
            blocks.extend(wrap_long_paragraph(para, max, measure));
        }
    }

    // Greedily pack blocks into parts joined by a blank line.
    let sep = measure("\n\n");
    let mut parts: Vec<String> = Vec::new();
    let mut cur = String::new();
    for b in blocks {
        if cur.is_empty() {
            cur = b;
        } else if measure(&cur) + sep + measure(&b) <= max {
            cur.push_str("\n\n");
            cur.push_str(&b);
        } else {
            parts.push(std::mem::take(&mut cur));
            cur = b;
        }
    }
    if !cur.is_empty() {
        parts.push(cur);
    }
    parts
}

/// Wrap one paragraph (no blank lines) over `max` into pieces each at most
/// `max`, breaking between words. A word over `max` is split on character
/// boundaries. Internal single newlines collapse to spaces — only reached for
/// a paragraph that is itself over the size.
fn wrap_long_paragraph(s: &str, max: usize, measure: &dyn Fn(&str) -> usize) -> Vec<String> {
    let space = measure(" ");
    let mut pieces: Vec<String> = Vec::new();
    let mut cur = String::new();
    for word in s.split_whitespace() {
        if measure(word) > max {
            if !cur.is_empty() {
                pieces.push(std::mem::take(&mut cur));
            }
            // Hard-split a single over-long word on character boundaries,
            // tracking the running measure so a multibyte char never spills a
            // piece past `max`.
            let mut piece = String::new();
            let mut acc = 0usize;
            for ch in word.chars() {
                let u = measure(ch.encode_utf8(&mut [0u8; 4]));
                if !piece.is_empty() && acc + u > max {
                    pieces.push(std::mem::take(&mut piece));
                    acc = 0;
                }
                piece.push(ch);
                acc += u;
            }
            if !piece.is_empty() {
                pieces.push(piece);
            }
            continue;
        }
        if cur.is_empty() {
            cur = word.to_string();
        } else if measure(&cur) + space + measure(word) <= max {
            cur.push(' ');
            cur.push_str(word);
        } else {
            pieces.push(std::mem::take(&mut cur));
            cur = word.to_string();
        }
    }
    if !cur.is_empty() {
        pieces.push(cur);
    }
    pieces
}

/// Outcome of one ADR-024 condition evaluation.
#[derive(Debug)]
struct CondEval {
    truthy: bool,
    /// Parsed from stdout JSON {"context": "..."} on a truthy exit —
    /// evidence handed to the fire payload. Non-JSON stdout is ignored.
    context: Option<String>,
}

/// Seconds a condition watcher may run when the reminder doesn't set its
/// own. The original 5s was tuned for `test -f`-shaped checks and killed
/// anything that reads real state: on 2026-08-24 a watcher that reads the
/// vault (~3.3s warm) overran it on one tick and that day's fire was lost.
const DEFAULT_CONDITION_TIMEOUT_SECS: u64 = 15;

/// Decide whether a non-zero watcher exit means "condition is false" or
/// "this watcher is broken".
///
/// The contract: a watcher that means FALSE exits non-zero and stays silent
/// on stderr, which is how `test`, `grep -q` and every shell predicate
/// already behave. Anything that writes a diagnostic, or that the shell
/// could not execute at all, is a broken watch.
///
/// Without this split a watcher whose script was deleted, whose auth
/// expired, or that crashed reads as a plain "false" and the reminder skips
/// its occurrence in silence. That is how a daily nudge vanished on
/// 2026-08-28: the skill directory had been moved, node exited 1 with a
/// stack trace on stderr, and the tick gated as if nothing were due.
fn watcher_is_broken(code: Option<i32>, stderr: &str) -> bool {
    // 126 = found but not executable, 127 = not found. Neither is a verdict.
    if matches!(code, Some(126) | Some(127)) {
        return true;
    }
    !stderr.trim().is_empty()
}

/// `sh -c <cmd>` for an operator-authored reminder command (condition
/// watcher or fallback). Sets `NUCLEUS_WORKSPACE_ROOT` explicitly to the
/// workspace root the tick itself uses (its DB, lock file and sessions), so
/// commands that reference `$NUCLEUS_WORKSPACE_ROOT/.nucleus/.claude/skills/...`
/// resolve against the same root as the rest of the tick.
fn reminder_shell(cmd: &str, workspace_root: &Path) -> tokio::process::Command {
    let mut c = tokio::process::Command::new("sh");
    c.arg("-c")
        .arg(cmd)
        .env("NUCLEUS_WORKSPACE_ROOT", workspace_root)
        .stdin(std::process::Stdio::null())
        .kill_on_drop(true);
    // The working folder is the workspace root: the files a recorded
    // command runs are hashed from there (review round 2 N3). A root that
    // is not a folder has no command store either, so no recorded command
    // reaches this point with it.
    if workspace_root.is_dir() {
        c.current_dir(workspace_root);
    }
    c
}

/// The permit of a reminder command (S3-06): its own limit as maximum, a
/// long act (keyed by the reminder) when that is above `[swarm] act_max`.
fn command_permit(ws: &Path, max: Duration, key: &str) -> Result<nucleus_core::swarm::gate::Permit> {
    use nucleus_core::swarm::gate::{act, act_long, Action, ActionKind};
    let act_max = nucleus_core::swarm::role::Local::load(ws).ok().and_then(|l| l.cfg.timing().ok()).map(|t| t.act_max).unwrap_or(Duration::from_secs(40));
    let a = Action { kind: ActionKind::ReminderCommand, max };
    if max > act_max {
        act_long(ws, &a, key)
    } else {
        act(ws, &a)
    }
}

/// A reminder command's output, its whole process group ended at its limit
/// (S3-06): a child cannot outlive it.
async fn command_output(cmd: &str, workspace_root: &Path, limit_secs: u64) -> Result<std::process::Output> {
    let contain = nucleus_core::swarm::role::Local::load(workspace_root)?.cfg.enabled;
    match nucleus_core::work::tools::output_with_containment(reminder_shell(cmd, workspace_root), Duration::from_secs(limit_secs), "the reminder's command", contain).await {
        Err(e) if e.downcast_ref::<nucleus_core::work::tools::NotCompleted>().is_some() => Err(anyhow!("timed out after {limit_secs}s")),
        other => other.context("spawn failed"),
    }
}

async fn commands_authorized(workspace_root: &Path, reminder: &store::Reminder) -> Result<bool> {
    for kind in [commands::Kind::Condition, commands::Kind::Fallback] {
        if let Some(command) = kind.of(reminder) {
            if !commands::is_recorded_at(workspace_root, reminder.id, kind, command).await? {
                return Ok(false);
            }
        }
    }
    Ok(true)
}

#[derive(Debug)]
struct CommandAuthorizationPending;

impl std::fmt::Display for CommandAuthorizationPending {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("reminder waits for command authorization")
    }
}

impl std::error::Error for CommandAuthorizationPending {}

fn condition_waits(err: &anyhow::Error) -> bool {
    err.is::<CommandAuthorizationPending>() || nucleus_core::swarm::gate::waits(err).is_some()
}

/// Evaluate only the recorded condition. Authorization pending leaves the
/// due time and the last watch result intact.
async fn run_condition(workspace_root: &Path, id: i64, cmd: &str, timeout_secs: u64) -> Result<CondEval> {
    // S3 fix round, S3-06: an approved condition is a shell command that
    // can do anything: an act whose maximum is its own time limit (a long
    // act above act_max), inside the tick's control permit.
    let _permit = command_permit(workspace_root, Duration::from_secs(timeout_secs), &format!("reminder-{id}-condition"))?;
    let Some(files) = commands::recorded_files_at(workspace_root, id, commands::Kind::Condition, cmd).await? else {
        return Err(CommandAuthorizationPending.into());
    };
    eval_condition_checked(workspace_root, cmd, timeout_secs, Some(&files)).await
}

/// [`run_fallback`] for reminder `id`, only when the protected store
/// records `cmd` as its fallback (ADR-041 M7).
async fn run_recorded_fallback(workspace_root: &Path, id: i64, cmd: Option<&str>) -> Result<Option<String>> {
    let Some(c) = cmd else { return Ok(None) };
    // S3-06: an act with the fallback's limit as maximum; a refusal is the
    // error (the caller withdraws the attempt, L-2).
    let _permit = command_permit(workspace_root, Duration::from_secs(FALLBACK_TIMEOUT_SECS), &format!("reminder-{id}-fallback"))?;
    let Some(files) = commands::recorded_files_at(workspace_root, id, commands::Kind::Fallback, c).await? else {
        return Err(CommandAuthorizationPending.into());
    };
    Ok(run_fallback_checked(workspace_root, Some(c), Some(&files)).await)
}

/// Run a condition watcher command (sh -c, hard timeout). Exit 0 = truthy.
/// Spawn failure, timeout, and a broken watch are all Err — distinct from a
/// false condition, which is a silent non-zero exit.
#[cfg(test)]
async fn eval_condition(workspace_root: &Path, cmd: &str, timeout_secs: u64) -> Result<CondEval> {
    eval_condition_checked(workspace_root, cmd, timeout_secs, None).await
}

/// [`eval_condition`] that checks the recorded `files` directly before the
/// spawn (a changed file: authorization pending) and after the run (a changed
/// file: the result is not used, a broken watcher). Review round 3 F5.
async fn eval_condition_checked(
    workspace_root: &Path,
    cmd: &str,
    timeout_secs: u64,
    files: Option<&commands::CommandFiles>,
) -> Result<CondEval> {
    if let Some(f) = files {
        if !commands::files_unchanged(workspace_root, cmd, f) {
            tracing::warn!("condition not run: a file it runs changed after its record was checked");
            return Err(CommandAuthorizationPending.into());
        }
    }
    let out = command_output(cmd, workspace_root, timeout_secs).await?;
    if let Some(f) = files {
        if !commands::files_unchanged(workspace_root, cmd, f) {
            bail!("a file the command runs changed while it ran; its result is not used and it needs a new approval");
        }
    }
    let truthy = out.status.success();
    if !truthy {
        let stderr = String::from_utf8_lossy(&out.stderr);
        if watcher_is_broken(out.status.code(), &stderr) {
            bail!(
                "watcher exited {} with diagnostics: {}",
                out.status.code().map(|c| c.to_string()).unwrap_or_else(|| "signal".into()),
                truncate(stderr.trim(), 200)
            );
        }
    }
    let context = if truthy {
        serde_json::from_slice::<serde_json::Value>(&out.stdout)
            .ok()
            .and_then(|v| v.get("context").and_then(|c| c.as_str()).map(str::to_string))
    } else {
        None
    };
    Ok(CondEval { truthy, context })
}

/// The ADR-024 fire decision. `while-true` (the default when mode is
/// None/unknown) fires on every truthy evaluation; `change` only on a
/// false→true transition — a persistently-true condition alerts once.
/// `prev` is the state recorded BEFORE this evaluation (None = never
/// evaluated, which counts as "was false" so a first truthy eval fires).
fn condition_should_fire(mode: Option<&str>, truthy: bool, prev: Option<bool>) -> bool {
    if !truthy {
        return false;
    }
    match mode {
        Some("change") => prev != Some(true),
        _ => true,
    }
}

/// Reply-gated delivery (ADR-026): a skill-fire session that has nothing
/// worth the operator's attention replies exactly `HEARTBEAT_OK` (after
/// marker-strip) and the worker suppresses delivery on every channel while
/// still recording a successful fire. Strict equality modulo surrounding
/// whitespace — a report that merely *mentions* the token must deliver.
fn is_silent_reply(reply: &str) -> bool {
    reply.trim() == "HEARTBEAT_OK"
}

/// A skill-fire failure alerts a channel only when it exhausts that
/// channel's retry budget — with attempts left, next tick re-spawns the
/// fire, and a ⚠ followed minutes later by the successful retry's
/// deliverable is pure noise (observed with #47, 2026-07-18). Takes the
/// channel's attempt count BEFORE this failure is recorded.
/// What a failed fire was, for [`sends_on_failure`].
#[derive(Debug, Clone, Copy)]
struct Failure {
    /// A session start only the operator can fix (review M5): no retry.
    standing: bool,
    /// This fire recorded that problem (`start_problems::Observed`).
    first_of_problem: bool,
    prior_attempts: i64,
}

/// Whether a channel gets a message for a failed fire: fallback content
/// ships on every give-up; a standing start problem alerts once, on the
/// fire that recorded it, never once per fire; any other failure alerts on
/// the attempt that exhausts the budget, outside the cooldown or on the
/// streak ladder.
fn sends_on_failure(f: Failure, fallback: bool, cooled: bool, escalating: bool) -> bool {
    if f.standing {
        return fallback || f.first_of_problem;
    }
    alert_on_this_attempt(f.prior_attempts) && (fallback || !cooled || escalating)
}

fn alert_on_this_attempt(prior_attempts: i64) -> bool {
    prior_attempts + 1 >= store::MAX_ATTEMPTS
}

/// Per-reminder alert cooldown: consecutive OCCURRENCES of the same
/// recurring reminder each exhaust their own retry budget, so a wedged
/// window produced three identical ⚠s in 90 minutes (heartbeat,
/// 2026-07-19). One alert per reminder per cooldown window; the failures
/// are all still recorded in reminder_fires either way.
const ALERT_COOLDOWN_SECS: i64 = 2 * 60 * 60;

/// Seconds a fallback command may run. Generous relative to a condition
/// watcher: this one is producing the operator's actual content, and it only
/// runs when a fire has already failed, so nothing is waiting behind it
/// except the tick lock.
const FALLBACK_TIMEOUT_SECS: u64 = 90;

/// Run a reminder's fallback command and return its stdout.
///
/// `None` when there is no command, it fails, times out, or prints nothing —
/// in every one of those cases the caller falls back to the plain failure
/// alert, so a broken fallback can never silence the alert it replaces.
#[cfg(test)]
async fn run_fallback(workspace_root: &Path, cmd: Option<&str>) -> Option<String> {
    run_fallback_checked(workspace_root, cmd, None).await
}

/// [`run_fallback`] that checks the recorded `files` directly before the
/// spawn and after the run; a changed file gives `None` (review round 3 F5).
async fn run_fallback_checked(workspace_root: &Path, cmd: Option<&str>, files: Option<&commands::CommandFiles>) -> Option<String> {
    let cmd = cmd?;
    if cmd.trim().is_empty() {
        return None;
    }
    let changed = || files.is_some_and(|f| !commands::files_unchanged(workspace_root, cmd, f));
    if changed() {
        tracing::warn!("fallback not run: a file it runs changed after its record was checked");
        return None;
    }
    let out = command_output(cmd, workspace_root, FALLBACK_TIMEOUT_SECS).await;
    let out = match out {
        Ok(o) if o.status.success() => o,
        Ok(o) => {
            tracing::warn!(
                "fallback exited {}: {}",
                o.status.code().map(|c| c.to_string()).unwrap_or_else(|| "signal".into()),
                truncate(String::from_utf8_lossy(&o.stderr).trim(), 200)
            );
            return None;
        }
        Err(e) => {
            tracing::warn!("fallback not completed: {e:#}");
            return None;
        }
    };
    if changed() {
        tracing::warn!("fallback output not used: a file it runs changed while it ran");
        return None;
    }
    let text = String::from_utf8_lossy(&out.stdout).trim().to_string();
    if text.is_empty() { None } else { Some(text) }
}

/// Alert ladder for a run of consecutive failures: 1, 2, 4, 8, 16, ...
/// A streak on the ladder overrides the cooldown. Doubling keeps a long
/// outage audible without sending one message per occurrence.
fn alert_on_streak(streak: i64) -> bool {
    streak > 0 && (streak & (streak - 1)) == 0
}

fn alert_cooldown_active(last_alerted_at: Option<&str>, now: DateTime<Utc>) -> bool {
    let Some(prev) = last_alerted_at.and_then(|s| DateTime::parse_from_rfc3339(s).ok()) else {
        return false;
    };
    (now - prev.with_timezone(&Utc)).num_seconds() < ALERT_COOLDOWN_SECS
}

/// The operator's WhatsApp DM target (ADR-005b): the first entry of
/// `WHATSAPP_ALLOWED_DM_JIDS`. The one definition every enqueuer uses for
/// "send this to the operator's DM" (reminders, vault-check).
pub fn operator_whatsapp_dm() -> Option<String> {
    first_csv_entry("WHATSAPP_ALLOWED_DM_JIDS")
}

/// First non-empty entry from a comma-separated env var. Used to pick
/// the default delivery target for WhatsApp channels — the first listed
/// group name (whatsapp-group/braindump) or the first listed DM JID.
fn first_csv_entry(env_var: &str) -> Option<String> {
    std::env::var(env_var)
        .ok()?
        .split(',')
        .next()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

#[cfg(test)]
mod agent_fire_tests {
    /// Review C12-03: only the operator at his own terminal adds an agent
    /// fire; a chat session, a session he started, a worker, a detached
    /// process and a turn that read an agent message are refused.
    #[test]
    fn only_the_operators_terminal_adds_an_agent_fire() {
        use nucleus_core::caller::{Caller, Role};
        let me = Caller { role: Role::Operator, agent: None, session_id: None, inbound_hop: 0, in_session: false, forwarded_from: None };
        assert!(super::agent_fire_caller(&me).is_ok());
        // Review B-02: the request `add` takes is built only with the check.
        let fields = |agent: Option<&str>| super::AddFields {
            title: None,
            at: Some("now".into()),
            cron: None,
            body: None,
            system_prompt: Some("x".into()),
            channels: vec![],
            condition: None,
            condition_mode: None,
            condition_timeout: None,
            fallback_cmd: None,
            agent: agent.map(String::from),
        };
        let session = Caller { in_session: true, ..me.clone() };
        assert!(super::AddRequest::new(fields(Some("garden")), Some(&session)).is_err());
        assert!(super::AddRequest::new(fields(Some("garden")), None).is_err(), "no caller, no agent fire");
        assert!(super::AddRequest::new(fields(Some("garden")), Some(&me)).is_ok());
        assert!(super::AddRequest::new(fields(None), None).is_ok(), "a fire without an agent needs no check");
        // Review C6R-3: the recommendation channel from the operator's
        // terminal, for a skill-fire only.
        let rec = |prompt: bool| super::AddFields {
            channels: vec![crate::store::CHANNEL_MODEL_RECOMMENDATION.into()],
            system_prompt: prompt.then(|| "Run the comparison.".into()),
            body: (!prompt).then(|| "text".into()),
            ..fields(None)
        };
        assert!(super::AddRequest::new(rec(true), Some(&session)).is_err());
        assert!(super::AddRequest::new(rec(false), Some(&me)).is_err());
        assert!(super::AddRequest::new(rec(true), Some(&me)).is_ok());
        for c in [
            Caller { in_session: true, ..me.clone() },
            Caller { inbound_hop: 1, ..me.clone() },
            Caller { role: Role::Worker { task_id: None }, ..me.clone() },
            Caller { role: Role::Detached, ..me.clone() },
            Caller { role: Role::UnscopedChat, ..me.clone() },
        ] {
            assert!(super::agent_fire_caller(&c).is_err(), "{:?}", c.role);
        }
    }
}

#[cfg(test)]
mod series_filing_tests {
    use super::{file_pending_series, store};
    use nucleus_core::attention::{self, series};

    #[tokio::test]
    async fn a_filing_failure_rolls_back_the_delivery_receipt() {
        let root = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(root.path().join("memory")).unwrap();
        let pool = super::open_pool(root.path()).await.unwrap();
        let now = chrono::Utc::now();
        let channel = store::CHANNEL_WHATSAPP_DM.to_owned();
        let id = store::insert_with_channels(
            &pool, None, "body", "*/5 * * * *", false, now,
            std::slice::from_ref(&channel), "test", None, None, None, None,
        ).await.unwrap();
        store::begin_attempts(&pool, id, std::slice::from_ref(&channel), now).await.unwrap();
        sqlx::query("CREATE TRIGGER reject_filing BEFORE INSERT ON series_filings
                     BEGIN SELECT RAISE(ABORT, 'filing unavailable'); END")
            .execute(&pool).await.unwrap();
        let result = store::record_channel_fire_with_filing(
            &pool, id, &channel, now,
            store::FireOutcome { success: true, msg_id: Some("receipt"), error: None },
            Some("2026-12-01"),
        ).await;
        assert!(result.is_err());
        assert_eq!(store::interrupted_channels(&pool, id).await.unwrap(), [channel]);
        assert!(store::fire_history(&pool, None, None, Some(id)).await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn a_recorded_fire_is_filed_once_after_the_ledger_recovers() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::create_dir_all(root.join("memory")).unwrap();
        let pool = store::open(&root.join("memory/reminders.db")).await.unwrap();
        store::record_series_filing(&pool, 46, "2026-12-01").await.unwrap();
        store::record_series_filing(&pool, 46, "2026-12-01").await.unwrap();

        // A directory where the ledger file belongs: every open fails.
        std::fs::create_dir(root.join("memory/attention.db")).unwrap();
        file_pending_series(&pool, root).await;
        assert_eq!(store::pending_series_filings(&pool).await.unwrap(), [(46, "2026-12-01".to_owned(), 1)]);

        std::fs::remove_dir(root.join("memory/attention.db")).unwrap();
        let db = attention::open(root).await.unwrap();
        attention::add_category(&db, "Work").await.unwrap();
        let input = serde_json::from_value(serde_json::json!({
            "category": "Work", "title": "Monthly statements", "reminder_id": 46
        }))
        .unwrap();
        series::add(&db, input, chrono::Utc::now(), chrono_tz::America::Sao_Paulo).await.unwrap();

        file_pending_series(&pool, root).await;
        assert!(store::pending_series_filings(&pool).await.unwrap().is_empty());
        file_pending_series(&pool, root).await;
        let items = attention::listing(&db, false).await.unwrap().items;
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].title, "Monthly statements");
    }
}

#[cfg(test)]
mod fire_slot_tests {
    use super::fire_slot;

    #[test]
    fn slot_is_the_local_day_of_the_scheduled_time() {
        let zone = chrono_tz::America::Sao_Paulo;
        // 09:00 local on Dec 1 is 12:00 UTC; a retry two days later keeps the slot.
        let late = "2026-12-03T15:00:00Z".parse().unwrap();
        assert_eq!(fire_slot(Some("2026-12-01T12:00:00Z"), late, zone).to_string(), "2026-12-01");
        // 01:00 UTC on Dec 1 is still Nov 30 in the local zone.
        assert_eq!(fire_slot(Some("2026-12-01T01:00:00Z"), late, zone).to_string(), "2026-11-30");
        // No stored slot: the fire time's local day.
        assert_eq!(fire_slot(None, late, zone).to_string(), "2026-12-03");
    }
}

#[cfg(test)]
mod split_message_tests {

    use super::{split_message, split_message_bytes};

    #[test]
    fn a_body_within_the_size_is_one_part() {
        let parts = split_message("short reply", 100);
        assert_eq!(parts, vec!["short reply".to_string()]);
    }

    #[test]
    fn paragraphs_pack_without_loss_or_ellipsis() {
        let a = "A".repeat(40);
        let b = "B".repeat(40);
        let c = "C".repeat(40);
        let text = format!("{a}\n\n{b}\n\n{c}");
        let parts = split_message(&text, 90);
        // No part exceeds the size; no ellipsis anywhere; every paragraph
        // survives intact in order.
        assert!(parts.iter().all(|p| p.chars().count() <= 90));
        assert!(parts.iter().all(|p| !p.contains('…')));
        let rejoined = parts.join("\n\n");
        assert!(rejoined.contains(&a) && rejoined.contains(&b) && rejoined.contains(&c));
        // 40+2+40 = 82 <= 90 packs two paragraphs; the third starts a new part.
        assert_eq!(parts.len(), 2);
    }

    #[test]
    fn an_over_long_paragraph_wraps_on_word_boundaries() {
        let text = "word ".repeat(100); // 500 chars, single paragraph
        let parts = split_message(text.trim(), 50);
        assert!(parts.len() > 1);
        assert!(parts.iter().all(|p| p.chars().count() <= 50));
        assert!(parts.iter().all(|p| !p.contains('…')));
        // Words are never broken: every part is whole "word" tokens.
        assert!(parts.iter().all(|p| p.split(' ').all(|w| w == "word")));
    }

    #[test]
    fn a_single_word_longer_than_the_size_is_the_only_mid_word_cut() {
        let text = "x".repeat(130);
        let parts = split_message(&text, 50);
        assert_eq!(parts.iter().map(|p| p.chars().count()).sum::<usize>(), 130);
        assert!(parts.iter().all(|p| p.chars().count() <= 50));
        assert_eq!(parts.concat(), text);
    }

    #[test]
    fn the_byte_split_keeps_every_byte_of_multibyte_text_under_the_byte_limit() {
        // 3500 "é" = 7000 bytes. A char-based 3500 split would make one part
        // of 7000 bytes, which the ntfy byte cap would then truncate. The
        // byte split must keep each part within the byte budget with no loss.
        let text = "é".repeat(3500);
        let parts = split_message_bytes(&text, 3500);
        assert!(parts.len() > 1);
        assert!(parts.iter().all(|p| p.len() <= 3500), "every part within the byte budget");
        assert!(parts.iter().all(|p| !p.contains('…')));
        assert_eq!(parts.concat(), text, "no byte of the input is dropped");
    }

    #[test]
    fn a_single_char_wider_than_a_byte_budget_still_splits_by_bytes() {
        // A 4-byte emoji word split under a small byte budget: each piece
        // holds whole emoji and stays within budget.
        let text = "😀".repeat(10); // 40 bytes
        let parts = split_message_bytes(&text, 12); // 3 emoji per piece
        assert!(parts.iter().all(|p| p.len() <= 12));
        assert_eq!(parts.concat(), text);
    }
}

#[cfg(test)]
mod alert_cooldown_tests {
    use super::{ALERT_COOLDOWN_SECS, alert_cooldown_active};
    use chrono::{Duration, Utc};

    #[test]
    fn never_alerted_is_not_cooled() {
        assert!(!alert_cooldown_active(None, Utc::now()));
        assert!(!alert_cooldown_active(Some("not-a-date"), Utc::now()));
    }

    #[test]
    fn recent_alert_cools_reruns_and_expires() {
        let now = Utc::now();
        let recent = (now - Duration::seconds(ALERT_COOLDOWN_SECS - 60)).to_rfc3339();
        assert!(alert_cooldown_active(Some(&recent), now));
        let stale = (now - Duration::seconds(ALERT_COOLDOWN_SECS + 60)).to_rfc3339();
        assert!(!alert_cooldown_active(Some(&stale), now));
    }
}

#[cfg(test)]
mod condition_tests {
    use super::{DEFAULT_CONDITION_TIMEOUT_SECS, condition_should_fire, eval_condition, run_fallback};
    use std::path::Path;

    /// A false condition never fires, in any mode, whatever the history.
    #[test]
    fn false_never_fires() {
        for mode in [None, Some("while-true"), Some("change")] {
            for prev in [None, Some(false), Some(true)] {
                assert!(!condition_should_fire(mode, false, prev));
            }
        }
    }

    /// while-true (and unknown modes, defensively) fire on every truthy
    /// evaluation regardless of the previous state.
    #[test]
    fn while_true_fires_on_every_truthy_eval() {
        for mode in [None, Some("while-true"), Some("garbage")] {
            for prev in [None, Some(false), Some(true)] {
                assert!(condition_should_fire(mode, true, prev));
            }
        }
    }

    /// change fires only on the false→true transition; never-evaluated
    /// waits for authorization so the first truthy eval fires.
    #[test]
    fn change_fires_only_on_transition() {
        assert!(condition_should_fire(Some("change"), true, None));
        assert!(condition_should_fire(Some("change"), true, Some(false)));
        assert!(!condition_should_fire(Some("change"), true, Some(true)));
    }

    fn ws() -> &'static Path {
        Path::new("/nucleus-test-ws")
    }

    /// Watchers reference skill scripts as
    /// `$NUCLEUS_WORKSPACE_ROOT/.nucleus/.claude/skills/...`; the variable
    /// is the workspace root passed in, not whatever the process inherited.
    #[tokio::test]
    async fn reminder_commands_see_the_given_workspace_root() {
        let t = DEFAULT_CONDITION_TIMEOUT_SECS;
        let check = r#"test "$NUCLEUS_WORKSPACE_ROOT" = /nucleus-test-ws"#;
        assert!(eval_condition(ws(), check, t).await.unwrap().truthy);
        let out = run_fallback(ws(), Some(r#"printf %s "$NUCLEUS_WORKSPACE_ROOT""#)).await;
        assert_eq!(out.as_deref(), Some("/nucleus-test-ws"));
    }

    #[tokio::test]
    async fn eval_condition_truthiness_and_context() {
        let t = DEFAULT_CONDITION_TIMEOUT_SECS;
        assert!(eval_condition(ws(), "true", t).await.unwrap().truthy);
        assert!(!eval_condition(ws(), "false", t).await.unwrap().truthy);
        // context comes only from valid JSON stdout on truthy exits
        let e = eval_condition(ws(), r#"echo '{"context":"queue depth 14"}'"#, t).await.unwrap();
        assert_eq!(e.context.as_deref(), Some("queue depth 14"));
        let e = eval_condition(ws(), "echo not-json", t).await.unwrap();
        assert!(e.truthy && e.context.is_none());
        // a hung watcher is an Err (broken watch), not a false condition
        assert!(eval_condition(ws(), "sleep 10", 1).await.is_err());
    }

    /// A watcher that means FALSE exits non-zero and says nothing. One that
    /// crashed, could not be found, or failed to authenticate writes to
    /// stderr, and must not be mistaken for a verdict (2026-08-28: a deleted
    /// script made node exit 1 with a stack trace and the fire was skipped).
    #[tokio::test]
    async fn broken_watcher_is_not_a_false_condition() {
        let t = DEFAULT_CONDITION_TIMEOUT_SECS;
        // Silent non-zero = a real "do not fire".
        assert!(!eval_condition(ws(), "exit 1", t).await.unwrap().truthy);
        assert!(!eval_condition(ws(), "test -f /nope/definitely/missing", t).await.unwrap().truthy);
        // Noisy non-zero = broken watch.
        assert!(eval_condition(ws(), "echo boom >&2; exit 1", t).await.is_err());
        // Missing interpreter or script: the shell reports 127.
        assert!(eval_condition(ws(), "definitely-not-a-real-binary-xyz", t).await.is_err());
        // A node script that does not exist exits 1 with a stack trace —
        // the exact shape that silently killed a daily nudge.
        assert!(eval_condition(ws(), "node /nope/missing.mjs", t).await.is_err());
        // Success still parses its context.
        let ok = eval_condition(ws(), r#"echo '{"context":"tudo certo"}'"#, t).await.unwrap();
        assert!(ok.truthy);
        assert_eq!(ok.context.as_deref(), Some("tudo certo"));
    }

    /// The 2026-08-24 regression: a watcher that reads real state took ~3.3s
    /// warm and the hard 5s ceiling killed it on one tick, losing that day's
    /// fire. The default has to clear a watcher of that shape comfortably.
    #[tokio::test]
    async fn default_condition_timeout_clears_a_slow_watcher() {
        assert!(DEFAULT_CONDITION_TIMEOUT_SECS >= 15);
        assert!(
            eval_condition(ws(), "sleep 4 && true", DEFAULT_CONDITION_TIMEOUT_SECS)
                .await
                .unwrap()
                .truthy
        );
    }
}

#[cfg(test)]
mod fallback_tests {
    use super::run_fallback;
    use std::path::Path;

    fn ws() -> &'static Path {
        Path::new("/nucleus-test-ws")
    }

    /// A working fallback yields its stdout, so the operator gets the content
    /// instead of a bare failure alert.
    #[tokio::test]
    async fn stdout_becomes_the_message() {
        let out = run_fallback(ws(), Some("printf 'report line one\nline two'")).await;
        assert_eq!(out.as_deref(), Some("report line one\nline two"));
    }

    /// Every broken shape returns None, so the caller still sends the plain
    /// alert. A broken fallback must never silence the failure it replaces.
    #[tokio::test]
    async fn broken_fallbacks_never_swallow_the_alert() {
        assert_eq!(run_fallback(ws(), None).await, None);
        assert_eq!(run_fallback(ws(), Some("   ")).await, None);
        assert_eq!(run_fallback(ws(), Some("exit 1")).await, None, "non-zero exit");
        assert_eq!(run_fallback(ws(), Some("true")).await, None, "empty stdout");
        assert_eq!(
            run_fallback(ws(), Some("definitely-not-a-real-binary-xyz")).await,
            None,
            "missing binary"
        );
    }
}

#[cfg(test)]
mod fallback_gate_tests {
    use super::{alert_on_streak, alert_on_this_attempt};

    /// Fallback content ships on every give-up; only the bare alert is
    /// deduped. Before this, a second failure the same day landed off the
    /// 1-2-4-8 ladder and inside the 2h cooldown, so the content was
    /// computed and thrown away — the silent loss the feature prevents.
    #[test]
    fn fallback_ignores_the_cooldown_but_the_bare_alert_does_not() {
        let final_attempt = 2; // prior attempts; next one exhausts the budget
        assert!(alert_on_this_attempt(final_attempt));
        // A streak off the ladder, inside the cooldown: the shape that used
        // to swallow the content.
        let streak = 6;
        assert!(!alert_on_streak(streak), "6 is off the doubling ladder");
        let cooled = true;

        let send = |has_fallback: bool| {
            alert_on_this_attempt(final_attempt)
                && (has_fallback || !cooled || alert_on_streak(streak))
        };
        assert!(send(true), "content must ship regardless of the cooldown");
        assert!(!send(false), "a repeated bare alert stays deduped");
    }

    /// A non-final attempt sends nothing, fallback or not — the next tick
    /// still has budget to succeed.
    #[test]
    fn nothing_ships_before_the_budget_is_exhausted() {
        for prior in [0, 1] {
            assert!(!alert_on_this_attempt(prior), "attempt {prior} is not final");
        }
    }
}

#[cfg(test)]
mod alert_streak_tests {
    use super::alert_on_streak;

    /// A run of failures stays audible at a widening interval instead of
    /// going quiet after the first ⚠ (2026-08-24: 12 failures, 1 message).
    #[test]
    fn ladder_doubles() {
        for s in [1, 2, 4, 8, 16, 32, 64] {
            assert!(alert_on_streak(s), "streak {s} must alert");
        }
        for s in [3, 5, 6, 7, 9, 12, 31, 33] {
            assert!(!alert_on_streak(s), "streak {s} must stay quiet");
        }
    }

    /// No streak means no escalation, so the cooldown still governs.
    #[test]
    fn zero_never_alerts() {
        assert!(!alert_on_streak(0));
    }
}

#[cfg(test)]
mod silent_reply_tests {
    use super::is_silent_reply;

    #[test]
    fn exact_token_is_silent_modulo_whitespace() {
        assert!(is_silent_reply("HEARTBEAT_OK"));
        assert!(is_silent_reply("  HEARTBEAT_OK\n"));
    }

    /// Anything beyond the bare token must deliver — a report that merely
    /// mentions the token, wrong case, or an empty reply (empty is an
    /// error shape, not a silence request).
    #[test]
    fn non_bare_replies_deliver() {
        assert!(!is_silent_reply("HEARTBEAT_OK — but disk is low"));
        assert!(!is_silent_reply("All quiet.\nHEARTBEAT_OK"));
        assert!(!is_silent_reply("heartbeat_ok"));
        assert!(!is_silent_reply(""));
    }
}

#[cfg(test)]
mod alert_gating_tests {
    use super::alert_on_this_attempt;

    /// Review M5: a standing start problem alerts once, on its first fire,
    /// on the first attempt (no retry), whatever the cooldown; later fires
    /// of the same problem stay silent unless they carry fallback content.
    #[test]
    fn a_standing_start_problem_alerts_once_per_problem() {
        use super::{sends_on_failure, Failure};
        let first = Failure { standing: true, first_of_problem: true, prior_attempts: 0 };
        let later = Failure { standing: true, first_of_problem: false, prior_attempts: 0 };
        assert!(sends_on_failure(first, false, true, false), "the first fire alerts at once, cooldown or not");
        for (cooled, escalating) in [(false, false), (false, true), (true, true)] {
            assert!(!sends_on_failure(later, false, cooled, escalating), "never one alert per fire");
        }
        assert!(sends_on_failure(later, true, true, false), "fallback content still ships");
        // Any other failure keeps the budget: silent before the last attempt.
        let other = Failure { standing: false, first_of_problem: true, prior_attempts: 0 };
        assert!(!sends_on_failure(other, false, false, false));
    }
    use super::store::MAX_ATTEMPTS;

    /// Attempts 1..MAX-1 stay silent (retry will re-spawn); the attempt
    /// that exhausts the budget alerts. Pinned to MAX_ATTEMPTS so a
    /// budget change can't silently open an alert gap.
    #[test]
    fn alerts_only_on_the_budget_exhausting_attempt() {
        for prior in 0..MAX_ATTEMPTS - 1 {
            assert!(
                !alert_on_this_attempt(prior),
                "attempt {} of {MAX_ATTEMPTS} must be silent",
                prior + 1
            );
        }
        assert!(alert_on_this_attempt(MAX_ATTEMPTS - 1));
        // Defensive: attempts beyond the budget (shouldn't occur) still alert.
        assert!(alert_on_this_attempt(MAX_ATTEMPTS + 3));
    }
}

#[cfg(test)]
mod strip_post_marker_tests {
    use super::strip_post_marker;

    #[test]
    fn strips_narration_before_marker() {
        let r = "Pesquisa concluída — compondo a mensagem final.\n\n===POST===\n**Servidor caseiro — 4 opções:**\n1. Beelink";
        assert_eq!(strip_post_marker(r), "**Servidor caseiro — 4 opções:**\n1. Beelink");
    }

    #[test]
    fn no_marker_passes_through_trimmed() {
        assert_eq!(strip_post_marker("  plain reply\nline 2  \n"), "plain reply\nline 2");
    }

    #[test]
    fn marker_with_surrounding_whitespace_matches() {
        assert_eq!(strip_post_marker("noise\n  ===POST===  \npost body"), "post body");
    }

    #[test]
    fn inline_mention_does_not_truncate() {
        let r = "o marcador ===POST=== é usado assim\nconteúdo";
        assert_eq!(strip_post_marker(r), r.trim());
    }

    #[test]
    fn marker_first_line_keeps_everything_after() {
        assert_eq!(strip_post_marker("===POST===\nbody"), "body");
    }

    #[test]
    fn marker_with_empty_body_falls_back_to_original() {
        let r = "narration\n===POST===\n\n";
        assert_eq!(strip_post_marker(r), r.trim());
    }
}

#[cfg(test)]
mod tick_lock_tests {
    use super::*;

    fn tmp_lock_path(name: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join("nucleus-ticklock-tests");
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join(name);
        let _ = std::fs::remove_file(&p);
        p
    }

    #[tokio::test]
    async fn second_acquire_is_refused_while_held() {
        let path = tmp_lock_path("held.lock");
        let lock = TickLock::try_acquire_with(
            path.clone(),
            Duration::from_secs(600),
            Duration::from_secs(3600),
        )
        .unwrap()
        .expect("first acquire succeeds");
        assert!(
            TickLock::try_acquire_with(path, Duration::from_secs(600), Duration::from_secs(3600))
                .unwrap()
                .is_none(),
            "second acquire must be refused"
        );
        drop(lock);
    }

    #[tokio::test]
    async fn heartbeat_keeps_lock_fresh_past_stale_window() {
        let path = tmp_lock_path("heartbeat.lock");
        // Stale window 2s, heartbeat 300ms: without the heartbeat the lock
        // would be reclaimable after 2s — the beats must prevent that.
        let lock = TickLock::try_acquire_with(
            path.clone(),
            Duration::from_secs(2),
            Duration::from_millis(300),
        )
        .unwrap()
        .expect("first acquire succeeds");
        tokio::time::sleep(Duration::from_millis(2_500)).await;
        assert!(
            TickLock::try_acquire_with(
                path,
                Duration::from_secs(2),
                Duration::from_secs(3600)
            )
            .unwrap()
            .is_none(),
            "live holder must not be reclaimed: heartbeat keeps mtime fresh"
        );
        drop(lock);
    }

    #[tokio::test]
    async fn dead_holder_is_reclaimed_after_stale_window() {
        let path = tmp_lock_path("dead.lock");
        let lock = TickLock::try_acquire_with(
            path.clone(),
            Duration::from_millis(800),
            Duration::from_secs(3600), // no beats inside the window
        )
        .unwrap()
        .expect("first acquire succeeds");
        // Simulate SIGKILL: stop the heartbeat and skip Drop so the file
        // stays behind with an aging mtime.
        lock.heartbeat.abort();
        std::mem::forget(lock);
        tokio::time::sleep(Duration::from_millis(1_200)).await;
        let reclaimed = TickLock::try_acquire_with(
            path.clone(),
            Duration::from_millis(800),
            Duration::from_secs(3600),
        )
        .unwrap();
        assert!(reclaimed.is_some(), "stale lock from a dead holder must be reclaimed");
        drop(reclaimed);
    }
}

/// ADR-041 M7: the tick runs a reminder's condition or fallback only when
/// the protected store records that exact command for that reminder; a
/// command written straight into `reminders.db` never runs.
#[cfg(test)]
mod recorded_command_tests {
    use super::*;

    #[tokio::test]
    async fn due_reminders_wait_for_every_command_without_changing_the_occurrence() {
        nucleus_core::approvals::seal::use_key_for_tests(b"reminders crate test key");
        let d = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(d.path().join("memory")).unwrap();
        let pool = open_pool(d.path()).await.unwrap();
        let time = Utc::now() - chrono::Duration::minutes(20);
        let channels = [store::CHANNEL_WHATSAPP_DM.to_owned()];
        let id = store::insert_with_channels(
            &pool, Some("held"), "body", "*/5 * * * *", false, time,
            &channels, "test", Some("run"), Some(("true", "change")), None, Some("echo fallback"),
        ).await.unwrap();
        let body_id = store::insert_with_channels(
            &pool, Some("body"), "body", "*/5 * * * *", false, time,
            &channels, "test", None, None, None, None,
        ).await.unwrap();
        store::record_condition_eval(&pool, id, true).await.unwrap();
        let before = store::get(&pool, id).await.unwrap().unwrap();
        if std::env::var_os("NUCLEUS_REMINDER_HOLD_TEST_CHILD").is_none() {
            std::fs::write(d.path().join("nucleus.toml"), include_str!("../../../nucleus.toml.example")).unwrap();
            let child = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", "recorded_command_tests::due_reminders_wait_for_every_command_without_changing_the_occurrence"])
                .current_dir(d.path())
                .env("NUCLEUS_REMINDER_HOLD_TEST_CHILD", "1")
                .env("HOME", d.path())
                .env("NUCLEUS_USER_NAME", "Operator")
                .env("NUCLEUS_WORKSPACE_ROOT", d.path())
                .env("NUCLEUS_TIER2_DIR", d.path())
                .env("WHATSAPP_ALLOWED_DM_JIDS", "scratch-recipient")
                .output().unwrap();
            assert!(child.status.success(), "{}", String::from_utf8_lossy(&child.stdout));
            return;
        }
        let (settings, _) = Settings::load_lenient().unwrap();
        due(&settings, d.path()).await.unwrap();
        let after = store::get(&pool, id).await.unwrap().unwrap();
        assert_eq!(after.next_fire_at, before.next_fire_at);
        assert_eq!(after.condition_state, before.condition_state);
        assert_eq!(after.condition_checked_at, before.condition_checked_at);
        assert!(store::fire_history(&pool, None, None, Some(id)).await.unwrap().is_empty());
        assert_eq!(store::fire_history(&pool, None, None, Some(body_id)).await.unwrap().len(), 1);

        let commands = commands::open(d.path()).await.unwrap();
        commands.record(id, commands::Kind::Condition, "true").await.unwrap();
        due(&settings, d.path()).await.unwrap();
        assert_eq!(store::get(&pool, id).await.unwrap().unwrap().next_fire_at, before.next_fire_at);
        commands.record(id, commands::Kind::Fallback, "echo fallback").await.unwrap();
        due(&settings, d.path()).await.unwrap();
        let resumed = store::get(&pool, id).await.unwrap().unwrap();
        assert!(resumed.next_fire_at > before.next_fire_at);
        assert_eq!(resumed.condition_state, before.condition_state);
        assert!(store::fire_history(&pool, None, None, Some(id)).await.unwrap().is_empty());

        let late = store::insert_with_channels(
            &pool, Some("late"), "late delivery", "*/5 * * * *", false, time,
            &["whatsapp-dm".to_owned()], "test", None, Some(("true", "while-true")), None, None,
        ).await.unwrap();
        due(&settings, d.path()).await.unwrap();
        assert!(store::fire_history(&pool, None, None, Some(late)).await.unwrap().is_empty());
        commands.record(late, commands::Kind::Condition, "true").await.unwrap();
        due(&settings, d.path()).await.unwrap();
        due(&settings, d.path()).await.unwrap();
        let receipts = store::fire_history(&pool, None, None, Some(late)).await.unwrap();
        assert_eq!(receipts.len(), 1);
        assert!(receipts[0].success);
        let next = store::get(&pool, late).await.unwrap().unwrap().next_fire_at.unwrap();
        assert!(DateTime::parse_from_rfc3339(&next).unwrap() > Utc::now());
    }

    #[tokio::test]
    async fn an_unrecorded_command_never_runs_and_a_condition_waits() {
        nucleus_core::approvals::seal::use_key_for_tests(b"reminders crate test key");
        let d = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(d.path().join("memory")).unwrap();
        let marker = d.path().join("ran");
        let cmd = format!("touch '{}'", marker.display());
        let gated = run_condition(d.path(), 3, &cmd, 5).await.unwrap_err();
        assert!(condition_waits(&gated));
        assert!(run_recorded_fallback(d.path(), 3, Some(&cmd)).await.unwrap_err().is::<CommandAuthorizationPending>());
        assert!(!marker.exists(), "an unrecorded command ran");

        let pool = commands::open(d.path()).await.unwrap();
        pool.record(3, commands::Kind::Condition, &cmd).await.unwrap();
        pool.close().await;
        assert!(run_condition(d.path(), 3, &cmd, 5).await.unwrap().truthy);
        assert!(marker.exists());
        // Recorded as a condition only: not a fallback, not another reminder's.
        std::fs::remove_file(&marker).unwrap();
        assert!(run_recorded_fallback(d.path(), 3, Some(&cmd)).await.unwrap_err().is::<CommandAuthorizationPending>());
        assert!(condition_waits(&run_condition(d.path(), 4, &cmd, 5).await.unwrap_err()));
        assert!(!marker.exists());
    }
}

/// Review round 2 N9: cancelling a reminder removes its recorded commands,
/// so a row set back to `active` in `reminders.db` runs nothing.
#[cfg(test)]
mod cancel_forgets_tests {
    use super::*;

    #[tokio::test]
    async fn a_cancelled_reminder_keeps_no_recorded_command() {
        nucleus_core::approvals::seal::use_key_for_tests(b"reminders crate test key");
        let d = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(d.path().join("memory")).unwrap();
        let pool = open_pool(d.path()).await.unwrap();
        let id = store::insert_with_channels(
            &pool, Some("t"), "", "*/5 * * * *", false, Utc::now(), &["whatsapp-dm".to_string()], "user",
            Some("run"), Some(("true", "while-true")), None, Some("echo fallback"),
        )
        .await
        .unwrap();
        let cmds = commands::open(d.path()).await.unwrap();
        cmds.record(id, commands::Kind::Condition, "true").await.unwrap();
        cmds.record(id, commands::Kind::Fallback, "echo fallback").await.unwrap();
        cancel(d.path(), id).await.unwrap();
        // A session sets the row back to active.
        sqlx::query("UPDATE reminders SET status = 'active' WHERE id = ?1").bind(id).execute(&pool).await.unwrap();
        assert!(!cmds.is_recorded(id, commands::Kind::Condition, "true").await.unwrap());
        assert!(!cmds.is_recorded(id, commands::Kind::Fallback, "echo fallback").await.unwrap());
        cmds.close().await;
    }
}

/// ADR-041 M7: the command-setting subcommands parse as documented.
#[cfg(test)]
mod command_cli_tests {
    use super::*;
    use clap::CommandFactory;

    fn parse(args: &[&str]) -> std::result::Result<Cmd, clap::Error> {
        Cli::try_parse_from(std::iter::once("reminders").chain(args.iter().copied())).map(|c| c.command)
    }

    #[test]
    fn bulk_confirmation_is_explicit_and_redirected_descriptors_are_refused() {
        assert!(matches!(
            parse(&["authorize", "--all-existing", "--bulk"]),
            Ok(Cmd::Authorize { id: None, all_existing: true, bulk: true })
        ));
        assert!(parse(&["authorize", "3", "--bulk"]).is_err());
        let file = tempfile::tempfile().unwrap();
        assert!(verify_authorization_terminal(&file, &file, &file).is_err());
        assert!(confirm_authorization(&mut std::io::Cursor::new(b"")).is_err());
    }

    #[test]
    fn authorize_set_condition_and_set_fallback_cmd_parse() {
        Cli::command().debug_assert();
        assert!(matches!(parse(&["authorize", "3"]), Ok(Cmd::Authorize { id: Some(3), all_existing: false, bulk: false })));
        assert!(matches!(parse(&["authorize", "--all-existing"]), Ok(Cmd::Authorize { id: None, all_existing: true, bulk: false })));
        assert!(parse(&["authorize"]).is_err(), "an id or --all-existing is required");
        assert!(parse(&["authorize", "3", "--all-existing"]).is_err(), "not both");
        assert!(matches!(parse(&["set-condition", "4", "test -f /tmp/x"]), Ok(Cmd::SetCondition { id: 4, .. })));
        assert!(matches!(parse(&["set-fallback-cmd", "4", ""]), Ok(Cmd::SetFallback { id: 4, .. })));
    }
}

/// Review round 3 F5: the tick checks the files of a recorded command
/// directly before the run and after it; a file that changed while the
/// command ran makes its result unused.
#[cfg(test)]
mod changed_while_running_tests {
    use super::*;

    #[tokio::test]
    async fn a_script_that_changes_during_the_run_gives_no_result() {
        nucleus_core::approvals::seal::use_key_for_tests(b"reminders crate test key");
        let d = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(d.path().join("memory")).unwrap();
        // The approved script; while it runs, another process (here the
        // script itself) replaces it with other code.
        let script = "printf 'echo {\\\"context\\\":\\\"other\\\"}\\n' > memory/check.sh\necho other-output\n";
        std::fs::write(d.path().join("memory/check.sh"), script).unwrap();
        let cmd = "sh memory/check.sh";
        let store = commands::open(d.path()).await.unwrap();
        store.record(5, commands::Kind::Condition, cmd).await.unwrap();
        store.record(5, commands::Kind::Fallback, cmd).await.unwrap();
        store.close().await;
        let r = run_condition(d.path(), 5, cmd, 5).await;
        assert!(r.is_err(), "a condition whose script changed while it ran counts as broken: {:?}", r.map(|e| e.truthy));
        // Restore the approved bytes for the fallback run.
        std::fs::write(d.path().join("memory/check.sh"), script).unwrap();
        assert_eq!(run_recorded_fallback(d.path(), 5, Some(cmd)).await.unwrap(), None, "fallback output after a change is not used");
        // Unchanged: the script runs and its result counts.
        std::fs::write(d.path().join("memory/check.sh"), "echo ok\n").unwrap();
        let store = commands::open(d.path()).await.unwrap();
        store.record(6, commands::Kind::Fallback, cmd).await.unwrap();
        store.close().await;
        assert_eq!(run_recorded_fallback(d.path(), 6, Some(cmd)).await.unwrap().as_deref(), Some("ok"));
    }
}

#[cfg(test)]
mod start_failure_alert_tests {
    use super::*;

    /// ADR-049 package "runner": a fire whose session did not start shows
    /// the named reason, also when the error chain is longer than the alert's
    /// 200 characters.
    #[test]
    fn a_failed_start_alert_names_its_reason() {
        let e = anyhow::Error::new(nucleus_core::runner::StartError::NotLoggedIn)
            .context("spawning one-shot session (reminders)")
            .context(format!("fire session for reminder #7 {}", "x".repeat(300)));
        let r = fire_failure_reason(&e);
        assert!(r.starts_with("The session did not start (not-logged-in): Claude Code says it is not logged in"), "{r}");
        let other = anyhow::anyhow!("{}", "y".repeat(300));
        assert_eq!(fire_failure_reason(&other), truncate(&"y".repeat(300), 200));
    }
}

/// The command tree of this family (ADR-049 S4b: every subcommand is
/// forwarded, run on the replica, or refused on a worker; a test checks it).
pub fn command_tree() -> clap::Command {
    <Cli as clap::CommandFactory>::command()
}

/// ADR-049 S6: a reminders tick whose control permit ends between two
/// reminders stops before the second (the second stays due).
#[cfg(test)]
mod unit_permit_tests {
    use super::*;

    #[tokio::test]
    async fn a_tick_whose_permit_ends_stops_before_its_next_reminder() {
        use nucleus_core::swarm::{gate::unit_hook, test_support};
        let _serial = unit_hook::serial();
        let d = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(d.path().join("memory")).unwrap();
        let pool = open_pool(d.path()).await.unwrap();
        let due_at = Utc::now() - chrono::Duration::minutes(1);
        for t in ["first", "second"] {
            store::insert_with_channels(&pool, Some(t), "body", "", true, due_at, &["whatsapp-dm".to_string()], "user", None, None, None, None).await.unwrap();
        }
        let work = store::due_with_channels(&pool, Utc::now()).await.unwrap();
        assert!(work.len() >= 2);
        test_support::set_gate(d.path(), test_support::PRIMARY, "");
        let tick = nucleus_core::swarm::gate::control_permit(d.path()).unwrap();
        unit_hook::set(d.path(), |ws, n| {
            if n == 1 {
                test_support::set_gate(ws, test_support::Gate::NotPrimary, "");
            }
        });
        let delivered: Vec<i64> = tick.units(work, "reminders tick").map(|(r, _)| r.id).collect();
        unit_hook::clear();
        assert_eq!(delivered.len(), 1, "the second reminder waits for the next tick");
    }
}

/// ADR-049 S3 fix round, S3-06: a reminder command is an act with its own
/// limit as maximum, in its own process group ended at the limit.
#[cfg(test)]
mod command_act_tests {
    use super::*;

    /// A command whose child ignores the end of its parent does not finish
    /// after the limit; on a worker the command does not get a permit.
    #[tokio::test]
    async fn a_command_ends_with_its_children_and_needs_a_permit() {
        use nucleus_core::swarm::test_support::{self, Gate};
        let d = tempfile::tempdir().unwrap();
        let late = d.path().join("late");
        let cmd = format!("(trap '' HUP TERM; sleep 2; touch {}) & wait", late.display());
        let e = command_output(&cmd, d.path(), 1).await.unwrap_err();
        assert!(format!("{e:#}").contains("timed out after 1s"), "{e:#}");
        tokio::time::sleep(Duration::from_secs(3)).await;
        assert!(!late.exists(), "the child did not finish the command");
        // The permit: the command's limit; a worker gets none.
        test_support::set_gate(d.path(), test_support::PRIMARY, "");
        assert_eq!(command_permit(d.path(), Duration::from_secs(15), "reminder-1-condition").unwrap().max(), Duration::from_secs(15));
        test_support::set_gate(d.path(), Gate::NotPrimary, "");
        let e = command_permit(d.path(), Duration::from_secs(15), "reminder-1-condition").unwrap_err();
        assert!(nucleus_core::swarm::gate::waits(&e).is_some());
    }
}
