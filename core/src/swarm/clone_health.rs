//! Clone health (finding 2 after the acceptance on the final build): a
//! clone to a peer that fails continuously is one needs-you line and one
//! notice, naming the peer, the last error's class (a closed list) and the
//! repair command when the code knows it. The next confirmed clone to that
//! peer clears it.
//!
//! The sender (`nucleus swarm clone run`) records, after each cycle, the
//! first failure since the last confirmed clone per peer in
//! [`HEALTH_FILE`]; [`problems`] turns an entry older than `[swarm]
//! clone_failing_after` into the line and the notice.
use std::collections::BTreeMap;
use std::path::Path;

use anyhow::Result;
use serde::{Deserialize, Serialize};

use super::clone::Outcome;

pub const HEALTH_FILE: &str = "memory/swarm/clone-health.json";

/// The class of a clone failure, read from its error text: a closed list,
/// each with code-owned words.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum FailClass {
    /// The signer broker issues or accepts no report nonce (a broker of an
    /// older build): it refuses every primary-only request, clones too.
    SignerNoNonce,
    /// The signer broker cannot be reached.
    SignerUnreachable,
    /// The signer broker refused the request for another reason.
    SignerRefused,
    /// The peer's node daemon answered with a refusal.
    PeerRefused,
    PeerWalBlocked,
    PeerStaleWal,
    /// The peer's node daemon cannot be reached.
    PeerUnreachable,
    /// The transfer took longer than `[swarm] clone_timeout`.
    TimedOut,
    /// The transfer ran but the peer's receipt does not confirm it.
    NotConfirmed,
    /// Anything on this node (the local copy, the tool, a file).
    Local,
}

impl FailClass {
    pub fn of(why: &str) -> Self {
        let w = why.to_ascii_lowercase();
        if w.contains("clone-wal-blocked") {
            FailClass::PeerWalBlocked
        } else if w.contains("clone-stale-wal") {
            FailClass::PeerStaleWal
        } else if w.contains("report nonce") || w.contains("echoes no nonce") || w.contains("nonce of this broker") {
            FailClass::SignerNoNonce
        } else if w.contains("connecting to the signer broker") {
            FailClass::SignerUnreachable
        } else if w.contains("signer broker") {
            FailClass::SignerRefused
        } else if w.contains("took longer than its limit") {
            FailClass::TimedOut
        } else if w.contains("receipt") {
            FailClass::NotConfirmed
        } else if w.contains(" answered ") {
            FailClass::PeerRefused
        } else if w.contains("connect") || w.contains("error sending request") || w.contains("timed out") {
            FailClass::PeerUnreachable
        } else {
            FailClass::Local
        }
    }
    pub fn word(self) -> &'static str {
        match self {
            FailClass::SignerNoNonce => "signer-no-nonce",
            FailClass::SignerUnreachable => "signer-unreachable",
            FailClass::SignerRefused => "signer-refused",
            FailClass::PeerRefused => "peer-refused",
            FailClass::PeerWalBlocked => "peer-wal-blocked",
            FailClass::PeerStaleWal => "peer-stale-wal",
            FailClass::PeerUnreachable => "peer-unreachable",
            FailClass::TimedOut => "timed-out",
            FailClass::NotConfirmed => "not-confirmed",
            FailClass::Local => "local",
        }
    }
    pub fn text(self) -> &'static str {
        match self {
            FailClass::SignerNoNonce => "the signer broker issued no report nonce",
            FailClass::SignerUnreachable => "the signer broker cannot be reached",
            FailClass::SignerRefused => "the signer broker refused the clone request",
            FailClass::PeerRefused => "the peer's node daemon refused the clone",
            FailClass::PeerWalBlocked => "the peer could not checkpoint the database's non-empty write-ahead log",
            FailClass::PeerStaleWal => "the peer found a non-empty write-ahead log beside a rollback-journal replica",
            FailClass::PeerUnreachable => "the peer's node daemon cannot be reached",
            FailClass::TimedOut => "the transfer took longer than its limit",
            FailClass::NotConfirmed => "the peer's receipt does not confirm the transfer",
            FailClass::Local => "a failure on this node (see the swarm-clone log)",
        }
    }
    /// The command that repairs the cause, where the code knows it.
    pub fn repair(self) -> Option<&'static str> {
        match self {
            FailClass::SignerNoNonce => Some(
                "install this build for the signer broker with './tools/deploy/setup-signer-user.sh --apply' (as root add --workspace-user and --workspace-root) and restart the broker",
            ),
            _ => None,
        }
    }
}

/// One peer whose clones have failed since its last confirmed clone. M5
/// (review after the acceptance): per database; the peer-level fields are
/// the oldest failure and the last class of the databases that fail.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PeerHealth {
    pub failing_since_wall: i64,
    pub class: FailClass,
    pub rounds: u64,
    /// Each database whose clones to this peer have failed since its own
    /// last confirmed clone (`""`: every database, the tool could not run).
    #[serde(default)]
    pub dbs: BTreeMap<String, DbHealth>,
}

/// One database's failures to one peer since its last confirmed clone.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DbHealth {
    pub failing_since_wall: i64,
    pub class: FailClass,
    pub rounds: u64,
}

impl PeerHealth {
    /// The databases that fail, for the line (`every database` for `""`).
    pub fn databases(&self) -> String {
        if self.dbs.contains_key("") || self.dbs.is_empty() {
            return "every database".into();
        }
        self.dbs.keys().filter(|d| super::shared::shared_name(d).is_some()).cloned().collect::<Vec<_>>().join(", ")
    }
}

pub type Health = BTreeMap<String, PeerHealth>;

pub fn load(ws: &Path) -> Health {
    std::fs::read(ws.join(HEALTH_FILE))
        .ok()
        .filter(|b| b.len() <= 64 * 1024)
        .and_then(|b| serde_json::from_slice::<Health>(&b).ok())
        // An entry of the earlier per-peer format has no databases: dropped
        // (the next failure starts it again).
        .map(|h| h.into_iter().filter(|(p, e)| super::clone::valid_peer(p) && !e.dbs.is_empty()).collect())
        .unwrap_or_default()
}

fn save(ws: &Path, h: &Health) -> Result<()> {
    if h.is_empty() {
        match std::fs::remove_file(ws.join(HEALTH_FILE)) {
            Ok(()) => return Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(e) => return Err(e.into()),
        }
    }
    if let Some(d) = ws.join(HEALTH_FILE).parent() {
        std::fs::create_dir_all(d)?;
    }
    super::role::write_private(&ws.join(HEALTH_FILE), &serde_json::to_vec(h)?)
}

/// Record one cycle's outcomes. M5: per (peer, database): a confirmed
/// clone of a database clears that database only; a failure starts its
/// time (kept while it goes on) and sets its last class; an unchanged
/// database keeps its state. A peer is clear only when every database that
/// failed has had a confirmed clone since. The "every database" entry
/// (the tool could not run) is cleared by any confirmed clone to the peer.
/// L8: entries of peers no longer in `configured` (the `[nodes]` peers)
/// are dropped.
pub fn record_cycle(ws: &Path, outcomes: &[Outcome], now_wall: i64, configured: &[String]) -> Result<()> {
    let mut h = load(ws);
    let before = h.clone();
    h.retain(|p, _| configured.contains(p));
    for o in outcomes {
        if let Outcome::Sent { peer, db, .. } = o {
            if let Some(e) = h.get_mut(peer) {
                e.dbs.remove(*db);
                e.dbs.remove("");
            }
        }
    }
    let mut counted = std::collections::BTreeSet::new();
    for o in outcomes {
        if let Outcome::Failed { peer, db, why } = o {
            if !super::clone::valid_peer(peer) || !configured.contains(peer) {
                continue;
            }
            let class = FailClass::of(why);
            let e = h.entry(peer.clone()).or_insert(PeerHealth { failing_since_wall: now_wall, class, rounds: 0, dbs: BTreeMap::new() });
            let d = e.dbs.entry(db.to_string()).or_insert(DbHealth { failing_since_wall: now_wall, class, rounds: 0 });
            d.class = class;
            d.rounds += 1;
            e.class = class;
            if counted.insert(peer.clone()) {
                e.rounds += 1;
            }
        }
    }
    h.retain(|_, e| !e.dbs.is_empty());
    for e in h.values_mut() {
        e.failing_since_wall = e.dbs.values().map(|d| d.failing_since_wall).min().unwrap_or(now_wall);
    }
    if h != before {
        save(ws, &h)?;
    }
    Ok(())
}

/// This node sends no clone (no permit, swarm off): nothing it recorded
/// stays a problem.
pub fn clear(ws: &Path) -> Result<()> {
    save(ws, &Health::new())
}

/// The peers with a database whose clones have failed longer than
/// `bound_ms`; each with only those databases (and their oldest time and
/// last class).
pub fn failing_past(ws: &Path, bound_ms: i64, now_wall: i64) -> Vec<(String, PeerHealth)> {
    load(ws)
        .into_iter()
        .filter_map(|(peer, mut p)| {
            p.dbs.retain(|_, d| now_wall.saturating_sub(d.failing_since_wall) >= bound_ms);
            let oldest = p.dbs.iter().min_by_key(|(_, d)| d.failing_since_wall).map(|(_, d)| (d.failing_since_wall, d.class))?;
            p.failing_since_wall = oldest.0;
            p.class = oldest.1;
            Some((peer, p))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    fn failed(peer: &str, why: &str) -> Outcome {
        Outcome::Failed { peer: peer.into(), db: "reminders.db", why: why.into() }
    }
    #[test]
    fn f2_the_classes_are_read_from_the_error_text() {
        for (why, class) in [
            ("the clone transfer ended with exit status: 1: Error: signing a clone request to node b\n\nCaused by:\n    the signer broker refused: the answer to report 7 echoes no nonce of this broker (a decider of an older build", FailClass::SignerNoNonce),
            ("the signer broker issues no report nonces (it is of an older build", FailClass::SignerNoNonce),
            ("Error: signing a request to node b\n\nCaused by:\n    0: connecting to the signer broker at /run/x/signer.sock", FailClass::SignerUnreachable),
            ("the signer broker refused: this node is not the primary now", FailClass::SignerRefused),
            ("Error: node b answered 403: clone-refused: this node was promoted", FailClass::PeerRefused),
            ("the clone transfer took longer than its limit of 30 s", FailClass::TimedOut),
            ("b recorded no receipt for this transfer", FailClass::NotConfirmed),
            ("error sending request for url (https://b/v1/swarm/clone)", FailClass::PeerUnreachable),
            ("the sent candidate could not be kept: Permission denied", FailClass::Local),
        ] {
            assert_eq!(FailClass::of(why), class, "{why}");
        }
        assert!(FailClass::SignerNoNonce.repair().unwrap().contains("setup-signer-user.sh --apply"));
        assert!(FailClass::PeerRefused.repair().is_none());
    }
    fn peers() -> Vec<String> {
        vec!["node-b".into(), "node-c".into()]
    }
    #[test]
    fn f2_a_failure_keeps_its_first_time_until_a_confirmed_clone() {
        let ws = tempfile::tempdir().unwrap();
        let w = ws.path();
        record_cycle(w, &[failed("node-b", "connecting to the signer broker at /x")], 1_000, &peers()).unwrap();
        record_cycle(w, &[failed("node-b", "the signer broker refused: echoes no nonce of this broker"), failed("node-b", "x")], 2_000, &peers()).unwrap();
        let h = load(w);
        assert_eq!(h["node-b"].failing_since_wall, 1_000);
        assert_eq!(h["node-b"].class, FailClass::Local, "the last error's class");
        assert_eq!(h["node-b"].rounds, 2);
        record_cycle(w, &[Outcome::Unchanged { peer: "node-b".into(), db: "jobs.db" }], 3_000, &peers()).unwrap();
        assert_eq!(load(w)["node-b"].failing_since_wall, 1_000, "an unchanged round does not clear it");
        assert!(failing_past(w, 600_000, 600_999).is_empty());
        assert_eq!(failing_past(w, 600_000, 601_000).len(), 1);
        record_cycle(w, &[Outcome::Sent { peer: "node-b".into(), db: "reminders.db", term: 3 }], 4_000, &peers()).unwrap();
        assert!(load(w).is_empty(), "a confirmed clone of the database that failed clears it");
        assert!(!w.join(HEALTH_FILE).exists());
        record_cycle(w, &[failed("node-b", "x")], 5_000, &peers()).unwrap();
        clear(w).unwrap();
        assert!(load(w).is_empty());
    }

    /// M5 (review after the acceptance): one database that always fails is
    /// named, while another database of the same peer clones fine.
    #[test]
    fn m5_a_database_that_keeps_failing_is_named_while_another_clones() {
        let ws = tempfile::tempdir().unwrap();
        let w = ws.path();
        let work = |why: &str| Outcome::Failed { peer: "node-b".into(), db: "work.db", why: why.into() };
        let reminders = Outcome::Sent { peer: "node-b".into(), db: "reminders.db", term: 3 };
        for t in (0..12).map(|m| 1_000 + m * 60_000) {
            record_cycle(w, &[reminders.clone(), work("the clone transfer took longer than its limit of 30 s")], t, &peers()).unwrap();
        }
        let past = failing_past(w, 600_000, 1_000 + 11 * 60_000);
        assert_eq!(past.len(), 1, "{past:?}");
        assert_eq!(past[0].1.failing_since_wall, 1_000, "the first failure's time is kept");
        assert_eq!(past[0].1.databases(), "work.db");
        assert_eq!(past[0].1.class, FailClass::TimedOut);
        // Cleared only by a confirmed clone of that database.
        record_cycle(w, &[Outcome::Sent { peer: "node-b".into(), db: "work.db", term: 3 }], 900_000, &peers()).unwrap();
        assert!(load(w).is_empty());
    }

    /// L8: a peer no longer configured keeps no entry.
    #[test]
    fn l8_a_peer_removed_from_the_settings_is_dropped() {
        let ws = tempfile::tempdir().unwrap();
        let w = ws.path();
        record_cycle(w, &[failed("node-c", "x")], 1_000, &peers()).unwrap();
        assert!(load(w).contains_key("node-c"));
        record_cycle(w, &[], 2_000, &["node-b".to_string()]).unwrap();
        assert!(load(w).is_empty(), "node-c was removed from [nodes]");
    }
}
