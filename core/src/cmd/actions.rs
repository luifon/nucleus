//! `nucleus actions` — Nucleus's own actions from its stores (ADR-044).
//!
//!   nucleus actions list [--hours N] [--chat <jid>]
//!   nucleus actions check --turn-started <rfc3339> [--chat <jid>]   # reply on stdin
//!
//! `list` prints the code-built action list that the ADR-025 summary turn
//! and the WhatsApp sessions' start text receive. `check` prints, as JSON,
//! what the stores say about each statement of a done action in the reply
//! read from stdin. The WhatsApp bot runs both; they read the stores
//! read-only and print no message bodies.
//!
//! Who may read what is decided from the process tree
//! ([`crate::caller`]), as for `nucleus tasks`, never from a flag:
//!
//! - **The operator** (a terminal, a Claude Code session he started) and a
//!   **detached process** (the WhatsApp bot, started by launchd, which
//!   chooses the scope per chat): everything, or one chat with `--chat`.
//! - **A WhatsApp DM chat session with a task scope**: only its own chat
//!   (the messages queued to it, the tasks it started). `--chat` naming
//!   another chat is refused.
//! - **A chat session without a scope** (the group session, a revoked
//!   one), **a task worker**, **any other Nucleus session** and **an
//!   unidentified caller**: refused. None of them may read the operator's
//!   tasks today (`tasks list` refuses them), and the list holds task
//!   titles.
//!
//! As for the tasks CLI, these checks are not isolation (ADR-033).

use crate::caller::{self, Caller, Role};
use crate::checked_output::{self, actions, ListScope};
use anyhow::{bail, Context, Result};
use clap::{Parser, Subcommand};
use std::io::Read;

#[derive(Parser)]
#[command(name = "actions", about = "Nucleus's own actions from its stores (ADR-044)")]
struct Cli {
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Print the action list.
    List {
        /// Hours back (default: [checked_output] list_hours).
        #[arg(long)]
        hours: Option<u32>,
        /// Only this WhatsApp chat's actions (a group, a contact's DM).
        #[arg(long)]
        chat: Option<String>,
    },
    /// Check the action statements of the reply on stdin; prints JSON.
    Check {
        /// When the turn that wrote the reply started (RFC 3339).
        #[arg(long)]
        turn_started: String,
        /// Only this WhatsApp chat's actions (a group, a contact's DM).
        #[arg(long)]
        chat: Option<String>,
    },
}

/// The scope `caller` may read, given the `--chat` it asked for (pure;
/// tested below).
fn authorize(caller: &Caller, chat: Option<String>) -> Result<ListScope> {
    match &caller.role {
        Role::Operator | Role::Detached => Ok(match chat {
            Some(c) => ListScope::WhatsappChat(c),
            None => ListScope::Operator,
        }),
        Role::Chat { chat: own, .. } => {
            if chat.as_deref().is_some_and(|c| c != own) {
                bail!("a chat session reads only its own chat's actions; drop --chat");
            }
            Ok(ListScope::WhatsappChat(own.clone()))
        }
        Role::UnscopedChat => bail!(
            "this chat session has no valid task scope, so it cannot read Nucleus's recorded actions \
             (only the operator, the WhatsApp bot and the WhatsApp DM chat sessions can)"
        ),
        Role::Worker { .. } => bail!(
            "background task workers cannot read Nucleus's recorded actions; the result is checked \
             automatically when the task ends (ADR-044)"
        ),
        Role::Session { kind } => bail!(
            "this Nucleus session ({kind}) cannot read Nucleus's recorded actions: its replies are \
             checked by the code that delivers them (ADR-044)"
        ),
        Role::Unknown(reason) => bail!("the actions CLI cannot identify its caller: {reason}"),
    }
}

pub async fn run(args: Vec<std::ffi::OsString>) -> Result<()> {
    let cli = Cli::parse_from(args);
    let settings = crate::config::Settings::load().context("loading settings")?;
    let root = settings.workspace_root()?;
    let caller = caller::detect(&root).await?;
    let mut cfg = settings.checked_output.clone();
    match cli.cmd {
        Cmd::List { hours, chat } => {
            let scope = authorize(&caller, chat)?;
            if let Some(h) = hours {
                cfg.list_hours = h;
            }
            let text = checked_output::action_list(&root, &cfg, &scope, chrono::Utc::now()).await?;
            println!("{text}");
        }
        Cmd::Check { turn_started, chat } => {
            let scope = authorize(&caller, chat)?;
            let started = chrono::DateTime::parse_from_rfc3339(&turn_started)
                .context("--turn-started must be RFC 3339")?
                .with_timezone(&chrono::Utc);
            let mut reply = String::new();
            std::io::stdin().read_to_string(&mut reply).context("reading the reply from stdin")?;
            let stores = actions::ActionStores::in_workspace(&root);
            let findings = actions::check(&stores, &scope, &reply, actions::CheckWindow::new(started, &cfg)).await?;
            println!("{}", serde_json::json!({ "findings": findings }));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn caller(role: Role) -> Caller {
        Caller { role, agent: None, session_id: None, inbound_hop: 0, in_session: false, forwarded_from: None }
    }

    const OWN: &str = "5511900000001@s.whatsapp.net";
    const OTHER: &str = "5511900000002@s.whatsapp.net";

    /// H2: the actions CLI follows the caller authorization of ADR-033.
    #[test]
    fn authorization_by_caller() {
        // The operator and the bot (detached): everything, or one chat.
        for role in [Role::Operator, Role::Detached] {
            assert_eq!(authorize(&caller(role.clone()), None).unwrap(), ListScope::Operator);
            assert_eq!(
                authorize(&caller(role), Some(OTHER.into())).unwrap(),
                ListScope::WhatsappChat(OTHER.into())
            );
        }
        // A DM chat session: its own chat only, never another one, and no
        // flag widens it to everything.
        let chat = caller(Role::Chat { origin: "whatsapp-dm".into(), chat: OWN.into() });
        assert_eq!(authorize(&chat, None).unwrap(), ListScope::WhatsappChat(OWN.into()));
        assert_eq!(authorize(&chat, Some(OWN.into())).unwrap(), ListScope::WhatsappChat(OWN.into()));
        assert!(authorize(&chat, Some(OTHER.into())).is_err());
        // Refused: the group session (no scope), a worker, another Nucleus
        // session, an unidentified caller — also with --chat.
        for role in [
            Role::UnscopedChat,
            Role::Worker { task_id: Some("ab12cd34".into()) },
            Role::Session { kind: "reminder".into() },
            Role::Unknown("no process tree".into()),
        ] {
            assert!(authorize(&caller(role.clone()), None).is_err(), "{role:?}");
            assert!(authorize(&caller(role.clone()), Some(OWN.into())).is_err(), "{role:?}");
        }
    }
}
