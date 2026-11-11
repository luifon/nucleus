//! `nucleus approvals` — "ask me first" approvals (ADR-040).
//!
//! - `hook` is the Claude Code hook (PreToolUse and UserPromptSubmit),
//!   installed in the user-level settings by
//!   `tools/hooks/install-approvals-hook.sh`.
//! - `request --kind delete` is the delete guard's entry point (ADR-041
//!   §1.5): JSON in on stdin, JSON out.
//! - `list`, `show` read the requests (the operator only).
//! - `allow`, `deny`, `rules add|revoke`, `totp-setup` change state on the
//!   operator's behalf and run only from a terminal: a process with no
//!   Claude session among its ancestors. An operator's interactive session
//!   answers its own requests in its chat instead, where the answer is read
//!   from the transcript (`crate::approvals::hook`).
//! - `tick` closes expired requests, sends due WhatsApp notices and types
//!   due decision messages (also run by every `nucleus work tick`).
//! - `epoch show|bump` reads or starts the authorization epoch (ADR-043 §4).

use crate::approvals::{self, epoch, hook, route, store, ActionKind, Outcome};
use crate::config::Settings;
use crate::proc_tree;
use anyhow::{bail, Context, Result};
use clap::{Parser, Subcommand};
use std::io::Read;
use std::path::{Path, PathBuf};

#[derive(Parser)]
#[command(name = "approvals", about = "\"Ask me first\" approvals (ADR-040)")]
struct Cli {
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// The Claude Code hook: reads the hook input on stdin.
    Hook,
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
    /// Allow request N once (terminal only).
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
    /// Create the TOTP secret for the dashboard confirmation (terminal only).
    TotpSetup {
        #[arg(long)]
        force: bool,
    },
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
    /// Always allow form submissions of AGENT on SITE (an origin).
    Add { agent: String, site: String },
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

pub async fn run(args: Vec<std::ffi::OsString>) -> Result<()> {
    let cli = Cli::parse_from(args);
    if let Cmd::Hook = cli.cmd {
        return run_hook().await;
    }
    let settings = Settings::load().context("loading settings")?;
    let ws = settings.workspace_root()?;
    let cfg = &settings.approvals;
    let public_url = settings.public_urls.nucleus.as_deref();
    match cli.cmd {
        Cmd::Hook => unreachable!(),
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
            require_terminal("approvals allow").await?;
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
                RulesCmd::Add { agent, site } => {
                    require_terminal("approvals rules add").await?;
                    let id = store::add_rule(&pool, &agent, &site, ActionKind::FormSubmit, "terminal", None).await?;
                    println!("rule {id}: form submissions of {agent} on {site} are allowed");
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
        Cmd::TotpSetup { force } => {
            require_terminal("approvals totp-setup").await?;
            let path = approvals::totp::expand(&cfg.dashboard.totp_secret_file);
            if path.starts_with(&ws) {
                bail!("the TOTP secret file must be outside the workspace ({})", path.display());
            }
            let secret = approvals::totp::write_new_secret(&path, force)?;
            println!("TOTP secret written to {} (mode 600).", path.display());
            println!("Add it to an authenticator app with this URI, then set [approvals.dashboard] confirmation = \"totp\":");
            println!("{}", approvals::totp::otpauth_uri(&secret));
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
    let d = store::Decision { allow, expected_hash: None, via: "terminal", cause: &cause, notify: true };
    let r = match store::decide(&pool, &ep.token, cfg, n, &d).await? {
        Ok(r) => r,
        Err(e) => bail!("request #{n}: {e}"),
    };
    if allow && save_rule {
        match (r.kind(), r.site.as_deref()) {
            (Some(ActionKind::FormSubmit), Some(site)) => {
                let id = store::add_rule(&pool, &r.agent, site, ActionKind::FormSubmit, "terminal", Some(n)).await?;
                println!("rule {id} saved: {} on {site}", r.agent);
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
async fn run_hook() -> Result<()> {
    let mut text = String::new();
    std::io::stdin().read_to_string(&mut text)?;
    let input: hook::HookInput = match serde_json::from_str(&text) {
        Ok(i) => i,
        Err(_) => return Ok(()), // not hook input: nothing to decide
    };
    let event = input.hook_event_name.clone().unwrap_or_default();
    let reply = match event.as_str() {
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
    let tool_input = input.tool_input.as_ref().unwrap_or(&null);
    if !approvals::resolve::candidate(tool, tool_input) {
        return hook::Reply::Pass;
    }
    let loaded = Settings::load().and_then(|s| Ok((s.workspace_root()?, s)));
    let (ws, settings) = match loaded {
        Ok(x) => x,
        Err(e) => {
            // Without settings nothing can be recorded: an action in scope
            // (read with the default scope) is refused.
            let cfg = crate::config::ApprovalsConfig::default();
            let cwd = PathBuf::from(input.cwd.clone().unwrap_or_else(|| ".".into()));
            let env = approvals::resolve::Env { cfg: &cfg, cwd: &cwd, transcript: None, operator_emails: vec![] };
            return match approvals::resolve::resolve(tool, tool_input, &env) {
                approvals::resolve::Resolution::NotInScope => hook::Reply::Pass,
                _ => hook::Reply::Deny(format!(
                    "This action needs the operator's approval (ADR-040), and the approval hook could not load Nucleus's \
                     settings ({e:#}). The action was not run."
                )),
            };
        }
    };
    let hs = hook::HookSettings::from_settings(&settings);
    if !hs.cfg.enabled {
        return hook::Reply::Pass;
    }
    let ctx = match hook::CallerContext::detect(&ws).await {
        Ok(c) => c,
        Err(e) => {
            return hook::Reply::Deny(format!("The approval hook could not identify its caller ({e:#}); the action was not run."))
        }
    };
    hook::pre_tool_use(&ws, &hs, input, &ctx).await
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
