//! `whatsapp-send` — put a text message for the operator's WhatsApp DM on
//! the bot's outbound queue (ADR-033). The running bot sends it, through
//! the same target policy and secret filter as every other queued text.
//!
//! For scheduled jobs and the operator's own scripts: the target is always
//! the operator's DM (the first `WHATSAPP_ALLOWED_DM_JIDS` entry), never a
//! group or another chat.
//!
//! Examples:
//!   whatsapp-send --source study-report --text "…"
//!   some-report | whatsapp-send --source study-report

use anyhow::{Context, Result, bail};
use clap::Parser;
use std::io::Read;
use std::path::PathBuf;

use crate::caller::{self, Caller, Role};

/// The largest body accepted. A WhatsApp text can be longer, but a queued
/// text this long is a mistake of the caller, not a report.
const MAX_BODY_CHARS: usize = 8000;

#[derive(Parser)]
#[command(
    name = "whatsapp-send",
    about = "Queue a text message for the operator's WhatsApp DM (sent by the running bot)"
)]
struct Cli {
    /// Who queues the message: a short label stored with the queue row
    /// (letters, digits, `-`, `_`, `.`).
    #[arg(long)]
    source: String,
    /// Message text. Without it the text is read from standard input.
    #[arg(long)]
    text: Option<String>,
    /// Workspace root (defaults to `NUCLEUS_WORKSPACE_ROOT` from settings).
    #[arg(long)]
    workspace_root: Option<PathBuf>,
}

/// Refusal reason for `caller`, or `None` when it may queue a message.
///
/// The operator (a terminal or a session he started) and a detached process
/// (a launchd or systemd job) may. A Nucleus session may not: its reply is
/// sent by the bot, and a worker's result is delivered by the task ledger.
/// A detached process is allowed although a session could detach a child
/// to reach this path: the target is fixed to the operator's own DM, so the
/// most such a child can do is send the operator a message, which the chat
/// session can do already in its reply.
pub fn refusal(caller: &Caller) -> Option<String> {
    match &caller.role {
        Role::Operator | Role::Detached => None,
        Role::Worker { .. } => Some(
            "this is a background task worker session. Workers do not send messages; the task result is delivered automatically"
                .into(),
        ),
        Role::Chat { .. } | Role::UnscopedChat => {
            Some("a WhatsApp chat session may not queue messages; its reply is sent by the bot".into())
        }
        Role::Session { kind } => {
            Some(format!("a Nucleus {kind} session may not send WhatsApp messages directly"))
        }
        Role::Unknown(reason) => Some(format!("the caller cannot be identified: {reason}")),
    }
}

fn valid_source(source: &str) -> bool {
    !source.is_empty()
        && source.len() <= 64
        && source.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
}

/// The body to queue: trailing whitespace removed; refused when empty or
/// longer than [`MAX_BODY_CHARS`].
pub fn body_of(text: &str) -> Result<String> {
    let body = text.trim_end().trim_start_matches('\n').to_string();
    if body.trim().is_empty() {
        bail!("the message is empty; nothing was queued");
    }
    let chars = body.chars().count();
    if chars > MAX_BODY_CHARS {
        bail!("the message has {chars} characters, more than {MAX_BODY_CHARS}; nothing was queued");
    }
    Ok(body)
}

/// Entry point for the `nucleus whatsapp-send` subcommand. `args` is the
/// full argv for the subcommand, argv[0] included.
pub async fn run(args: Vec<std::ffi::OsString>) -> Result<()> {
    let cli = Cli::parse_from(args);
    if !valid_source(&cli.source) {
        bail!("--source must be 1 to 64 letters, digits, '-', '_' or '.'");
    }
    let settings = crate::config::Settings::load().context("loading settings")?;
    let workspace_root = match cli.workspace_root {
        Some(p) => p,
        None => settings.workspace_root()?,
    };

    let caller = caller::detect(&workspace_root).await?;
    if let Some(reason) = refusal(&caller) {
        bail!("whatsapp-send: refused — {reason} (ADR-033)");
    }

    let text = match cli.text {
        Some(t) => t,
        None => {
            let mut s = String::new();
            std::io::stdin().read_to_string(&mut s).context("reading the message from standard input")?;
            s
        }
    };
    let body = body_of(&text)?;

    let Some(target) = crate::whatsapp_queue::operator_dm_target() else {
        bail!("WHATSAPP_ALLOWED_DM_JIDS is not set; the operator's DM is unknown, nothing was queued");
    };
    let pool = crate::whatsapp_queue::open(&workspace_root).await?;
    let id = crate::whatsapp_queue::enqueue_text(&pool, &target, &body, &cli.source).await?;
    println!("queued as outbound message {id}");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn with(role: Role) -> Caller {
        Caller { role, ..Caller::operator() }
    }

    #[test]
    fn operator_and_detached_may_queue() {
        assert!(refusal(&with(Role::Operator)).is_none());
        assert!(refusal(&with(Role::Detached)).is_none());
    }

    #[test]
    fn nucleus_sessions_and_unknown_callers_are_refused() {
        for role in [
            Role::Worker { task_id: None },
            Role::Chat { origin: "whatsapp".into(), chat: "dm".into() },
            Role::UnscopedChat,
            Role::Session { kind: "other".into() },
            Role::Unknown("no process table".into()),
        ] {
            assert!(refusal(&with(role.clone())).is_some(), "{role:?} must be refused");
        }
    }

    #[test]
    fn source_labels() {
        assert!(valid_source("study-report"));
        assert!(valid_source("a.b_c-1"));
        assert!(!valid_source(""));
        assert!(!valid_source("two words"));
        assert!(!valid_source(&"x".repeat(65)));
    }

    #[test]
    fn body_rules() {
        assert_eq!(body_of("line one\nline two\n\n").unwrap(), "line one\nline two");
        assert!(body_of("  \n\t").is_err());
        assert!(body_of(&"x".repeat(MAX_BODY_CHARS + 1)).is_err());
        assert!(body_of(&"x".repeat(MAX_BODY_CHARS)).is_ok());
    }
}
