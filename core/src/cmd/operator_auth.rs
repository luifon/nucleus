//! Setup and recovery of dashboard operator authentication.

use crate::operator_auth as route;
use crate::{operator_auth, proc_tree};
use anyhow::{Context, Result, bail};
use clap::{Parser, Subcommand};
use std::path::Path;

#[derive(Parser)]
#[command(name = "operator-auth")]
struct Cli {
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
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
}

/// Only a terminal of the operator: no Claude session among the ancestors.
async fn require_terminal(what: &str) -> Result<()> {
    let origin = tokio::task::spawn_blocking(proc_tree::origin).await?;
    match origin {
        proc_tree::Origin::Terminal => Ok(()),
        other => bail!("{what} runs only in the operator's terminal (caller: {other:?})"),
    }
}

/// The workspace of the TOTP commands: `NUCLEUS_WORKSPACE_ROOT` (after
/// reading `.env` in the current folder), an absolute folder.
fn totp_workspace() -> Result<std::path::PathBuf> {
    let _ = dotenvy::dotenv();
    let ws = std::env::var_os("NUCLEUS_WORKSPACE_ROOT")
        .filter(|v| !v.is_empty())
        .map(std::path::PathBuf::from)
        .context("NUCLEUS_WORKSPACE_ROOT is not set")?;
    if !ws.is_absolute() || !ws.is_dir() {
        bail!(
            "NUCLEUS_WORKSPACE_ROOT must be an absolute folder, got {}",
            ws.display()
        );
    }
    Ok(ws)
}

/// `totp-setup` and `totp-unlock`, from `[operator_auth]`.
async fn totp_command(cmd: Cmd, ws: &Path, cfg: &crate::config::OperatorAuthConfig) -> Result<()> {
    match cmd {
        Cmd::TotpSetup { force } => {
            let path = operator_auth::totp::expand(&cfg.totp_secret_file);
            if force && path.exists() {
                // Replacing the secret needs a code from the current one.
                require_operator(ws, cfg, "operator-auth totp-setup --force").await?;
            } else {
                require_terminal("operator-auth totp-setup").await?;
            }
            if path.starts_with(ws) {
                bail!(
                    "the TOTP secret file must be outside the workspace ({})",
                    path.display()
                );
            }
            let secret = operator_auth::totp::write_new_secret(&path, force)?;
            println!("TOTP secret written to {} (mode 600).", path.display());
            println!(
                "Add it to an authenticator app with this URI, then set [operator_auth] confirmation = \"totp\":"
            );
            println!("{}", operator_auth::totp::otpauth_uri(&secret));
            Ok(())
        }
        Cmd::LockDevices => {
            require_terminal("operator-auth lock-devices").await?;
            let e = operator_auth::device::lock_all(&cfg.totp_secret_file)?;
            println!(
                "every dashboard device is locked (epoch {e}); each one unlocks again with a code or a passkey"
            );
            Ok(())
        }
        Cmd::TotpUnlock => {
            require_terminal("operator-auth totp-unlock").await?;
            operator_auth::totp::clear_lock(&operator_auth::totp::expand(&cfg.totp_secret_file))?;
            println!("code checks are unlocked");
            Ok(())
        }
        _ => unreachable!("only the TOTP commands"),
    }
}

async fn require_operator(
    ws: &Path,
    cfg: &crate::config::OperatorAuthConfig,
    what: &str,
) -> Result<()> {
    require_terminal(what).await?;
    let path = operator_auth::totp::expand(&cfg.totp_secret_file);
    if !path.exists() {
        bail!(
            "{what} needs a TOTP code from the operator, and no TOTP secret is set up ({}). Run `nucleus operator-auth totp-setup` first.",
            path.display()
        );
    }
    let code = read_code_from_tty(what)?;
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)?
        .as_secs();
    match operator_auth::totp::check_code(&path, &code, now)? {
        operator_auth::totp::CodeCheck::Accepted => Ok(()),
        operator_auth::totp::CodeCheck::Wrong => {
            bail!("the code is not valid (or was used already)")
        }
        operator_auth::totp::CodeCheck::Locked { .. } => {
            bail!("too many wrong codes; code checks are locked for now")
        }
        operator_auth::totp::CodeCheck::HardLocked => {
            bail!("code checks are locked; run `nucleus operator-auth totp-unlock`")
        }
        operator_auth::totp::CodeCheck::LockedNow {
            until,
            lockout,
            hard,
        } => {
            let _ = route::notify_operator(
                ws,
                &route::lockout_text("terminal", lockout, hard, until),
                &format!("operator-auth:lockout:terminal:{lockout}:{until}"),
            )
            .await;
            bail!("the code is not valid; too many wrong codes, code checks are locked")
        }
    }
}

/// Queue a passkey notice to the operator's DM before the change; a notice
/// that cannot be queued stops the change (fail closed).
async fn passkey_notice(ws: &Path, body: &str, what: &str) -> Result<()> {
    let key = format!(
        "operator-auth:passkey-{what}:{}",
        operator_auth::random_hex(8)?
    );
    route::notify_operator(ws, body, &key).await.context(
        "the WhatsApp notice of this passkey change could not be queued, so nothing was changed",
    )
}

/// A code typed on the controlling terminal (never from arguments or a pipe).
fn read_code_from_tty(what: &str) -> Result<String> {
    use std::io::{BufRead, Write};
    let tty = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open("/dev/tty")
        .context("opening the terminal (/dev/tty)")?;
    let mut w = tty.try_clone()?;
    write!(w, "{what}: TOTP code from your authenticator: ")?;
    w.flush()?;
    let mut line = String::new();
    std::io::BufReader::new(tty).read_line(&mut line)?;
    Ok(line.trim().to_string())
}

pub async fn run(args: Vec<std::ffi::OsString>) -> Result<()> {
    let cli = Cli::parse_from(args);
    let ws = totp_workspace()?;
    let cfg = &crate::config::load_operator_auth(&ws)?;
    match cli.cmd {
        Cmd::PasskeyEnroll => {
            // Review H1: no trust on first use. A TOTP secret must exist and
            // a current code be typed here; the operator is told on WhatsApp
            // before the code is printed.
            require_terminal("operator-auth passkey-enroll").await?;
            operator_auth::passkey::totp_secret_ready(cfg)?;
            let rp = operator_auth::passkey::RelyingParty::from_config(cfg)?;
            require_operator(&ws, cfg, "operator-auth passkey-enroll").await?;
            let store = operator_auth::passkey::Store::from_config(cfg);
            if !cfg
                .confirmation
                .split([',', '+', ' '])
                .any(|m| m.trim() == "passkey")
            {
                println!(
                    "Note: [operator_auth] confirmation is {:?}; add \"passkey\" before a passkey can confirm.",
                    cfg.confirmation
                );
            }
            passkey_notice(&ws, operator_auth::passkey::ENROLL_OPENED_TEXT, "enroll").await?;
            let now = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)?
                .as_secs();
            let code = operator_auth::passkey::start_enrollment(&store, now)?;
            println!(
                "Enrollment code (single use, valid {} minutes): {code}",
                operator_auth::passkey::ENROLL_MINUTES
            );
            println!(
                "Open {}/operator, choose \"register a passkey\" and enter the code.",
                rp.origin
            );
            Ok(())
        }
        Cmd::PasskeyList => {
            let file = operator_auth::passkey::Store::from_config(cfg).read()?;
            if file.credentials.is_empty() {
                println!("no passkeys registered");
            }
            for c in &file.credentials {
                println!(
                    "{}  {:<20} {:<5} rp {}  counter {}  added {}  last used {}",
                    &c.id[..c.id.len().min(12)],
                    c.label,
                    operator_auth::passkey::alg_name(c),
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
            require_terminal("operator-auth passkey-remove").await?;
            operator_auth::passkey::totp_secret_ready(cfg)?;
            require_operator(&ws, cfg, "operator-auth passkey-remove").await?;
            let store = operator_auth::passkey::Store::from_config(cfg);
            operator_auth::passkey::find(&store.read()?, &which)?;
            passkey_notice(&ws, operator_auth::passkey::PASSKEY_REMOVED_TEXT, "remove").await?;
            let c = operator_auth::passkey::remove(&store, &which)?;
            println!("removed passkey {:?} ({})", c.label, c.id);
            Ok(())
        }
        cmd => totp_command(cmd, &ws, cfg).await,
    }
}
