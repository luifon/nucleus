//! `nucleus node` — the ADR-047 node daemon and its operator commands.
//!
//!   nucleus node serve            run the daemon (systemd/launchd, or a terminal)
//!   nucleus node signer           run the signer broker (as its own OS user)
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

use crate::node::{capabilities, client, identity, server, sign::Signer, signer};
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

#[derive(Subcommand, Debug)]
enum Cmd {
    /// Run the node daemon on `[nodes] bind` (a tailnet address).
    Serve,
    /// Run the signer broker on `[nodes] signer_socket`, as its own OS user:
    /// it holds `[nodes] key_file` and signs the task workers' node requests.
    Signer,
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
        // F-G: the broker-side commands (`signer`, `keygen`, `pubkey`) share
        // one rule: the signer's OS user runs them from its configuration
        // folder, from a terminal or without one (runuser from a script, the
        // service manager).
        (Origin::Terminal | Origin::Detached, Cmd::Serve | Cmd::Signer | Cmd::Keygen { .. } | Cmd::Pubkey) => Ok(()),
        (Origin::OperatorSession { .. }, Cmd::Signer) => {
            bail!("start the signer broker from a terminal or its service, as its own OS user")
        }
        (Origin::OperatorSession { .. }, Cmd::Serve) => bail!(
            "start the node daemon from a terminal or its service unit, not inside a Claude Code session \
             (its workers would inherit the session's variables)"
        ),
        (Origin::Terminal | Origin::OperatorSession { .. }, _) => Ok(()),
        (Origin::Detached, _) => bail!("run this from a terminal (only `node serve`, `signer`, `keygen` and `pubkey` run without one)"),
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
            cfg.check_identities()?;
            check_install(&cfg, &server::install_paths())?;
            if cfg.tmux_session == settings.tasks.tmux_session {
                bail!("[nodes] tmux_session must differ from [tasks] tmux_session: the daemon ends unknown windows in its own session at start");
            }
            let ws = settings.workspace_root()?;
            // Clone roots, session roots, the records folder and the
            // workspace kept apart (ADR-049 P4 fix round).
            crate::node::clones::check_folders(&cfg, &ws)?;
            // The live-folder rule of the guarded git start (ADR-049 P10)
            // holds on a node too: its workspace root, its generation folder
            // and its `[[work.repos]] live_paths` (P8, after the rebase onto
            // P10).
            crate::work::pipeline::register_live_folders(&ws, &settings.generations.dir_path(&ws), &settings.work);
            let identity: Arc<dyn identity::IdentityProvider> = Arc::from(identity::from_config(&cfg)?);
            let host = Arc::new(server::LiveHost::new(&settings, ws.clone()));
            let state = server::NodeState::new(cfg.clone(), ws, host, identity).with_approvals(settings.approvals.clone())
                // The commands a clone may run come from this node's own
                // settings (`[[work.repos]]`), never from a request.
                .with_repo_commands(settings.work.repos.clone());
            let listener = tokio::net::TcpListener::bind(bind).await.with_context(|| format!("binding {bind}"))?;
            tracing::info!(node = %cfg.name, %bind, callers = cfg.callers.len(), "node daemon listening");
            server::serve(state, listener, shutdown_signal()).await
        }
        Cmd::Signer => {
            let (Some(socket), Some(client_uid), Some(db)) =
                (cfg.signer_socket.as_deref(), cfg.signer_client_uid, cfg.signer_tasks_db.as_deref())
            else {
                bail!("the signer broker needs [nodes] signer_socket, signer_client_uid and signer_tasks_db");
            };
            let me = signer::current_uid();
            if me == client_uid {
                bail!(
                    "the signer broker must not run as the workspace user (uid {me}): every session of that \
                     user could read its key; run it as its own OS user"
                );
            }
            let path = crate::config::expand_home(socket);
            #[cfg(target_os = "macos")]
            if let Err(error) = signer::install_caller_inspector(settings.workspace_root()?, client_uid).await {
                if error.is::<crate::node::signer_caller::Disconnected>() {
                    crate::node::signer_caller::exit_after_loss(&path, &error);
                }
                return Err(error);
            }
            let key = Arc::new(Signer::load(&cfg.key_path())?);
            let policy = Arc::new(signer::BrokerPolicy {
                client_uid,
                caller: cfg.name.clone(),
                peers: cfg.peers.iter().map(|p| p.name.clone()).collect(),
                ledger: Arc::new(signer::SqliteLedger { path: crate::config::expand_home(db) }),
                test_instance: cfg.test_instance,
                // ADR-049 P8: the build check's time limit decides how long
                // a finished builder's clone may still be collected.
                clone_collect_window: signer::clone_collect_window(settings.work.test_timeout_minutes),
                // ADR-049 S7, F-B: the role verified by the broker itself,
                // from its own configuration copy (the working folder), its
                // own clock and its state beside the key; it reads no file
                // of the workspace for it.
                role: crate::node::signer_role::BrokerRole::open(
                    &std::env::current_dir().context("the broker's working folder")?,
                    cfg.key_path().with_file_name(crate::node::signer_role::STATE_FILE),
                    Arc::new(swarm_proto::clock::SystemClock),
                )?,
            });
            let listener = signer::bind(&path)?;
            tracing::info!(socket = %path.display(), client_uid, "node signer broker listening");
            #[cfg(target_os = "macos")]
            return tokio::select! {
                biased;
                error = signer::caller_inspector_lost() => crate::node::signer_caller::exit_after_loss(&path, &error),
                r = signer::serve(listener, key, policy) => r,
                _ = shutdown_signal() => Ok(()),
            };
            #[cfg(not(target_os = "macos"))]
            tokio::select! {
                r = signer::serve(listener, key, policy) => r,
                _ = shutdown_signal() => Ok(()),
            }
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

/// Refuse to serve when the daemon's binary or configuration can be changed
/// by its own user (review L6): its remote workers run as that user. Only
/// `[nodes] allow_writable_install = true` (development) lets it start, and
/// health then reports the problem.
fn check_install(cfg: &crate::config::NodesConfig, paths: &[std::path::PathBuf]) -> Result<()> {
    let problems = server::writable_install_problems(paths);
    if problems.is_empty() {
        return Ok(());
    }
    if cfg.allow_writable_install {
        tracing::warn!(problems = ?problems, "node: serving with a writable install ([nodes] allow_writable_install)");
        return Ok(());
    }
    bail!(
        "the node daemon's binary or configuration is writable by the user it runs as, so a remote worker \
         could change it ({}). Install the binary and run from a configuration directory owned by another \
         user (see tools/systemd/nucleus-node.service.example)",
        problems.join("; ")
    )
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
            automation: None,
            node: None, forwarded: None });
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
        assert!(authorize(&Origin::Detached, &Cmd::Signer).is_ok());
        assert!(authorize(&worker, &Cmd::Signer).is_err());
        assert!(authorize(&op_session, &Cmd::Signer).is_err());
        // F-G: the three broker-side commands share one rule: the signer
        // user runs them from its configuration folder, from a terminal or
        // without one (runuser, a service); never from a Nucleus session.
        for cmd in [Cmd::Signer, Cmd::Keygen { force: false }, Cmd::Pubkey] {
            assert!(authorize(&Origin::Terminal, &cmd).is_ok(), "{cmd:?}");
            assert!(authorize(&Origin::Detached, &cmd).is_ok(), "{cmd:?}");
            assert!(authorize(&worker, &cmd).is_err(), "{cmd:?}");
        }
    }

    /// Review L6: a writable binary or configuration stops the daemon, unless
    /// development explicitly allows it.
    #[test]
    fn a_writable_install_is_refused() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let f = dir.path().join("nucleus.toml");
        std::fs::write(&f, "").unwrap();
        let mut cfg = crate::config::NodesConfig::default();
        assert!(check_install(&cfg, &[f.clone()]).is_err());
        // A missing file in a writable directory is writable too.
        assert!(check_install(&cfg, &[dir.path().join("absent")]).is_err());
        cfg.allow_writable_install = true;
        assert!(check_install(&cfg, &[f.clone()]).is_ok());
        cfg.allow_writable_install = false;
        // Read-only file in a read-only directory (as a non-root user).
        if signer::current_uid() != 0 {
            let ro = dir.path().join("ro");
            std::fs::create_dir(&ro).unwrap();
            let g = ro.join("nucleus.toml");
            std::fs::write(&g, "").unwrap();
            std::fs::set_permissions(&g, std::fs::Permissions::from_mode(0o444)).unwrap();
            std::fs::set_permissions(&ro, std::fs::Permissions::from_mode(0o555)).unwrap();
            let r = check_install(&cfg, &[g.clone(), ro.clone()]);
            std::fs::set_permissions(&ro, std::fs::Permissions::from_mode(0o755)).unwrap();
            assert!(r.is_ok(), "{r:?}");
        }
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
