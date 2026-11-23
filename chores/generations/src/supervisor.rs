//! The window supervisor (ADR-043 §3).
//!
//! It runs from `<dir>/supervisor/nucleus`, a copy of the rollback target's
//! binary, never from the candidate. It holds `supervisor.lock` for its
//! lifetime (one supervisor at a time). On every pass it first completes a
//! transaction a crash left in the journal ([`crate::txn::recover`]), then
//! runs the checks against the installed candidate as child processes with
//! a deadline, sends the alerts, applies the operator's answers recorded in
//! `window.json`, and performs the rollback. It exits when no window and no
//! transaction is open.
//!
//! The settings come from `nucleus.toml` on every pass; when it cannot be
//! read, the settings stored with the window are used and one alert is sent
//! (review M4).
//!
//! Every change of `window.json` is made with `generations.lock` held. The
//! checks run without it; a round whose window was replaced meanwhile (a
//! fix was installed) is dropped. Before exiting, the supervisor releases
//! `supervisor.lock` while it still holds `generations.lock`, so an install
//! that opens a window right then always finds the lock free for the
//! supervisor it starts.

use crate::deps::{Deps, run_with_timeout};
use crate::rollback;
use crate::store::{self, Layout};
use crate::window::{AlertKind, CheckResult, EndReason, Next, Round, Status, Window, evaluate_services};
use anyhow::Result;
use nucleus_core::config::GenerationsConfig;
use std::time::Duration;

/// Longest sleep between two looks at `window.json` (answers from the
/// operator are seen within this time).
const POLL: Duration = Duration::from_secs(1);
/// F-L: how often a running supervisor renews the swarm's jobs beat (well
/// inside `[swarm] jobs_within`, default 3 minutes).
const BEAT_EVERY: Duration = Duration::from_secs(20);

/// Review M2: how young the running supervisor's progress mark must be for
/// another instance to write the jobs beat for it. Its loop writes the mark
/// every round (at most `POLL`, or `RECOVERY_RETRY`, plus one round's
/// work); well inside `[swarm] jobs_within` (default 3 minutes), so a hung
/// supervisor lets the beat go stale within about this time plus
/// `jobs_within`.
pub const PROGRESS_FRESH: Duration = Duration::from_secs(60);

/// What one `supervise` did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Supervised {
    /// This process held the lock and supervised until nothing was open.
    Ran,
    /// Another supervisor holds the lock; `Ok(age)`: its progress mark,
    /// written by its loop, is this young (it is alive and progressing);
    /// `Err(why)`: it is not (no mark, a mark of another boot, or too old).
    OtherRuns(std::result::Result<Duration, String>),
}

impl Supervised {
    /// Whether the jobs beat may be written: this process supervised, or
    /// the running supervisor shows progress.
    pub fn beat(&self) -> bool {
        match self {
            Supervised::Ran => true,
            Supervised::OtherRuns(r) => r.is_ok(),
        }
    }
}

#[derive(serde::Serialize, serde::Deserialize)]
struct Progress {
    boot_id: String,
    /// The sleep-counting clock (`swarm_proto::clock::boot_now`) in ms.
    boot_ms: u64,
    pid: u32,
}

/// Write the progress mark: this boot, the sleep-counting clock now.
pub fn mark_progress(l: &Layout) {
    let Some(boot_id) = swarm_proto::clock::boot_id() else { return };
    let p = Progress { boot_id, boot_ms: swarm_proto::clock::boot_now().as_millis() as u64, pid: std::process::id() };
    if let Err(e) = store::write_json(&l.supervisor_progress(), &p) {
        eprintln!("the window supervisor's progress mark was not written: {e:#}");
    }
}

/// The age of the running supervisor's progress mark, or why it shows no
/// progress.
pub fn progress_age(l: &Layout) -> std::result::Result<Duration, String> {
    let p: Progress = match store::read_json(&l.supervisor_progress()) {
        Ok(Some(p)) => p,
        Ok(None) => return Err("it has written no progress mark".into()),
        Err(e) => return Err(format!("its progress mark cannot be read ({e:#})")),
    };
    if swarm_proto::clock::boot_id().as_deref() != Some(p.boot_id.as_str()) {
        return Err("its progress mark is from another boot".into());
    }
    let age = swarm_proto::clock::boot_now().saturating_sub(Duration::from_millis(p.boot_ms));
    if age > PROGRESS_FRESH {
        return Err(format!("its last progress mark is {} s old", age.as_secs()));
    }
    Ok(age)
}

/// Pause between two attempts at completing an interrupted transaction.
const RECOVERY_RETRY: Duration = Duration::from_secs(5);

/// The check commands of one round.
pub fn run_round(l: &Layout, cfg: &GenerationsConfig, w: &Window, deps: &Deps) -> Result<Round> {
    let started_at = chrono::Utc::now().timestamp();
    let timeout = cfg.timeout()?;
    let bin = l.installed_bin();
    let mut checks = Vec::new();
    let mut run = |name: &str, program: &std::path::Path, args: Vec<String>| {
        let r = run_with_timeout(program, &args, &l.root, timeout);
        checks.push(match r {
            Ok(o) => CheckResult { name: name.to_string(), ok: o.ok, detail: o.tail },
            Err(e) => CheckResult { name: name.to_string(), ok: false, detail: format!("{e:#}") },
        });
    };
    run("version", &bin, vec!["--version".into()]);
    run("self-test", &bin, vec!["self-test".into(), "--root".into(), l.root.to_string_lossy().into_owned()]);
    if let Some((first, rest)) = cfg.service_check.split_first() {
        let program = if std::path::Path::new(first).is_absolute() { first.into() } else { l.root.join(first) };
        let args = rest.iter().map(|a| a.replace("{since}", &w.started_at.to_string())).collect();
        run("services", &program, args);
    }
    // The launchd jobs that run the binary: loaded, alive, no failed exit
    // and no restart loop since the window started (review H7).
    let boot = deps.services.boot_id().ok();
    match deps.services.health(&bin) {
        Ok(now) if !now.is_empty() => checks.push(evaluate_services(
            w.service_baseline.as_deref().unwrap_or(&[]),
            w.service_boot.as_deref(),
            &now,
            boot.as_deref(),
        )),
        Ok(_) => {}
        Err(e) => checks.push(CheckResult { name: "service-health".into(), ok: false, detail: format!("{e:#}") }),
    }
    Ok(Round { started_at, finished_at: chrono::Utc::now().timestamp(), checks })
}

/// Text of the alerts. Code-owned English, like every Nucleus notice.
pub mod texts {
    use super::*;

    pub fn local(epoch: i64) -> String {
        chrono::DateTime::from_timestamp(epoch, 0)
            .map(|t| t.with_timezone(&chrono::Local).format("%H:%M").to_string())
            .unwrap_or_else(|| epoch.to_string())
    }

    fn answers(l: &Layout) -> String {
        let bin = l.supervisor_bin();
        format!(
            "Answer \"keep it\" to keep it installed, or \"roll back now\". From a terminal: `{} generations keep` or `{} generations rollback-now`.",
            bin.display(),
            bin.display()
        )
    }

    pub fn failed(l: &Layout, w: &Window, round: &Round, snapshot_dbs: &[String]) -> String {
        let fails = round
            .checks
            .iter()
            .filter(|c| !c.ok)
            .map(|c| format!("- {}: {}", c.name, c.detail.lines().last().unwrap_or("")))
            .collect::<Vec<_>>()
            .join("\n");
        let restore = if snapshot_dbs.is_empty() {
            "the binary only; no data is lost".to_string()
        } else {
            format!("the binary and the snapshots of {}; writes made to them since the install are lost", snapshot_dbs.join(", "))
        };
        format!(
            "⚠️ Nucleus generation {} failed its checks:\n{fails}\nIf the checks still fail at {}, generation {} is installed again ({restore}). A fix installed before then cancels this. {}",
            w.candidate,
            local(w.ends_at),
            w.target,
            answers(l)
        )
    }

    pub fn recovered(w: &Window) -> String {
        format!("✅ Nucleus generation {} passes its checks again. It is rolled back only if they fail at {}.", w.candidate, local(w.ends_at))
    }

    pub fn kept(w: &Window, reason: EndReason) -> String {
        match reason {
            EndReason::Operator => format!("✅ Generation {} stays installed (kept by the operator).", w.candidate),
            EndReason::WindowEnd => format!("✅ Generation {} passed its checks at the end of the window and stays installed.", w.candidate),
        }
    }

    pub fn rolled_back(r: &rollback::Report, why: &str) -> String {
        let mut s = format!("↩️ Rolled back from generation {} to {} ({why}).", r.from, r.target);
        if r.restored.is_empty() && r.removed.is_empty() {
            s.push_str(" Binary only; no data was lost.");
        } else {
            if !r.restored.is_empty() {
                s.push_str(&format!(" Restored: {}.", r.restored.join(", ")));
            }
            if !r.removed.is_empty() {
                s.push_str(&format!(" Moved aside (created after the rollback target): {}.", r.removed.join(", ")));
            }
            s.push_str(&format!(" Writes lost:\n{}", rollback::describe_lost(&r.lost)));
            if !r.reconciled.is_empty() {
                s.push_str(&format!("\nQueued work checked against what already happened:\n{}", crate::reconcile::describe(&r.reconciled)));
            }
            if let Some(d) = &r.replaced_dir {
                s.push_str(&format!("\nThe databases before the restore are kept in {}.", d.display()));
            }
            s.push_str(" Every approval and confirmation that was waiting must be given again.");
        }
        if !r.terminated.is_empty() {
            s.push_str(&format!(
                "\nThese processes kept databases open past the wait and were stopped with a signal (rerun their work if it matters): {}.",
                r.terminated.join("; ")
            ));
        }
        if let Err(e) = &r.restarted {
            s.push_str(&format!("\nRestarting the services failed: {e}"));
        }
        s
    }

    pub fn rollback_failed(w: &Window, e: &anyhow::Error) -> String {
        format!(
            "🛑 The rollback of generation {} to {} failed: {e:#}. Nothing else is tried automatically; `nucleus generations status` shows which generation is installed.",
            w.candidate, w.target
        )
    }

    pub fn rollback_blocked(w: &Window, e: &str) -> String {
        format!(
            "🛑 The rollback of generation {} to {} cannot start: {e}. Nothing was changed; it is tried again every check interval.",
            w.candidate, w.target
        )
    }

    pub fn recovery_failed(e: &anyhow::Error) -> String {
        format!("🛑 An interrupted install or rollback could not be completed yet: {e:#}. It is tried again; `nucleus generations status` shows the journal.")
    }

    pub fn rollback_not_started(why: &str) -> String {
        format!(
            "⚠️ A rollback ({why}) was interrupted while it prepared, before it changed the binary or a database. Its preparation was undone and the stopped services run again; the check window decides again."
        )
    }

    pub fn services_started(target: u64, jobs: &[String]) -> String {
        format!("✅ The services stopped by the rollback to generation {target} run again: {}.", jobs.join(", "))
    }

    pub fn install_abandoned(generation: u64, why: &str) -> String {
        format!("⚠️ The install of generation {generation} was interrupted before the build was moved into place and was undone ({why}). The installed binary is unchanged.")
    }

    pub fn settings_unreadable(e: &anyhow::Error) -> String {
        format!("⚠️ [generations] in nucleus.toml cannot be read ({e:#}). The check window continues with the settings it started with.")
    }

    pub fn abandoned(w: &Window, why: &str) -> String {
        format!("⚠️ The check window of generation {} stopped: {why}. No automatic rollback.", w.candidate)
    }
}

/// Run until no window and no transaction is open. Returns when the
/// supervisor ends.
pub fn supervise(l: &Layout, cfg_loader: &dyn Fn() -> Result<GenerationsConfig>, deps: &Deps) -> Result<Supervised> {
    // Review H1: never act on another workspace's directory.
    store::check_owner(l)?;
    let Some(_running) = store::FileLock::try_acquire(&l.supervisor_lock())? else {
        // Review M2: the lock alone says only that a holder exists, not
        // that it works; its progress mark says whether it progresses.
        let progress = progress_age(l);
        match &progress {
            Ok(_) => eprintln!("another window supervisor runs; exiting"),
            Err(why) => eprintln!("another window supervisor holds the lock but is not progressing ({why}); exiting without the jobs beat"),
        }
        return Ok(Supervised::OtherRuns(progress));
    };
    let mut running = Some(_running);
    let mut recovery_alerted: Option<String> = None;
    let mut beat_at: Option<std::time::Instant> = None;
    loop {
        // F-L: the swarm's "own jobs" evidence while this supervisor runs:
        // during a check window it runs for the whole window and the minute
        // job cannot start again, so its end alone would leave the beat
        // stale and take the node out of the list for every upgrade. Written
        // each round while this process holds the supervisor lock; a dead
        // supervisor writes nothing.
        // Review M2: the progress mark, each round, from this loop.
        mark_progress(l);
        if beat_at.is_none_or(|t: std::time::Instant| t.elapsed() >= BEAT_EVERY) {
            nucleus_core::swarm::beat::record(&l.root, nucleus_core::swarm::beat::Beat::Generations);
            beat_at = Some(std::time::Instant::now());
        }
        let now = chrono::Utc::now().timestamp();
        let lock = store::FileLock::acquire(&l.lock_path())?;

        // 1. A transaction a crash left unfinished (reviews H1, H2).
        if l.txn_path().exists() {
            let id = crate::txn::load(l).ok().flatten().map(|t| t.id).unwrap_or_default();
            match crate::txn::recover(l, deps) {
                Ok(done) => {
                    drop(lock);
                    recovery_alerted = None;
                    match done {
                        crate::txn::Recovered::RollbackCompleted(report, why) => deps.alerter.alert(
                            &format!("{id}:recovered-rollback"),
                            &texts::rolled_back(&report, &format!("{why}; completed after an interruption")),
                        ),
                        crate::txn::Recovered::InstallAbandoned { generation, why } => {
                            deps.alerter.alert(&format!("{id}:install-abandoned"), &texts::install_abandoned(generation, &why))
                        }
                        crate::txn::Recovered::RollbackNotStarted { reason } => {
                            deps.alerter.alert(&format!("{id}:rollback-undone"), &texts::rollback_not_started(&reason))
                        }
                        crate::txn::Recovered::RollbackServicesStarted { target, jobs } => {
                            deps.alerter.alert(&format!("{id}:services-started"), &texts::services_started(target, &jobs))
                        }
                        _ => {}
                    }
                }
                Err(e) => {
                    drop(lock);
                    if recovery_alerted.as_deref() != Some(id.as_str()) {
                        deps.alerter.alert(&format!("{id}:recovery-failed"), &texts::recovery_failed(&e));
                        recovery_alerted = Some(id);
                    }
                    std::thread::sleep(RECOVERY_RETRY);
                }
            }
            continue;
        }

        let Some(mut w) = store::load_window(l)? else {
            drop(running.take());
            drop(lock);
            return Ok(Supervised::Ran);
        };
        if !w.is_open() {
            drop(running.take());
            drop(lock);
            return Ok(Supervised::Ran);
        }

        // 2. The settings (review M4).
        let cfg = match cfg_loader() {
            Ok(c) => c,
            Err(e) => {
                let fallback = w
                    .settings
                    .clone()
                    .or_else(|| store::read_json::<GenerationsConfig>(&l.settings_path()).ok().flatten())
                    .unwrap_or_default();
                if !w.settings_alerted {
                    w.settings_alerted = true;
                    store::write_json(&l.window_path(), &w)?;
                    deps.alerter.alert(&format!("{}:settings", w.id), &texts::settings_unreadable(&e));
                }
                fallback
            }
        };
        if w.apply_lengths(cfg.window()?.as_secs(), cfg.interval()?.as_secs()) {
            store::write_json(&l.window_path(), &w)?;
        }
        // The installed file must still be the candidate.
        if let Some(why) = installed_mismatch(l, &w) {
            w.close(Status::Abandoned, now, why.clone());
            finish(l, &w)?;
            let _ = store::drop_reserve(l);
            drop(lock);
            deps.alerter.alert(&format!("{}:abandoned", w.id), &texts::abandoned(&w, &why));
            continue;
        }
        // The services' state when the window started, when the install
        // could not read it (reviews H7, M1).
        if w.service_baseline.is_none() {
            w.service_baseline = Some(deps.services.health(&l.installed_bin()).unwrap_or_default());
            w.service_boot = deps.services.boot_id().ok();
            store::write_json(&l.window_path(), &w)?;
        }
        match w.next(now) {
            Next::Done => {
                drop(running.take());
                drop(lock);
                return Ok(Supervised::Ran);
            }
            Next::Wait(until) => {
                drop(lock);
                let secs = (until - now).max(0) as u64;
                std::thread::sleep(Duration::from_secs(secs).min(POLL));
            }
            Next::Accept(reason) => {
                let mut state = store::load_state(l)?;
                state.known_good = Some(w.candidate);
                store::write_json(&l.state_path(), &state)?;
                w.close(Status::Accepted, now, match reason {
                    EndReason::Operator => "kept by the operator",
                    EndReason::WindowEnd => "checks passed at the end of the window",
                });
                finish(l, &w)?;
                let _ = store::drop_reserve(l);
                // The chain is no longer protected (review M7).
                let _ = crate::install::rotate(l, &state, Some(&w));
                drop(lock);
                // Alert-first: a build that never failed is accepted silently.
                if reason == EndReason::Operator || w.alerted {
                    deps.alerter.alert(&format!("{}:accepted", w.id), &texts::kept(&w, reason));
                }
            }
            Next::RollBack(reason) => {
                if w.rollback_retry_at.is_some_and(|at| now < at) {
                    drop(lock);
                    std::thread::sleep(POLL);
                    continue;
                }
                let why = match reason {
                    EndReason::Operator => "the operator asked to roll back now".to_string(),
                    EndReason::WindowEnd => format!(
                        "the checks still failed at the end of the window: {}",
                        w.last_round.as_ref().map(|r| r.failed_names().join(", ")).unwrap_or_default()
                    ),
                };
                let req = rollback::Request {
                    target: w.target,
                    chain: w.chain.clone(),
                    reason: why.clone(),
                    restore_allowed: true,
                    window_id: Some(w.id.clone()),
                };
                match rollback::run(l, &cfg, deps, &req) {
                    Ok(report) => {
                        drop(lock);
                        deps.alerter.alert(&format!("{}:rolled-back", w.id), &texts::rolled_back(&report, &why));
                    }
                    Err(e) if e.downcast_ref::<rollback::NotStarted>().is_some() => {
                        // Nothing changed: the window stays open and the
                        // rollback is tried again after one interval.
                        let msg = format!("{e:#}");
                        let first = w.rollback_retry.is_none();
                        w.rollback_retry = Some(msg.clone());
                        w.rollback_retry_at = Some(now + w.interval_secs as i64);
                        store::write_json(&l.window_path(), &w)?;
                        drop(lock);
                        if first {
                            deps.alerter.alert(&format!("{}:rollback-blocked", w.id), &texts::rollback_blocked(&w, &msg));
                        }
                    }
                    Err(e) => {
                        // The journal holds the rollback; the next pass
                        // completes it.
                        drop(lock);
                        deps.alerter.alert(&format!("{}:rollback-interrupted", w.id), &texts::rollback_failed(&w, &e));
                    }
                }
            }
            Next::RunChecks { .. } => {
                drop(lock);
                let round = run_round(l, &cfg, &w, deps)?;
                let lock = store::FileLock::acquire(&l.lock_path())?;
                let Some(mut current) = store::load_window(l)? else { continue };
                if current.id != w.id || !current.is_open() {
                    continue; // replaced by a fix, or answered meanwhile
                }
                let _ = store::append_line(&l.rounds_log(), &serde_json::json!({ "window": current.id, "round": round }).to_string());
                let snapshot_dbs = snapshot_dbs(l, &current);
                let alert = current.record(round.clone());
                store::write_json(&l.window_path(), &current)?;
                drop(lock);
                match alert {
                    Some(AlertKind::Failed) => {
                        let key = format!("{}:failed:{}", current.id, round.started_at);
                        deps.alerter.alert(&key, &texts::failed(l, &current, &round, &snapshot_dbs));
                    }
                    Some(AlertKind::Recovered) => {
                        deps.alerter.alert(&format!("{}:recovered:{}", current.id, round.started_at), &texts::recovered(&current));
                    }
                    None => {}
                }
            }
        }
    }
}

fn finish(l: &Layout, w: &Window) -> Result<()> {
    store::write_json(&l.window_path(), w)?;
    store::append_line(&l.windows_log(), &serde_json::to_string(w)?)
}

fn installed_mismatch(l: &Layout, w: &Window) -> Option<String> {
    let want = store::load_record(l, w.candidate).ok()?.sha256;
    match store::sha256_file(&l.installed_bin()) {
        Ok(have) if have == want => None,
        Ok(_) => Some(format!("target/release/nucleus is no longer generation {} (it was replaced outside the generations)", w.candidate)),
        Err(e) => Some(format!("target/release/nucleus cannot be read: {e:#}")),
    }
}

/// The databases a rollback of this window would restore.
fn snapshot_dbs(l: &Layout, w: &Window) -> Vec<String> {
    rollback::plan(l, w.target, &w.chain).map(|p| p.dbs()).unwrap_or_default()
}

/// Record an operator answer for the open window. The supervisor applies it.
pub fn answer(l: &Layout, decision: crate::window::Decision) -> Result<Window> {
    let _lock = store::FileLock::acquire(&l.lock_path())?;
    store::check_owner(l)?;
    let Some(mut w) = store::load_window(l)? else {
        anyhow::bail!("no check window is open");
    };
    if !w.is_open() {
        anyhow::bail!("no check window is open (the last one, for generation {}, is {:?})", w.candidate, w.status);
    }
    w.decision = Some(decision);
    store::write_json(&l.window_path(), &w)?;
    Ok(w)
}
