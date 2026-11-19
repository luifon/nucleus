//! What a node can run and how loaded it is (ADR-047 §1, §2).
//!
//! The report has two halves. **Detected**: OS, CPU count, RAM, load, and
//! the toolchains found on PATH (a missing one is absent). **Declared** by
//! the operator in `[nodes]`: repositories (reported only when their path
//! exists), logins, and Mac-only apps (reported only on macOS, when the app
//! exists). Placement reads only this report.

use crate::config::NodesConfig;
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Capabilities {
    pub node: String,
    /// `linux` or `macos` (Rust's `std::env::consts::OS`).
    pub os: String,
    pub arch: String,
    pub cpus: u32,
    pub ram_total_mb: u64,
    pub ram_available_mb: u64,
    /// One-minute load average.
    pub load_1m: f64,
    pub toolchains: Vec<String>,
    pub repos: Vec<String>,
    pub logins: Vec<String>,
    pub mac_apps: Vec<String>,
    pub max_sessions: u32,
    pub active_sessions: u32,
    pub version: String,
    /// This machine holds the control plane's databases. Set only by the
    /// control plane for its own report; a node's claim is overwritten
    /// (`client::NodeClient::capabilities`).
    #[serde(default)]
    pub control_plane: bool,
    /// This machine has a current vault copy. Set only by the control plane
    /// for its own report until the §5 sync gate exists.
    #[serde(default)]
    pub vault: bool,
    /// This machine's instance is a test instance (ADR-049 §6 step 2). A
    /// control plane places only on nodes of its own kind; a report without
    /// the field (an older build) is a live instance's.
    #[serde(default)]
    pub test_instance: bool,
    /// The work repositories this node holds a build command for, with the
    /// command's digest (`node::command_digest`), from its own
    /// `[[work.repos]]` (ADR-049 P8 fix round, M4). Set by the daemon;
    /// placement chooses for an item only a node with the control plane's
    /// command for the item's repository.
    #[serde(default)]
    pub work_builds: std::collections::BTreeMap<String, String>,
    /// The runners this node starts with a pinned binary and a recorded
    /// choice (ADR-049 C3): `claude-code`, and `codex` when its
    /// `[agents] codex_bin` has the operator's recorded hash. Set by the
    /// daemon; empty in a report of an older build, whose worker starts only
    /// Claude Code with the default model.
    #[serde(default)]
    pub runners: Vec<String>,
}

impl Capabilities {
    pub fn free_sessions(&self) -> u32 {
        self.max_sessions.saturating_sub(self.active_sessions)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Health {
    pub node: String,
    pub ok: bool,
    pub uptime_secs: u64,
    pub active_sessions: u32,
    /// What is wrong, in words (`tmux not found`, …). Empty when ok.
    pub problems: Vec<String>,
}

/// Is `name` an executable on `path_var` (a PATH value)?
pub fn which(name: &str, path_var: &str) -> Option<PathBuf> {
    use std::os::unix::fs::PermissionsExt;
    if name.contains('/') {
        let p = PathBuf::from(name);
        return p.metadata().ok().filter(|m| m.is_file() && m.permissions().mode() & 0o111 != 0).map(|_| p);
    }
    path_var.split(':').filter(|d| !d.is_empty()).map(|d| Path::new(d).join(name)).find(|p| {
        p.metadata().map(|m| m.is_file() && m.permissions().mode() & 0o111 != 0).unwrap_or(false)
    })
}

/// Memory in MB: (total, available).
fn memory_mb() -> (u64, u64) {
    #[cfg(target_os = "linux")]
    {
        let text = std::fs::read_to_string("/proc/meminfo").unwrap_or_default();
        parse_meminfo(&text)
    }
    #[cfg(target_os = "macos")]
    {
        let mut total: u64 = 0;
        let mut size = std::mem::size_of::<u64>();
        let name = std::ffi::CString::new("hw.memsize").unwrap();
        // SAFETY: the buffer is a u64 of the size passed.
        unsafe {
            libc::sysctlbyname(name.as_ptr(), &mut total as *mut u64 as *mut libc::c_void, &mut size, std::ptr::null_mut(), 0);
        }
        let avail = std::process::Command::new("vm_stat")
            .output()
            .ok()
            .map(|o| parse_vm_stat(&String::from_utf8_lossy(&o.stdout)))
            .unwrap_or(0);
        (total / (1024 * 1024), avail / (1024 * 1024))
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        (0, 0)
    }
}

/// `/proc/meminfo` → (MemTotal, MemAvailable) in MB.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
fn parse_meminfo(text: &str) -> (u64, u64) {
    let field = |k: &str| -> u64 {
        text.lines()
            .find(|l| l.starts_with(k))
            .and_then(|l| l.split_whitespace().nth(1))
            .and_then(|v| v.parse::<u64>().ok())
            .unwrap_or(0)
            / 1024
    };
    (field("MemTotal:"), field("MemAvailable:"))
}

/// `vm_stat` → available bytes (free + inactive + speculative pages).
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
fn parse_vm_stat(text: &str) -> u64 {
    let page: u64 = text
        .lines()
        .next()
        .and_then(|l| l.split("page size of ").nth(1))
        .and_then(|r| r.split_whitespace().next())
        .and_then(|v| v.parse().ok())
        .unwrap_or(4096);
    let pages = |k: &str| -> u64 {
        text.lines()
            .find(|l| l.starts_with(k))
            .and_then(|l| l.rsplit(':').next())
            .and_then(|v| v.trim().trim_end_matches('.').parse::<u64>().ok())
            .unwrap_or(0)
    };
    (pages("Pages free") + pages("Pages inactive") + pages("Pages speculative")) * page
}

fn load_1m() -> f64 {
    let mut l = [0f64; 3];
    // SAFETY: the buffer holds three doubles.
    let n = unsafe { libc::getloadavg(l.as_mut_ptr(), 3) };
    if n >= 1 { l[0] } else { 0.0 }
}

fn mac_app_exists(name: &str) -> bool {
    if name.contains('/') || name.contains("..") {
        return false;
    }
    ["/Applications", "/System/Applications"].iter().any(|d| Path::new(d).join(format!("{name}.app")).exists())
}

/// The report for this machine. `active` is the number of sessions it runs
/// now.
pub fn detect(cfg: &NodesConfig, active: u32) -> Capabilities {
    let path_var = std::env::var("PATH").unwrap_or_default();
    let (ram_total_mb, ram_available_mb) = memory_mb();
    let os = std::env::consts::OS.to_string();
    let mut toolchains: Vec<String> =
        cfg.toolchains.iter().filter(|t| which(t, &path_var).is_some()).cloned().collect();
    toolchains.sort();
    toolchains.dedup();
    Capabilities {
        node: cfg.name.clone(),
        cpus: std::thread::available_parallelism().map(|n| n.get() as u32).unwrap_or(1),
        ram_total_mb,
        ram_available_mb,
        load_1m: load_1m(),
        toolchains,
        repos: cfg
            .repos
            .iter()
            .filter(|r| crate::config::expand_home(&r.path).is_dir())
            .map(|r| r.name.clone())
            .collect(),
        logins: cfg.logins.clone(),
        mac_apps: if os == "macos" { cfg.mac_apps.iter().filter(|a| mac_app_exists(a)).cloned().collect() } else { vec![] },
        os,
        arch: std::env::consts::ARCH.to_string(),
        max_sessions: cfg.max_sessions,
        active_sessions: active,
        version: env!("CARGO_PKG_VERSION").to_string(),
        control_plane: false,
        vault: false,
        test_instance: cfg.test_instance,
        work_builds: Default::default(),
        runners: Default::default(),
    }
}

/// The node's health: the tools a session needs are present.
pub fn health(cfg: &NodesConfig, active: u32, uptime_secs: u64) -> Health {
    let path_var = std::env::var("PATH").unwrap_or_default();
    let mut problems = Vec::new();
    if which("tmux", &path_var).is_none() {
        problems.push("tmux not found on PATH".to_string());
    }
    let claude = crate::claude_session::claude_bin();
    if which(&claude, &path_var).is_none() {
        problems.push(format!("the claude binary ({claude}) not found"));
    }
    Health { node: cfg.name.clone(), ok: problems.is_empty(), uptime_secs, active_sessions: active, problems }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn missing_toolchains_and_repos_are_absent() {
        let dir = tempfile::tempdir().unwrap();
        let bin = dir.path().join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        let tool = bin.join("faketool");
        std::fs::write(&tool, "#!/bin/sh\n").unwrap();
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&tool, std::fs::Permissions::from_mode(0o755)).unwrap();
        let path = bin.to_string_lossy().to_string();
        assert!(which("faketool", &path).is_some());
        assert!(which("absenttool", &path).is_none());

        let mut cfg = NodesConfig::default();
        cfg.name = "n1".into();
        cfg.toolchains = vec![tool.to_string_lossy().into_owned(), "/nonexistent/tool".into()];
        cfg.repos = vec![
            crate::config::NodeRepo { name: "here".into(), path: dir.path().to_string_lossy().into_owned() },
            crate::config::NodeRepo { name: "gone".into(), path: "/nonexistent/repo".into() },
        ];
        cfg.logins = vec!["gh".into()];
        cfg.mac_apps = vec!["../../etc".into()];
        let c = detect(&cfg, 1);
        assert_eq!(c.toolchains, vec![tool.to_string_lossy().into_owned()]);
        assert_eq!(c.repos, vec!["here"]);
        assert_eq!(c.logins, vec!["gh"]);
        assert!(c.mac_apps.is_empty());
        // The traversal guard itself, on every platform (the report above is
        // empty off macOS whatever the guard does).
        assert!(!mac_app_exists("../../etc") && !mac_app_exists("a/b") && !mac_app_exists(".."));
        // Only the control plane claims its databases and the vault.
        assert!(!c.control_plane && !c.vault);
        assert_eq!(c.os, std::env::consts::OS);
        assert!(c.cpus >= 1);
        assert_eq!(c.free_sessions(), cfg.max_sessions - 1);
    }

    #[test]
    fn memory_parsers() {
        let mi = "MemTotal:       16384000 kB\nMemFree:  1000 kB\nMemAvailable:    8192000 kB\n";
        assert_eq!(parse_meminfo(mi), (16000, 8000));
        let vm = "Mach Virtual Memory Statistics: (page size of 16384 bytes)\nPages free:      100.\nPages active: 5.\nPages inactive:  50.\nPages speculative: 10.\n";
        assert_eq!(parse_vm_stat(vm), 160 * 16384);
    }
}
