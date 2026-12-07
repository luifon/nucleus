//! The decider's settings file (`tools/decider/decider.toml.example`). On the
//! public machine the real file is root-owned and readable by the decider's
//! user; it names the nodes by the names they report with and holds their
//! public keys, never an operator identifier.

use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::Deserialize;
use swarm_proto::duration;
use swarm_proto::wire::{InstanceKind, NodeKey};

use crate::rule::Timing;

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Raw {
    /// Per-kind sustained-clear periods; omitted kinds use one hour.
    #[serde(default)]
    problem_clear_hold: std::collections::BTreeMap<String, String>,
    instance: String,
    #[serde(default = "default_listen")]
    listen: String,
    state_file: PathBuf,
    key_file: PathBuf,
    order: Vec<String>,
    #[serde(default)]
    node: Vec<RawNode>,
    #[serde(default = "d_validity")]
    validity: String,
    #[serde(default = "d_takeover")]
    takeover_after: String,
    #[serde(default = "d_stable")]
    stable_for: String,
    #[serde(default = "d_gap")]
    stable_gap: String,
    #[serde(default = "d_grace")]
    grace: String,
    #[serde(default = "d_no_primary")]
    no_primary_after: String,
    #[serde(default = "d_push_every")]
    push_every: String,
    #[serde(default = "d_push_timeout")]
    push_timeout: String,
    #[serde(default = "d_push_ttl")]
    push_ttl: String,
    #[serde(default = "d_window")]
    replay_window: String,
    #[serde(default = "d_rate")]
    max_reports_per_minute: u32,
    #[serde(default = "d_body")]
    max_body_bytes: usize,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawNode {
    name: String,
    public_key: String,
}

fn default_listen() -> String {
    "127.0.0.1:7390".into()
}
fn d_validity() -> String {
    "60s".into()
}
fn d_takeover() -> String {
    "2m".into()
}
fn d_stable() -> String {
    "30m".into()
}
fn d_gap() -> String {
    "15s".into()
}
fn d_grace() -> String {
    "2s".into()
}
fn d_push_every() -> String {
    "5s".into()
}
fn d_push_timeout() -> String {
    "5s".into()
}
fn d_push_ttl() -> String {
    "24h".into()
}
fn d_no_primary() -> String {
    "10m".into()
}
fn d_window() -> String {
    "60s".into()
}
fn d_rate() -> u32 {
    60
}
fn d_body() -> usize {
    8192
}

/// The largest clock-rate difference the timing check allows for
/// (assumption A1).
pub const RHO: f64 = swarm_proto::wire::RHO;

/// Assumption A1 for these values: `v(1 + rho) < (v + g)(1 - rho)`.
pub fn drift_covered(validity: Duration, grace: Duration) -> bool {
    let (v, g) = (validity.as_secs_f64(), grace.as_secs_f64());
    v * (1.0 + RHO) < (v + g) * (1.0 - RHO)
}

/// The decider's settings, checked.
#[derive(Debug, Clone)]
pub struct Config {
    pub problem_clear_hold: std::collections::BTreeMap<String, Duration>,
    pub instance: InstanceKind,
    pub listen: SocketAddr,
    pub state_file: PathBuf,
    pub key_file: PathBuf,
    /// The ordered list with the keys.
    pub list: Vec<NodeKey>,
    pub timing: Timing,
    /// After how long without a primary package S13's message goes out (not
    /// used by S1).
    pub no_primary_after: Duration,
    pub push_every: Duration,
    pub push_timeout: Duration,
    pub push_ttl: Duration,
    /// A signed request whose wall-clock time differs from the decider's by
    /// more than this is refused.
    pub replay_window: Duration,
    pub max_reports_per_minute: u32,
    pub max_body_bytes: usize,
}

impl Config {
    pub fn clear_hold(&self, kind: &str) -> Duration {
        self.problem_clear_hold
            .get(kind)
            .copied()
            .unwrap_or(Duration::from_secs(3600))
    }
    pub fn load(path: &Path) -> Result<Config, String> {
        let text = std::fs::read_to_string(path)
            .map_err(|e| format!("reading {}: {e}", path.display()))?;
        let config = Self::parse(&text)?;
        if config.instance != InstanceKind::Live {
            return Err("test-copy decider mode was removed".into());
        }
        Ok(config)
    }

    pub fn parse(text: &str) -> Result<Config, String> {
        let raw: Raw = toml::from_str(text).map_err(|e| format!("decider settings: {e}"))?;
        let instance = match raw.instance.as_str() {
            "test" => InstanceKind::Test,
            "live" => InstanceKind::Live,
            other => return Err(format!("instance = {other:?}: give \"test\" or \"live\"")),
        };
        let listen: SocketAddr = raw
            .listen
            .parse()
            .map_err(|_| format!("listen = {:?} is not <address>:<port>", raw.listen))?;
        // D-S1.1: a live decider sits behind the public machine's reverse
        // proxy, so it listens on loopback only. A test decider may listen on
        // a private address (a test server's tailnet address).
        if instance == InstanceKind::Live && !listen.ip().is_loopback() {
            return Err(format!(
                "listen = {listen}: a live decider listens on loopback, behind the reverse proxy"
            ));
        }
        let d = |name: &str, v: &str| duration::parse(v).map_err(|e| format!("{name}: {e}"));
        let timing = Timing {
            validity: d("validity", &raw.validity)?,
            takeover_after: d("takeover_after", &raw.takeover_after)?,
            stable_for: d("stable_for", &raw.stable_for)?,
            stable_gap: d("stable_gap", &raw.stable_gap)?,
            grace: d("grace", &raw.grace)?,
        };
        if timing.takeover_after < timing.validity + timing.grace {
            return Err("takeover_after must be at least validity + grace".into());
        }
        // Review S1-01: the bound the hold after a start uses when the
        // stored state does not say which validity the last answer had.
        if timing.validity > crate::rule::MAX_VALIDITY {
            return Err(format!(
                "validity must be at most {} s",
                crate::rule::MAX_VALIDITY.as_secs()
            ));
        }
        // Review S1-03, assumption A1: v(1 + rho) < (v + g)(1 - rho) for clock
        // rates within rho = 0.1 %.
        if !drift_covered(timing.validity, timing.grace) {
            return Err(format!("grace is too short for validity: validity × {} must be below (validity + grace) × {}", 1.0 + RHO, 1.0 - RHO));
        }
        if d("push_ttl", &raw.push_ttl)?.as_secs() > 86_400 {
            return Err("push_ttl must be at most 24h (VAPID)".into());
        }
        if raw.order.is_empty() {
            return Err("order is empty: list the nodes that can be primary".into());
        }
        let mut list = Vec::new();
        for name in &raw.order {
            if list.iter().any(|k: &NodeKey| &k.name == name) {
                return Err(format!("order names {name:?} twice"));
            }
            let valid_name = !name.is_empty()
                && name.len() <= 64
                && name
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_');
            if !valid_name {
                return Err(format!(
                    "node name {name:?}: letters, digits, - and _ only, at most 64"
                ));
            }
            let mut nodes = raw.node.iter().filter(|n| &n.name == name);
            let (Some(n), None) = (nodes.next(), nodes.next()) else {
                return Err(format!("order names {name:?}: give exactly one [[node]] with that name and its public_key"));
            };
            if !swarm_proto::keys::valid_public_key(&n.public_key) {
                return Err(format!(
                    "[[node]] {name:?}: public_key is not a base64 Ed25519 key"
                ));
            }
            list.push(NodeKey {
                name: name.clone(),
                public_key: n.public_key.trim().to_string(),
            });
        }
        if let Some(n) = raw.node.iter().find(|n| !raw.order.contains(&n.name)) {
            return Err(format!("[[node]] {:?} is not in order", n.name));
        }
        if raw.max_reports_per_minute == 0 || raw.max_body_bytes < 512 {
            return Err(
                "max_reports_per_minute must be above 0 and max_body_bytes at least 512".into(),
            );
        }
        let mut problem_clear_hold = std::collections::BTreeMap::new();
        for (kind, value) in &raw.problem_clear_hold {
            if kind == "approvals" {
                continue;
            }
            if !crate::push::PROBLEM_KINDS.contains(&kind.as_str()) {
                return Err(format!("problem_clear_hold: unknown kind {kind:?}"));
            }
            problem_clear_hold.insert(kind.clone(), d("problem_clear_hold", value)?);
        }
        Ok(Config {
            problem_clear_hold,
            instance,
            listen,
            state_file: raw.state_file,
            key_file: raw.key_file,
            list,
            timing,
            push_every: d("push_every", &raw.push_every)?,
            push_timeout: d("push_timeout", &raw.push_timeout)?,
            push_ttl: d("push_ttl", &raw.push_ttl)?,
            no_primary_after: d("no_primary_after", &raw.no_primary_after)?,
            replay_window: d("replay_window", &raw.replay_window)?,
            max_reports_per_minute: raw.max_reports_per_minute,
            max_body_bytes: raw.max_body_bytes,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    pub(crate) fn key() -> String {
        let k = swarm_proto::keys::SigningKey::from_pkcs8(
            &swarm_proto::keys::SigningKey::generate().unwrap(),
        )
        .unwrap();
        k.public_key_b64()
    }

    fn text(extra: &str) -> String {
        format!(
            "instance = \"test\"\nstate_file = \"/s\"\nkey_file = \"/k\"\norder = [\"node-a\", \"node-b\"]\n{extra}\n[[node]]\nname = \"node-a\"\npublic_key = \"{}\"\n[[node]]\nname = \"node-b\"\npublic_key = \"{}\"\n",
            key(),
            key()
        )
    }

    #[test]
    fn the_defaults_are_the_plans_values() {
        let c = Config::parse(&text("")).unwrap();
        assert_eq!(c.timing.validity, Duration::from_secs(60));
        assert_eq!(c.timing.takeover_after, Duration::from_secs(120));
        assert_eq!(c.timing.stable_for, Duration::from_secs(1800));
        assert_eq!(c.timing.grace, Duration::from_secs(2));
        assert_eq!(c.listen.to_string(), "127.0.0.1:7390");
        assert_eq!(
            c.list.iter().map(|k| k.name.as_str()).collect::<Vec<_>>(),
            ["node-a", "node-b"]
        );
    }

    /// Reviews S1-01, S1-03: the validity bound and the drift check.
    #[test]
    fn the_validity_bound_and_the_drift_check() {
        assert!(
            Config::parse(&text("validity = \"301s\"\ntakeover_after = \"10m\"")).is_err(),
            "above the bound"
        );
        assert!(Config::parse(&text("validity = \"300s\"\ntakeover_after = \"10m\"")).is_ok());
        assert!(
            !drift_covered(Duration::from_secs(600), Duration::from_secs(1)),
            "0.6 + 0.601 > 1"
        );
        assert!(drift_covered(
            Duration::from_secs(60),
            Duration::from_secs(2)
        ));
    }

    #[test]
    fn f1_each_kind_defaults_to_a_one_hour_clear_hold_and_can_be_set_separately() {
        let c = Config::parse(&text("")).unwrap();
        for kind in crate::push::PROBLEM_KINDS {
            assert_eq!(c.clear_hold(kind), Duration::from_secs(3600));
        }
        let c = Config::parse(&text("[problem_clear_hold]\ndisk='2h'\nbackup='10m'")).unwrap();
        assert_eq!(c.clear_hold("disk"), Duration::from_secs(7200));
        assert_eq!(c.clear_hold("backup"), Duration::from_secs(600));
        assert_eq!(c.clear_hold("jobs"), Duration::from_secs(3600));
        assert!(Config::parse(&text("[problem_clear_hold]\ndisk='0s'")).is_err());
        assert!(Config::parse(&text("[problem_clear_hold]\nunknown='1h'")).is_err());
        assert_eq!(c.push_ttl, Duration::from_secs(86400));
    }

    #[test]
    fn bad_settings_are_refused() {
        assert!(Config::parse(&text("validity = \"0s\"")).is_err());
        assert!(
            Config::parse(&text("takeover_after = \"61s\"")).is_err(),
            "takeover_after < validity + grace"
        );
        assert!(Config::parse(&text("unknown = 1")).is_err());
        let live = text("").replace("\"test\"", "\"live\"");
        assert!(
            Config::parse(&live.replace("state_file", "listen = \"192.0.2.1:7390\"\nstate_file"))
                .is_err(),
            "live: loopback only"
        );
        assert!(
            Config::parse(&text("").replace("node-b\"]", "node-b\", \"node-c\"]")).is_err(),
            "a listed node without a key"
        );
        let bad_key = "instance = \"test\"\nstate_file = \"/s\"\nkey_file = \"/k\"\norder = [\"a\"]\n[[node]]\nname = \"a\"\npublic_key = \"bad\"\n";
        assert!(Config::parse(bad_key).is_err());
    }
}
