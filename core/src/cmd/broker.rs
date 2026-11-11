//! `nucleus broker` — the login broker of ADR-045 and its client.
//!
//!   nucleus broker serve --allowlist <file> [--socket <path>]   (as the broker's OS user)
//!   nucleus broker status | unlock | lock                        (operator terminal)
//!   nucleus broker login <reference> [--storage-state <file>]
//!
//! There is no `value` subcommand: registered code paths call
//! `nucleus_core::broker::client::value` in their own process, and no
//! command prints a value.
//!
//! In this build `serve` runs with stores that report "unreachable" (the
//! Vaultwarden adapter and the broker's browser are not built), so it
//! refuses every secret verb.

use crate::broker::{self, protocol::OutRequest};
use anyhow::{Context, Result, bail};
use clap::{Parser, Subcommand};
use std::path::PathBuf;
use std::sync::Arc;

#[derive(Parser)]
#[command(name = "broker", about = "Login broker (ADR-045): logs in inside its own browser, hands back storage state")]
struct Cli {
    /// Broker socket.
    #[arg(long, global = true, default_value = broker::client::DEFAULT_SOCKET)]
    socket: PathBuf,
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
        /// Allow running as a user the allowlist names as a client (tests
        /// only: it gives up the separation from the workspace user).
        #[arg(long, hide = true)]
        same_user_for_testing: bool,
    },
    /// Locked or unlocked, and whether the store answers.
    Status,
    /// Unlock with the operational account's master password (read from
    /// the terminal, not echoed).
    Unlock,
    /// Forget the unlocked account.
    Lock,
    /// Log in for a reference and merge the storage state into the shared
    /// file the session browsers load (ADR-022).
    Login {
        reference: String,
        #[arg(long)]
        storage_state: Option<PathBuf>,
    },
}

pub async fn run(args: Vec<std::ffi::OsString>) -> Result<()> {
    let cli = Cli::parse_from(args);
    match cli.cmd {
        Cmd::Serve { allowlist, socket_mode, same_user_for_testing } => {
            serve(&cli.socket, &allowlist, &socket_mode, same_user_for_testing).await
        }
        Cmd::Status => {
            let r = broker::client::request(&cli.socket, &OutRequest::Status).await?;
            match r.state {
                Some(s) => println!(
                    "{}; store {}; {} requests refused while locked",
                    if s.unlocked { "unlocked" } else { "locked" },
                    if s.store_reachable { "reachable" } else { "UNREACHABLE" },
                    s.refused_while_locked
                ),
                None => bail!("{}", refusal(&r)),
            }
            Ok(())
        }
        Cmd::Unlock => {
            let master = read_hidden("Operational account master password: ")?;
            let r = broker::client::request(&cli.socket, &OutRequest::Unlock { master: master.expose() }).await?;
            drop(master);
            if !r.ok {
                bail!("{}", refusal(&r));
            }
            println!("unlocked");
            Ok(())
        }
        Cmd::Lock => {
            let r = broker::client::request(&cli.socket, &OutRequest::Lock).await?;
            if !r.ok {
                bail!("{}", refusal(&r));
            }
            println!("locked");
            Ok(())
        }
        Cmd::Login { reference, storage_state } => {
            let r = broker::client::request(&cli.socket, &OutRequest::Login { reference: &reference }).await?;
            let (Some(state), Some(origins)) = (r.storage_state.clone(), r.origins.clone()) else {
                bail!("{}", refusal(&r));
            };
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
    let mode = u32::from_str_radix(mode, 8).context("--socket-mode is octal")?;
    let listener = broker::server::bind(socket, mode)?;
    let b = Arc::new(broker::service::Broker::new(
        Arc::new(broker::store::NotBuiltStore),
        Arc::new(broker::browser::NotBuiltBrowser),
        list,
        vec![0, me],
    ));
    tracing::info!(target: "nucleus::broker", socket = %socket.display(), "broker started, locked");
    broker::server::serve(listener, b, Arc::new(broker::peer::SystemProcessInfo)).await
}

/// Read a line from the controlling terminal with echo off.
fn read_hidden(prompt: &str) -> Result<broker::secret::Secret> {
    use std::io::{BufRead, Write};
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
    let mut line = zeroize::Zeroizing::new(String::new());
    let read = std::io::BufReader::new(&tty).read_line(&mut line);
    unsafe { libc::tcsetattr(fd, libc::TCSANOW, &saved) };
    let _ = writeln!(out);
    read?;
    let v = line.trim_end_matches(['\n', '\r']).to_string();
    if v.is_empty() {
        bail!("empty password");
    }
    Ok(broker::secret::Secret::new(v))
}
