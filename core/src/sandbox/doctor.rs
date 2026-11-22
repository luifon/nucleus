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
        launchers(sys, s, &mut out);
    }
    out
}

/// The routes by which a Claude Code session gets its sandbox settings
/// (ADR-041 implementation notes, "Launchers"): the user settings file must
/// hold no write list and no grant that widens every session's writes, the
/// interactive settings file must match what `[sandbox]` renders now, and
/// the `claude` function must be loaded by `~/.zshenv`. Launchers that do not
/// pass through the function are listed as not covered.
fn launchers(sys: &dyn System, s: &Sandbox, out: &mut Vec<Check>) {
    let Some(paths) = &s.paths else { return };
    let home = &paths.home;
    let fallback = s.user_fallback_value();
    let mut fallback_installed = false;
    for name in [".claude/settings.json", ".claude/settings.local.json"] {
        let file = home.join(name);
        let Some(text) = sys.read(&file) else { continue };
        let Ok(v) = serde_json::from_str::<serde_json::Value>(&text) else {
            out.push(check("user settings", Status::Warn, format!("{} is not valid JSON; not checked", file.display()), None));
            continue;
        };
        // The fallback lives in settings.json only (the installer's file).
        let expected = if name == ".claude/settings.json" { fallback.as_ref() } else { None };
        fallback_installed |= user_settings(&file, &v, expected, out);
    }
    let interactive = home.join(super::INTERACTIVE_SETTINGS_FILE);
    let installed = match sys.read(&interactive) {
        None => {
            out.push(check(
                "interactive settings",
                Status::Info,
                format!("{} does not exist: the operator's sessions start without the sandbox", interactive.display()),
                Some("tools/sandbox/install-sandbox-settings.sh"),
            ));
            false
        }
        Some(text) => {
            let want = s.settings_value(super::WriteProfile::Interactive);
            match serde_json::from_str::<serde_json::Value>(&text) {
                Ok(v) if v == want => out.push(check("interactive settings", Status::Ok, format!("{} matches [sandbox]", interactive.display()), None)),
                Ok(_) => out.push(check(
                    "interactive settings",
                    Status::Warn,
                    format!("{} differs from what [sandbox] renders now (configuration or environment changed)", interactive.display()),
                    Some("tools/sandbox/install-sandbox-settings.sh"),
                )),
                Err(_) => out.push(check(
                    "interactive settings",
                    Status::Missing,
                    format!("{} is not valid JSON: the claude function refuses to start sessions", interactive.display()),
                    Some("tools/sandbox/install-sandbox-settings.sh"),
                )),
            }
            true
        }
    };
    let zshenv = home.join(".zshenv");
    let wrapper = sys.read(&zshenv).is_some_and(|t| {
        t.lines().any(|l| {
            let l = l.trim_start();
            !l.starts_with('#') && l.contains("claude-wrapper.zsh")
        })
    });
    match (wrapper, installed) {
        (true, _) => out.push(check("claude function", Status::Ok, format!("{} sources tools/claude-wrapper.zsh", zshenv.display()), None)),
        (false, true) => out.push(check(
            "claude function",
            Status::Missing,
            format!("{} does not source tools/claude-wrapper.zsh: the interactive settings reach no session", zshenv.display()),
            Some("add `source <checkout>/tools/claude-wrapper.zsh` to ~/.zshenv"),
        )),
        (false, false) => out.push(check("claude function", Status::Info, format!("{} does not source tools/claude-wrapper.zsh", zshenv.display()), None)),
    }
    match (&fallback, fallback_installed) {
        (Some(_), true) => out.push(check(
            "user fallback",
            Status::Ok,
            "the user settings file turns the sandbox on for sessions started without --settings (working folder and temp folder writable, the common denyWrite)",
            None,
        )),
        // Review L2: reported whether or not the interactive file is
        // installed.
        (Some(_), false) => out.push(check(
            "user fallback",
            Status::Warn,
            "[sandbox] user_fallback is on but the user settings file does not hold it exactly (missing, different, or with other sandbox keys): sessions started without --settings run unsandboxed or weaker",
            Some("tools/sandbox/install-sandbox-settings.sh"),
        )),
        _ => {}
    }
    if installed && fallback_installed {
        out.push(check(
            "not covered",
            Status::Info,
            "sessions that do not start through the zsh `claude` function (`claude-cli://` deep links, the desktop app and IDE extensions, \
             bash or sh, `command claude` or an absolute path) run with the user-level fallback: their working folder and the temp folder \
             are writable, the common denyWrite applies, the network is confined, and a repository's own settings file can turn it off. \
             Codex agents are not Claude Code",
            None,
        ));
    } else if installed {
        out.push(check(
            "not covered",
            Status::Warn,
            "sessions that do not start through the zsh `claude` function run without the interactive sandbox: \
             `claude-cli://` deep links, the desktop app and IDE extensions, bash or sh, `command claude` or an absolute path, \
             and Codex agents. Orca terminals run `zsh -l`, so Claude agents typed or dispatched there are covered. \
             Nucleus sessions pass their own profile's --settings and are not affected",
            None,
        ));
    }
}

/// Checks of one user-level settings file. `fallback` is the user-level
/// fallback this file should hold (`settings.json` with `[sandbox]
/// user_fallback` on). Returns whether the file holds it as rendered now.
fn user_settings(file: &Path, v: &serde_json::Value, fallback: Option<&serde_json::Value>, out: &mut Vec<Check>) -> bool {
    let shown = file.display();
    let fs = v.pointer("/sandbox/filesystem");
    // The installer's keys of the file, in the fallback's form.
    let owned = |v: &serde_json::Value| {
        let sb = v.get("sandbox");
        let mut o = serde_json::Map::new();
        for k in ["enabled", "failIfUnavailable", "allowUnsandboxedCommands"] {
            if let Some(x) = sb.and_then(|s| s.get(k)) {
                o.insert(k.to_string(), x.clone());
            }
        }
        if let Some(d) = sb.and_then(|s| s.pointer("/filesystem/denyWrite")) {
            o.insert("filesystem".into(), serde_json::json!({ "denyWrite": d }));
        }
        serde_json::json!({ "sandbox": o })
    };
    let has_deny = fs.and_then(|f| f.get("denyWrite")).is_some();
    // Review L2: every other key under `sandbox` (a Unix-socket or network
    // grant, a weaker nested sandbox, …) changes what the fallback gives;
    // the fallback holds only when there is none.
    let mut extra: Vec<String> = Vec::new();
    if let Some(sb) = v.get("sandbox").and_then(|x| x.as_object()) {
        for (k, x) in sb {
            match k.as_str() {
                "enabled" | "failIfUnavailable" | "allowUnsandboxedCommands" => {}
                "filesystem" => {
                    for fk in x.as_object().map(|o| o.keys().cloned().collect::<Vec<_>>()).unwrap_or_default() {
                        if fk != "denyWrite" {
                            extra.push(format!("filesystem.{fk}"));
                        }
                    }
                }
                "network" => {
                    for nk in x.as_object().map(|o| o.keys().cloned().collect::<Vec<_>>()).unwrap_or_default() {
                        extra.push(format!("network.{nk}"));
                    }
                    if !x.is_object() {
                        extra.push("network".into());
                    }
                }
                other => extra.push(other.to_string()),
            }
        }
    }
    let holds_fallback = extra.is_empty() && fallback.is_some_and(|f| owned(v) == *f);
    // Keys warned about below with their own reason are not repeated.
    let own_reason = ["filesystem.allowWrite", "filesystem.disabled", "excludedCommands"];
    let other: Vec<&String> = extra.iter().filter(|k| !own_reason.contains(&k.as_str())).collect();
    if !other.is_empty() {
        out.push(check(
            "user settings",
            Status::Warn,
            format!(
                "{shown} sets sandbox key(s) the fallback does not have: {}; they reach every session started without --settings (a Unix-socket or network grant, a weaker nested sandbox)",
                other.iter().map(|k| format!("sandbox.{k}")).collect::<Vec<_>>().join(", ")
            ),
            Some("remove them, or move them into a launcher's --settings"),
        ));
    }
    if let (Some(_), true, false) = (fallback, has_deny, holds_fallback) {
        out.push(check(
            "user settings",
            Status::Warn,
            format!("{shown} holds a user-level fallback that differs from what [sandbox] renders now"),
            Some("tools/sandbox/install-sandbox-settings.sh"),
        ));
    }
    // A denyWrite list is expected there only as the fallback's (it holds
    // the list every profile has, so it widens nothing); an allowWrite list
    // is never expected.
    let lists: Vec<&str> = ["allowWrite", "denyWrite"]
        .into_iter()
        .filter(|k| fs.and_then(|f| f.get(*k)).is_some())
        .filter(|k| !(*k == "denyWrite" && fallback.is_some()))
        .collect();
    if !lists.is_empty() {
        out.push(check(
            "user settings",
            Status::Missing,
            format!(
                "{shown} has sandbox.filesystem.{}: Claude Code merges these lists into every session, the narrow Nucleus profiles included",
                lists.join(" and ")
            ),
            Some("tools/sandbox/install-sandbox-settings.sh removes them (the interactive lists move to --settings)"),
        ));
    }
    if fs.and_then(|f| f.get("disabled")).is_some() {
        out.push(check("user settings", Status::Warn, format!("{shown} has sandbox.filesystem.disabled"), None));
    }
    let non_empty = |p: &str| v.pointer(p).and_then(|x| x.as_array()).is_some_and(|a| !a.is_empty());
    if non_empty("/sandbox/excludedCommands") {
        out.push(check("user settings", Status::Warn, format!("{shown} has sandbox.excludedCommands: those commands run outside the sandbox in every session"), None));
    }
    if non_empty("/permissions/additionalDirectories") {
        out.push(check(
            "user settings",
            Status::Warn,
            format!("{shown} has permissions.additionalDirectories: sandboxed commands of every session may write there"),
            None,
        ));
    }
    let edit_allows = v
        .pointer("/permissions/allow")
        .and_then(|a| a.as_array())
        .map(|a| a.iter().filter_map(|e| e.as_str()).filter(|e| e.starts_with("Edit(") || e.starts_with("Write(")).count())
        .unwrap_or(0);
    if edit_allows > 0 {
        out.push(check(
            "user settings",
            Status::Warn,
            format!("{shown} has {edit_allows} Edit(...)/Write(...) allow rule(s): sandboxed commands of every session may write there too"),
            None,
        ));
    }
    if let Some(e) = v.pointer("/sandbox/enabled").and_then(|e| e.as_bool()) {
        out.push(check(
            "user settings",
            Status::Info,
            format!("{shown} sets sandbox.enabled = {e} for sessions started without --settings"),
            None,
        ));
    }
    holds_fallback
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

/// Claude Code exposes its optional filter status in the interactive
/// sandbox panel. These version checks establish what can be checked
/// from an instance command without starting a provider session.
pub(crate) fn linux_swarm_dependencies(sys: &dyn System) -> anyhow::Result<String> {
    let mut versions = Vec::new();
    for (name, flag) in [("bwrap", "--version"), ("socat", "-V")] {
        let path = sys.which(name).filter(|p| p.is_absolute())
            .ok_or_else(|| anyhow::anyhow!("swarm-session-sandbox-dependency: {name} is missing"))?;
        let (ok, output) = sys.run(&path, &[flag]);
        let version = output.lines().find(|line| line.contains("version") || line.starts_with("bubblewrap "))
            .unwrap_or(first_line(&output));
        anyhow::ensure!(ok && !version.is_empty(), "swarm-session-sandbox-dependency: {name} version check failed");
        versions.push(format!("{name}: {version}"));
    }
    Ok(format!("{}; socket filter not verified; this node relies on filesystem denial of socket paths", versions.join(", ")))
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

#[cfg(test)]
mod swarm_dependencies_tests {
    use super::*;

    struct LinuxReport { missing: Option<&'static str> }

    impl System for LinuxReport {
        fn os(&self) -> &str { "linux" }
        fn which(&self, name: &str) -> Option<PathBuf> {
            (Some(name) != self.missing).then(|| Path::new("/usr/bin").join(name))
        }
        fn read(&self, _: &Path) -> Option<String> { None }
        fn exists(&self, _: &Path) -> bool { false }
        fn run(&self, program: &Path, args: &[&str]) -> (bool, String) {
            match (program.file_name().unwrap().to_str().unwrap(), args) {
                ("bwrap", ["--version"]) => (true, "bubblewrap 0.11.0".into()),
                ("socat", ["-V"]) => (true, "socat version 1.8.0.3".into()),
                _ => panic!("unexpected dependency version check"),
            }
        }
    }

    #[test]
    fn standalone_dependency_versions_do_not_attest_the_claude_socket_filter() {
        let report = linux_swarm_dependencies(&LinuxReport { missing: None }).unwrap();
        assert_eq!(report, "bwrap: bubblewrap 0.11.0, socat: socat version 1.8.0.3; socket filter not verified; this node relies on filesystem denial of socket paths");
        let error = linux_swarm_dependencies(&LinuxReport { missing: Some("socat") }).unwrap_err();
        assert_eq!(error.to_string(), "swarm-session-sandbox-dependency: socat is missing");
    }
}
