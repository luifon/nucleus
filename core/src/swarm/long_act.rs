//! Long acts (package S3): an outward act whose maximum is longer than
//! `[swarm] act_max` asks the decider for a long answer before it starts.
//!
//! The gate writes a request here when a long act finds the stored answer
//! too short; the reporter's next report asks for the largest validity the
//! live requests need ([`wanted`]); the decider gives it only to the node it
//! names as primary, at most `MAX_VALIDITY` (`swarm_proto::wire`), and holds
//! for it. The act starts on a later attempt, when the stored answer covers
//! its whole maximum; its permit removes the request when the act ends
//! (`gate::Permit`'s drop), and a request that is not renewed ends by itself
//! after [`REQUEST_LIFE`] beyond its validity, so the reports return to the
//! normal validity.
//!
//! One file per request in `memory/swarm/long-acts/` (per machine, never
//! cloned, not writable by sessions). The key is the call site's stable
//! name of the act (a run's push, a queued row), so a retry renews the same
//! request instead of adding one.

use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use swarm_proto::clock::Clock;

/// The folder of the requests.
pub const LONG_ACTS_DIR: &str = "memory/swarm/long-acts";
/// How long a request lives beyond the validity it asks for, unless the act
/// renews or ends it.
pub const REQUEST_LIFE: Duration = Duration::from_secs(120);
const FORMAT: u32 = 1;

/// One request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Request {
    pub format: u32,
    pub boot_id: String,
    /// The validity the act needs: its maximum plus the margin, one report
    /// interval and one request, at most `MAX_VALIDITY`.
    pub want_validity_ms: u64,
    /// The sleep-counting clock's reading after which the request is void.
    pub expires_at_boot_ms: u64,
}

/// The request file of `key` (characters other than letters, digits, `-`
/// and `_` become `_`).
pub fn path(ws: &Path, key: &str) -> PathBuf {
    let name: String = key.chars().map(|c| if c.is_ascii_alphanumeric() || c == '-' || c == '_' { c } else { '_' }).take(120).collect();
    ws.join(LONG_ACTS_DIR).join(format!("{name}.json"))
}

/// Write or renew the request of `key` for `want`.
pub fn request(ws: &Path, clock: &dyn Clock, key: &str, want: Duration) -> anyhow::Result<PathBuf> {
    let boot_id = clock.boot_id().ok_or_else(|| anyhow::anyhow!("this machine's boot identity cannot be read"))?;
    let want = want.min(Duration::from_millis(swarm_proto::wire::MAX_VALIDITY_MS));
    let r = Request {
        format: FORMAT,
        boot_id,
        want_validity_ms: want.as_millis() as u64,
        expires_at_boot_ms: (clock.now() + want + REQUEST_LIFE).as_millis() as u64,
    };
    let p = path(ws, key);
    if let Some(dir) = p.parent() {
        std::fs::create_dir_all(dir)?;
    }
    super::role::write_private(&p, &serde_json::to_vec(&r)?)?;
    Ok(p)
}

/// The validity the next report asks for: the largest of the live requests
/// of this boot; None when there is none (the normal validity).
pub fn wanted(ws: &Path, clock: &dyn Clock) -> Option<u64> {
    let boot = clock.boot_id()?;
    let now = clock.now().as_millis() as u64;
    let dir = std::fs::read_dir(ws.join(LONG_ACTS_DIR)).ok()?;
    dir.flatten()
        .filter_map(|e| std::fs::read(e.path()).ok())
        .filter_map(|b| serde_json::from_slice::<Request>(&b).ok())
        .filter(|r| r.format == FORMAT && r.boot_id == boot && r.expires_at_boot_ms > now)
        .map(|r| r.want_validity_ms.min(swarm_proto::wire::MAX_VALIDITY_MS))
        .max()
}

/// Remove a request (the act ended).
pub fn end(p: &Path) {
    let _ = std::fs::remove_file(p);
}

#[cfg(test)]
mod tests {
    use super::*;
    use swarm_proto::clock::FakeClock;

    #[test]
    fn the_largest_live_request_of_this_boot_is_wanted_and_ends() {
        let d = tempfile::tempdir().unwrap();
        let c = FakeClock::new(Duration::from_secs(1000), 0);
        assert_eq!(wanted(d.path(), &c), None);
        let a = request(d.path(), &c, "work push run-1", Duration::from_secs(100)).unwrap();
        request(d.path(), &c, "wa media 7", Duration::from_secs(900)).unwrap();
        assert_eq!(wanted(d.path(), &c), Some(swarm_proto::wire::MAX_VALIDITY_MS), "bounded");
        end(&path(d.path(), "wa media 7"));
        assert_eq!(wanted(d.path(), &c), Some(100_000));
        c.advance(Duration::from_secs(100) + REQUEST_LIFE);
        assert_eq!(wanted(d.path(), &c), None, "a request not renewed ends by itself");
        request(d.path(), &c, "work push run-1", Duration::from_secs(100)).unwrap();
        c.reboot("boot-2", Duration::from_secs(5), Duration::from_secs(1));
        assert_eq!(wanted(d.path(), &c), None, "a request of another boot is void");
        assert!(a.ends_with("work_push_run-1.json"));
    }
}
