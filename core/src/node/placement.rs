//! Where a task runs (ADR-047 §2).
//!
//! A task declares its requirements ([`Requirements`]); placement picks a
//! node whose capability report meets them and has a free session slot,
//! and among those the one with the most free capacity. A pin names the
//! node outright; a pinned node that lacks a requirement or a free slot is
//! an error, never a silent move elsewhere.
//!
//! "Most free capacity", in order: more free session slots, then more
//! available RAM, then lower load per CPU; the node name breaks a tie, so
//! the choice is deterministic.
//!
//! **Defaults (review H1).** A task that states no requirement and no pin
//! runs on the control plane; the worker never asks [`place`] for it
//! (`tasks::place_with`). Work that needs the control plane's databases
//! (`needs:db`), the vault (`needs:vault`, until the §5 sync gate gives
//! nodes a synced copy) or the Mac (`needs:mac`, `app:<Mac app>`) declares
//! it, and [`Requirements::missing`] enforces it: only the control plane's
//! own report claims the databases and the vault, whatever a node says.

use super::capabilities::Capabilities;
use anyhow::{bail, Result};
use serde::{Deserialize, Serialize};

/// What a task needs from the machine it runs on. Empty: anything.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct Requirements {
    /// `linux` or `macos`.
    pub os: Option<String>,
    pub toolchains: Vec<String>,
    pub repos: Vec<String>,
    pub logins: Vec<String>,
    pub mac_apps: Vec<String>,
    pub min_ram_mb: Option<u64>,
    /// The task reads or writes the control plane's databases (reminders,
    /// tasks, work, WhatsApp …): it runs on the control plane.
    pub control_plane: bool,
    /// The task reads or writes the Obsidian vault: it runs where the vault
    /// is current (the control plane until the §5 sync gate exists).
    pub vault: bool,
}

impl Requirements {
    pub fn is_empty(&self) -> bool {
        *self == Self::default()
    }

    /// Requirements that only the control plane meets (`needs:db`,
    /// `needs:vault`) and nothing else.
    pub fn only_control_plane(&self) -> bool {
        let mut rest = self.clone();
        rest.control_plane = false;
        rest.vault = false;
        rest.is_empty()
    }

    /// What every task a chat session starts declares: its brief comes from a
    /// conversation that keeps reminders, tasks and notes on the control
    /// plane, so it needs the databases and the vault.
    pub fn chat_default() -> Self {
        Self { control_plane: true, vault: true, ..Self::default() }
    }

    /// Parse `os:linux,toolchain:cargo,repo:x,login:gh,app:Mail,ram:8192,
    /// needs:db,needs:vault,needs:mac` (the `tasks start --requires` form).
    /// Repeated keys add up.
    pub fn parse(spec: &str) -> Result<Self> {
        let mut r = Self::default();
        for part in spec.split(',').map(str::trim).filter(|p| !p.is_empty()) {
            let Some((k, v)) = part.split_once(':') else {
                bail!("requirement {part:?} must look like key:value (os, toolchain, repo, login, app, ram)");
            };
            let v = v.trim().to_string();
            if v.is_empty() {
                bail!("requirement {part:?} has no value");
            }
            match k.trim() {
                "os" => {
                    if !matches!(v.as_str(), "linux" | "macos") {
                        bail!("os must be linux or macos, not {v:?}");
                    }
                    if r.os.as_ref().is_some_and(|o| o != &v) {
                        bail!("two different os requirements");
                    }
                    r.os = Some(v)
                }
                "toolchain" => r.toolchains.push(v),
                "repo" => r.repos.push(v),
                "login" => r.logins.push(v),
                "app" => r.mac_apps.push(v),
                "ram" => r.min_ram_mb = Some(v.parse().map_err(|_| anyhow::anyhow!("ram:{v} is not a number of MB"))?),
                "needs" => match v.as_str() {
                    "db" => r.control_plane = true,
                    "vault" => r.vault = true,
                    "mac" => {
                        if r.os.as_deref().is_some_and(|o| o != "macos") {
                            bail!("two different os requirements");
                        }
                        r.os = Some("macos".into())
                    }
                    other => bail!("needs:{other} is unknown (needs:db, needs:vault, needs:mac)"),
                },
                other => bail!("unknown requirement key {other:?} (os, toolchain, repo, login, app, ram, needs)"),
            }
        }
        Ok(r)
    }

    /// What `c` lacks of these requirements, in words. Empty: it meets them.
    pub fn missing(&self, c: &Capabilities) -> Vec<String> {
        let mut out = Vec::new();
        if let Some(os) = &self.os {
            if &c.os != os {
                out.push(format!("os {os}"));
            }
        }
        // A Mac-only app implies macOS.
        if !self.mac_apps.is_empty() && c.os != "macos" {
            out.push("macOS (for a Mac-only app)".into());
        }
        let lacks = |have: &[String], want: &[String], what: &str, out: &mut Vec<String>| {
            for w in want {
                if !have.iter().any(|h| h == w) {
                    out.push(format!("{what} {w}"));
                }
            }
        };
        if self.control_plane && !c.control_plane {
            out.push("the control plane's databases".into());
        }
        if self.vault && !c.vault {
            out.push("a current vault copy".into());
        }
        lacks(&c.toolchains, &self.toolchains, "toolchain", &mut out);
        lacks(&c.repos, &self.repos, "repo", &mut out);
        lacks(&c.logins, &self.logins, "login", &mut out);
        lacks(&c.mac_apps, &self.mac_apps, "app", &mut out);
        if let Some(min) = self.min_ram_mb {
            if c.ram_total_mb < min {
                out.push(format!("{min} MB of RAM"));
            }
        }
        out
    }
}

/// The chosen node and why.
#[derive(Debug, Clone, PartialEq)]
pub struct Placement {
    pub node: String,
    pub reason: String,
}

fn load_per_cpu(c: &Capabilities) -> f64 {
    c.load_1m / c.cpus.max(1) as f64
}

/// Pick the node for a task. `candidates` are the reports of the reachable
/// nodes; `unreachable` names the configured nodes that did not answer
/// (only for the error text).
pub fn place(req: &Requirements, candidates: &[Capabilities], pin: Option<&str>, unreachable: &[String]) -> Result<Placement> {
    if let Some(pin) = pin {
        let Some(c) = candidates.iter().find(|c| c.node == pin) else {
            if unreachable.iter().any(|u| u == pin) {
                bail!("the task is pinned to node {pin}, which did not answer");
            }
            bail!("the task is pinned to node {pin}, which is not a configured node");
        };
        let missing = req.missing(c);
        if !missing.is_empty() {
            bail!("the task is pinned to node {pin}, which lacks: {}", missing.join(", "));
        }
        if c.free_sessions() == 0 {
            bail!("the task is pinned to node {pin}, which has no free session slot ({} running)", c.active_sessions);
        }
        return Ok(Placement { node: pin.to_string(), reason: format!("pinned to {pin}") });
    }
    let matching: Vec<&Capabilities> = candidates.iter().filter(|c| req.missing(c).is_empty()).collect();
    if matching.is_empty() {
        let why: Vec<String> =
            candidates.iter().map(|c| format!("{} lacks {}", c.node, req.missing(c).join(", "))).collect();
        let down = if unreachable.is_empty() { String::new() } else { format!("; not answering: {}", unreachable.join(", ")) };
        bail!("no node meets the task's requirements ({}{down})", if why.is_empty() { "no node answered".into() } else { why.join("; ") });
    }
    let free: Vec<&Capabilities> = matching.iter().copied().filter(|c| c.free_sessions() > 0).collect();
    if free.is_empty() {
        bail!(
            "every node that meets the task's requirements is full ({})",
            matching.iter().map(|c| c.node.as_str()).collect::<Vec<_>>().join(", ")
        );
    }
    let best = free
        .iter()
        .copied()
        .max_by(|a, b| {
            a.free_sessions()
                .cmp(&b.free_sessions())
                .then(a.ram_available_mb.cmp(&b.ram_available_mb))
                .then(load_per_cpu(b).partial_cmp(&load_per_cpu(a)).unwrap_or(std::cmp::Ordering::Equal))
                .then(b.node.cmp(&a.node))
        })
        .expect("free is not empty");
    let reason = if free.len() == 1 {
        format!("the only node with a free slot that meets the requirements ({})", best.node)
    } else {
        format!(
            "most free capacity among {}: {} free slots, {} MB RAM available",
            free.iter().map(|c| c.node.as_str()).collect::<Vec<_>>().join(", "),
            best.free_sessions(),
            best.ram_available_mb
        )
    };
    Ok(Placement { node: best.node.clone(), reason })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn node(name: &str, os: &str, free: u32, ram: u64) -> Capabilities {
        Capabilities {
            node: name.into(),
            os: os.into(),
            arch: "x86_64".into(),
            cpus: 8,
            ram_total_mb: 32_000,
            ram_available_mb: ram,
            load_1m: 1.0,
            toolchains: vec!["cargo".into(), "git".into()],
            repos: vec!["nucleus".into()],
            logins: vec!["gh".into()],
            mac_apps: if os == "macos" { vec!["Mail".into()] } else { vec![] },
            max_sessions: 4,
            active_sessions: 4 - free,
            version: "0".into(),
            control_plane: false,
            vault: false,
            test_instance: false,
            work_builds: Default::default(),
            runners: Default::default(),
        }
    }

    #[test]
    fn mac_only_app_goes_to_the_mac() {
        let nodes = [node("mac", "macos", 1, 2_000), node("homelab", "linux", 4, 30_000)];
        let r = Requirements::parse("app:Mail").unwrap();
        assert_eq!(place(&r, &nodes, None, &[]).unwrap().node, "mac");
    }

    #[test]
    fn requirements_decide_then_capacity() {
        let nodes = [node("mac", "macos", 2, 8_000), node("homelab", "linux", 2, 30_000)];
        // Two matching nodes: more free capacity wins (equal slots, more RAM).
        assert_eq!(place(&Requirements::default(), &nodes, None, &[]).unwrap().node, "homelab");
        // More free slots beat more RAM.
        let nodes2 = [node("mac", "macos", 3, 8_000), node("homelab", "linux", 2, 30_000)];
        assert_eq!(place(&Requirements::default(), &nodes2, None, &[]).unwrap().node, "mac");
        // A linux requirement excludes the Mac.
        let r = Requirements::parse("os:linux,toolchain:cargo").unwrap();
        assert_eq!(place(&r, &nodes2, None, &[]).unwrap().node, "homelab");
        // A requirement nobody meets is an error that names what is missing.
        let e = place(&Requirements::parse("toolchain:go").unwrap(), &nodes, None, &["far".into()]).unwrap_err();
        assert!(format!("{e}").contains("toolchain go") && format!("{e}").contains("far"), "{e}");
        // A full node is skipped; all full is an error.
        let nodes3 = [node("mac", "macos", 1, 1_000), node("homelab", "linux", 0, 30_000)];
        assert_eq!(place(&Requirements::default(), &nodes3, None, &[]).unwrap().node, "mac");
        let nodes4 = [node("homelab", "linux", 0, 30_000)];
        assert!(place(&Requirements::default(), &nodes4, None, &[]).is_err());
    }

    #[test]
    fn pinned_task_goes_to_its_node_or_fails() {
        let nodes = [node("mac", "macos", 1, 1_000), node("homelab", "linux", 4, 30_000)];
        assert_eq!(place(&Requirements::default(), &nodes, Some("mac"), &[]).unwrap().node, "mac");
        // A pin is never moved: lacking a requirement or unknown is an error.
        assert!(place(&Requirements::parse("app:Mail").unwrap(), &nodes, Some("homelab"), &[]).is_err());
        assert!(place(&Requirements::default(), &nodes, Some("nowhere"), &[]).is_err());
        let e = place(&Requirements::default(), &nodes, Some("far"), &["far".into()]).unwrap_err();
        assert!(format!("{e}").contains("did not answer"));
    }

    /// Review H1: database-, vault- and Mac-bound work is declared and only
    /// the control plane / the Mac meet it, however much free capacity a
    /// node has.
    #[test]
    fn database_vault_and_mac_bound_work_stays_put() {
        let mut mac = node("mac", "macos", 1, 1_000);
        mac.control_plane = true;
        mac.vault = true;
        let homelab = node("homelab", "linux", 4, 30_000);
        let nodes = [mac, homelab];
        for spec in ["needs:db", "needs:vault", "needs:mac", "needs:db,toolchain:cargo", "app:Mail"] {
            let r = Requirements::parse(spec).unwrap();
            assert_eq!(place(&r, &nodes, None, &[]).unwrap().node, "mac", "{spec}");
            let e = place(&r, &nodes, Some("homelab"), &[]).unwrap_err();
            assert!(format!("{e}").contains("lacks"), "{spec}: {e}");
        }
        assert!(Requirements::chat_default().only_control_plane());
        assert!(!Requirements::parse("needs:db,os:linux").unwrap().only_control_plane());
        assert!(Requirements::parse("needs:cloud").is_err());
        assert!(Requirements::parse("os:linux,needs:mac").is_err());
    }

    #[test]
    fn requirement_specs() {
        let r = Requirements::parse("os:linux, toolchain:cargo,toolchain:node,repo:r,login:gh,app:Mail,ram:4096").unwrap();
        assert_eq!(r.os.as_deref(), Some("linux"));
        assert_eq!(r.toolchains, vec!["cargo", "node"]);
        assert_eq!(r.min_ram_mb, Some(4096));
        assert!(Requirements::parse("").unwrap().is_empty());
        for bad in ["os:windows", "cpu:4", "ram:lots", "toolchain:", "nocolon", "os:linux,os:macos"] {
            assert!(Requirements::parse(bad).is_err(), "{bad}");
        }
        let json = serde_json::to_string(&r).unwrap();
        assert_eq!(serde_json::from_str::<Requirements>(&json).unwrap(), r);
    }
}
