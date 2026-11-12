//! The sync gate and the monitor (ADR-047 §5).
//!
//! **Gate.** When a node starts or reconnects it does no vault work until it
//! has synced. The gate writes `syncing` (vault reads wait), then asks
//! Syncthing every `poll_secs`: the first connected peer in hierarchy order
//! (the primary first, then the others as listed in `[[vault_sync.peers]]`)
//! that shares the folder is the one it syncs with. The vault counts as
//! synced when this machine has nothing left to pull (the folder is `idle`,
//! `need` is 0) **and** there is evidence that the peer's index has
//! arrived: the peer's `remoteState` is `valid` and the connection has been
//! up for at least [`GateParams::index_settle`]. Right after a connection
//! comes up, local `need` is 0 only because the peer's changes are not
//! known yet; the settle time covers that window. The peer's own
//! completion (what the peer still needs) does not hold this machine back.
//! A connected peer whose completion cannot be read, or that does not
//! share the folder (`notSharing`, `paused`), is skipped for the next one.
//! If no peer is reachable within `reach_timeout_secs` (or the reachable
//! peer does not finish within `sync_timeout_secs`), the gate writes
//! `local`: the node works from its local copy and every vault read
//! reports the copy's age.
//!
//! **Monitor.** After the gate, [`monitor_step`] runs every `poll_secs`:
//! while synced it refreshes the time of the last confirmed sync; when every
//! peer drops it writes `local`; when the folder stays connected but out of
//! sync for longer than `sync_timeout_secs` (an error state, a file that
//! cannot be pulled, a long backlog) it writes `local` too, naming that
//! peer, and does not run the gate again for the same stuck peer; when a
//! peer comes back to a node working from its local copy (or the stuck
//! peer is in sync again) it reports a reconnect, and the caller runs the
//! gate again.

use super::state::{Phase, StateFile, SyncState};
use super::syncthing::{same_device, Api, Connected};
use crate::config::VaultSyncConfig;
use anyhow::Result;
use chrono::Utc;
use std::time::Duration;

#[derive(Debug, Clone)]
pub struct GateParams {
    pub reach_timeout: Duration,
    pub sync_timeout: Duration,
    pub poll: Duration,
    /// How long a connection must have been up before an empty local
    /// `need` counts as in sync (the peer's index has had time to arrive).
    pub index_settle: Duration,
}

/// The default [`GateParams::index_settle`]: Syncthing exchanges cluster
/// configuration and the index within seconds of connecting.
pub const INDEX_SETTLE: Duration = Duration::from_secs(20);

impl GateParams {
    pub fn from_config(cfg: &VaultSyncConfig) -> Self {
        let poll = Duration::from_secs(cfg.poll_secs.max(1));
        Self {
            reach_timeout: Duration::from_secs(cfg.reach_timeout_secs),
            sync_timeout: Duration::from_secs(cfg.sync_timeout_secs),
            poll,
            index_settle: INDEX_SETTLE.max(poll * 2),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GateOutcome {
    Synced { peer: String },
    Local { reason: String },
}

/// One look at Syncthing: the first connected peer in gate order, and
/// whether the folder is in sync with it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Observation {
    NoPeer,
    Syncing { peer: String },
    InSync { peer: String },
}

pub async fn observe(api: &dyn Api, cfg: &VaultSyncConfig, index_settle: Duration) -> Result<Observation> {
    let connected = api.connected().await?;
    let now = Utc::now();
    for peer in cfg.gate_order() {
        let Some(conn) = find_connected(&connected, &peer.device_id) else { continue };
        let completion = match api.completion(&cfg.folder_id, &peer.device_id).await {
            Ok(c) => c,
            Err(e) => {
                tracing::debug!(peer = %peer.name, "vault sync gate: skipping a peer whose completion cannot be read: {e:#}");
                continue;
            }
        };
        if matches!(completion.remote_state.as_deref(), Some("notSharing" | "paused")) {
            continue;
        }
        let status = api.folder_status(&cfg.folder_id).await?;
        let settled = conn.started_at.is_none_or(|t| (now - t).to_std().unwrap_or_default() >= index_settle);
        let index_in = completion.remote_state.as_deref().is_none_or(|s| s == "valid") && settled;
        return Ok(if status.state == "idle" && status.need_items == 0 && index_in {
            Observation::InSync { peer: peer.name.clone() }
        } else {
            Observation::Syncing { peer: peer.name.clone() }
        });
    }
    Ok(Observation::NoPeer)
}

fn find_connected<'a>(connected: &'a [Connected], device: &str) -> Option<&'a Connected> {
    connected.iter().find(|c| same_device(&c.device, device))
}

/// Run the gate: write `syncing`, then `synced` or `local`.
pub async fn run_gate(api: &dyn Api, cfg: &VaultSyncConfig, params: &GateParams, file: &StateFile) -> Result<GateOutcome> {
    let prev = file.read().ok().flatten();
    let (last_at, last_peer) = prev.map(|p| (p.last_synced_at, p.last_synced_peer)).unwrap_or((None, None));
    let started = tokio::time::Instant::now();
    let now = Utc::now();
    let mut state = SyncState {
        phase: Phase::Syncing,
        since: now,
        updated_at: now,
        peer: None,
        last_synced_at: last_at,
        last_synced_peer: last_peer,
        reason: None,
    };
    file.write(&state)?;
    tracing::info!("vault sync gate: vault work waits until the vault has synced");
    let mut sync_deadline: Option<tokio::time::Instant> = None;
    loop {
        let elapsed_reach = started.elapsed() >= params.reach_timeout;
        match observe(api, cfg, params.index_settle).await {
            Ok(Observation::InSync { peer }) => {
                let now = Utc::now();
                state = SyncState {
                    phase: Phase::Synced,
                    since: now,
                    updated_at: now,
                    peer: Some(peer.clone()),
                    last_synced_at: Some(now),
                    last_synced_peer: Some(peer.clone()),
                    reason: None,
                };
                file.write(&state)?;
                tracing::info!(%peer, "vault sync gate: synced");
                return Ok(GateOutcome::Synced { peer });
            }
            Ok(Observation::Syncing { peer }) => {
                let deadline = *sync_deadline.get_or_insert_with(|| tokio::time::Instant::now() + params.sync_timeout);
                if tokio::time::Instant::now() >= deadline {
                    let reason = format!("sync with {peer} did not finish within {} s", params.sync_timeout.as_secs());
                    return go_local(file, &mut state, reason, Some(peer));
                }
                state.peer = Some(peer);
                state.updated_at = Utc::now();
                file.write(&state)?;
            }
            Ok(Observation::NoPeer) => {
                if elapsed_reach && sync_deadline.is_none() {
                    let reason = format!("no peer reachable within {} s", params.reach_timeout.as_secs());
                    return go_local(file, &mut state, reason, None);
                }
                if let Some(d) = sync_deadline {
                    // The peer we were syncing with dropped.
                    if elapsed_reach || tokio::time::Instant::now() >= d {
                        return go_local(file, &mut state, "the peer dropped before the sync finished".into(), None);
                    }
                }
                state.peer = None;
                state.updated_at = Utc::now();
                file.write(&state)?;
            }
            Err(e) => {
                if elapsed_reach {
                    let reason = format!("Syncthing's API did not answer ({e:#})");
                    return go_local(file, &mut state, reason, None);
                }
            }
        }
        tokio::time::sleep(params.poll).await;
    }
}

/// Write `local`. `stuck_with`: a peer that is connected but whose sync
/// did not finish; the monitor does not run the gate again for it until it
/// is in sync or another peer connects.
fn go_local(file: &StateFile, state: &mut SyncState, reason: String, stuck_with: Option<String>) -> Result<GateOutcome> {
    let now = Utc::now();
    state.phase = Phase::Local;
    state.since = now;
    state.updated_at = now;
    state.peer = stuck_with;
    state.reason = Some(reason.clone());
    file.write(state)?;
    tracing::warn!(%reason, "vault sync gate: working from the local copy");
    Ok(GateOutcome::Local { reason })
}

/// What the monitor saw.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MonitorEvent {
    /// Nothing changed that needs the caller.
    Steady,
    /// A peer is reachable again after the node worked from its local copy:
    /// run the gate again.
    Reconnected,
    /// Every peer dropped (or Syncthing stopped answering): the node now
    /// works from its local copy.
    WentLocal,
}

/// One monitor pass after the gate.
pub async fn monitor_step(api: &dyn Api, cfg: &VaultSyncConfig, params: &GateParams, file: &StateFile) -> Result<MonitorEvent> {
    let Some(mut state) = file.read()? else { return Ok(MonitorEvent::Reconnected) };
    let obs = observe(api, cfg, params.index_settle).await;
    let now = Utc::now();
    match (state.phase, obs) {
        // A gate that did not finish (the process stopped): run it again.
        (Phase::Syncing, _) => Ok(MonitorEvent::Reconnected),
        (Phase::Local, Ok(Observation::NoPeer)) | (Phase::Local, Err(_)) => {
            state.updated_at = now;
            state.peer = None;
            file.write(&state)?;
            Ok(MonitorEvent::Steady)
        }
        (Phase::Local, Ok(Observation::InSync { .. })) => Ok(MonitorEvent::Reconnected),
        (Phase::Local, Ok(Observation::Syncing { peer })) => {
            if state.peer.as_deref() == Some(peer.as_str()) {
                // Still stuck with the same peer: keep working locally
                // rather than blocking reads with another gate.
                state.updated_at = now;
                file.write(&state)?;
                Ok(MonitorEvent::Steady)
            } else {
                Ok(MonitorEvent::Reconnected)
            }
        }
        (Phase::Synced, Ok(Observation::InSync { peer })) => {
            state.updated_at = now;
            state.peer = Some(peer.clone());
            state.last_synced_at = Some(now);
            state.last_synced_peer = Some(peer);
            file.write(&state)?;
            Ok(MonitorEvent::Steady)
        }
        (Phase::Synced, Ok(Observation::Syncing { peer })) => {
            let behind = state.last_synced_at.map(|t| (now - t).to_std().unwrap_or_default());
            if behind.is_none_or(|b| b > params.sync_timeout) {
                let reason = format!(
                    "connected to {peer}, but the vault has not been in sync for more than {} s",
                    params.sync_timeout.as_secs()
                );
                go_local(file, &mut state, reason, Some(peer))?;
                return Ok(MonitorEvent::WentLocal);
            }
            // Ordinary traffic: still connected, catching up.
            state.updated_at = now;
            state.peer = Some(peer);
            file.write(&state)?;
            Ok(MonitorEvent::Steady)
        }
        (Phase::Synced, Ok(Observation::NoPeer)) => {
            go_local(file, &mut state, "every peer disconnected".into(), None)?;
            Ok(MonitorEvent::WentLocal)
        }
        (Phase::Synced, Err(e)) => {
            go_local(file, &mut state, format!("Syncthing's API did not answer ({e:#})"), None)?;
            Ok(MonitorEvent::WentLocal)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::syncthing::{fake, Http};
    use super::*;
    use crate::config::VaultSyncPeer;
    use std::sync::{Arc, Mutex};

    fn cfg() -> VaultSyncConfig {
        let mut c = VaultSyncConfig::default();
        c.enabled = true;
        c.folder_id = "vault".into();
        c.peers = vec![
            VaultSyncPeer { name: "laptop".into(), device_id: "DEV-LAPTOP".into(), primary: false },
            VaultSyncPeer { name: "primary".into(), device_id: "DEV-PRIMARY".into(), primary: true },
            VaultSyncPeer { name: "desk".into(), device_id: "DEV-DESK".into(), primary: false },
        ];
        c
    }

    fn quick() -> GateParams {
        GateParams {
            reach_timeout: Duration::from_millis(400),
            sync_timeout: Duration::from_millis(800),
            poll: Duration::from_millis(20),
            index_settle: Duration::from_secs(20),
        }
    }

    async fn setup(world: fake::World) -> (fake::Shared, Http, tempfile::TempDir, StateFile) {
        let shared: fake::Shared = Arc::new(Mutex::new(world));
        let url = fake::start(shared.clone()).await;
        let api = Http::new(&url, fake::KEY).unwrap();
        let ws = tempfile::tempdir().unwrap();
        let file = StateFile::of(ws.path());
        (shared, api, ws, file)
    }

    #[test]
    fn gate_order_puts_the_primary_first() {
        let c = cfg();
        let names: Vec<_> = c.gate_order().iter().map(|p| p.name.clone()).collect();
        assert_eq!(names, ["primary", "laptop", "desk"]);
        assert!(c.validate().is_ok());
        let mut bad = c.clone();
        bad.peers[0].primary = true;
        assert!(bad.validate().is_err());
        let mut me = c.clone();
        me.primary = true;
        assert!(me.validate().is_err(), "a primary has no primary peer");
        me.peers[1].primary = false;
        assert!(me.validate().is_ok());
    }

    #[tokio::test]
    async fn waits_for_the_primary_then_reports_synced() {
        let (w, api, _ws, file) = setup(fake::World {
            connected: vec!["DEV-LAPTOP".into(), "dev-primary".into()],
            state: "syncing".into(),
            need_files: 3,
            completion: [("DEV-PRIMARY".to_string(), 40.0), ("DEV-LAPTOP".to_string(), 100.0)].into(),
            ..Default::default()
        })
        .await;
        let c = cfg();
        let w2 = w.clone();
        let file2 = file.clone();
        // While the gate runs, the state says syncing with the primary.
        let finisher = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(150)).await;
            let s = file2.read().unwrap().unwrap();
            assert_eq!(s.phase, Phase::Syncing);
            assert_eq!(s.peer.as_deref(), Some("primary"), "the primary is tried first");
            let mut w = w2.lock().unwrap();
            w.state = "idle".into();
            w.need_files = 0;
            w.completion.insert("DEV-PRIMARY".into(), 100.0);
        });
        let out = run_gate(&api, &c, &quick(), &file).await.unwrap();
        finisher.await.unwrap();
        assert_eq!(out, GateOutcome::Synced { peer: "primary".into() });
        let s = file.read().unwrap().unwrap();
        assert_eq!(s.phase, Phase::Synced);
        assert!(s.last_synced_at.is_some());
    }

    #[tokio::test]
    async fn falls_back_to_the_next_peer_in_order() {
        let (_w, api, _ws, file) = setup(fake::World {
            connected: vec!["DEV-DESK".into(), "DEV-LAPTOP".into()],
            state: "idle".into(),
            completion: [("DEV-LAPTOP".to_string(), 100.0), ("DEV-DESK".to_string(), 100.0)].into(),
            ..Default::default()
        })
        .await;
        let out = run_gate(&api, &cfg(), &quick(), &file).await.unwrap();
        assert_eq!(out, GateOutcome::Synced { peer: "laptop".into() }, "listed order after the primary");
    }

    #[tokio::test]
    async fn no_peer_within_the_timeout_works_locally_and_reads_report_age() {
        let (_w, api, ws, file) = setup(fake::World { state: "idle".into(), ..Default::default() }).await;
        // A previous sync is remembered across the restart.
        let earlier = Utc::now() - chrono::Duration::hours(5);
        file.write(&SyncState {
            phase: Phase::Synced,
            since: earlier,
            updated_at: earlier,
            peer: Some("primary".into()),
            last_synced_at: Some(earlier),
            last_synced_peer: Some("primary".into()),
            reason: None,
        })
        .unwrap();
        let t0 = std::time::Instant::now();
        let out = run_gate(&api, &cfg(), &quick(), &file).await.unwrap();
        assert!(t0.elapsed() >= Duration::from_millis(400), "waited the reach timeout");
        assert!(matches!(out, GateOutcome::Local { ref reason } if reason.contains("no peer reachable")), "{out:?}");
        let mut nodes = crate::config::NodesConfig::default();
        nodes.enabled = true;
        let n = super::super::state::guard_with(ws.path(), &nodes, &cfg(), false).await.unwrap().unwrap();
        assert!(n.contains("local copy") && n.contains("last synced 5 h") && n.contains("primary"), "{n}");
    }

    #[tokio::test]
    async fn a_peer_that_never_finishes_hits_the_sync_timeout() {
        let (_w, api, _ws, file) = setup(fake::World {
            connected: vec!["DEV-PRIMARY".into()],
            state: "syncing".into(),
            need_files: 1,
            completion: [("DEV-PRIMARY".to_string(), 50.0)].into(),
            ..Default::default()
        })
        .await;
        let out = run_gate(&api, &cfg(), &quick(), &file).await.unwrap();
        assert!(matches!(out, GateOutcome::Local { ref reason } if reason.contains("did not finish")), "{out:?}");
    }

    #[tokio::test]
    async fn syncthing_down_is_local_after_the_timeout() {
        let (_w, api, _ws, file) = setup(fake::World { broken: true, ..Default::default() }).await;
        let out = run_gate(&api, &cfg(), &quick(), &file).await.unwrap();
        assert!(matches!(out, GateOutcome::Local { ref reason } if reason.contains("did not answer")), "{out:?}");
    }

    #[tokio::test]
    async fn monitor_goes_local_on_disconnect_and_reports_reconnect() {
        let (w, api, _ws, file) = setup(fake::World {
            connected: vec!["DEV-PRIMARY".into()],
            state: "idle".into(),
            completion: [("DEV-PRIMARY".to_string(), 100.0)].into(),
            ..Default::default()
        })
        .await;
        let c = cfg();
        run_gate(&api, &c, &quick(), &file).await.unwrap();
        assert_eq!(monitor_step(&api, &c, &quick(), &file).await.unwrap(), MonitorEvent::Steady);
        w.lock().unwrap().connected.clear();
        assert_eq!(monitor_step(&api, &c, &quick(), &file).await.unwrap(), MonitorEvent::WentLocal);
        let s = file.read().unwrap().unwrap();
        assert_eq!(s.phase, Phase::Local);
        assert!(s.last_synced_at.is_some(), "the last sync is kept for the age report");
        assert_eq!(monitor_step(&api, &c, &quick(), &file).await.unwrap(), MonitorEvent::Steady);
        w.lock().unwrap().connected.push("DEV-DESK".into());
        assert_eq!(monitor_step(&api, &c, &quick(), &file).await.unwrap(), MonitorEvent::Reconnected);
        // The reconnect runs the gate again: reads wait while it runs.
        w.lock().unwrap().completion.insert("DEV-DESK".into(), 100.0);
        let out = run_gate(&api, &c, &quick(), &file).await.unwrap();
        assert_eq!(out, GateOutcome::Synced { peer: "desk".into() });
    }

    /// Review M2: right after the connection comes up (or before the peer's
    /// cluster configuration arrived) an empty local `need` is not "synced";
    /// the peer's own completion does not hold this machine back.
    #[tokio::test]
    async fn in_sync_needs_local_need_zero_and_the_peers_index() {
        let (w, api, _ws, _file) = setup(fake::World {
            connected: vec!["DEV-PRIMARY".into()],
            state: "idle".into(),
            completion: [("DEV-PRIMARY".to_string(), 40.0)].into(),
            connected_for: [("DEV-PRIMARY".to_string(), 2)].into(),
            ..Default::default()
        })
        .await;
        let c = cfg();
        let settle = Duration::from_secs(20);
        let syncing = Observation::Syncing { peer: "primary".into() };
        let in_sync = Observation::InSync { peer: "primary".into() };
        assert_eq!(observe(&api, &c, settle).await.unwrap(), syncing, "connected 2 s ago");
        w.lock().unwrap().connected_for.insert("DEV-PRIMARY".into(), 60);
        w.lock().unwrap().remote_state.insert("DEV-PRIMARY".into(), "unknown".into());
        assert_eq!(observe(&api, &c, settle).await.unwrap(), syncing, "the peer's configuration has not arrived");
        w.lock().unwrap().remote_state.insert("DEV-PRIMARY".into(), "valid".into());
        assert_eq!(observe(&api, &c, settle).await.unwrap(), in_sync, "the peer at 40% does not hold us back");
        w.lock().unwrap().need_files = 2;
        assert_eq!(observe(&api, &c, settle).await.unwrap(), syncing, "this machine still needs files");
    }

    /// Review L7: a connected peer whose completion fails or that does not
    /// share the folder is skipped for the next one in order.
    #[tokio::test]
    async fn a_peer_that_cannot_be_read_is_skipped() {
        let (w, api, _ws, file) = setup(fake::World {
            connected: vec!["DEV-PRIMARY".into(), "DEV-LAPTOP".into(), "DEV-DESK".into()],
            state: "idle".into(),
            completion_fails: vec!["DEV-PRIMARY".into()],
            remote_state: [("DEV-LAPTOP".to_string(), "notSharing".to_string())].into(),
            ..Default::default()
        })
        .await;
        let out = run_gate(&api, &cfg(), &quick(), &file).await.unwrap();
        assert_eq!(out, GateOutcome::Synced { peer: "desk".into() });
        w.lock().unwrap().connected = vec!["DEV-PRIMARY".into()];
        assert_eq!(observe(&api, &cfg(), Duration::ZERO).await.unwrap(), Observation::NoPeer);
    }

    /// Review M3: connected but out of sync for longer than the sync
    /// timeout degrades to the local copy (reads report the age), without a
    /// new gate for the same stuck peer; back in sync runs the gate again.
    #[tokio::test]
    async fn a_stuck_folder_degrades_to_local() {
        let (w, api, ws, file) = setup(fake::World {
            connected: vec!["DEV-PRIMARY".into()],
            state: "idle".into(),
            ..Default::default()
        })
        .await;
        let c = cfg();
        let p = quick();
        run_gate(&api, &c, &p, &file).await.unwrap();
        {
            let mut w = w.lock().unwrap();
            w.state = "error".into();
            w.need_files = 1;
        }
        assert_eq!(monitor_step(&api, &c, &p, &file).await.unwrap(), MonitorEvent::Steady, "within the timeout");
        tokio::time::sleep(p.sync_timeout + Duration::from_millis(50)).await;
        assert_eq!(monitor_step(&api, &c, &p, &file).await.unwrap(), MonitorEvent::WentLocal);
        let s = file.read().unwrap().unwrap();
        assert_eq!(s.phase, Phase::Local);
        assert!(s.reason.as_deref().unwrap().contains("not been in sync"), "{s:?}");
        let mut nodes = crate::config::NodesConfig::default();
        nodes.enabled = true;
        let n = super::super::state::guard_with(ws.path(), &nodes, &c, false).await.unwrap();
        assert!(n.is_some_and(|n| n.contains("local copy")));
        assert_eq!(monitor_step(&api, &c, &p, &file).await.unwrap(), MonitorEvent::Steady, "no new gate for the same stuck peer");
        {
            let mut w = w.lock().unwrap();
            w.state = "idle".into();
            w.need_files = 0;
        }
        assert_eq!(monitor_step(&api, &c, &p, &file).await.unwrap(), MonitorEvent::Reconnected);
    }
}
