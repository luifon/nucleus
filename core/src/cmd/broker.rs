//! `nucleus broker` — the login broker of ADR-045 and its client.
//!
//!   nucleus broker serve --allowlist <file> [--socket <path>]   (as the broker's OS user)
//!   nucleus broker status | lock                                 (operator terminal)
//!   nucleus broker alert-check                                   (reminders tick)
//!   /usr/local/libexec/nucleus/nucleus broker unlock             (operator's own OS user)
//!   nucleus broker login <reference> [--storage-state <file>]
//!
//! A login that stops at a second step the operator must do waits there:
//! the broker holds the page for the dashboard's live login view (ADR-045
//! §6), and `login` waits for the step's end (`login_continue`).
//!
//! There is no `value` subcommand: registered code paths call
//! `nucleus_core::broker::client::value` in their own process, and no
//! command prints a value.
//!
//! `unlock` sends the master password only from a binary the workspace user
//! cannot replace (the root-owned copy, run by absolute path), run as the
//! allowlist's operator user (not a client), to a socket whose peer runs as
//! the broker's own user ([`unlock_preflight`]); it checks all of that
//! before it prompts.
//!
//! `serve` uses the Bitwarden-protocol adapter when the allowlist has a
//! `[store]` section and the broker's own Chrome when it has `[browser]`;
//! without them it refuses every secret verb.

use crate::broker::{self, protocol::OutRequest};
use anyhow::{Context, Result, bail};
use clap::{Parser, Subcommand};
use std::path::PathBuf;
use std::sync::Arc;

#[derive(Parser)]
#[command(name = "broker", about = "Login broker (ADR-045): logs in inside its own browser, hands back storage state")]
struct Cli {
    /// Broker socket (default: NUCLEUS_BROKER_SOCKET, else a test instance's
    /// own socket, else /var/run/nucleus-broker/broker.sock).
    #[arg(long, global = true)]
    socket: Option<PathBuf>,
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Run the broker (as its own OS user). Starts locked.
    Serve {
        /// Allowlist file, owned by root or the broker user, not writable
        /// by others.
        #[arg(long)]
        allowlist: PathBuf,
        /// Socket file mode (octal).
        #[arg(long, default_value = "660")]
        socket_mode: String,
        /// Allow running as a user the allowlist names as a client (debug
        /// builds only: it gives up the separation from the workspace user).
        #[cfg(debug_assertions)]
        #[arg(long, hide = true)]
        same_user_for_testing: bool,
    },
    /// Locked or unlocked, and whether the store answers.
    Status,
    /// Unlock with the operational account's master password (read from
    /// the terminal, not echoed). Run as the operator's own OS user, from
    /// the root-owned copy of this binary, by absolute path.
    Unlock {
        /// The broker's allowlist (to check this user is its operator).
        #[arg(long, default_value = DEFAULT_ALLOWLIST)]
        allowlist: PathBuf,
    },
    /// Forget the unlocked account.
    Lock,
    /// Check whether the broker is locked with a waiting consumer and, once
    /// per locked period, record the "what needs you" item and queue the
    /// WhatsApp alert (the reminders tick runs this every minute).
    AlertCheck,
    /// Log in for a reference and merge the storage state into the shared
    /// file the session browsers load (ADR-022).
    Login {
        reference: String,
        #[arg(long)]
        storage_state: Option<PathBuf>,
    },
}

pub const DEFAULT_ALLOWLIST: &str = "/etc/nucleus-broker/allowlist.toml";

pub async fn run(args: Vec<std::ffi::OsString>) -> Result<()> {
    let cli = Cli::parse_from(args);
    let socket = cli.socket.clone().unwrap_or_else(crate::instance::broker_socket_of_this_process);
    crate::credential_scan::quiet_panics();
    match cli.cmd {
        #[cfg(debug_assertions)]
        Cmd::Serve { allowlist, socket_mode, same_user_for_testing } => {
            serve(&socket, &allowlist, &socket_mode, same_user_for_testing).await
        }
        #[cfg(not(debug_assertions))]
        Cmd::Serve { allowlist, socket_mode } => serve(&socket, &allowlist, &socket_mode, false).await,
        Cmd::Status => {
            let r = broker::client::request(&socket, &OutRequest::Status).await?;
            match r.state {
                Some(s) => println!(
                    "{}; store {}; {} requests refused while locked; {} failed unlocks since start{}",
                    if s.unlocked { "unlocked" } else { "locked" },
                    if s.store_reachable { "reachable" } else { "UNREACHABLE" },
                    s.refused_while_locked,
                    s.failed_unlocks,
                    if s.unlock_blocked_secs > 0 { format!("; unlock blocked for {} s", s.unlock_blocked_secs) } else { String::new() }
                ),
                None => bail!("{}", refusal(&r)),
            }
            Ok(())
        }
        Cmd::Unlock { allowlist } => {
            let exe = std::env::current_exe().context("reading this program's path")?;
            // SAFETY: getuid has no failure mode.
            let me = unsafe { libc::getuid() };
            let broker_uid = unlock_preflight(&exe, me, &allowlist, &socket)?;
            // The check again on the connection that carries the password.
            let master = read_hidden("Operational account master password: ")?;
            let r = broker::client::request_to_broker(&socket, broker_uid, &OutRequest::Unlock { master: master.expose() }).await;
            drop(master);
            let r = r?;
            if !r.ok {
                bail!("{}", refusal(&r));
            }
            println!("unlocked");
            Ok(())
        }
        Cmd::AlertCheck => {
            let root = crate::config::Settings::load().context("loading settings")?.workspace_root()?;
            match broker::alert::check(&root, &socket).await? {
                None => println!("no broker socket at {}", socket.display()),
                Some(c) => println!(
                    "{}{}{} closed",
                    c.opened.map(|n| format!("item #{n} opened; ")).unwrap_or_default(),
                    c.alerted.map(|n| format!("alert queued (outbound #{n}); ")).unwrap_or_default(),
                    c.closed
                ),
            }
            Ok(())
        }
        Cmd::Lock => {
            // The broker refuses everyone but the operator's OS user and the
            // dashboard's own user; the socket's owner is checked first.
            let uid = broker::client::broker_uid(&socket)?;
            let r = broker::client::request_to_broker(&socket, uid, &OutRequest::Lock).await?;
            if !r.ok {
                bail!("{}", refusal(&r));
            }
            println!("locked");
            Ok(())
        }
        Cmd::Login { reference, storage_state } => {
            let mut r = gated_request(&socket, &OutRequest::Login { reference: &reference, limit_ms: None }, false).await?;
            if let (Some("needs_operator"), Some(step)) = (r.error.as_deref(), r.step.clone()) {
                // ADR-045 §6: the broker holds the page; the operator finishes
                // the step in the dashboard's live login view and the login
                // continues from there. The request is routed like an
                // ADR-040 approval: this session's chat first (WhatsApp after
                // the chat minutes), or WhatsApp at once for background work.
                record_operator_step(true).await;
                let settings = crate::config::Settings::load().ok();
                // The workspace even when the settings do not load, so the
                // operator can still be told (review M4).
                let ws = match &settings {
                    Some(s) => s.workspace_root().ok(),
                    None => std::env::var_os("NUCLEUS_WORKSPACE_ROOT")
                        .and_then(|r| crate::config::resolve_workspace_root(std::path::Path::new(&r), None).ok()),
                };
                // The live view is served by the logins dashboard (its own
                // OS user, `NUCLEUS_LOGINS_PUBLIC_URL`); without it, the
                // workspace dashboard's logins page. The link comes from the
                // workspace's `.env`, never from this process's environment,
                // which the calling session sets (review H2).
                let public_url = ws.as_deref().and_then(crate::config::logins_url_of);
                let minutes = settings.as_ref().map(|s| s.approvals.chat_whatsapp_after_minutes).unwrap_or(10);
                let route = match &ws {
                    Some(ws) => match crate::approvals::hook::CallerContext::detect(ws).await {
                        Ok(c) => c.route,
                        Err(_) => crate::approvals::Route::Background,
                    },
                    None => crate::approvals::Route::Background,
                };
                let announced = match &ws {
                    Some(ws) => broker::steps::announce(ws, &step, route, minutes).await,
                    None => Err(anyhow::anyhow!("no workspace (the settings did not load and NUCLEUS_WORKSPACE_ROOT is not usable)")),
                };
                match announced {
                    Ok(broker::steps::Announced::Recorded(_)) => {}
                    Ok(broker::steps::Announced::FellBack { error, .. }) => {
                        eprintln!("recording the login step failed ({error}); the operator was told on WhatsApp at once");
                    }
                    Err(e) if route == crate::approvals::Route::Background => {
                        // Nobody would learn of this step: end the login
                        // instead of waiting unseen (fail closed).
                        anyhow::bail!(
                            "the login for {reference} needs the operator at a second step, and the operator could not be \
                             told ({e:#}); the login is ended"
                        );
                    }
                    Err(e) => eprintln!("recording the login step for the operator's WhatsApp notice failed: {e:#}"),
                }
                eprintln!("{}", broker::steps::session_text(route, &reference, minutes, public_url.as_deref(), &step));
                let outcome = gated_request(&socket, &OutRequest::LoginContinue { step: &step }, true).await;
                if let Some(ws) = &ws {
                    let reason = match &outcome {
                        Ok(o) if o.storage_state.is_some() => "logged_in".to_string(),
                        Ok(o) => o.error.clone().unwrap_or_else(|| "ended".into()),
                        Err(_) => "client_error".into(),
                    };
                    if let Err(e) = broker::steps::finish(ws, &step, &reason).await {
                        eprintln!("recording the end of the login step failed: {e:#}");
                    }
                }
                r = outcome?;
            }
            if r.error.as_deref() == Some("locked") {
                // ADR-045 §4: the wait becomes a "what needs you" item and
                // one WhatsApp alert per locked period.
                let root = crate::config::Settings::load().and_then(|s| s.workspace_root());
                if let Err(e) = async { broker::alert::check(&root?, &socket).await }.await {
                    tracing::warn!(target: "nucleus::broker", "locked-broker alert: {e:#}");
                }
            }
            let (Some(state), Some(origins)) = (r.storage_state.clone(), r.origins.clone()) else {
                if r.error.as_deref() == Some("needs_operator") {
                    record_operator_step(true).await;
                }
                bail!("{}", refusal(&r));
            };
            record_operator_step(false).await;
            let origins = origins
                .iter()
                .map(|o| broker::origin::HttpsOrigin::parse(o).map_err(|e| anyhow::anyhow!(e)))
                .collect::<Result<Vec<_>>>()?;
            let path = storage_state.unwrap_or_else(|| crate::config::expand_home("~/.nucleus/playwright-storage.json"));
            broker::storage_state::merge_into_file(&path, state, &origins)?;
            println!(
                "logged in for {reference}; storage state for {} merged into {}",
                origins.iter().map(|o| o.serialize()).collect::<Vec<_>>().join(", "),
                path.display()
            );
            Ok(())
        }
    }
}

/// The chore-state key of the ADR-046 login item: the time the last login
/// stopped at a step only the operator can do; empty once a login succeeds.
pub const OPERATOR_STEP_KEY: &str = "broker:operator-step";

/// Record (or clear) that a login waits for the operator's own step, for the
/// "what needs you" list (ADR-046). Best effort: without a loadable workspace
/// the login's own outcome is unchanged and nothing is recorded.
async fn record_operator_step(waiting: bool) {
    let Some(ws) = crate::config::Settings::load().ok().and_then(|s| s.workspace_root().ok()) else {
        eprintln!("the workspace settings did not load; the \"what needs you\" list is not updated");
        return;
    };
    let value = if waiting { crate::timestamp::now() } else { String::new() };
    if let Err(e) = crate::chore_state::set_watermark(&ws, OPERATOR_STEP_KEY, &value).await {
        eprintln!("recording the login step for the \"what needs you\" list failed: {e:#}");
    }
}

/// Everything the unlock checks before it prompts for the master password
/// (review M2). Returns the broker's uid.
///
/// - This program (`exe`) and every directory above it are owned by root
///   and not writable by others: the root-owned copy, not
///   `target/release/nucleus` or a copy the workspace user can rebuild.
/// - The allowlist is protected the same way (root or the broker's user),
///   and `uid` is its operator and not one of its clients: the password is
///   typed in a terminal of the operator's own OS user, whose shell setup
///   the workspace user cannot write.
/// - The socket belongs to the broker's own user ([`broker::client::broker_uid`]).
pub fn unlock_preflight(exe: &std::path::Path, uid: u32, allowlist: &std::path::Path, socket: &std::path::Path) -> Result<u32> {
    let exe = std::fs::canonicalize(exe).with_context(|| format!("reading {}", exe.display()))?;
    broker::allowlist::check_protected_path(&exe, &[0]).with_context(|| {
        "the unlock runs only from the root-owned copy of nucleus, by absolute path (for example /usr/local/libexec/nucleus/nucleus broker unlock)"
    })?;
    let broker_uid = broker::client::broker_uid(socket)?;
    let list = broker::allowlist::Allowlist::load(allowlist, &[0, broker_uid])?;
    if uid != list.operator_uid || list.client_uids.contains(&uid) {
        bail!("uid {uid} is not the broker's operator user; unlock from a terminal of the operator's own OS user");
    }
    Ok(broker_uid)
}

fn refusal(r: &broker::protocol::Response) -> String {
    format!(
        "the broker refused: {} ({})",
        r.error.as_deref().unwrap_or("unknown"),
        r.message.as_deref().unwrap_or("")
    )
}

async fn serve(socket: &std::path::Path, allowlist: &std::path::Path, mode: &str, same_user: bool) -> Result<()> {
    broker::harden::harden()?;
    // SAFETY: getuid has no failure mode.
    let me = unsafe { libc::geteuid() };
    if me == 0 {
        bail!("the broker must not run as root; run it as its own user");
    }
    let list = broker::allowlist::Allowlist::load(allowlist, &[0, me])?;
    if !same_user && (list.client_uids.contains(&me) || list.operator_uid == me) {
        bail!("the broker runs as uid {me}, which the allowlist names as a client; it needs its own OS user");
    }
    if list.values.iter().any(|v| v.consumer_uid == me) {
        bail!("the broker runs as uid {me}, which the allowlist names as a value consumer; it needs its own OS user");
    }
    let mode = u32::from_str_radix(mode, 8).context("--socket-mode is octal")?;
    let listener = broker::server::bind(socket, mode)?;
    // The allowlist's [store] and [browser] sections choose the real
    // adapter and browser; without them the broker refuses every secret
    // verb (store unreachable) or fails every login.
    let store: Arc<dyn broker::store::SecretStore> = match &list.store {
        Some(cfg) => Arc::new(broker::vaultwarden::Vaultwarden::new(cfg, &[0, me])?),
        None => Arc::new(broker::store::NotBuiltStore),
    };
    let browser: Arc<dyn broker::browser::LoginBrowser> = match &list.browser {
        Some(cfg) => Arc::new(broker::chrome::ChromeBrowser::new(cfg.executable.clone(), &[0, me])?),
        None => Arc::new(broker::browser::NotBuiltBrowser),
    };
    let b = Arc::new(broker::service::Broker::new(store, browser, list, vec![0, me]));
    tracing::info!(target: "nucleus::broker", socket = %socket.display(), "broker started, locked");
    broker::server::serve(listener, b, Arc::new(broker::peer::SystemProcessInfo)).await
}

/// Read a line from the controlling terminal with echo off, byte by byte
/// into a buffer reserved up front and zeroed on drop (no intermediate
/// reader buffer keeps a copy).
fn read_hidden(prompt: &str) -> Result<broker::secret::Secret> {
    use std::io::{Read, Write};
    use std::os::fd::AsRawFd;
    let tty = std::fs::OpenOptions::new().read(true).write(true).open("/dev/tty").context("opening the terminal")?;
    let fd = tty.as_raw_fd();
    // SAFETY: termios calls on an open terminal descriptor with a zeroed struct.
    let mut term: libc::termios = unsafe { std::mem::zeroed() };
    if unsafe { libc::tcgetattr(fd, &mut term) } != 0 {
        bail!("the unlock needs a terminal");
    }
    let saved = term;
    term.c_lflag &= !libc::ECHO;
    unsafe { libc::tcsetattr(fd, libc::TCSANOW, &term) };
    let mut out = &tty;
    let _ = write!(out, "{prompt}");
    let _ = out.flush();
    const MAX: usize = 4096;
    let mut line = zeroize::Zeroizing::new(String::with_capacity(MAX));
    let mut bytes = zeroize::Zeroizing::new(Vec::with_capacity(MAX));
    let mut one = [0u8; 1];
    let read: std::io::Result<()> = (|| {
        let mut r = &tty;
        while bytes.len() < MAX {
            if r.read(&mut one)? == 0 || one[0] == b'\n' {
                break;
            }
            bytes.push(one[0]);
        }
        Ok(())
    })();
    zeroize::Zeroize::zeroize(&mut one);
    unsafe { libc::tcsetattr(fd, libc::TCSANOW, &saved) };
    let _ = writeln!(out);
    read?;
    if bytes.last() == Some(&b'\r') {
        bytes.pop();
    }
    line.push_str(std::str::from_utf8(&bytes).context("the password is not UTF-8")?);
    if line.is_empty() {
        bail!("empty password");
    }
    Ok(broker::secret::Secret::new(std::mem::take(&mut *line)))
}

/// Package S3, Q4 (i): a request to the login broker from the workspace
/// side takes a permit immediately before it. A login takes `[swarm]
/// act_max` and runs at most that long. A continued login (`held`) waits in
/// the broker for the operator's step: the held step is not counted, so it
/// takes a permit with maximum 0 (this node is primary now) and keeps no
/// limit of its own beyond the broker's. The workspace comes from the
/// settings or `NUCLEUS_WORKSPACE_ROOT`; without one the gate cannot be
/// read and the request is refused.
async fn gated_request(socket: &std::path::Path, req: &OutRequest<'_>, held: bool) -> Result<broker::protocol::Response> {
    let ws = crate::config::Settings::load()
        .ok()
        .and_then(|s| s.workspace_root().ok())
        .or_else(|| std::env::var_os("NUCLEUS_WORKSPACE_ROOT").and_then(|r| crate::config::resolve_workspace_root(std::path::Path::new(&r), None).ok()))
        .context("no workspace: the send gate cannot be read, so the broker is not asked")?;
    gated_request_in(&ws, socket, req, held).await
}

/// [`gated_request`] for the workspace `ws`.
async fn gated_request_in(ws: &std::path::Path, socket: &std::path::Path, req: &OutRequest<'_>, held: bool) -> Result<broker::protocol::Response> {
    let ws = ws.to_path_buf();
    if held {
        let _permit = crate::swarm::gate::act(&ws, &crate::swarm::gate::Action { kind: crate::swarm::gate::ActionKind::BrokerRequest, max: std::time::Duration::ZERO })?;
        return broker::client::request(socket, req).await;
    }
    let max = crate::config::load_swarm(&ws).ok().and_then(|(c, _, _)| c.timing().ok()).map(|t| t.act_max).unwrap_or(std::time::Duration::from_secs(40));
    let permit = crate::swarm::gate::act(&ws, &crate::swarm::gate::Action { kind: crate::swarm::gate::ActionKind::BrokerRequest, max })?;
    // S3-07: a login carries the permit's maximum; the broker stops it there.
    let with_limit;
    let req = match req {
        OutRequest::Login { reference, .. } => {
            with_limit = OutRequest::Login { reference, limit_ms: Some(permit.max().as_millis() as u64) };
            &with_limit
        }
        other => other,
    };
    tokio::time::timeout(permit.max(), broker::client::request(socket, req))
        .await
        .context("the broker did not answer within the request's limit")?
}

#[cfg(test)]
mod gate_tests {
    use super::*;
    use crate::swarm::test_support::{waits_code, ws, Gate, PRIMARY};

    /// Package S3, Q4 (i): a broker request takes its permit before the
    /// socket is opened (a login: act_max; a held continuation: maximum 0).
    #[tokio::test]
    async fn a_broker_request_takes_its_permit_before_the_socket_opens() {
        tokio::time::timeout(std::time::Duration::from_secs(30), async {
            let sock = std::path::Path::new("/nonexistent-dir/broker.sock");
            for held in [false, true] {
                let e = gated_request_in(ws(Gate::NotPrimary).path(), sock, &OutRequest::Status, held).await.unwrap_err();
                assert_eq!(waits_code(&e), Some("names-other"));
            }
            for g in [Gate::Off, PRIMARY] {
                let e = gated_request_in(ws(g).path(), sock, &OutRequest::Status, false).await.unwrap_err();
                assert!(waits_code(&e).is_none() && format!("{e:#}").contains("connecting"), "{g:?}: past the gate: {e:#}");
            }
        })
        .await
        .unwrap();
    }
}
