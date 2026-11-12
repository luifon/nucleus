//! The sync gate's state on this machine, and what every vault read reports
//! from it (ADR-047 §5).
//!
//! The gate and the monitor (`nucleus vault-sync run`) are the only writers
//! of `memory/vault_sync/state.json`; vault readers (`nucleus vault-search`,
//! `nucleus vault-check`, the dashboard's vault routes) read it before they
//! touch the vault:
//!
//! - **syncing** — the gate has not finished: a read waits for it (up to
//!   `[vault_sync] read_wait_secs`, none on the dashboard) and then fails.
//!   This is "no vault work until synced".
//! - **synced** — nothing to report.
//! - **local** — no peer was reachable, or the sync with a connected peer
//!   did not finish (or stayed out of sync) for `sync_timeout_secs`: the
//!   read goes ahead and reports the local copy's age (the time since this
//!   machine was last confirmed in sync with a peer).
//!
//! A missing state file, or one the monitor has not refreshed for
//! `state_stale_secs`, is reported too: the copy's age is then unknown or
//! as of the last refresh.

use crate::config::{NodesConfig, VaultSyncConfig};
use anyhow::{Context, Result};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

pub const STATE_PATH: &str = "memory/vault_sync/state.json";

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Phase {
    Syncing,
    Synced,
    Local,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct SyncState {
    pub phase: Phase,
    /// When this phase began.
    pub since: DateTime<Utc>,
    /// When the gate or the monitor last wrote this state.
    pub updated_at: DateTime<Utc>,
    /// The peer being synced with (syncing), in sync with (synced), or
    /// connected but stuck (local; the monitor does not run the gate again
    /// for it until it is in sync).
    pub peer: Option<String>,
    /// The last time this machine was confirmed in sync with a peer.
    pub last_synced_at: Option<DateTime<Utc>>,
    pub last_synced_peer: Option<String>,
    /// Why the machine works from its local copy.
    pub reason: Option<String>,
}

/// The state file of one workspace.
#[derive(Debug, Clone)]
pub struct StateFile {
    pub path: PathBuf,
}

impl StateFile {
    pub fn of(workspace_root: &Path) -> Self {
        Self { path: workspace_root.join(STATE_PATH) }
    }

    pub fn read(&self) -> Result<Option<SyncState>> {
        match std::fs::read(&self.path) {
            Ok(b) => Ok(Some(
                serde_json::from_slice(&b).with_context(|| format!("parsing {}", self.path.display()))?,
            )),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e).with_context(|| format!("reading {}", self.path.display())),
        }
    }

    /// Replace the state atomically (a reader sees the old or the new file).
    pub fn write(&self, s: &SyncState) -> Result<()> {
        let dir = self.path.parent().context("state path has no parent")?;
        std::fs::create_dir_all(dir)?;
        let mut tmp = tempfile::NamedTempFile::new_in(dir)?;
        serde_json::to_writer_pretty(&mut tmp, s)?;
        tmp.as_file().sync_all()?;
        tmp.persist(&self.path).map_err(|e| e.error)?;
        Ok(())
    }
}

/// What a vault read does, decided from the state. Pure.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Readiness {
    /// Sync is off: single-machine behaviour.
    Off,
    /// In sync with a peer; nothing to report.
    Fresh,
    /// Go ahead, and report this line with the result.
    Notice(String),
    /// The gate is running: no vault work yet.
    Wait(String),
}

pub fn assess(active: bool, state: Option<&SyncState>, now: DateTime<Utc>, stale_secs: u64) -> Readiness {
    if !active {
        return Readiness::Off;
    }
    let Some(s) = state else {
        return Readiness::Notice(
            "vault sync: the sync gate has not run on this machine; the local copy's age is unknown".into(),
        );
    };
    let last = match (&s.last_synced_at, &s.last_synced_peer) {
        (Some(t), Some(p)) => format!("last synced {} ago with {p}", age(now - *t)),
        (Some(t), None) => format!("last synced {} ago", age(now - *t)),
        _ => "never confirmed in sync".to_string(),
    };
    if (now - s.updated_at).num_seconds() > stale_secs as i64 {
        return Readiness::Notice(format!(
            "vault sync: state not refreshed for {} (the sync monitor is not running); local copy {last}",
            age(now - s.updated_at)
        ));
    }
    match s.phase {
        Phase::Synced => Readiness::Fresh,
        Phase::Local => Readiness::Notice(format!(
            "vault sync: working from the local copy for {} ({}); {last}",
            age(now - s.since),
            s.reason.as_deref().unwrap_or("no peer reachable")
        )),
        Phase::Syncing => Readiness::Wait(match &s.peer {
            Some(p) => format!("vault sync: the vault is syncing with {p}; vault work waits until it has synced"),
            None => "vault sync: the sync gate is looking for a peer; vault work waits until it has synced".into(),
        }),
    }
}

/// A duration as a short human phrase: `45 s`, `12 min`, `3 h 5 min`, `2 d 4 h`.
pub fn age(d: chrono::Duration) -> String {
    let s = d.num_seconds().max(0);
    match s {
        0..=59 => format!("{s} s"),
        60..=3599 => format!("{} min", s / 60),
        3600..=86_399 => format!("{} h {} min", s / 3600, (s % 3600) / 60),
        _ => format!("{} d {} h", s / 86_400, (s % 86_400) / 3600),
    }
}

/// The guard's error while the gate runs (as opposed to a configuration
/// that cannot be read): its text is safe to show to a client.
#[derive(Debug)]
pub struct GateRunning(pub String);

impl std::fmt::Display for GateRunning {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for GateRunning {}

/// The guard every vault read calls first. `Ok(None)`: go ahead quietly.
/// `Ok(Some(line))`: go ahead and report the line with the result. `Err`:
/// the gate is still running after `wait` (the whole `read_wait_secs` when
/// `wait` is true, none otherwise), or the configuration cannot be read.
pub async fn read_guard(workspace_root: &Path, wait: bool) -> Result<Option<String>> {
    let (nodes, cfg) = crate::config::load_vault_sync(workspace_root)?;
    guard_with(workspace_root, &nodes, &cfg, wait).await
}

pub async fn guard_with(
    workspace_root: &Path,
    nodes: &NodesConfig,
    cfg: &VaultSyncConfig,
    wait: bool,
) -> Result<Option<String>> {
    let active = cfg.active(nodes);
    if !active {
        return Ok(None);
    }
    let file = StateFile::of(workspace_root);
    let deadline = tokio::time::Instant::now()
        + if wait { std::time::Duration::from_secs(cfg.read_wait_secs) } else { std::time::Duration::ZERO };
    loop {
        let state = file.read()?;
        match assess(active, state.as_ref(), Utc::now(), cfg.state_stale_secs) {
            Readiness::Off | Readiness::Fresh => return Ok(None),
            Readiness::Notice(n) => return Ok(Some(n)),
            Readiness::Wait(why) => {
                if tokio::time::Instant::now() >= deadline {
                    return Err(GateRunning(format!("{why}; try again shortly")).into());
                }
                tokio::time::sleep(std::time::Duration::from_millis(250)).await;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    fn st(phase: Phase, updated: i64, last: Option<i64>) -> SyncState {
        let t = |s| Utc.timestamp_opt(s, 0).unwrap();
        SyncState {
            phase,
            since: t(updated - 600),
            updated_at: t(updated),
            peer: Some("homelab".into()),
            last_synced_at: last.map(t),
            last_synced_peer: last.map(|_| "homelab".into()),
            reason: Some("no peer reachable within 120 s".into()),
        }
    }

    #[test]
    fn readiness_by_phase() {
        let now = Utc.timestamp_opt(100_000, 0).unwrap();
        assert_eq!(assess(false, None, now, 300), Readiness::Off);
        assert!(matches!(assess(true, None, now, 300), Readiness::Notice(n) if n.contains("unknown")));
        assert_eq!(assess(true, Some(&st(Phase::Synced, 99_990, Some(99_990))), now, 300), Readiness::Fresh);
        assert!(matches!(assess(true, Some(&st(Phase::Syncing, 99_990, None)), now, 300), Readiness::Wait(w) if w.contains("homelab")));
        // Local: the read goes ahead and reports the copy's age.
        let r = assess(true, Some(&st(Phase::Local, 99_990, Some(100_000 - 3 * 3600 - 300))), now, 300);
        let Readiness::Notice(n) = r else { panic!("{r:?}") };
        assert!(n.contains("local copy"), "{n}");
        assert!(n.contains("last synced 3 h 5 min ago with homelab"), "{n}");
        // Never synced.
        let Readiness::Notice(n) = assess(true, Some(&st(Phase::Local, 99_990, None)), now, 300) else { panic!() };
        assert!(n.contains("never confirmed in sync"), "{n}");
        // A state the monitor stopped refreshing is reported, even "synced".
        let Readiness::Notice(n) = assess(true, Some(&st(Phase::Synced, 90_000, Some(90_000))), now, 300) else {
            panic!()
        };
        assert!(n.contains("not refreshed"), "{n}");
        // A stale "syncing" does not block reads forever.
        assert!(matches!(assess(true, Some(&st(Phase::Syncing, 90_000, None)), now, 300), Readiness::Notice(_)));
    }

    #[test]
    fn ages_read_short() {
        assert_eq!(age(chrono::Duration::seconds(5)), "5 s");
        assert_eq!(age(chrono::Duration::seconds(125)), "2 min");
        assert_eq!(age(chrono::Duration::seconds(2 * 86_400 + 4 * 3600)), "2 d 4 h");
        assert_eq!(age(chrono::Duration::seconds(-5)), "0 s");
    }

    #[tokio::test]
    async fn guard_waits_then_fails_during_the_gate_and_reports_local() {
        let ws = tempfile::tempdir().unwrap();
        let mut nodes = NodesConfig::default();
        nodes.enabled = true;
        let mut cfg = VaultSyncConfig::default();
        cfg.enabled = true;
        cfg.read_wait_secs = 0;
        let file = StateFile::of(ws.path());
        // Missing state: reported, not refused.
        assert!(guard_with(ws.path(), &nodes, &cfg, true).await.unwrap().unwrap().contains("unknown"));
        let now = Utc::now();
        let mut s = SyncState {
            phase: Phase::Syncing,
            since: now,
            updated_at: now,
            peer: None,
            last_synced_at: None,
            last_synced_peer: None,
            reason: None,
        };
        file.write(&s).unwrap();
        let e = guard_with(ws.path(), &nodes, &cfg, true).await.unwrap_err();
        assert!(e.to_string().contains("waits until it has synced"), "{e}");
        // The gate finishes while a read waits: the read goes ahead.
        cfg.read_wait_secs = 5;
        let f2 = file.clone();
        let mut done = s.clone();
        done.phase = Phase::Synced;
        tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_millis(300)).await;
            f2.write(&done).unwrap();
        });
        assert_eq!(guard_with(ws.path(), &nodes, &cfg, true).await.unwrap(), None);
        s.phase = Phase::Local;
        s.last_synced_at = Some(now - chrono::Duration::hours(2));
        file.write(&s).unwrap();
        let n = guard_with(ws.path(), &nodes, &cfg, false).await.unwrap().unwrap();
        assert!(n.contains("last synced 2 h"), "{n}");
        // Off unless [nodes] is on too.
        nodes.enabled = false;
        assert_eq!(guard_with(ws.path(), &nodes, &cfg, false).await.unwrap(), None);
    }
}
