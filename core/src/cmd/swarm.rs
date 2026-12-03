//! `nucleus swarm status|report|keygen|pubkey` (ADR-049 package S2).

use anyhow::{Context, Result};
use clap::{Parser, Subcommand};
use std::path::Path;
use std::time::Duration;

use crate::swarm::gate::{self, Action, ActionKind};
use crate::swarm::report;
use crate::swarm::role::{self, Local, Role};

#[derive(Parser)]
#[command(name = "swarm", about = "The takeover half on this node: status, the reporter, its key (ADR-049 S2)")]
struct Cli {
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand, Debug)]
pub enum Cmd {
    /// This node's role, term, the answer's remaining validity and why a
    /// permit would be refused. Exit 2 when the settings cannot be read.
    Status,
    /// The resident reporter (the `swarm-report` job). Does nothing while
    /// `[swarm] enabled = false`.
    Report,
    /// Create the reporter key (`[swarm] key_file`, mode 0600) and print its
    /// public key for the decider's `[[node]]` entry.
    Keygen,
    /// Print the reporter key's public key.
    Pubkey,
    /// Link this machine's own WhatsApp device, with the bot stopped.
    /// A worker links before enabling swarm; no credentials are copied.
    WhatsappLink,
    /// Package S3: this machine's sleep-counting clock and boot identity as
    /// JSON (`{"boot_id":…,"now_ms":…}`), the clock the gate measures with;
    /// the WhatsApp bot's gate reads it (Node.js has no clock that counts
    /// sleep on macOS).
    Clock {
        /// L-1: also report whether the swarm settings of this workspace
        /// pass the loader's checks (`settings_ok`).
        #[arg(long)]
        workspace: Option<std::path::PathBuf>,
    },
    /// Whether this node may write the database `DB` (a file name under
    /// `memory/`, package S4): exit 0 when it may, 75 with the reason when
    /// it is a shared database on a node that is not its writer, 2 for a
    /// name not in the list. The WhatsApp package asks this before it opens
    /// a database while the swarm folder exists.
    Writes { db: String },
    /// The transport program `sqlite3_rsync` starts as its remote shell
    /// (package S5; through `memory/swarm/bin/nucleus-swarm-transport`):
    /// it carries the stream over the node daemon's clone route to the peer
    /// named in its environment.
    #[command(hide = true)]
    Transport {
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        words: Vec<String>,
    },
    /// The receiving side of one clone, started by the node daemon's clone
    /// route with the authenticated sender and its term (package S5).
    #[command(hide = true)]
    Receive {
        db: String,
        #[arg(long)]
        sender: String,
        #[arg(long)]
        term: u64,
        /// The content hash of the sender's recorded candidate.
        #[arg(long)]
        sha256: String,
        /// The sender's nonce for this transfer (signed into the receipt).
        #[arg(long)]
        nonce: String,
    },
    /// Test instances only: discard the local changes of a returning node
    /// and clear the returning state (fix round H1; refused on a live
    /// instance, where only package S10's return clears it).
    DiscardLocal,
    /// Record the durable mark "wrote as primary in this term" for a writer
    /// outside Rust (the WhatsApp package, once per term): exit 0 when this
    /// node may write the shared databases and the mark is recorded, 75
    /// with the reason otherwise (fix round of S4b, F5).
    #[command(hide = true)]
    Mark,
    /// Exit 0 when `[swarm] enabled = true`, 1 when it is off, 2 when the
    /// settings cannot be read (ADR-049 S6: the install scripts' branch).
    Enabled,
    /// The data clone (package S5).
    Clone {
        #[command(subcommand)]
        cmd: CloneCmd,
    },
    /// Rule A (operator decision of 2026-11-23): declare this machine's
    /// data the origin of the installation (your terminal only). Run once,
    /// on the machine that holds the real data, before `[swarm] enabled =
    /// true` on the installation's first node. Refused when this node
    /// already has a confirmed copy, when it holds no shared database, when
    /// the decider's last answer shows another node with a copy, and with
    /// the swarm on but no answer from the decider.
    Genesis,
    /// The records of nodes' returns held on this node (the primary) for
    /// the operator (package S11).
    Return {
        #[command(subcommand)]
        cmd: ReturnCmd,
    },
}

#[derive(Subcommand, Debug)]
pub enum CloneCmd {
    /// The resident sender (the `swarm-clone` job). Idle while `[swarm]` is
    /// off or this node holds no permit.
    Run,
    /// The clones this node sent and received, and the pinned tool.
    Status,
}

#[derive(Subcommand, Debug)]
pub enum ReturnCmd {
    /// The records that wait for your decision, with their options.
    List,
    /// Decide one record (your terminal only): `insert-as-new`,
    /// `keep-primary` or `apply-update`, as the list offers it.
    Decide { record: String, action: String },
    /// Mark the versions return <id> kept from the primary as read (your
    /// terminal only); its needs-you line then counts only waiting records.
    Seen { id: i64 },
    /// Give the returning node another bounded round of completion attempts.
    RetryCompletion,
    /// Close a return this build cannot complete (your terminal only; `list`
    /// names those): this node's rows stay, the returning node's records
    /// are kept in a dated file under memory/swarm/stale-returns/.
    CloseStale { id: i64 },
}

/// Fix round of S11, L3: a row printed by the list is cut to this many
/// characters.
const ROW_PRINT_MAX: usize = 2_000;

fn cut(text: String) -> String {
    if text.chars().count() > ROW_PRINT_MAX {
        format!("{}… (cut; {} characters)", text.chars().take(ROW_PRINT_MAX).collect::<String>(), text.chars().count())
    } else {
        text
    }
}

/// `nucleus swarm return list`: plain text; a row's values are printed as
/// JSON text, never interpreted.
async fn return_list(ws: &Path) -> Result<()> {
    let open = crate::swarm::agent::open_records(ws).await?;
    let kept = crate::swarm::agent::kept_versions(ws).await?;
    for (id, node, _, _, _, problems) in crate::swarm::agent::waiting_returns(ws).await? {
        for problem in problems {
            println!("return {id}  from {node}  {problem}");
        }
    }
    for issue in crate::swarm::agent::transfer_issues(ws).await? {
        println!("  from {} term {} object {:?}: {}", issue.node, issue.term, issue.object_id, issue.reason);
    }
    for k in &kept {
        println!("return {}  from {}  {}:{} kept the primary's version (record {})", k.return_id, k.node, k.db, k.table, k.record);
        println!("  facts: {}", cut(serde_json::to_string(&k.facts).unwrap_or_default()));
    }
    if open.is_empty() {
        println!("No record of a node's return waits for you.");
        return Ok(());
    }
    for r in open {
        println!("record {}  from {}  {}:{}  ({})", r.id, r.node, r.db, r.table, r.op);
        if let Some(why) = &r.why {
            println!("  why: {why}");
        }
        println!("  the returning node's row: {}", cut(serde_json::to_string(&r.returning_after).unwrap_or_default()));
        println!("  this node's row now:      {}", cut(serde_json::to_string(&r.primary_now).unwrap_or_default()));
        for a in r.options {
            let meaning = if a == crate::swarm::agent::Action::InsertAsNew
                && crate::swarm::agent::object_of(&r.db, &r.table) == Some(None)
            {
                "add the returning node's object whole in a stopped state"
            } else {
                a.meaning()
            };
            println!("  - {}: {}", a.word(), meaning);
        }
        if let Some(line) = &r.insert_withheld {
            println!("  ({line})");
        }
    }
    Ok(())
}

pub async fn run(args: Vec<std::ffi::OsString>) -> Result<()> {
    let cli = Cli::parse_from(args);
    if let Cmd::Clock { workspace } = &cli.cmd {
        use swarm_proto::clock::Clock;
        let c = swarm_proto::clock::SystemClock;
        let mut v = serde_json::json!({ "boot_id": c.boot_id(), "now_ms": c.now().as_millis() as u64 });
        if let Some(ws) = workspace {
            v["settings_ok"] = serde_json::Value::Bool(crate::swarm::gate::settings_ok(ws));
            if let Some(until) = crate::swarm::gate::bootstrap_deadline_ms(ws) {
                v["bootstrap_until_ms"] = until.into();
            }
        }
        println!("{v}");
        return Ok(());
    }
    let settings = match crate::config::Settings::load().context("loading settings") {
        Ok(s) => s,
        Err(e) => {
            // F-J2 round (the small item): `enabled` and `status` exit 2
            // when the settings cannot be read, as documented; before, the
            // error ended the command with 1, which reads as "off".
            if let Some(code) = settings_failure_exit(&cli.cmd) {
                eprintln!("swarm: the settings cannot be read ({e:#})");
                std::process::exit(code);
            }
            return Err(e);
        }
    };
    let ws = settings.workspace_root()?;
    match cli.cmd {
        Cmd::Transport { words } => transport(&settings, &words).await,
        Cmd::Clone { cmd: CloneCmd::Run } => clone_run(&settings, &ws).await,
        cmd => run_cmd(&ws, cmd).await,
    }
}

pub async fn run_cmd(ws: &Path, cmd: Cmd) -> Result<()> {
    match cmd {
        Cmd::Return { cmd: ReturnCmd::List } => return_list(ws).await,
        Cmd::Return { cmd: ReturnCmd::Decide { record, action } } => {
            // The operator's terminal only (not a session, a worker or a
            // job): a decision changes the primary's rows.
            let caller = crate::caller::detect(ws).await?;
            if !(caller.role == crate::caller::Role::Operator && caller.is_human_terminal()) {
                anyhow::bail!("swarm return decide runs only in the operator's own terminal (caller: {:?})", caller.role);
            }
            let a = crate::swarm::agent::Action::parse(&action).with_context(|| format!("{action} is not an action (insert-as-new, keep-primary, apply-update)"))?;
            crate::swarm::agent::decide(ws, &record, a).await?;
            println!("record {record}: {} applied", a.word());
            Ok(())
        }
        Cmd::Return { cmd: ReturnCmd::Seen { id } } => {
            let caller = crate::caller::detect(ws).await?;
            if !(caller.role == crate::caller::Role::Operator && caller.is_human_terminal()) {
                anyhow::bail!("swarm return seen runs only in the operator's own terminal (caller: {:?})", caller.role);
            }
            crate::swarm::agent::mark_seen(ws, id).await?;
            println!("return {id}: its kept versions are marked read");
            Ok(())
        }
        Cmd::Return { cmd: ReturnCmd::CloseStale { id } } => {
            let caller = crate::caller::detect(ws).await?;
            if !(caller.role == crate::caller::Role::Operator && caller.is_human_terminal()) {
                anyhow::bail!("swarm return close-stale runs only in the operator's own terminal (caller: {:?})", caller.role);
            }
            let file = crate::swarm::agent::stale::close(ws, id).await?;
            println!("return {id} is closed: this node's rows stay as they are; the returning node's records are kept in {}", file.display());
            Ok(())
        }
        Cmd::Return { cmd: ReturnCmd::RetryCompletion } => {
            let caller = crate::caller::detect(ws).await?;
            anyhow::ensure!(caller.role == crate::caller::Role::Operator && caller.is_human_terminal(),
                "swarm return retry-completion runs only in the operator's own terminal");
            crate::swarm::changes::retry_completion(ws)?;
            println!("the returning node will compare again at its next step");
            Ok(())
        }
        Cmd::Genesis => {
            let caller = crate::caller::detect(ws).await?;
            anyhow::ensure!(genesis_caller_allowed(&caller), "swarm genesis runs only in the operator's own terminal (caller: {:?})", caller.role);
            let local = Local::load(ws)?;
            let rec = crate::swarm::copy::genesis(ws, &local)?;
            println!(
                "this node ({}) now holds the installation's origin copy ({} shared database(s)); it may be named primary. Run this on no other node.",
                rec.node,
                rec.dbs.len()
            );
            Ok(())
        }
        Cmd::Status => {
            print!("{}", status_text(ws, &swarm_proto::clock::SystemClock));
            Ok(())
        }
        Cmd::Report => report::run(ws).await,
        Cmd::WhatsappLink => {
            let caller=crate::caller::detect(ws).await?;
            anyhow::ensure!(caller.role==crate::caller::Role::Operator&&caller.is_human_terminal(),"linking a device runs only in the operator's own terminal");
            crate::swarm::whatsapp::link(ws).await
        },
        Cmd::Clock { .. } => unreachable!("handled before the settings load"),
        Cmd::Transport { .. } | Cmd::Clone { cmd: CloneCmd::Run } => anyhow::bail!("needs the settings (run through `nucleus swarm`)"),
        Cmd::Receive { db, sender, term, sha256, nonce } => {
            use crate::swarm::receive;
            let local = Local::load(ws)?;
            let clock = swarm_proto::clock::SystemClock;
            let name = receive::check(ws, &local, &clock, &db, &sender, term).map_err(|r| anyhow::anyhow!(r.text()))?;
            if !receive::valid_nonce(&nonce) {
                anyhow::bail!("the transfer's nonce is not 32 lowercase hex characters");
            }
            if !receive::valid_sha256(&sha256) {
                anyhow::bail!("the content hash is not 64 lowercase hex characters");
            }
            let pin = crate::swarm::clone::tool(&local.cfg)?;
            crate::swarm::clone::check_version(&pin).await?;
            let limit = local.cfg.timing()?.receive_timeout;
            let into_compare = crate::swarm::changes::wants_copy(ws, name);
            let inc = receive::Incoming { db: name, sender: &sender, term, sha256: &sha256, limit, into_compare };
            let r = receive::receive(ws, &local, &clock, &inc, &receive::ToolReplica { pin }, &crate::swarm::state::NoStop).await;
            // Fix round of S4b, F2: the signed result the sender reads.
            receive::record_receipt(ws, &local, &sender, name, &sha256, term, &nonce, r.as_ref().err().map(|e| format!("{e:#}"))).await?;
            r?;
            crate::swarm::changes::after_receive(ws, &sender, name, term, &sha256, into_compare).await
        }
        Cmd::Mark => match crate::swarm::state::admit_write(ws) {
            Ok(()) => Ok(()),
            Err(np) => {
                eprintln!("{np}");
                std::process::exit(75);
            }
        },
        Cmd::Enabled => match Local::load(ws) {
            Ok(l) if l.cfg.enabled => {
                println!("swarm: on");
                Ok(())
            }
            Ok(_) => {
                println!("swarm: off");
                std::process::exit(1);
            }
            Err(e) => {
                eprintln!("swarm: the settings cannot be read ({e:#})");
                std::process::exit(2);
            }
        },
        Cmd::DiscardLocal => {
            let local = Local::load(ws)?;
            crate::swarm::state::discard_local(ws, &local)?;
            println!("the returning state and the write marks are cleared; the next clone overwrites the local copies");
            Ok(())
        }
        Cmd::Clone { cmd: CloneCmd::Status } => {
            print!("{}", clone_status(ws).await);
            Ok(())
        }
        Cmd::Writes { db } => {
            let Some(store) = crate::swarm::shared::store(&format!("memory/{db}")) else {
                eprintln!("{db} is not a database of the shared list (core/src/swarm/shared.rs)");
                std::process::exit(2);
            };
            if store.kind != crate::swarm::shared::Kind::Shared {
                println!("{db}: per machine, writable");
                return Ok(());
            }
            match crate::swarm::role::shared_writes(ws) {
                Ok(()) => {
                    println!("{db}: writable on this node");
                    Ok(())
                }
                Err(np) => {
                    eprintln!("{np}");
                    std::process::exit(75);
                }
            }
        }
        Cmd::Keygen => {
            let local = Local::load(ws)?;
            let public = swarm_proto::keys::SigningKey::create_file(&crate::config::expand_home(&local.cfg.key_file)).map_err(anyhow::Error::msg)?;
            println!("{public}");
            Ok(())
        }
        Cmd::Pubkey => {
            let local = Local::load(ws)?;
            let k = swarm_proto::keys::SigningKey::load(&crate::config::expand_home(&local.cfg.key_file)).map_err(anyhow::Error::msg)?;
            println!("{}", k.public_key_b64());
            Ok(())
        }
    }
}

fn ago(now_wall: i64, at: i64) -> String {
    format!("{} s ago", (now_wall - at).max(0) / 1000)
}

/// The exit status of a command whose settings cannot be read, when it has
/// a documented one: 2 for `enabled` and `status`.
fn settings_failure_exit(cmd: &Cmd) -> Option<i32> {
    matches!(cmd, Cmd::Enabled | Cmd::Status).then_some(2)
}

/// The status lines (code-owned text).
pub fn status_text(ws: &Path, clock: &dyn swarm_proto::clock::Clock) -> String {
    let mut out = String::new();
    let local = match Local::load(ws) {
        Ok(l) => l,
        Err(e) => return format!("swarm: the settings cannot be read ({e:#})\n"),
    };
    if !local.cfg.enabled {
        return "swarm: off ([swarm] enabled = false). This node acts as primary.\n".into();
    }
    out.push_str(&format!("node: {} ({} instance)\n", local.node, local.instance.label()));
    let stored = role::load(ws).ok().flatten();
    match gate::role_for_display(ws, &local, clock) {
        Role::Primary { term, remaining } => {
            out.push_str(&format!("role: primary\nterm: {term}\nvalidity: {:.1} s remain\n", remaining.as_secs_f64()));
        }
        Role::NotPrimary { primary, term, why } => {
            let who = primary.map(|p| format!("primary {p}")).unwrap_or_else(|| "no usable primary".into());
            out.push_str(&format!("role: not primary ({who})\nterm: {term}\nvalidity: none ({})\n", why.text()));
        }
    }
    // Fix round of S4b, F3: an answer whose validity cannot cover an act.
    if let (Some(s), Ok(t)) = (&stored, local.cfg.timing()) {
        if let Ok(a) = role::verified(&local, s) {
            let needed = t.act_max + t.send_margin + t.report_every;
            if Duration::from_millis(a.validity_ms) <= needed {
                out.push_str(&format!(
                    "warning: the decider's validity ({} s) does not exceed act_max + send_margin + report_every ({} s): no act gets a permit\n",
                    a.validity_ms / 1000,
                    needed.as_secs()
                ));
            }
        }
    }
    // Finding 4: the decider's last change, by its name (a restart's wait
    // is not a withdrawal).
    if let Some(h) = stored.as_ref().and_then(|s| role::verified(&local, s).ok()).and_then(|a| a.history.last().cloned()) {
        out.push_str(&format!(
            "decider's last change: term {} {} ({})\n",
            h.term,
            h.label(),
            ago(clock.wall_ms(), h.at_wall)
        ));
    }
    // Finding 8: the node daemon runs an older build than its installed file.
    if let Some(line) = crate::swarm::receive::daemon_replaced(ws) {
        out.push_str(&line);
        out.push('\n');
    }
    // F-A: the self-check's "own jobs" item can never pass.
    if let Some(cause) = crate::swarm::beat::jobs_beat_cause(ws) {
        out.push_str(&format!("self-check: own jobs: {cause}\n"));
    }
    if let Some(line) = crate::swarm::state::returning_line(ws) {
        out.push_str(&line);
        out.push('\n');
    }
    // Rule A: this node's confirmed copy, and when nothing may serve.
    let copy = crate::swarm::copy::state(ws, &local.node);
    out.push_str(&crate::swarm::copy::status_line(&copy));
    out.push('\n');
    if crate::swarm::copy::before_genesis(ws, &local, clock) {
        out.push_str(crate::swarm::copy::BEFORE_GENESIS);
        out.push('\n');
    } else if let Some(line) = stored.as_ref().and_then(|s| role::verified(&local, s).ok()).and_then(|a| crate::swarm::copy::nobody_line(&a, &local.node, &copy)) {
        out.push_str(&line);
        out.push('\n');
    }
    if let Some(s) = &stored {
        out.push_str(&format!("highest term seen: {}\nanswer: received {}\n", s.highest_term, ago(clock.wall_ms(), s.received_at_wall)));
    } else {
        out.push_str("answer: none stored\n");
    }
    let rs = report::load_state(ws);
    match (rs.last_attempt_wall, &rs.last_error) {
        (None, _) => out.push_str("last report: none\n"),
        (Some(at), None) => out.push_str(&format!("last report: {}, answered\n", ago(clock.wall_ms(), at))),
        (Some(at), Some(w)) => out.push_str(&format!("last report: {}, failed ({w})\n", ago(clock.wall_ms(), at))),
    }
    // S2b: the outage path.
    let o = crate::swarm::outage::load(ws);
    if o.active {
        let e = crate::swarm::outage::end(&o).map(|e| format!("{:.1} s", e.saturating_sub(clock.now()).as_secs_f64())).unwrap_or_else(|| "none (not every peer has promised)".into());
        out.push_str(&format!("outage path: on (term {}); the outage permit ends in {e}\n", o.term));
        for p in &o.peers {
            let state = match (p.answered, p.last_refusal) {
                (true, None) => "promised".to_string(),
                (true, Some(r)) => r.text().to_string(),
                (false, _) => "no answer".into(),
            };
            out.push_str(&format!("  peer {}: {state}\n", p.node));
        }
    } else {
        out.push_str("outage path: off\n");
    }
    if let Some(n) = &o.notice {
        out.push_str(&format!("outage message due: {}\n", n.text));
    }
    let probe = Action { kind: ActionKind::StatusProbe, max: Duration::ZERO };
    match {
        #[cfg(test)]
        let permit = gate::permit_with(ws, &local, clock, &probe);
        #[cfg(not(test))]
        let permit = gate::permit_for(&probe);
        permit
    } {
        Ok(_) => out.push_str("permit: yes\n"),
        Err(r) => out.push_str(&format!("permit: no ({})\n", r.text())),
    }
    out
}

/// `nucleus swarm transport WORDS…`: the database from the tool's words
/// (a closed form, `receive::transport_db`), the peer and term from the
/// environment the sender set, the stream over the peer's clone route.
async fn transport(settings: &crate::config::Settings, words: &[String]) -> Result<()> {
    use crate::swarm::clone::{ENV_NONCE, ENV_PEER, ENV_SHA, ENV_TERM};
    let ws = settings.workspace_root()?;
    // Fix round M2: the transport carries only the sender job's clones. A
    // session, a worker task or a turn that read an agent message is refused
    // (decided from the process tree, ADR-033; as for every caller check,
    // this is not isolation: the signer's check of the recorded candidate is
    // the other half).
    let caller = crate::caller::detect(&ws).await?;
    if !transport_caller_allowed(&caller) {
        anyhow::bail!("the clone transport runs only for the swarm-clone job or the operator's terminal (caller: {:?})", caller.role);
    }
    let db = crate::swarm::receive::transport_db(words)?;
    let peer = std::env::var(ENV_PEER).context("the transport program needs its peer")?;
    let term: u64 = std::env::var(ENV_TERM).context("the transport program needs its term")?.parse().context("the term is a number")?;
    let sha256 = std::env::var(ENV_SHA).context("the transport program needs the candidate's hash")?;
    let nonce = std::env::var(ENV_NONCE).context("the transport program needs the transfer's nonce")?;
    // Review L1: the transport ends at the transfer's limit, with the tool.
    let limit = settings.swarm.timing()?.clone_timeout;
    // And only while this node holds a permit for it.
    gate::permit(&ws, &Action { kind: ActionKind::CloneTransfer, max: limit }).map_err(|r| anyhow::anyhow!("no permit for the clone: {}", r.text()))?;
    let client = crate::node::client::clients(settings)?
        .into_iter()
        .find(|c| c.node() == peer)
        .with_context(|| format!("{peer} is not a peer in [nodes] peers"))?;
    let carry = async {
        let up = client.clone_stream(db, term, &sha256, &nonce).await?;
        // F-M: the tool's input and output owned, so the output closes as
        // soon as the remote side ends (the origin reads to its end).
        use std::os::fd::FromRawFd;
        // SAFETY: fds 0 and 1 are this process's standard input and output,
        // which the tool gave it; nothing else in this process uses them
        // (logs go to standard error).
        let (input, output) = unsafe { (std::os::fd::OwnedFd::from_raw_fd(0), std::os::fd::OwnedFd::from_raw_fd(1)) };
        crate::swarm::receive::carry_stdio(up, input, output).await.context("carrying the clone")
    };
    tokio::time::timeout(limit, carry).await.map_err(|_| anyhow::anyhow!("the clone transport took longer than clone_timeout"))?
}

/// Rule A: genesis is the operator's, at his own terminal (not a session,
/// a worker, a job, or a turn that read an agent message).
pub fn genesis_caller_allowed(c: &crate::caller::Caller) -> bool {
    c.role == crate::caller::Role::Operator && c.is_human_terminal()
}

/// The callers the clone transport serves: a detached process (the
/// `swarm-clone` job) or the operator at his own terminal.
pub fn transport_caller_allowed(c: &crate::caller::Caller) -> bool {
    match c.role {
        crate::caller::Role::Detached => c.inbound_hop == 0,
        crate::caller::Role::Operator => c.is_human_terminal(),
        _ => false,
    }
}

/// The resident sender: one cycle every `clone_every` while this node may
/// clone (a permit); idle otherwise.
async fn clone_run(settings: &crate::config::Settings, ws: &Path) -> Result<()> {
    use crate::swarm::clone::{self, LivePermit, PermitSource, Sender, ToolTransfer};
    let mut said_idle = false;
    let mut tool: Option<crate::work::tools::Pin> = None;
    let mut attention_ready = false;
    let mut last = std::collections::HashMap::new();
    let configured: Vec<String> = settings.nodes.peers.iter().map(|p| p.name.clone()).collect();
    loop {
        let local = Local::load(ws)?;
        let every = local.cfg.timing().map(|t| t.clone_every).unwrap_or(Duration::from_secs(10));
        if !local.cfg.enabled {
            let _ = crate::swarm::clone_health::clear(ws);
            if !said_idle {
                eprintln!("swarm clone: [swarm] enabled = false; idle");
                said_idle = true;
            }
            tokio::time::sleep(Duration::from_secs(60)).await;
            continue;
        }
        let limit = local.cfg.timing()?.clone_timeout;
        if tool.is_none() {
            match clone::tool(&local.cfg) {
                Ok(p) => match clone::check_version(&p).await {
                    Ok(_) => {
                        clone::write_transport_script(ws, &std::env::current_exe()?)?;
                        tool = Some(p);
                    }
                    Err(e) => tracing::warn!(err = %format!("{e:#}"), "swarm clone: the tool cannot be used"),
                },
                Err(e) => tracing::warn!(err = %format!("{e:#}"), "swarm clone: the tool is not pinned"),
            }
        }
        let permit = LivePermit(ws.to_path_buf());
        let now_wall = || chrono::Utc::now().timestamp_millis();
        let cloning = permit.permit(limit);
        if cloning.is_ok() && (!attention_ready || !ws.join(crate::attention::DB).is_file()) {
            // A ledger no one has filed to yet is part of the primary's
            // shared inventory. Prepare it through the regular migrations.
            match crate::attention::open(ws).await {
                Ok(db) => {
                    db.close().await;
                    attention_ready = true;
                }
                Err(e) => {
                    tracing::warn!(err = %format!("{e:#}"), "swarm clone: could not prepare the attention ledger");
                    tokio::time::sleep(every).await;
                    continue;
                }
            }
        }
        match (tool.clone(), cloning) {
            (Some(pin), Ok(_)) => {
                let transfer = ToolTransfer { pin, ws: ws.to_path_buf(), clients: crate::node::client::clients(settings).unwrap_or_default() };
                let mut sender = Sender { ws: ws.to_path_buf(), transfer: &transfer, permit: &permit, limit, last: std::mem::take(&mut last) };
                let peers = clone::workers(ws, &local, &configured);
                let outcomes = sender.cycle(&peers).await;
                for o in &outcomes {
                    match o {
                        clone::Outcome::Failed { peer, db, why } => tracing::warn!(peer, db, why, "swarm clone: failed"),
                        clone::Outcome::NoPermit { why } => tracing::info!(why, "swarm clone: the permit ended; the cycle stops"),
                        _ => {}
                    }
                }
                // Finding 2: a peer whose clones keep failing becomes one
                // needs-you line and one notice after clone_failing_after.
                if let Err(e) = crate::swarm::clone_health::record_cycle(ws, &outcomes, now_wall(), &configured) {
                    tracing::warn!(err = %format!("{e:#}"), "swarm clone: the clone health was not recorded");
                }
                last = sender.last;
            }
            (None, Ok(_)) => {
                // A primary whose tool cannot be used sends no clone at all.
                let failed: Vec<_> = clone::workers(ws, &local, &configured)
                    .into_iter()
                    .map(|peer| clone::Outcome::Failed { peer, db: "", why: "the clone tool cannot be used (see the swarm-clone log)".into() })
                    .collect();
                let _ = crate::swarm::clone_health::record_cycle(ws, &failed, now_wall(), &configured);
            }
            (_, Err(_)) => {
                // A node that is no longer primary sends nothing: what it
                // recorded is no longer a problem. A primary's brief
                // refusal keeps the record (and its first time).
                if !matches!(crate::swarm::switch::role_now(ws), crate::swarm::switch::NodeRole::Primary { .. }) {
                    let _ = crate::swarm::clone_health::clear(ws);
                }
            }
        }
        tokio::time::sleep(every).await;
    }
}

/// `nucleus swarm clone status`: the tool and every recorded clone.
pub async fn clone_status(ws: &Path) -> String {
    let mut s = String::new();
    match Local::load(ws) {
        Ok(l) if !l.cfg.enabled => s.push_str("swarm: off (no clone is sent or received)\n"),
        Ok(l) => match crate::swarm::clone::tool(&l.cfg) {
            Ok(p) => s.push_str(&format!("tool: {} (pinned)\n", p.path.display())),
            Err(e) => s.push_str(&format!("tool: {e:#}\n")),
        },
        Err(e) => s.push_str(&format!("swarm settings: {e:#}\n")),
    }
    match crate::swarm::store::list(ws).await {
        Ok(rows) if rows.is_empty() => s.push_str("no clone recorded\n"),
        Ok(rows) => {
            for r in rows {
                let at = chrono::DateTime::<chrono::Utc>::from_timestamp_millis(r.at_wall).map(|t| t.to_rfc3339()).unwrap_or_default();
                s.push_str(&format!("{} {} {} term {} at {at}\n", r.direction, r.db, r.peer, r.term));
            }
        }
        Err(e) => s.push_str(&format!("the clone record cannot be read: {e:#}\n")),
    }
    s
}

#[cfg(test)]
mod exit_tests {
    #[test]
    fn disabled_swarm_reports_local_operation_only() {
        let root = tempfile::tempdir().unwrap();
        std::fs::write(root.path().join("nucleus.toml"), "[swarm]\nenabled = false\n").unwrap();
        assert_eq!(
            super::status_text(root.path(), &swarm_proto::clock::SystemClock),
            "swarm: off ([swarm] enabled = false). This node acts as primary.\n"
        );
    }

    /// `swarm enabled` and `swarm status` exit 2 when the settings cannot
    /// be read (the documented contract); other commands keep their error.
    #[test]
    fn enabled_and_status_exit_2_on_unreadable_settings() {
        use super::{settings_failure_exit, Cmd};
        assert_eq!(settings_failure_exit(&Cmd::Enabled), Some(2));
        assert_eq!(settings_failure_exit(&Cmd::Status), Some(2));
        assert_eq!(settings_failure_exit(&Cmd::Pubkey), None);
    }
}

#[cfg(test)]
mod transport_tests {
    use crate::caller::{Caller, Role};

    /// Fix round M2: the transport serves the sender job (detached) and the
    /// operator's terminal, never a session, a worker task or a turn that
    /// read an agent message.
    #[test]
    fn the_transport_refuses_sessions_workers_and_agent_turns() {
        let with = |role: Role, in_session: bool, hop: u8| Caller { role, agent: None, session_id: None, inbound_hop: hop, in_session, forwarded_from: None };
        assert!(super::transport_caller_allowed(&with(Role::Detached, false, 0)));
        assert!(super::transport_caller_allowed(&with(Role::Operator, false, 0)));
        assert!(!super::transport_caller_allowed(&with(Role::Operator, true, 0)), "a session the operator started");
        assert!(!super::transport_caller_allowed(&with(Role::Operator, false, 1)), "a turn that read an agent message");
        assert!(!super::transport_caller_allowed(&with(Role::Worker { task_id: None }, true, 0)));
        assert!(!super::transport_caller_allowed(&with(Role::Session { kind: "agent".into() }, true, 0)));
        assert!(!super::transport_caller_allowed(&with(Role::Unknown("x".into()), false, 0)));
    }

    /// Rule A: genesis only at the operator's own terminal.
    #[test]
    fn genesis_is_refused_for_sessions_workers_jobs_and_agent_turns() {
        let with = |role: Role, in_session: bool, hop: u8| Caller { role, agent: None, session_id: None, inbound_hop: hop, in_session, forwarded_from: None };
        assert!(super::genesis_caller_allowed(&with(Role::Operator, false, 0)));
        assert!(!super::genesis_caller_allowed(&with(Role::Operator, true, 0)), "a session the operator started");
        assert!(!super::genesis_caller_allowed(&with(Role::Operator, false, 1)), "a turn that read an agent message");
        assert!(!super::genesis_caller_allowed(&with(Role::Detached, false, 0)), "a job");
        assert!(!super::genesis_caller_allowed(&with(Role::Worker { task_id: None }, true, 0)));
        assert!(!super::genesis_caller_allowed(&with(Role::Session { kind: "agent".into() }, true, 0)));
    }
}
