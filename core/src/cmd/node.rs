//! `nucleus node` — the ADR-047 node daemon and its operator commands.
//!
//!   nucleus node serve            run the daemon (systemd/launchd, or a terminal)
//!   nucleus node keygen           create this machine's signing key, print its public key
//!   nucleus node pubkey           print the public key of the existing key
//!   nucleus node caps [--json]    this machine's capability report
//!   nucleus node check <peer>     call a configured peer: capabilities and health
//!
//! Who may run them is decided from the process tree (`crate::proc_tree`,
//! CLAUDE.md Rule 13), never from the command's environment. `serve` runs
//! only from the operator's terminal or detached (a service manager): a
//! Nucleus session must not start a daemon that runs sessions for remote
//! callers, and a daemon started inside the operator's own Claude Code
//! session would hand that session's variables to every worker. The other
//! commands are the operator's.

use crate::node::{capabilities, client, identity, server, sign::Signer};
use crate::proc_tree::{self, Origin};
use anyhow::{bail, Context, Result};
use clap::{Parser, Subcommand};
use std::sync::Arc;

#[derive(Parser)]
#[command(name = "node", about = "Nucleus node daemon over the tailnet (ADR-047)")]
struct Cli {
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Run the node daemon on `[nodes] bind` (a tailnet address).
    Serve,
    /// Create this machine's Ed25519 signing key at `[nodes] key_file`
    /// (mode 0600) and print its public key.
    Keygen {
        /// Replace an existing key (every node that trusts the old public
        /// key must get the new one).
        #[arg(long)]
        force: bool,
    },
    /// Print the public key of `[nodes] key_file`.
    Pubkey,
    /// This machine's capability report.
    Caps {
        #[arg(long)]
        json: bool,
    },
    /// Call a configured peer (`[[nodes.peers]]`): capabilities and health.
    Check { peer: String },
}

/// Who may run `cmd`, from the caller's origin. Pure.
fn authorize(origin: &Origin, cmd: &Cmd) -> Result<()> {
    match (origin, cmd) {
        (Origin::Unknown(reason), _) => bail!("nucleus node cannot identify its caller: {reason}"),
        (Origin::Nucleus(n), _) => bail!(
            "a Nucleus session ({}) cannot run `nucleus node`: the node daemon and its keys are the operator's",
            n.kind
        ),
        (Origin::Terminal | Origin::Detached, Cmd::Serve) => Ok(()),
        (Origin::OperatorSession { .. }, Cmd::Serve) => bail!(
            "start the node daemon from a terminal or its service unit, not inside a Claude Code session \
             (its workers would inherit the session's variables)"
        ),
        (Origin::Terminal | Origin::OperatorSession { .. }, _) => Ok(()),
        (Origin::Detached, _) => bail!("run this from a terminal"),
    }
}

pub async fn run(args: Vec<std::ffi::OsString>) -> Result<()> {
    let cli = Cli::parse_from(args);
    let origin = tokio::task::spawn_blocking(proc_tree::origin).await?;
    authorize(&origin, &cli.cmd)?;
    let settings = crate::config::Settings::load().context("loading settings")?;
    let cfg = settings.nodes.clone();
    match cli.cmd {
        Cmd::Serve => {
            if !cfg.enabled {
                bail!("[nodes] enabled is false in nucleus.toml: the node daemon does not start (ADR-047)");
            }
            let bind = server::check_bind(cfg.bind.as_deref())?;
            if cfg.callers.is_empty() {
                bail!("[[nodes.callers]] is empty: no one could call this daemon");
            }
            for c in &cfg.callers {
                if base64_len(&c.public_key) != Some(32) {
                    bail!("[[nodes.callers]] {}: public_key is not a base64 Ed25519 key", c.name);
                }
            }
            let ws = settings.workspace_root()?;
            let identity: Arc<dyn identity::IdentityProvider> = Arc::from(identity::from_config(&cfg)?);
            let host = Arc::new(server::LiveHost { settings: settings.clone(), workspace_root: ws.clone() });
            let state = server::NodeState::new(cfg.clone(), ws, host, identity);
            let listener = tokio::net::TcpListener::bind(bind).await.with_context(|| format!("binding {bind}"))?;
            tracing::info!(node = %cfg.name, %bind, callers = cfg.callers.len(), "node daemon listening");
            server::serve(state, listener, shutdown_signal()).await
        }
        Cmd::Keygen { force } => {
            let path = cfg.key_path();
            if path.exists() && !force {
                bail!("{} exists; pass --force to replace it", path.display());
            }
            if let Some(dir) = path.parent() {
                std::fs::create_dir_all(dir)?;
            }
            let der = Signer::generate()?;
            write_private(&path, &der)?;
            println!("{}", Signer::from_pkcs8(&der)?.public_key_b64());
            eprintln!("key written to {} (mode 0600); give the public key above to each node's [[nodes.callers]]", path.display());
            Ok(())
        }
        Cmd::Pubkey => {
            println!("{}", Signer::load(&cfg.key_path())?.public_key_b64());
            Ok(())
        }
        Cmd::Caps { json } => {
            let c = capabilities::detect(&cfg, 0);
            if json {
                println!("{}", serde_json::to_string_pretty(&c)?);
            } else {
                print_caps(&c);
            }
            Ok(())
        }
        Cmd::Check { peer } => {
            if !cfg.enabled {
                bail!("[nodes] enabled is false in nucleus.toml");
            }
            let clients = client::clients(&settings)?;
            let c = clients
                .iter()
                .find(|c| c.node() == peer)
                .with_context(|| format!("{peer} is not in [[nodes.peers]]"))?;
            let caps = c.capabilities().await?;
            print_caps(&caps);
            let h = c.health().await?;
            println!("health: {}{}", if h.ok { "ok" } else { "NOT ok" }, if h.problems.is_empty() { String::new() } else { format!(" — {}", h.problems.join("; ")) });
            Ok(())
        }
    }
}

fn base64_len(s: &str) -> Option<usize> {
    use base64::Engine;
    base64::engine::general_purpose::STANDARD.decode(s.trim()).ok().map(|v| v.len())
}

fn write_private(path: &std::path::Path, bytes: &[u8]) -> Result<()> {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    let tmp = path.with_extension("tmp");
    let _ = std::fs::remove_file(&tmp);
    let mut f = std::fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(&tmp)?;
    f.write_all(bytes)?;
    f.sync_all()?;
    std::fs::rename(&tmp, path)?;
    Ok(())
}

fn print_caps(c: &capabilities::Capabilities) {
    println!("node {} — {} {} · {} CPUs · RAM {} MB ({} MB available) · load {:.2}", c.node, c.os, c.arch, c.cpus, c.ram_total_mb, c.ram_available_mb, c.load_1m);
    println!("sessions {}/{}", c.active_sessions, c.max_sessions);
    let list = |v: &[String]| if v.is_empty() { "-".to_string() } else { v.join(", ") };
    println!("toolchains: {}", list(&c.toolchains));
    println!("repos: {}", list(&c.repos));
    println!("logins: {}", list(&c.logins));
    println!("mac apps: {}", list(&c.mac_apps));
}

async fn shutdown_signal() {
    let term = async {
        match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
            Ok(mut s) => {
                s.recv().await;
            }
            Err(_) => std::future::pending::<()>().await,
        }
    };
    tokio::select! {
        _ = tokio::signal::ctrl_c() => {}
        _ = term => {}
    }
    tracing::info!("node daemon stopping; closing its sessions");
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::proc_tree::NucleusSession;

    #[test]
    fn who_may_run_node_commands() {
        let worker = Origin::Nucleus(NucleusSession {
            pid: 5,
            kind: "worker".into(),
            agent: None,
            scope: None,
            worker: Some("ab".into()),
            session_id: None,
        });
        let op_session = Origin::OperatorSession { session_id: None };
        assert!(authorize(&Origin::Terminal, &Cmd::Serve).is_ok());
        assert!(authorize(&Origin::Detached, &Cmd::Serve).is_ok());
        assert!(authorize(&op_session, &Cmd::Serve).is_err());
        assert!(authorize(&worker, &Cmd::Serve).is_err());
        assert!(authorize(&worker, &Cmd::Caps { json: true }).is_err());
        assert!(authorize(&worker, &Cmd::Keygen { force: false }).is_err());
        assert!(authorize(&Origin::Unknown("x".into()), &Cmd::Serve).is_err());
        assert!(authorize(&op_session, &Cmd::Keygen { force: false }).is_ok());
        assert!(authorize(&Origin::Terminal, &Cmd::Check { peer: "x".into() }).is_ok());
        assert!(authorize(&Origin::Detached, &Cmd::Keygen { force: false }).is_err());
    }

    #[test]
    fn private_key_file_is_owner_only() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("k.pk8");
        write_private(&p, &Signer::generate().unwrap()).unwrap();
        assert_eq!(std::fs::metadata(&p).unwrap().permissions().mode() & 0o777, 0o600);
        assert!(Signer::load(&p).is_ok());
        assert_eq!(base64_len(&Signer::load(&p).unwrap().public_key_b64()), Some(32));
    }
}
