//! `nucleus sandbox doctor`: check that this machine can run Claude Code's
//! sandbox (ADR-041 §3 stage 3 for the homelab). It reads and probes; it
//! installs and changes nothing.
//!
//! Requirements, from code.claude.com/docs/en/sandboxing (read 2026-11-11):
//!
//! - macOS: Seatbelt, through `/usr/bin/sandbox-exec`; nothing to install.
//! - Linux and WSL2: `bubblewrap` (`bwrap`, the file system isolation) and
//!   `socat` (the relay to the sandbox proxy), from the distribution's
//!   packages (`apt-get install bubblewrap socat`, `dnf install bubblewrap
//!   socat`). Claude Code runs the first `bwrap` on `PATH`. Unprivileged
//!   user namespaces must work: Ubuntu's AppArmor restriction
//!   (`kernel.apparmor_restrict_unprivileged_userns = 1`) stops
//!   `/usr/bin/bwrap` unless an AppArmor profile for it exists. ripgrep is
//!   bundled with the native Claude Code binary; the seccomp filter (Unix
//!   socket blocking) is optional (`@anthropic-ai/sandbox-runtime`).
//! - In an unprivileged container bubblewrap cannot mount a fresh `/proc`
//!   (`sandbox.enableWeakerNestedSandbox`, which weakens the isolation).

use super::Sandbox;
use serde::Serialize;
use std::path::{Path, PathBuf};
use std::process::Command;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Status {
    Ok,
    /// A requirement is not met: the sandbox will not start.
    Missing,
    /// It may start, with a limit the operator should know.
    Warn,
    Info,
}

#[derive(Debug, Clone, Serialize)]
pub struct Check {
    pub name: String,
    pub status: Status,
    pub detail: String,
    /// What the operator would run to fix it (never run by the doctor).
    pub fix: Option<String>,
}

/// The machine the checks read. A trait so the tests use a fake one.
pub trait System {
    fn os(&self) -> &str;
    /// The first `name` on `PATH`.
    fn which(&self, name: &str) -> Option<PathBuf>;
    fn read(&self, path: &Path) -> Option<String>;
    fn exists(&self, path: &Path) -> bool;
    /// Run a program; `(succeeded, stdout + stderr)`.
    fn run(&self, program: &Path, args: &[&str]) -> (bool, String);
}

pub struct Real;

impl System for Real {
    fn os(&self) -> &str {
        std::env::consts::OS
    }
    fn which(&self, name: &str) -> Option<PathBuf> {
        let path = std::env::var_os("PATH")?;
        std::env::split_paths(&path).map(|d| d.join(name)).find(|p| {
            use std::os::unix::fs::PermissionsExt;
            std::fs::metadata(p).map(|m| m.is_file() && m.permissions().mode() & 0o111 != 0).unwrap_or(false)
        })
    }
    fn read(&self, path: &Path) -> Option<String> {
        std::fs::read_to_string(path).ok()
    }
    fn exists(&self, path: &Path) -> bool {
        path.exists()
    }
    fn run(&self, program: &Path, args: &[&str]) -> (bool, String) {
        match Command::new(program).args(args).stdin(std::process::Stdio::null()).output() {
            Ok(o) => {
                let mut s = String::from_utf8_lossy(&o.stdout).into_owned();
                s.push_str(&String::from_utf8_lossy(&o.stderr));
                (o.status.success(), s.trim().to_string())
            }
            Err(e) => (false, e.to_string()),
        }
    }
}

fn check(name: &str, status: Status, detail: impl Into<String>, fix: Option<&str>) -> Check {
    Check { name: name.into(), status, detail: detail.into(), fix: fix.map(String::from) }
}

fn first_line(s: &str) -> &str {
    s.lines().next().unwrap_or("").trim()
}

/// Every check for this machine, and for the configured lists when
/// `sandbox` is given.
pub fn run(sys: &dyn System, sandbox: Option<&Sandbox>) -> Vec<Check> {
    let mut out = Vec::new();
    match sys.os() {
        "macos" => macos(sys, &mut out),
        "linux" => linux(sys, &mut out),
        other => out.push(check("platform", Status::Missing, format!("{other}: Claude Code's sandbox runs on macOS, Linux and WSL2 only"), None)),
    }
    if let Some(s) = sandbox {
        lists(sys, s, &mut out);
    }
    out
}

fn macos(sys: &dyn System, out: &mut Vec<Check>) {
    let exec = Path::new("/usr/bin/sandbox-exec");
    if !sys.exists(exec) {
        out.push(check("seatbelt", Status::Missing, "/usr/bin/sandbox-exec is missing", None));
        return;
    }
    let (ok, text) = sys.run(exec, &["-p", "(version 1)(allow default)", "/usr/bin/true"]);
    if ok {
        out.push(check("seatbelt", Status::Ok, "/usr/bin/sandbox-exec runs a profile", None));
    } else {
        out.push(check("seatbelt", Status::Missing, format!("/usr/bin/sandbox-exec failed: {}", first_line(&text)), None));
    }
}

fn linux(sys: &dyn System, out: &mut Vec<Check>) {
    if let Some(v) = sys.read(Path::new("/proc/version")) {
        if v.to_ascii_lowercase().contains("microsoft") {
            out.push(check("platform", Status::Info, "WSL: the sandbox needs WSL2 (WSL1 is refused)", None));
        }
    }
    let bwrap = sys.which("bwrap");
    match &bwrap {
        Some(p) => {
            let (_, v) = sys.run(p, &["--version"]);
            out.push(check("bubblewrap", Status::Ok, format!("{} ({})", p.display(), first_line(&v)), None));
        }
        None => out.push(check(
            "bubblewrap",
            Status::Missing,
            "bwrap is not on PATH",
            Some("sudo apt-get install bubblewrap   (Fedora: sudo dnf install bubblewrap)"),
        )),
    }
    match sys.which("socat") {
        Some(p) => {
            let (_, v) = sys.run(&p, &["-V"]);
            let version = v.lines().find(|l| l.contains("socat version")).unwrap_or("").trim().to_string();
            out.push(check("socat", Status::Ok, format!("{} {}", p.display(), version).trim().to_string(), None));
        }
        None => out.push(check(
            "socat",
            Status::Missing,
            "socat is not on PATH",
            Some("sudo apt-get install socat   (Fedora: sudo dnf install socat)"),
        )),
    }
    // Unprivileged user namespaces.
    let read_num = |p: &str| sys.read(Path::new(p)).and_then(|s| s.trim().parse::<i64>().ok());
    if read_num("/proc/sys/kernel/unprivileged_userns_clone") == Some(0) {
        out.push(check(
            "user namespaces",
            Status::Missing,
            "kernel.unprivileged_userns_clone = 0",
            Some("sudo sysctl -w kernel.unprivileged_userns_clone=1 (and persist it in /etc/sysctl.d/)"),
        ));
    }
    if read_num("/proc/sys/user/max_user_namespaces") == Some(0) {
        out.push(check(
            "user namespaces",
            Status::Missing,
            "user.max_user_namespaces = 0",
            Some("sudo sysctl -w user.max_user_namespaces=15000 (and persist it in /etc/sysctl.d/)"),
        ));
    }
    let apparmor = read_num("/proc/sys/kernel/apparmor_restrict_unprivileged_userns") == Some(1);
    if apparmor {
        let usr_bwrap = bwrap.as_deref() == Some(Path::new("/usr/bin/bwrap"));
        if usr_bwrap && sys.exists(Path::new("/etc/apparmor.d/bwrap")) {
            out.push(check("apparmor", Status::Ok, "the user namespace restriction is on; /etc/apparmor.d/bwrap exists", None));
        } else if usr_bwrap {
            out.push(check(
                "apparmor",
                Status::Missing,
                "kernel.apparmor_restrict_unprivileged_userns = 1 and no AppArmor profile for /usr/bin/bwrap",
                Some("add /etc/apparmor.d/bwrap as code.claude.com/docs/en/sandboxing#add-an-apparmor-profile-for-bubblewrap shows, then sudo systemctl reload apparmor"),
            ));
        } else {
            out.push(check(
                "apparmor",
                Status::Missing,
                "kernel.apparmor_restrict_unprivileged_userns = 1 and Claude Code runs a bwrap other than /usr/bin/bwrap",
                Some("sudo sysctl -w kernel.apparmor_restrict_unprivileged_userns=0 (the documented alternative to a profile)"),
            ));
        }
    }
    if sys.exists(Path::new("/.dockerenv")) || sys.exists(Path::new("/run/.containerenv")) {
        out.push(check(
            "container",
            Status::Warn,
            "this runs in a container: bubblewrap may not mount a fresh /proc (sandbox.enableWeakerNestedSandbox weakens the isolation)",
            None,
        ));
    }
    // A real start: the same namespaces bubblewrap needs for the sandbox.
    if let Some(p) = &bwrap {
        let (ok, text) = sys.run(p, &["--ro-bind", "/", "/", "--dev", "/dev", "--unshare-user", "--unshare-net", "--die-with-parent", "true"]);
        if ok {
            out.push(check("bubblewrap probe", Status::Ok, "bwrap starts a read-only, network-less namespace", None));
        } else {
            out.push(check("bubblewrap probe", Status::Missing, format!("bwrap could not start: {}", first_line(&text)), None));
        }
    }
    out.push(check(
        "seccomp filter",
        Status::Info,
        "optional (Unix socket blocking); `/sandbox` shows a Dependencies tab when it is missing",
        Some("npm install -g @anthropic-ai/sandbox-runtime"),
    ));
}

/// The configured lists on this machine: a `denyWrite` path that does not
/// exist, and an `allowWrite` path that does not exist.
fn lists(sys: &dyn System, s: &Sandbox, out: &mut Vec<Check>) {
    let Some(paths) = &s.paths else { return };
    let mut missing_allow = Vec::new();
    let mut missing_deny = Vec::new();
    for profile in super::WriteProfile::ALL {
        let l = s.lists(profile);
        for e in l.allow_write {
            let p = super::expand_entry(&e, &paths.home);
            if !sys.exists(&p) && !missing_allow.contains(&e) {
                missing_allow.push(e);
            }
        }
        for e in l.deny_write {
            let p = super::expand_entry(&e, &paths.home);
            if !sys.exists(&p) && !missing_deny.contains(&e) {
                missing_deny.push(e);
            }
        }
    }
    out.push(check("switch", Status::Info, format!("[sandbox] enabled = {} (Nucleus sessions)", s.config.enabled), None));
    if !missing_allow.is_empty() {
        out.push(check("allowWrite", Status::Info, format!("not on this machine (no effect until created): {}", missing_allow.join(", ")), None));
    }
    if !missing_deny.is_empty() {
        // Not verified yet whether Claude Code's generated profile denies a
        // path created after the session started (ADR-041 notes).
        let note = "not on this machine; check in a sandboxed session that a file created later at these paths is still denied";
        out.push(check("denyWrite", Status::Info, format!("{note}: {}", missing_deny.join(", ")), None));
    }
}

/// True when no check is `Missing`.
pub fn passed(checks: &[Check]) -> bool {
    checks.iter().all(|c| c.status != Status::Missing)
}
