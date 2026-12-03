//! `nucleus approvals` — "ask me first" approvals (ADR-040).
//!
//! - `hook` is the Claude Code hook (PreToolUse and UserPromptSubmit),
//!   installed in the user-level settings by
//!   `tools/hooks/install-approvals-hook.sh`.
//! - `request --kind delete` is the delete guard's entry point (ADR-041
//!   §1.5): JSON in on stdin, JSON out.
//! - `list`, `show` read the requests (the operator only).
//! - `allow`, `rules add`, `seal`, `totp-setup --force`, `passkey-enroll`
//!   and `passkey-remove` act on the operator's behalf. They run only from a terminal (no Claude session among
//!   the process's ancestors) **and** with a TOTP code typed on that
//!   terminal (`/dev/tty`, never an argument, which other processes can
//!   read). The process tree alone does not prove the operator: a session can
//!   start a process outside its tree (a new tmux server or window, review
//!   H2). Without a TOTP secret set up these commands refuse (fail closed);
//!   the operator answers in the session's chat, on WhatsApp or on the
//!   dashboard instead. `deny`, `rules revoke` and `totp-unlock` only
//!   stop things and need the terminal only. `passkey-enroll` and
//!   `passkey-remove` refuse without a TOTP secret (no trust on first use,
//!   review H1) and queue a WhatsApp notice before they change anything.
//! - `seal` stores the approval settings outside the workspace
//!   (`crate::approvals::seal`); `pre-push` is git's pre-push check
//!   (`crate::approvals::prepush`).
//! - `tick` closes expired requests, sends due WhatsApp notices and types
//!   due decision messages (also run by every `nucleus work tick`).
//! - `epoch show|bump` reads or starts the authorization epoch (ADR-043 §4).

use crate::approvals::{self, epoch, hook, route, store, ActionKind, Outcome};
use crate::config::Settings;
use crate::proc_tree;
use anyhow::{bail, Context, Result};
use clap::{Parser, Subcommand};
use std::io::Read;
use std::path::Path;

#[derive(Parser)]
#[command(name = "approvals", about = "\"Ask me first\" approvals (ADR-040)")]
struct Cli {
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Identify an interactive operator session for the delete guard.
    #[command(hide = true)]
    InteractiveCaller,

    /// The Claude Code hook: reads the hook input on stdin.
    Hook,
    /// The session-bound connector send gate, independent of ADR-040 approvals.
    #[command(hide = true)]
    ConnectorGate,
    /// Decide an action another hook escalates (`--kind delete`): reads a
    /// JSON request on stdin, prints {"outcome","request","message"}.
    Request {
        #[arg(long)]
        kind: String,
    },
    /// Open requests (with --all: the newest 50 of every state).
    List {
        #[arg(long)]
        all: bool,
        #[arg(long)]
        json: bool,
    },
    /// One request in full: the resolved action, its hashes, its events.
    Show { request: String },
    /// Allow request N once (terminal, with a TOTP code).
    Allow {
        request: String,
        /// Also save a rule for this agent and this site (form submissions).
        #[arg(long)]
        save_rule: bool,
    },
    /// Deny request N (terminal only).
    Deny { request: String },
    /// Saved rules (ADR-040 §3).
    Rules {
        #[command(subcommand)]
        cmd: RulesCmd,
    },
    /// Close expired requests, send due notices, type due decision messages.
    Tick,
    /// Create the TOTP secret for the operator confirmation (terminal only;
    /// replacing one needs a code from it).
    TotpSetup {
        #[arg(long)]
        force: bool,
    },
    /// End a code lockout (terminal only).
    TotpUnlock,
    /// Lock all devices: every dashboard device cookie (the READ level,
    /// ruled 2026-11-20) issued before is void; each device unlocks again
    /// (terminal only).
    LockDevices,
    /// Open a passkey enrollment and print its one-time code, which the
    /// dashboard asks for when a passkey is registered (terminal, with a
    /// TOTP code; sends a WhatsApp notice).
    PasskeyEnroll,
    /// The registered passkeys.
    PasskeyList,
    /// Remove a registered passkey by its id (or the start of it) or its
    /// label (terminal, with a TOTP code; sends a WhatsApp notice).
    PasskeyRemove { which: String },
    /// Seal the approval settings of nucleus.toml and .env (terminal, with a
    /// TOTP code once one is set up): from then on they come from the seal.
    Seal,
    /// git's pre-push check: `pre-push <remote> <url>`, ref updates on stdin.
    PrePush { remote: String, url: String },
    /// The authorization epoch (ADR-043 §4).
    Epoch {
        #[command(subcommand)]
        cmd: EpochCmd,
    },
}

#[derive(Subcommand)]
enum RulesCmd {
    List {
        #[arg(long)]
        all: bool,
    },
    /// Always allow form submissions of AUTOMATION (`reminder:<id>`) on SITE
    /// (an origin).
    Add { automation: String, site: String },
    Revoke { id: i64 },
}

#[derive(Subcommand)]
enum EpochCmd {
    Show,
    /// Start a new epoch: every outstanding grant and request is closed.
    Bump,
}

fn number(s: &str) -> Result<i64> {
    s.trim().trim_start_matches('#').parse().with_context(|| format!("{s:?} is not a request number"))
}

/// Only a terminal of the operator: no Claude session among the ancestors.
async fn require_terminal(what: &str) -> Result<()> {
    let origin = tokio::task::spawn_blocking(proc_tree::origin).await?;
    match origin {
        proc_tree::Origin::Terminal => Ok(()),
        proc_tree::Origin::OperatorSession { .. } => bail!(
            "{what} runs only in a terminal, not from a Claude session: a session must not answer an approval \
             request. Answer in the session's chat (\"allow #N\" / \"deny #N\"), on WhatsApp or on the dashboard."
        ),
        other => bail!("{what} runs only in the operator's terminal (caller: {other:?})"),
    }
}

/// The operator: his terminal (see [`require_terminal`]) and a TOTP code
/// typed on it, checked with the shared replay and lockout state.
/// The workspace of the TOTP commands: `NUCLEUS_WORKSPACE_ROOT` (after
/// reading `.env` in the current folder), an absolute folder.
fn totp_workspace() -> Result<std::path::PathBuf> {
    let _ = dotenvy::dotenv();
    let ws = std::env::var_os("NUCLEUS_WORKSPACE_ROOT")
        .filter(|v| !v.is_empty())
        .map(std::path::PathBuf::from)
        .context("NUCLEUS_WORKSPACE_ROOT is not set")?;
    if !ws.is_absolute() || !ws.is_dir() {
        bail!("NUCLEUS_WORKSPACE_ROOT must be an absolute folder, got {}", ws.display());
    }
    Ok(ws)
}

/// `totp-setup` and `totp-unlock`, from `[approvals]` only.
async fn totp_command(cmd: Cmd, ws: &Path, cfg: &crate::config::ApprovalsConfig) -> Result<()> {
    match cmd {
        Cmd::TotpSetup { force } => {
            let path = approvals::totp::expand(&cfg.dashboard.totp_secret_file);
            if force && path.exists() {
                // Replacing the secret needs a code from the current one.
                require_operator(ws, cfg, "approvals totp-setup --force").await?;
            } else {
                require_terminal("approvals totp-setup").await?;
            }
            if path.starts_with(ws) {
                bail!("the TOTP secret file must be outside the workspace ({})", path.display());
            }
            let secret = approvals::totp::write_new_secret(&path, force)?;
            println!("TOTP secret written to {} (mode 600).", path.display());
            println!("Add it to an authenticator app with this URI, then set [approvals.dashboard] confirmation = \"totp\":");
            println!("{}", approvals::totp::otpauth_uri(&secret));
            Ok(())
        }
        Cmd::LockDevices => {
            require_terminal("approvals lock-devices").await?;
            let e = approvals::device::lock_all(&cfg.dashboard.totp_secret_file)?;
            println!("every dashboard device is locked (epoch {e}); each one unlocks again with a code or a passkey");
            Ok(())
        }
        Cmd::TotpUnlock => {
            require_terminal("approvals totp-unlock").await?;
            approvals::totp::clear_lock(&approvals::totp::expand(&cfg.dashboard.totp_secret_file))?;
            println!("code checks are unlocked");
            Ok(())
        }
        _ => unreachable!("only the TOTP commands"),
    }
}

async fn require_operator(ws: &Path, cfg: &crate::config::ApprovalsConfig, what: &str) -> Result<()> {
    require_terminal(what).await?;
    let path = approvals::totp::expand(&cfg.dashboard.totp_secret_file);
    if !path.exists() {
        bail!(
            "{what} needs a TOTP code from the operator, and no TOTP secret is set up ({}). Run `nucleus approvals              totp-setup` first, or answer in the session's chat, on WhatsApp or on the dashboard.",
            path.display()
        );
    }
    let code = read_code_from_tty(what)?;
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH)?.as_secs();
    match approvals::totp::check_code(&path, &code, now)? {
        approvals::totp::CodeCheck::Accepted => Ok(()),
        approvals::totp::CodeCheck::Wrong => bail!("the code is not valid (or was used already)"),
        approvals::totp::CodeCheck::Locked { .. } => bail!("too many wrong codes; code checks are locked for now"),
        approvals::totp::CodeCheck::HardLocked => bail!("code checks are locked; run `nucleus approvals totp-unlock`"),
        approvals::totp::CodeCheck::LockedNow { until, lockout, hard } => {
            let _ = route::notify_operator(ws, &route::lockout_text("terminal", lockout, hard, until), &format!("approvals:lockout:terminal:{lockout}:{until}")).await;
            bail!("the code is not valid; too many wrong codes, code checks are locked")
        }
    }
}

/// Queue a passkey notice to the operator's DM before the change; a notice
/// that cannot be queued stops the change (fail closed).
async fn passkey_notice(ws: &Path, body: &str, what: &str) -> Result<()> {
    let key = format!("approvals:passkey-{what}:{}", approvals::random_hex(8)?);
    route::notify_operator(ws, body, &key)
        .await
        .context("the WhatsApp notice of this passkey change could not be queued, so nothing was changed")
}

/// A code typed on the controlling terminal (never from arguments or a pipe).
fn read_code_from_tty(what: &str) -> Result<String> {
    use std::io::{BufRead, Write};
    let tty = std::fs::OpenOptions::new().read(true).write(true).open("/dev/tty").context("opening the terminal (/dev/tty)")?;
    let mut w = tty.try_clone()?;
    write!(w, "{what}: TOTP code from your authenticator: ")?;
    w.flush()?;
    let mut line = String::new();
    std::io::BufReader::new(tty).read_line(&mut line)?;
    Ok(line.trim().to_string())
}

pub async fn run(args: Vec<std::ffi::OsString>) -> Result<()> {
    let cli = Cli::parse_from(args);
    if matches!(cli.cmd, Cmd::InteractiveCaller) {
        let ws = std::env::current_dir()?;
        let ctx = hook::CallerContext::detect(&ws).await?;
        anyhow::ensure!(ctx.operator && !ctx.terminal, "caller is outside the operator's interactive session");
        return Ok(());
    }
    if matches!(cli.cmd, Cmd::Hook | Cmd::ConnectorGate) {
        return run_hook(matches!(cli.cmd, Cmd::ConnectorGate)).await;
    }
    if let Cmd::PrePush { remote, url } = &cli.cmd {
        return run_pre_push(remote, url).await;
    }
    if let Cmd::Seal = cli.cmd {
        approvals::seal::read_workspace_values();
    }
    // The TOTP commands need only `[approvals]`. They also run for the
    // ADR-045 logins dashboard, whose nucleus.toml holds nothing else.
    if matches!(cli.cmd, Cmd::TotpSetup { .. } | Cmd::TotpUnlock | Cmd::LockDevices) {
        let ws = totp_workspace()?;
        let cfg = crate::config::load_approvals_strict(&ws)?;
        return totp_command(cli.cmd, &ws, &cfg).await;
    }
    let settings = Settings::load().context("loading settings")?;
    let ws = settings.workspace_root()?;
    let cfg = &settings.approvals;
    let public_url = settings.public_urls.nucleus.as_deref();
    match cli.cmd {
        Cmd::Hook | Cmd::ConnectorGate | Cmd::PrePush { .. } | Cmd::InteractiveCaller => unreachable!(),
        Cmd::Seal => {
            require_terminal("approvals seal").await?;
            let path = approvals::seal::seal_path()?;
            // Once a TOTP secret exists, only the operator reseals.
            if approvals::totp::expand(&cfg.dashboard.totp_secret_file).exists() {
                let cur = {
                    let mut c = cfg.clone();
                    approvals::seal::overlay_from(&path, &mut c);
                    c
                };
                require_operator(&ws, &cur, "approvals seal").await?;
            }
            let sealed = approvals::seal::write_seal(&path, cfg)?;
            println!("sealed the approval settings in {}:", path.display());
            println!("{}", serde_json::to_string_pretty(&sealed)?);
            println!("From now on these values come from the seal; edits of nucleus.toml and .env change them only after another `nucleus approvals seal`.");
            Ok(())
        }
        Cmd::PasskeyEnroll => {
            // Review H1: no trust on first use. A TOTP secret must exist and
            // a current code be typed here; the operator is told on WhatsApp
            // before the code is printed.
            require_terminal("approvals passkey-enroll").await?;
            let rp = approvals::passkey::enroll_preconditions(cfg)?;
            require_operator(&ws, cfg, "approvals passkey-enroll").await?;
            let store = approvals::passkey::Store::from_config(&cfg.dashboard);
            if !cfg.dashboard.confirmation.split([',', '+', ' ']).any(|m| m.trim() == "passkey") {
                println!(
                    "Note: [approvals.dashboard] confirmation is {:?}; add \"passkey\" (and seal again) before a passkey can confirm.",
                    cfg.dashboard.confirmation
                );
            }
            passkey_notice(&ws, approvals::passkey::ENROLL_OPENED_TEXT, "enroll").await?;
            let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH)?.as_secs();
            let code = approvals::passkey::start_enrollment(&store, now)?;
            println!("Enrollment code (single use, valid {} minutes): {code}", approvals::passkey::ENROLL_MINUTES);
            println!("Open {}/approvals, choose \"register a passkey\" and enter the code.", rp.origin);
            Ok(())
        }
        Cmd::PasskeyList => {
            let file = approvals::passkey::Store::from_config(&cfg.dashboard).read()?;
            if file.credentials.is_empty() {
                println!("no passkeys registered");
            }
            for c in &file.credentials {
                println!(
                    "{}  {:<20} {:<5} rp {}  counter {}  added {}  last used {}",
                    &c.id[..c.id.len().min(12)],
                    c.label,
                    approvals::passkey::alg_name(c),
                    c.rp_id,
                    c.sign_count,
                    c.created_at,
                    c.last_used_at.as_deref().unwrap_or("never")
                );
            }
            if let Some(e) = &file.enrollment {
                println!("an enrollment is open until unix time {}", e.expires);
            }
            Ok(())
        }
        Cmd::PasskeyRemove { which } => {
            // Review H1: removing the last passkey must not reopen anything,
            // so removal needs the TOTP code too, and the operator is told.
            require_terminal("approvals passkey-remove").await?;
            approvals::passkey::totp_secret_ready(&cfg.dashboard)?;
            require_operator(&ws, cfg, "approvals passkey-remove").await?;
            let store = approvals::passkey::Store::from_config(&cfg.dashboard);
            approvals::passkey::find(&store.read()?, &which)?;
            passkey_notice(&ws, approvals::passkey::PASSKEY_REMOVED_TEXT, "remove").await?;
            let c = approvals::passkey::remove(&store, &which)?;
            println!("removed passkey {:?} ({})", c.label, c.id);
            Ok(())
        }
        Cmd::TotpSetup { .. } | Cmd::TotpUnlock | Cmd::LockDevices => unreachable!(),
        Cmd::Request { kind } => {
            if kind != ActionKind::Delete.as_str() {
                bail!("only --kind delete is decided through this command; other kinds are resolved by the hook itself");
            }
            let mut text = String::new();
            std::io::stdin().read_to_string(&mut text)?;
            let req: approvals::DeleteRequest = serde_json::from_str(&text).context("reading the delete request JSON")?;
            let ctx = hook::CallerContext::detect(&ws).await?;
            let out = if cfg.enabled {
                approvals::request_delete(&ws, cfg, &req, &ctx).await?
            } else {
                Outcome::Refused { request: None, reason: "approvals are disabled ([approvals] enabled = false)".into() }
            };
            let v = match &out {
                Outcome::Granted { request, .. } => serde_json::json!({"outcome": "granted", "request": request, "message": ""}),
                Outcome::Pending { request, .. } => {
                    let identity_what = "delete files that need the operator's approval";
                    let msg = format!(
                        "Approval needed (ADR-040): request #{request}, {identity_what}. {} End your turn now with \
                         exactly: {}",
                        match ctx.route {
                            approvals::Route::Chat => format!(
                                "The operator answers in this chat with \"allow #{request}\" or \"deny #{request}\"."
                            ),
                            approvals::Route::Background => "The operator was asked on WhatsApp and on the dashboard.".to_string(),
                        },
                        approvals::waiting_line(*request)
                    );
                    serde_json::json!({"outcome": "pending", "request": request, "message": msg})
                }
                Outcome::Refused { request, reason } => serde_json::json!({"outcome": "refused", "request": request, "message": reason}),
            };
            println!("{v}");
            Ok(())
        }
        Cmd::List { all, json } => {
            require_reader(&ws).await?;
            let Some(pool) = store::open_read_only(&ws).await? else {
                println!("no requests");
                return Ok(());
            };
            let ep = epoch::current(&ws)?;
            let rows = if all { store::recent(&pool, 50).await? } else { store::open_requests(&pool, &ep.token).await? };
            if json {
                println!("{}", serde_json::to_string_pretty(&rows)?);
            } else if rows.is_empty() {
                println!("no requests");
            } else {
                for r in rows {
                    println!("#{:<4} {:<9} {:<10} {:<15} {} — {}", r.id, r.state, r.route, r.kind, r.agent, r.what);
                }
            }
            Ok(())
        }
        Cmd::Show { request } => {
            require_reader(&ws).await?;
            let n = number(&request)?;
            let pool = store::open_read_only(&ws).await?.context("no requests yet")?;
            let r = store::get(&pool, n).await?.with_context(|| format!("no request #{n}"))?;
            println!("{}", render(&r));
            for e in store::events(&pool, n).await? {
                println!("  {} {} {}", e.at, e.kind, e.detail);
            }
            Ok(())
        }
        Cmd::Allow { request, save_rule } => {
            require_operator(&ws, cfg, "approvals allow").await?;
            decide_terminal(&ws, cfg, number(&request)?, true, save_rule).await
        }
        Cmd::Deny { request } => {
            require_terminal("approvals deny").await?;
            decide_terminal(&ws, cfg, number(&request)?, false, false).await
        }
        Cmd::Rules { cmd } => {
            let pool = store::open(&ws).await?;
            match cmd {
                RulesCmd::List { all } => {
                    require_reader(&ws).await?;
                    for r in store::rules(&pool, all).await? {
                        println!(
                            "{:<4} {:<16} {:<40} {}{}",
                            r.id,
                            r.agent,
                            r.site,
                            r.kind,
                            r.revoked_at.map(|t| format!(" (revoked {t})")).unwrap_or_default()
                        );
                    }
                }
                RulesCmd::Add { automation, site } => {
                    require_operator(&ws, cfg, "approvals rules add").await?;
                    let id = store::add_rule(&pool, &automation, &site, ActionKind::FormSubmit, "terminal", None).await?;
                    println!("rule {id}: form submissions of {automation} on {site} are allowed");
                }
                RulesCmd::Revoke { id } => {
                    require_terminal("approvals rules revoke").await?;
                    if store::revoke_rule(&pool, id).await? {
                        println!("rule {id} revoked");
                    } else {
                        bail!("no active rule {id}");
                    }
                }
            }
            Ok(())
        }
        Cmd::Tick => {
            let r = route::tick(&ws, cfg, public_url).await?;
            for n in r.notices {
                println!("notice queued for #{n}");
            }
            for n in r.delivered {
                println!("decision message for #{n}");
            }
            for e in r.errors {
                eprintln!("error: {e}");
            }
            Ok(())
        }
        Cmd::Epoch { cmd } => match cmd {
            EpochCmd::Show => {
                let e = epoch::current(&ws)?;
                println!("{} (since {})", e.token, e.started_at);
                Ok(())
            }
            EpochCmd::Bump => {
                let origin = tokio::task::spawn_blocking(proc_tree::origin).await?;
                if !matches!(origin, proc_tree::Origin::Terminal | proc_tree::Origin::Detached) {
                    bail!("the epoch is bumped by the operator's terminal or the restore job, not by a session");
                }
                let e = epoch::bump(&ws)?;
                if let Ok(pool) = store::open(&ws).await {
                    store::close_due(&pool, &e.token).await?;
                }
                println!("new authorization epoch {} (since {}); every outstanding grant and request is closed", e.token, e.started_at);
                Ok(())
            }
        },
    }
}

/// Reading requests (their destinations are the operator's data): the
/// operator's terminal or interactive session.
async fn require_reader(ws: &Path) -> Result<()> {
    let c = crate::caller::detect(ws).await?;
    if c.role != crate::caller::Role::Operator {
        bail!("approval requests are listed for the operator only (dashboard, or his terminal)");
    }
    Ok(())
}

fn render(r: &store::Request) -> String {
    let identity: serde_json::Value = serde_json::from_str(&r.identity_json).unwrap_or(serde_json::Value::Null);
    let mut out = format!(
        "request #{} — {} ({})\nstate: {}\nroute: {}\nagent: {}\nsession: {}\ncwd: {}\ntool: {}\ncreated: {}\n",
        r.id, r.what, r.kind, r.state, r.route, r.agent, r.session_id, r.cwd, r.tool, r.created_at
    );
    if let Some(e) = &r.expires_at {
        out.push_str(&format!("expires: {e}\n"));
    }
    out.push_str(&format!("action hash: {}\n", r.action_hash));
    if let Some(m) = &r.manifest_hash {
        out.push_str(&format!("manifest hash: {m}\n"));
    }
    out.push_str(&format!("resolved action:\n{}\n", serde_json::to_string_pretty(&identity).unwrap_or_default()));
    if let Some(m) = &r.manifest_json {
        out.push_str(&format!("manifest: {m}\n"));
    }
    out
}

async fn decide_terminal(ws: &Path, cfg: &crate::config::ApprovalsConfig, n: i64, allow: bool, save_rule: bool) -> Result<()> {
    let ep = epoch::current(ws)?;
    let pool = store::open(ws).await?;
    let cause = format!("terminal:{n}:{}", approvals::random_hex(6)?);
    let d = store::Decision { allow, expected_hash: None, via: "terminal", cause: &cause, notify: true, chat_session: None };
    let r = match store::decide(&pool, &ep.token, cfg, n, &d).await? {
        Ok(r) => r,
        Err(e) => bail!("request #{n}: {e}"),
    };
    if allow && save_rule {
        match (r.kind(), r.site.as_deref(), r.automation.as_deref()) {
            (Some(ActionKind::FormSubmit), Some(site), Some(auto)) => {
                let id = store::add_rule(&pool, auto, site, ActionKind::FormSubmit, "terminal", Some(n)).await?;
                println!("rule {id} saved: {auto} on {site}");
            }
            (Some(ActionKind::FormSubmit), Some(_), None) => {
                println!("no rule saved: the request did not come from a named automation (a reminder), so no rule can bind to it")
            }
            _ => println!("no rule saved: rules are for form submissions on a site"),
        }
    }
    println!("request #{n} {}", if allow { "allowed once" } else { "denied" });
    if let Err(e) = route::deliver(ws, &pool, cfg, &r).await {
        eprintln!("the decision message could not be typed now ({e:#}); the next tick retries");
    }
    Ok(())
}

/// The hook: never fails the tool call by an error exit; every outcome is a
/// JSON reply (or nothing).
async fn run_hook(connector_only: bool) -> Result<()> {
    let mut text = String::new();
    std::io::stdin().read_to_string(&mut text)?;
    run_hook_text(&text, connector_only).await
}

/// Whether a standalone hook needs the independent ADR-040 approval path.
pub fn hook_needs_approvals(text: &str) -> bool {
    let Ok(input) = serde_json::from_str::<hook::HookInput>(text) else { return false };
    match input.hook_event_name.as_deref() {
        Some("UserPromptSubmit") => true,
        Some("PreToolUse") => approvals::resolve::candidate(
            input.tool_name.as_deref().unwrap_or(""),
            input.tool_input.as_ref().unwrap_or(&serde_json::Value::Null),
        ),
        _ => false,
    }
}

pub async fn run_hook_text(text: &str, connector_only: bool) -> Result<()> {
    let input: hook::HookInput = match serde_json::from_str(text) {
        Ok(i) => i,
        Err(error) if connector_only => return Err(error).context("invalid connector hook input"),
        Err(_) => return Ok(()), // not hook input: nothing to decide
    };
    let event = input.hook_event_name.clone().unwrap_or_default();
    let reply = match event.as_str() {
        "PreToolUse" if connector_only => {
            if !approvals::outward::needs_permit(input.tool_name.as_deref().unwrap_or("")) {
                hook::Reply::Pass
            } else {
                let ws = std::env::current_dir()?;
                if let Some(session) = &input.session_id {
                    if crate::tasks::session_hidden_by_transfer(&ws, session).await? {
                        println!("{}", hook::Reply::Deny("The task's return transfer is still in progress.".into()).to_json(&event).expect("a denial has JSON"));
                        return Ok(());
                    }
                }
                match approvals::outward::authorize(&ws) {
                    Ok(()) => hook::Reply::Pass,
                    Err(why) => hook::Reply::Deny(why),
                }
            }
        }
        "PreToolUse" => pre_tool_use(&input).await,
        "UserPromptSubmit" => match prompt_submit(&input).await {
            Ok(r) => r,
            Err(e) => {
                tracing::warn!(err = %format!("{e:#}"), "approvals: the prompt hook failed");
                hook::Reply::Pass
            }
        },
        _ => hook::Reply::Pass,
    };
    if let Some(json) = reply.to_json(&event) {
        println!("{json}");
    }
    Ok(())
}

async fn pre_tool_use(input: &hook::HookInput) -> hook::Reply {
    let tool = input.tool_name.as_deref().unwrap_or("");
    let null = serde_json::Value::Null;
    if (crate::swarm::gate::off_before_hooks() || !approvals::outward::needs_permit(tool))
        && !approvals::resolve::candidate(tool, input.tool_input.as_ref().unwrap_or(&null)) {
        return hook::Reply::Pass;
    }
    let loaded = Settings::load().and_then(|s| Ok((s.workspace_root()?, hook::HookSettings::from_settings(&s))));
    let ws = loaded.as_ref().map(|(w, _)| w.clone()).unwrap_or_default();
    hook::entry(input, loaded, hook::CallerContext::detect(&ws)).await
}

/// git's pre-push check. Exit 0 lets the push go on; anything else stops it.
async fn run_pre_push(remote: &str, url: &str) -> Result<()> {
    let mut text = String::new();
    std::io::stdin().read_to_string(&mut text)?;
    let updates = approvals::prepush::parse_updates(&text);
    let fail = |msg: String| -> Result<()> {
        eprintln!("{msg}");
        std::process::exit(1);
    };
    let settings = match Settings::load() {
        Ok(s) => s,
        Err(e) => {
            // The operator's own pushes never depend on Nucleus's settings.
            if matches!(tokio::task::spawn_blocking(proc_tree::origin).await?, proc_tree::Origin::Terminal) {
                return Ok(());
            }
            return fail(format!("Approvals (ADR-040): the push was stopped: Nucleus's settings could not be loaded ({e:#})."));
        }
    };
    let ws = settings.workspace_root()?;
    let ctx = match hook::CallerContext::detect(&ws).await {
        Ok(c) => c,
        Err(e) => return fail(format!("Approvals (ADR-040): the push was stopped: the caller could not be identified ({e:#}).")),
    };
    // The wrapper runs from the workspace; it passes the repository's folder.
    let repo = std::env::var_os("NUCLEUS_APPROVALS_REPO")
        .filter(|v| !v.is_empty())
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| std::env::current_dir().unwrap_or_default());
    match approvals::prepush::check(&ws, &settings.approvals, &ctx, ctx.terminal, &repo, remote, url, &updates).await {
        Ok(approvals::prepush::Verdict::Pass) => Ok(()),
        Ok(approvals::prepush::Verdict::Refuse(msg)) => fail(msg),
        Err(e) => fail(format!("Approvals (ADR-040): the push was stopped: the approval check failed ({e:#}).")),
    }
}

async fn prompt_submit(input: &hook::HookInput) -> Result<hook::Reply> {
    let settings = Settings::load()?;
    let ws = settings.workspace_root()?;
    if !ws.join(approvals::APPROVALS_DB_PATH).exists() {
        return Ok(hook::Reply::Pass);
    }
    let ctx = hook::CallerContext::detect(&ws).await?;
    hook::user_prompt_submit(&ws, &settings.approvals, input, &ctx).await
}
