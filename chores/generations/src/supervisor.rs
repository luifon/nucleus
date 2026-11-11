//! The window supervisor (ADR-043 §3).
//!
//! It runs from `<dir>/supervisor/nucleus`, a copy of the rollback target's
//! binary, never from the candidate. It holds `supervisor.lock` for its
//! lifetime (one supervisor at a time), runs the checks against the
//! installed candidate as child processes with a deadline, sends the
//! alerts, applies the operator's answers recorded in `window.json`, and
//! performs the rollback. It exits when no window is open.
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
use crate::window::{AlertKind, CheckResult, EndReason, Next, Round, Status, Window};
use anyhow::Result;
use nucleus_core::config::GenerationsConfig;
use std::time::Duration;

/// Longest sleep between two looks at `window.json` (answers from the
/// operator are seen within this time).
const POLL: Duration = Duration::from_secs(1);

/// The check commands of one round.
pub fn run_round(l: &Layout, cfg: &GenerationsConfig, w: &Window) -> Result<Round> {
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
        if r.restored.is_empty() {
            s.push_str(" Binary only; no data was lost.");
        } else {
            s.push_str(&format!(" Restored: {}. Writes lost:\n{}", r.restored.join(", "), rollback::describe_lost(&r.lost)));
            if let Some(d) = &r.replaced_dir {
                s.push_str(&format!("\nThe databases before the restore are kept in {}.", d.display()));
            }
            s.push_str(" Every approval and confirmation that was waiting must be given again.");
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

    pub fn abandoned(w: &Window, why: &str) -> String {
        format!("⚠️ The check window of generation {} stopped: {why}. No automatic rollback.", w.candidate)
    }
}

/// Run until no window is open. Returns when the supervisor ends.
pub fn supervise(l: &Layout, cfg_loader: &dyn Fn() -> Result<GenerationsConfig>, deps: &Deps) -> Result<()> {
    let Some(_running) = store::FileLock::try_acquire(&l.supervisor_lock())? else {
        eprintln!("another window supervisor runs; exiting");
        return Ok(());
    };
    let mut running = Some(_running);
    loop {
        let cfg = cfg_loader()?;
        let now = chrono::Utc::now().timestamp();
        let lock = store::FileLock::acquire(&l.lock_path())?;
        let Some(mut w) = store::read_json::<Window>(&l.window_path())? else {
            drop(running.take());
            drop(lock);
            return Ok(());
        };
        if !w.is_open() {
            drop(running.take());
            drop(lock);
            return Ok(());
        }
        if w.apply_lengths(cfg.window()?.as_secs(), cfg.interval()?.as_secs()) {
            store::write_json(&l.window_path(), &w)?;
        }
        // The installed file must still be the candidate.
        if let Some(why) = installed_mismatch(l, &w) {
            w.close(Status::Abandoned, now, why.clone());
            finish(l, &w)?;
            drop(lock);
            deps.alerter.alert(&format!("{}:abandoned", w.id), &texts::abandoned(&w, &why));
            continue;
        }
        match w.next(now) {
            Next::Done => {
                drop(running.take());
                drop(lock);
                return Ok(());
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
                drop(lock);
                // Alert-first: a build that never failed is accepted silently.
                if reason == EndReason::Operator || w.alerted {
                    deps.alerter.alert(&format!("{}:accepted", w.id), &texts::kept(&w, reason));
                }
            }
            Next::RollBack(reason) => {
                let why = match reason {
                    EndReason::Operator => "the operator asked to roll back now".to_string(),
                    EndReason::WindowEnd => format!(
                        "the checks still failed at the end of the window: {}",
                        w.last_round.as_ref().map(|r| r.failed_names().join(", ")).unwrap_or_default()
                    ),
                };
                let req = rollback::Request { target: w.target, chain: w.chain.clone(), reason: why.clone(), restore_allowed: true };
                match rollback::run(l, deps, &req) {
                    Ok(report) => {
                        w.close(Status::RolledBack, chrono::Utc::now().timestamp(), why.clone());
                        finish(l, &w)?;
                        drop(lock);
                        deps.alerter.alert(&format!("{}:rolled-back", w.id), &texts::rolled_back(&report, &why));
                    }
                    Err(e) => {
                        w.close(Status::Abandoned, chrono::Utc::now().timestamp(), format!("rollback failed: {e:#}"));
                        finish(l, &w)?;
                        drop(lock);
                        deps.alerter.alert(&format!("{}:rollback-failed", w.id), &texts::rollback_failed(&w, &e));
                    }
                }
            }
            Next::RunChecks { .. } => {
                drop(lock);
                let round = run_round(l, &cfg, &w)?;
                let lock = store::FileLock::acquire(&l.lock_path())?;
                let Some(mut current) = store::read_json::<Window>(&l.window_path())? else { continue };
                if current.id != w.id || !current.is_open() {
                    continue; // replaced by a fix, or answered meanwhile
                }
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
    rollback::plan(l, w.target, &w.chain).map(|p| p.restores.into_iter().map(|(d, _)| d).collect()).unwrap_or_default()
}

/// Record an operator answer for the open window. The supervisor applies it.
pub fn answer(l: &Layout, decision: crate::window::Decision) -> Result<Window> {
    let _lock = store::FileLock::acquire(&l.lock_path())?;
    let Some(mut w) = store::read_json::<Window>(&l.window_path())? else {
        anyhow::bail!("no check window is open");
    };
    if !w.is_open() {
        anyhow::bail!("no check window is open (the last one, for generation {}, is {:?})", w.candidate, w.status);
    }
    w.decision = Some(decision);
    store::write_json(&l.window_path(), &w)?;
    Ok(w)
}
